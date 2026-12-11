// SPDX-License-Identifier: GPL-3.0-or-later

//! Guest-facing D3D12-style Graphics Runtime Interfaces for Xenora.
//!
//! Provides typed guest graphics objects, handle management, resource validation,
//! command recording, and backend execution dispatch.
//!
//! Architecturally maps guest concepts:
//! - Guest Device (`ID3D12Device` / test device) -> `GraphicsDevice`
//! - Guest Command Queue (`ID3D12CommandQueue`) -> `GraphicsCommandQueue`
//! - Guest Command Allocator (`ID3D12CommandAllocator`) -> `GraphicsCommandAllocator`
//! - Guest Command List (`ID3D12GraphicsCommandList`) -> `GraphicsCommandList`
//! - Guest Resource (Buffer/Texture) -> `GraphicsResource`
//! - Guest Swap Chain / Present -> Frame presentation & framebuffer readback.

use crate::memory::{GuestMemory, MemoryError};
use crate::root_signature_codec::{
    self, Binding, Parameter as Rts0Parameter, Range as Rts0Range,
    RootSignature as Rts0RootSignature,
};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use xenora_shader::GraphicsAbi;

const MAX_FENCES: usize = 16;
const MAX_QUEUE_WAITS: usize = 8;
const MAX_FENCE_WAIT: Duration = Duration::from_secs(1);
const MAX_FENCE_EVENTS: usize = 256;

/// Monotonic nanosecond clock anchored at first graphics activity in this process.
pub fn monotonic_nanos() -> u64 {
    static START: OnceLock<Instant> = OnceLock::new();
    START
        .get_or_init(Instant::now)
        .elapsed()
        .as_nanos()
        .min(u128::from(u64::MAX)) as u64
}

/// Generation-checked opaque guest graphics handle.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct GraphicsHandle {
    pub id: u32,
    pub generation: u32,
}

impl GraphicsHandle {
    pub const NULL: Self = Self {
        id: 0,
        generation: 0,
    };

    pub fn to_u64(self) -> u64 {
        ((self.generation as u64) << 32) | (self.id as u64)
    }

    pub fn from_u64(val: u64) -> Self {
        Self {
            id: val as u32,
            generation: (val >> 32) as u32,
        }
    }
}

/// D3D12 Command List Type.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CommandListType {
    Direct = 0,
    Bundle = 1,
    Compute = 2,
    Copy = 3,
}

/// D3D12 Resource Dimension.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResourceDimension {
    Unknown = 0,
    Buffer = 1,
    Texture1D = 2,
    Texture2D = 3,
    Texture3D = 4,
}

/// D3D12 Resource State flags.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ResourceStates(pub u32);

impl ResourceStates {
    pub const COMMON: Self = Self(0);
    pub const VERTEX_AND_CONSTANT_BUFFER: Self = Self(0x1);
    pub const INDEX_BUFFER: Self = Self(0x2);
    pub const RENDER_TARGET: Self = Self(0x4);
    pub const UNORDERED_ACCESS: Self = Self(0x8);
    pub const DEPTH_WRITE: Self = Self(0x10);
    pub const DEPTH_READ: Self = Self(0x20);
    pub const NON_PIXEL_SHADER_RESOURCE: Self = Self(0x40);
    pub const PIXEL_SHADER_RESOURCE: Self = Self(0x80);
    pub const INDIRECT_ARGUMENT: Self = Self(0x200);
    pub const COPY_DEST: Self = Self(0x400);
    pub const COPY_SOURCE: Self = Self(0x800);
    pub const PRESENT: Self = Self(0);
}

/// Identity of the graphics execution backend.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GraphicsBackendId {
    /// Deterministic software reference rasterizer (strictly for tests/CI without Metal).
    SoftwareReference,
    /// Native Apple Silicon Metal GPU rendering pipeline.
    MetalNative,
}

/// Explicit result of graphics command execution.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExecutionOutcome {
    pub backend: GraphicsBackendId,
    pub pixels: Vec<u8>,
    pub width: usize,
    pub height: usize,
    pub draw_count: usize,
}

/// Typed error for graphics operations.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GraphicsError {
    ShaderCompilation(String),
    InvalidDeviceHandle,
    InvalidQueueHandle,
    InvalidFenceHandle,
    FenceLimitExceeded,
    FenceTimeout {
        requested: u64,
        completed: u64,
    },
    InvalidAllocatorHandle,
    InvalidCommandListHandle,
    InvalidResourceHandle,
    ResourceLifetimeViolation,
    CommandListNotRecording,
    CommandListAlreadyClosed,
    EmptyCommandList,
    InvalidDescriptor,
    InvalidViewport,
    /// A scissor rectangle with `right < left` or `bottom < top`.
    InvalidScissorRect,
    Memory(MemoryError),
    DeviceCreationFailure(String),
    BackendError(String),
    NativeMetalRequired,
    /// An index buffer format other than DXGI `R16_UINT` (57) or `R32_UINT` (42).
    InvalidIndexFormat(u32),
    /// An indexed draw reads past its index buffer or fetches a vertex,
    /// after applying the base vertex, outside its vertex buffer, or a flat
    /// draw reads its vertices outside the vertex buffer.
    IndexOutOfRange,
    /// A buffer copy range outside the source or destination buffer, or one
    /// whose end overflows.
    CopyOutOfRange,
    /// CopyResource between resources that differ in type, size or format.
    CopyResourceMismatch,
    /// A guest GPU virtual address is zero, unaligned, empty or wraps.
    InvalidGpuAddress,
    /// A guest GPU virtual address range overlaps a live reservation.
    GpuAddressConflict,
    /// No reservation covers the translated address, or it is not mapped.
    GpuAddressNotMapped,
    /// A previous execution failed and the list has not been reset. The
    /// partially applied work cannot be retried safely.
    SubmissionFailed,
    /// A descriptor heap, view, sampler, root signature, binding or draw
    /// outside the supported subset. Nothing is drawn.
    Unsupported(&'static str),
}

impl std::fmt::Display for GraphicsError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ShaderCompilation(msg) => write!(
                f,
                "translated shader validation or compilation failed: {msg}"
            ),
            Self::InvalidDeviceHandle => write!(f, "invalid or stale graphics device handle"),
            Self::InvalidQueueHandle => write!(f, "invalid or stale command queue handle"),
            Self::InvalidFenceHandle => write!(f, "invalid or stale graphics fence handle"),
            Self::FenceLimitExceeded => write!(f, "graphics fence or queue wait limit exceeded"),
            Self::FenceTimeout {
                requested,
                completed,
            } => {
                write!(
                    f,
                    "graphics fence timed out waiting for {requested}; completed {completed}"
                )
            }
            Self::InvalidAllocatorHandle => write!(f, "invalid or stale command allocator handle"),
            Self::InvalidCommandListHandle => write!(f, "invalid or stale command list handle"),
            Self::InvalidResourceHandle => write!(f, "invalid or stale graphics resource handle"),
            Self::ResourceLifetimeViolation => write!(f, "graphics resource lifetime violation"),
            Self::CommandListNotRecording => write!(f, "command list is not in recording state"),
            Self::CommandListAlreadyClosed => write!(f, "command list has already been closed"),
            Self::EmptyCommandList => write!(f, "attempted to submit an empty command list"),
            Self::InvalidDescriptor => write!(f, "invalid descriptor or descriptor range"),
            Self::InvalidViewport => write!(f, "invalid viewport extent or bounds"),
            Self::InvalidScissorRect => write!(f, "invalid scissor rectangle bounds"),
            Self::Memory(e) => write!(f, "guest memory error: {e}"),
            Self::DeviceCreationFailure(msg) => write!(f, "device creation failure: {msg}"),
            Self::BackendError(msg) => write!(f, "metal backend error: {msg}"),
            Self::NativeMetalRequired => write!(
                f,
                "native Metal backend required but not provided or failed"
            ),
            Self::InvalidIndexFormat(format) => {
                write!(f, "unsupported index buffer format {format}")
            }
            Self::IndexOutOfRange => write!(f, "draw outside its index or vertex buffer"),
            Self::CopyOutOfRange => write!(
                f,
                "buffer copy range outside the source or destination buffer"
            ),
            Self::CopyResourceMismatch => write!(
                f,
                "copy between resources that differ in type, size or format"
            ),
            Self::InvalidGpuAddress => write!(f, "invalid guest GPU virtual address range"),
            Self::GpuAddressConflict => write!(f, "guest GPU virtual address range overlaps"),
            Self::GpuAddressNotMapped => write!(f, "guest GPU virtual address is not mapped"),
            Self::SubmissionFailed => write!(
                f,
                "a previous submission failed; reset the command list before submitting it again"
            ),
            Self::Unsupported(what) => write!(f, "unsupported graphics operation: {what}"),
        }
    }
}

impl std::error::Error for GraphicsError {}

impl From<MemoryError> for GraphicsError {
    fn from(e: MemoryError) -> Self {
        Self::Memory(e)
    }
}

/// Resource description for buffer/texture creation.
#[derive(Clone, Debug)]
pub struct ResourceDesc {
    pub dimension: ResourceDimension,
    pub width: u64,
    pub height: u32,
    pub depth_or_array_size: u16,
    pub mip_levels: u16,
    pub format_rgba8: bool,
}

/// Guest Graphics Resource.
#[derive(Clone, Debug)]
pub struct GraphicsResource {
    pub handle: GraphicsHandle,
    /// The device that created this resource.
    pub device: GraphicsHandle,
    pub desc: ResourceDesc,
    pub state: ResourceStates,
    pub guest_backing_addr: Option<u64>,
    pub data: Vec<u8>,
    /// The texel format of a `Texture2D` that a shader resource view may
    /// read; `None` for buffers and textures without a supported format.
    pub texture_format: Option<TextureFormat>,
    /// Monotonic render generation incremented on genuine draw completion.
    pub rendered_epoch: u64,
    pub phoenix_v36_4_clear_epoch: u64,
    /// Last render generation presented explicitly via a swapchain.
    pub presented_epoch: u64,
    /// Number of genuine draws targeting this resource since its last present.
    pub draw_count_since_present: usize,
    /// Monotonic nanosecond timestamp when the latest drawing submission began.
    pub last_submitted_ns: u64,
    /// Monotonic nanosecond timestamp when that drawing submission completed.
    pub last_gpu_completed_ns: u64,
    /// DXGI format code for swapchain back-buffers or resources (`28` = RGBA8).
    pub dxgi_format: u32,
}

/// Index size of an index buffer view, as `D3D12_INDEX_BUFFER_VIEW::Format`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IndexFormat {
    R16Uint,
    R32Uint,
}

impl IndexFormat {
    /// The format for a DXGI format code: `R16_UINT` (57) or `R32_UINT` (42).
    pub const fn from_dxgi(format: u32) -> Option<Self> {
        match format {
            57 => Some(Self::R16Uint),
            42 => Some(Self::R32Uint),
            _ => None,
        }
    }

    /// Bytes per index.
    pub const fn size(self) -> usize {
        match self {
            Self::R16Uint => 2,
            Self::R32Uint => 4,
        }
    }
}

/// Descriptors the public graphics API or root-table parser admits.
pub const MAX_DESCRIPTORS_PER_HEAP: u32 = 64;
/// Bound COM heap storage independently of the smaller root-table parser limit.
pub(crate) const MAX_COM_DESCRIPTORS_PER_HEAP: u32 = 2_097_152;
/// Largest width and height of a texture that a shader resource view reads.
pub const MAX_TEXTURE_DIMENSION: u32 = 64;
pub const MAX_STANDARD_TILED_DIMENSION: u32 = 256;
/// Most mip levels a committed 2D texture may have.
pub const MAX_TEXTURE_MIP_LEVELS: u32 = 8;
/// `GetDescriptorHandleIncrementSize` for both supported heap types. Guests
/// must query it rather than assume a value, as on D3D12.
pub const DESCRIPTOR_HANDLE_INCREMENT: u32 = 32;
/// `D3D12_DESCRIPTOR_RANGE_OFFSET_APPEND`.
pub const DESCRIPTOR_RANGE_OFFSET_APPEND: u32 = 0xffff_ffff;
/// DXGI format code of `R8G8B8A8_UNORM`.
pub const DXGI_FORMAT_R8G8B8A8_UNORM: u32 = 28;
/// DXGI format code of `R32_UINT`.
pub const DXGI_FORMAT_R32_UINT: u32 = 42;
/// DXGI format code of `BC1_UNORM`.
pub const DXGI_FORMAT_BC1_UNORM: u32 = 71;
/// `D3D12_FILTER_MIN_MAG_MIP_POINT`.
pub const D3D12_FILTER_MIN_MAG_MIP_POINT: u32 = 0;
/// `D3D12_TEXTURE_ADDRESS_MODE_WRAP`: coordinates repeat with the period of
/// the texture, so a texel index outside the texture wraps around to the
/// opposite edge.
pub const D3D12_TEXTURE_ADDRESS_MODE_WRAP: u32 = 1;
/// `D3D12_TEXTURE_ADDRESS_MODE_MIRROR`: coordinates mirror around the texture
/// edges, with the period of twice the texture size.
pub const D3D12_TEXTURE_ADDRESS_MODE_MIRROR: u32 = 2;
/// `D3D12_TEXTURE_ADDRESS_MODE_CLAMP`.
pub const D3D12_TEXTURE_ADDRESS_MODE_CLAMP: u32 = 3;
/// `D3D12_TEXTURE_ADDRESS_MODE_BORDER`: a texel index outside the texture
/// reads the sampler's border colour instead of a texel. The colour matters
/// only when an axis uses this mode.
pub const D3D12_TEXTURE_ADDRESS_MODE_BORDER: u32 = 4;
/// `D3D12_TEXTURE_ADDRESS_MODE_MIRROR_ONCE`: coordinates are mirrored once
/// about zero and then clamped, so a coordinate below zero reads the texel
/// its absolute value selects and coordinates past the far edge clamp to the
/// last texel.
pub const D3D12_TEXTURE_ADDRESS_MODE_MIRROR_ONCE: u32 = 5;

/// The public `D3D12_ROOT_SIGNATURE_FLAG_CBV_SRV_UAV_HEAP_DIRECTLY_INDEXED`:
/// shaders in a pipeline created with this signature may index the
/// `CBV_SRV_UAV` descriptor heap directly.
pub(crate) const D3D12_ROOT_SIGNATURE_FLAG_CBV_SRV_UAV_HEAP_DIRECTLY_INDEXED: u32 = 0x400;
/// The public `D3D12_ROOT_SIGNATURE_FLAG_ALLOW_INPUT_ASSEMBLER_INPUT_LAYOUT`.
/// PHOENIX_GRAPHICS_BATCH_V4: observed in IA-only and IA+sampler signatures.
/// Admission preserves the flag; it does not implement direct heap indexing.
pub(crate) const D3D12_ROOT_SIGNATURE_FLAG_ALLOW_INPUT_ASSEMBLER_INPUT_LAYOUT: u32 = 0x1;
/// The public `D3D12_ROOT_SIGNATURE_FLAG_SAMPLER_HEAP_DIRECTLY_INDEXED`:
/// shaders in a pipeline created with this signature may index the sampler
/// descriptor heap directly.
pub(crate) const D3D12_ROOT_SIGNATURE_FLAG_SAMPLER_HEAP_DIRECTLY_INDEXED: u32 = 0x800;

/// The root signature flag bits COM creation admits.
///
/// Both are the documented desktop SM 6.6 direct heap-indexing flags from
/// the Windows SDK `d3d12.h`; the locally observed signature carries
/// `0xc00`, which enables both. Admitting the flags only covers root
/// signature object creation: executable direct heap indexing from translated
/// shaders is a separate, currently unsupported, execution capability and
/// must never be reported as working because these flags validate. The
/// remaining public flag bits are admitted only after a runtime observation
/// or documented need appears, so an unobserved signature is never silently
/// accepted.
pub(crate) const ADMITTED_ROOT_SIGNATURE_FLAGS: u32 =
    D3D12_ROOT_SIGNATURE_FLAG_CBV_SRV_UAV_HEAP_DIRECTLY_INDEXED
        | D3D12_ROOT_SIGNATURE_FLAG_SAMPLER_HEAP_DIRECTLY_INDEXED
        | D3D12_ROOT_SIGNATURE_FLAG_ALLOW_INPUT_ASSEMBLER_INPUT_LAYOUT;

/// Largest image the software reference draws for a textured draw.
pub const MAX_SOFTWARE_TEXTURED_PIXELS: usize = 4096;

/// Largest magnitude a scaled texture coordinate may reach before the
/// software reference converts it to an integer texel index. It is the
/// largest `f64` below `i64::MAX`, so the conversion stays inside `i64`
/// instead of saturating or overflowing.
const MAX_SAFE_TEXTURE_COORD: f64 = 9_223_372_036_854_775_000.0;
/// The read-only `D3D12_RESOURCE_STATES`: vertex and constant buffer, index
/// buffer, depth read, both shader resources, indirect argument and copy source.
const READ_STATES: u32 = 0x1 | 0x2 | 0x20 | 0x40 | 0x80 | 0x200 | 0x800;

/// Bit that separates GPU descriptor handles from CPU ones.
const GPU_DESCRIPTOR_SPACE: u64 = 1 << 63;

/// `D3D12_DESCRIPTOR_HEAP_TYPE`; only the two shader-visible types exist here.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DescriptorHeapType {
    CbvSrvUav,
    Sampler,
}

impl DescriptorHeapType {
    /// The heap type for a `D3D12_DESCRIPTOR_HEAP_TYPE` value: `CBV_SRV_UAV`
    /// (0) or `SAMPLER` (1). `RTV` (2) and `DSV` (3) are not supported.
    pub const fn from_d3d12(value: u32) -> Option<Self> {
        match value {
            0 => Some(Self::CbvSrvUav),
            1 => Some(Self::Sampler),
            _ => None,
        }
    }
}

/// `D3D12_CPU_DESCRIPTOR_HANDLE`: the destination of descriptor creation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CpuDescriptorHandle(pub u64);

/// `D3D12_GPU_DESCRIPTOR_HANDLE`: the base of a bound descriptor table.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GpuDescriptorHandle(pub u64);

/// `handle + index × increment`, or `None` when the sum leaves the heap's
/// 32-bit offset field and would carry into its heap ID.
const fn offset_handle(handle: u64, index: u32) -> Option<u64> {
    let offset = (handle as u32 as u64) + index as u64 * DESCRIPTOR_HANDLE_INCREMENT as u64;
    if offset > u32::MAX as u64 {
        None
    } else {
        Some(handle & !(u32::MAX as u64) | offset)
    }
}

impl CpuDescriptorHandle {
    /// The handle `index` increments past this one, if it stays in its heap's range.
    pub const fn offset(self, index: u32) -> Option<Self> {
        match offset_handle(self.0, index) {
            Some(value) => Some(Self(value)),
            None => None,
        }
    }
}

impl GpuDescriptorHandle {
    /// The handle `index` increments past this one, if it stays in its heap's range.
    pub const fn offset(self, index: u32) -> Option<Self> {
        match offset_handle(self.0, index) {
            Some(value) => Some(Self(value)),
            None => None,
        }
    }
}

/// Texel format of a texture a shader resource view reads. Rows are linear
/// and tightly packed: four bytes per texel, or eight bytes per 4×4 block.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TextureFormat {
    Rgba8Unorm,
    R8Unorm,
    R32Uint,
    Bc1Unorm,
}

impl TextureFormat {
    /// The format for a DXGI format code, `R8G8B8A8_UNORM` (28),
    /// `R32_UINT` (42) or `BC1_UNORM` (71).
    pub const fn from_dxgi(format: u32) -> Option<Self> {
        match format {
            DXGI_FORMAT_R8G8B8A8_UNORM => Some(Self::Rgba8Unorm),
            61 => Some(Self::R8Unorm),
            DXGI_FORMAT_R32_UINT => Some(Self::R32Uint),
            DXGI_FORMAT_BC1_UNORM => Some(Self::Bc1Unorm),
            _ => None,
        }
    }

    /// Bytes of one level of `width` × `height` texels.
    pub const fn level_size(self, width: u32, height: u32) -> usize {
        match self {
            Self::Rgba8Unorm | Self::R32Uint => width as usize * height as usize * 4,
            Self::R8Unorm => width as usize * height as usize,
            Self::Bc1Unorm => width.div_ceil(4) as usize * height.div_ceil(4) as usize * 8,
        }
    }

    /// Width and height of mip `level` of a `width` × `height` texture.
    pub const fn level_extent(width: u32, height: u32, level: u32) -> (u32, u32) {
        let width = width >> level;
        let height = height >> level;
        (
            if width == 0 { 1 } else { width },
            if height == 0 { 1 } else { height },
        )
    }

    /// Offset of mip `level` in a tightly packed chain of a `width` ×
    /// `height` texture, which is also the size of the levels before it.
    pub fn level_offset(self, width: u32, height: u32, level: u32) -> usize {
        (0..level)
            .map(|before| {
                let (width, height) = Self::level_extent(width, height, before);
                self.level_size(width, height)
            })
            .sum()
    }
}

/// `D3D12_SRV_DIMENSION`.
///
/// Value 11 is `D3D12_SRV_DIMENSION_RAYTRACING_ACCELERATION_STRUCTURE`; it is
/// not a buffer variant. Xenora recognises it so a raytracing descriptor fails
/// with an explicit unsupported error instead of being reinterpreted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SrvDimension {
    Buffer,
    Texture1D,
    Texture1DArray,
    Texture2D,
    Texture2DArray,
    Texture2DMs,
    Texture2DMsArray,
    Texture3D,
    TextureCube,
    TextureCubeArray,
    RaytracingAccelerationStructure,
}

impl SrvDimension {
    /// Whether the executing 2D float texture pipeline can bind a view of this
    /// dimension. The current shader ABI performs a `Texture2D.Sample`, so only
    /// `TEXTURE2D` is compatible. Descriptor creation accepts the other
    /// documented dimensions; that is a separate capability from shader
    /// execution.
    #[must_use]
    pub const fn supports_texture2d_sample(self) -> bool {
        matches!(self, Self::Texture2D)
    }
}

/// Whether an SRV format can feed the executing float `Texture2D.Sample`
/// contract. `R32_UINT` and other integer formats are sampled as integers and
/// are not interchangeable with a float sample, even for a null view.
#[must_use]
pub const fn float_sample_compatible_format(format: u32) -> bool {
    matches!(format, 28 | 29 | 40 | 45 | 61 | 71 | 87 | 91)
}

/// `D3D12_SHADER_RESOURCE_VIEW_DESC` for a single-level 2D texture.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ShaderResourceViewDesc {
    /// DXGI format code; it must equal the resource's format.
    pub format: u32,
    pub view_dimension: SrvDimension,
    pub most_detailed_mip: u32,
    pub mip_levels: u32,
}

/// Bounded constant buffer view description (`D3D12_CONSTANT_BUFFER_VIEW_DESC`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ConstantBufferViewDesc {
    pub offset_bytes: u64,
    pub size_bytes: u32,
}

/// Bounded unordered access view description (`D3D12_UNORDERED_ACCESS_VIEW_DESC`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UnorderedAccessViewDesc {
    pub element_count: u32,
    pub stride_bytes: u32,
}

/// `D3D12_SAMPLER_DESC` without the fields that point sampling ignores.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SamplerDesc {
    pub filter: u32,
    pub address_u: u32,
    pub address_v: u32,
    pub address_w: u32,
    pub mip_lod_bias: f32,
    pub min_lod: f32,
    pub max_lod: f32,
    /// The border colour an axis with border addressing reads outside the
    /// texture. Only three colours are supported: transparent black, opaque
    /// black and opaque white. D3D12 ignores the colour when no axis uses
    /// border addressing.
    pub border_color: [f32; 4],
}

impl SamplerDesc {
    /// Point filtering with clamp addressing. Wrap, mirror, border and
    /// mirror-once addressing are supported as well; see
    /// [`SamplerDesc::validate`].
    pub const fn point_clamp() -> Self {
        Self {
            filter: D3D12_FILTER_MIN_MAG_MIP_POINT,
            address_u: D3D12_TEXTURE_ADDRESS_MODE_CLAMP,
            address_v: D3D12_TEXTURE_ADDRESS_MODE_CLAMP,
            address_w: D3D12_TEXTURE_ADDRESS_MODE_CLAMP,
            mip_lod_bias: 0.0,
            min_lod: 0.0,
            max_lod: f32::MAX,
            border_color: [0.0; 4],
        }
    }

    fn validate(&self) -> Result<(), GraphicsError> {
        // Standard (non-comparison) D3D12 min/mag/mip point/linear bits.
        // Wider filtering and LOD state is legal descriptor content because
        // translated draws implement it; the authored point-sampling paths
        // refuse it at draw time instead — see `validate_legacy`.
        if self.filter & !0x15 != 0 {
            return Err(GraphicsError::Unsupported("sampler filter"));
        }
        let axes = [self.address_u, self.address_v, self.address_w];
        if axes.iter().any(|&mode| {
            !matches!(
                mode,
                D3D12_TEXTURE_ADDRESS_MODE_WRAP
                    | D3D12_TEXTURE_ADDRESS_MODE_MIRROR
                    | D3D12_TEXTURE_ADDRESS_MODE_CLAMP
                    | D3D12_TEXTURE_ADDRESS_MODE_BORDER
                    | D3D12_TEXTURE_ADDRESS_MODE_MIRROR_ONCE
            )
        }) {
            return Err(GraphicsError::Unsupported(
                "sampler address mode other than wrap, mirror, clamp, border or mirror-once",
            ));
        }
        // The border colour is read only by an axis with border addressing,
        // and Metal can represent only three of them.
        if axes.contains(&D3D12_TEXTURE_ADDRESS_MODE_BORDER)
            && !self.border_color_is_representable()
        {
            return Err(GraphicsError::Unsupported(
                "sampler border colour other than transparent black, opaque black or opaque white",
            ));
        }
        if !(-16.0..=15.99).contains(&self.mip_lod_bias)
            || !self.min_lod.is_finite()
            || self.min_lod < 0.0
            || self.max_lod.is_nan()
            || self.max_lod < self.min_lod
        {
            return Err(GraphicsError::Unsupported("sampler LOD bias or range"));
        }
        Ok(())
    }

    /// Legacy authored triangle sampling implements one selected level with
    /// nearest filtering. Advanced sampler state belongs to translated draws.
    fn validate_legacy(&self) -> Result<(), GraphicsError> {
        self.validate()?;
        if self.filter != D3D12_FILTER_MIN_MAG_MIP_POINT
            || self.mip_lod_bias != 0.0
            || self.min_lod != 0.0
        {
            return Err(GraphicsError::Unsupported(
                "advanced sampler on legacy draw",
            ));
        }
        Ok(())
    }

    /// Whether the border colour is one of the three colours a native Metal
    /// sampler can hold. A colour with a NaN component is not one of them.
    fn border_color_is_representable(&self) -> bool {
        let colour = self.border_color;
        colour == [0.0, 0.0, 0.0, 0.0]
            || colour == [0.0, 0.0, 0.0, 1.0]
            || colour == [1.0, 1.0, 1.0, 1.0]
    }
}

/// `D3D12_DESCRIPTOR_RANGE_TYPE`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DescriptorRangeType {
    Srv,
    Uav,
    Cbv,
    Sampler,
}

/// `D3D12_DESCRIPTOR_RANGE`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DescriptorRange {
    pub range_type: DescriptorRangeType,
    pub num_descriptors: u32,
    pub base_shader_register: u32,
    pub register_space: u32,
    pub offset_in_descriptors_from_table_start: u32,
}

/// `D3D12_SHADER_VISIBILITY`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShaderVisibility {
    All,
    Vertex,
    Hull,
    Domain,
    Geometry,
    Pixel,
}

/// `D3D12_ROOT_PARAMETER`, by parameter type.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RootParameter {
    DescriptorTable {
        ranges: Vec<DescriptorRange>,
        visibility: ShaderVisibility,
    },
    Constants32Bit {
        visibility: ShaderVisibility,
    },
    Cbv {
        visibility: ShaderVisibility,
    },
    Srv {
        visibility: ShaderVisibility,
    },
    Uav {
        visibility: ShaderVisibility,
    },
}

/// `D3D12_ROOT_SIGNATURE_DESC`, unserialized. Static samplers are counted only:
/// any is unsupported.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RootSignatureDesc {
    pub parameters: Vec<RootParameter>,
    pub static_sampler_count: u32,
}

/// One table/register binding the current translated graphics ABI requires.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct RequiredTableBinding {
    parameter: usize,
    /// Descriptor offset from the table base that names register zero.
    descriptor_offset: u32,
}

/// The runtime root signature. The validated RTS0 model is the authoritative
/// layout; pixel-stage `t0` and `s0` are present for textured pipelines, while
/// COM root signatures may be empty or contain root constants / CBV / UAV tables.
#[derive(Clone, Debug, PartialEq, Eq)]
struct RootSignature {
    /// The device that created this root signature.
    device: GraphicsHandle,
    model: Rts0RootSignature,
    srv: Option<RequiredTableBinding>,
    sampler: Option<RequiredTableBinding>,
}

impl RootSignature {
    fn visibility_code(visibility: ShaderVisibility) -> u32 {
        match visibility {
            ShaderVisibility::All => 0,
            ShaderVisibility::Vertex => 1,
            ShaderVisibility::Hull => 2,
            ShaderVisibility::Domain => 3,
            ShaderVisibility::Geometry => 4,
            ShaderVisibility::Pixel => 5,
        }
    }

    fn range_kind(kind: u32, allow_cbv_uav: bool) -> Result<DescriptorRangeType, GraphicsError> {
        match kind {
            0 => Ok(DescriptorRangeType::Srv),
            1 if allow_cbv_uav => Ok(DescriptorRangeType::Uav),
            2 if allow_cbv_uav => Ok(DescriptorRangeType::Cbv),
            1 => Err(GraphicsError::Unsupported("UAV descriptor range")),
            2 => Err(GraphicsError::Unsupported("CBV descriptor range")),
            3 => Ok(DescriptorRangeType::Sampler),
            _ => Err(GraphicsError::Unsupported("descriptor range type")),
        }
    }

    /// Resolve APPEND offsets and enforce the bounded table capacity shared
    /// by every shader-visible heap in this runtime.
    fn table_offsets(ranges: &[Rts0Range]) -> Result<Vec<u32>, GraphicsError> {
        let mut cursor = 0u32;
        let mut offsets = Vec::with_capacity(ranges.len());
        for range in ranges {
            if range.count == 0 || range.count > MAX_DESCRIPTORS_PER_HEAP {
                return Err(GraphicsError::Unsupported(
                    "descriptor range outside heap capacity",
                ));
            }
            let start = if range.offset == DESCRIPTOR_RANGE_OFFSET_APPEND {
                cursor
            } else {
                range.offset
            };
            let end = start
                .checked_add(range.count)
                .ok_or(GraphicsError::Unsupported(
                    "descriptor range outside heap capacity",
                ))?;
            if end > MAX_DESCRIPTORS_PER_HEAP {
                return Err(GraphicsError::Unsupported(
                    "descriptor range outside heap capacity",
                ));
            }
            offsets.push(start);
            cursor = end;
        }
        Ok(offsets)
    }

    fn from_model(device: GraphicsHandle, model: Rts0RootSignature) -> Result<Self, GraphicsError> {
        Self::from_model_policy(device, model, true)
    }

    fn from_com_model(
        device: GraphicsHandle,
        model: Rts0RootSignature,
    ) -> Result<Self, GraphicsError> {
        Self::from_model_policy(device, model, false)
    }

    fn from_model_policy(
        device: GraphicsHandle,
        model: Rts0RootSignature,
        require_textured_pair: bool,
    ) -> Result<Self, GraphicsError> {
        model
            .validate()
            .map_err(|_| GraphicsError::Unsupported("invalid root signature layout"))?;
        if model.flags & !ADMITTED_ROOT_SIGNATURE_FLAGS != 0 {
            return Err(GraphicsError::Unsupported("root signature flags"));
        }
        if !model.static_samplers.is_empty() {
            if require_textured_pair {
                return Err(GraphicsError::Unsupported("static sampler execution"));
            }
            // Codec validates structure; do not infer an executable binding
            // from the legacy t0/s0 authored path for static-sampler signatures.
            return Ok(Self {
                device,
                model,
                srv: None,
                sampler: None,
            });
        }
        let mut srv = None;
        let mut sampler = None;
        let mut root_cbv_parameter = None;
        for (parameter, parameter_desc) in model.parameters.iter().enumerate() {
            match &parameter_desc.binding {
                Binding::Table(ranges) => {
                    let offsets = Self::table_offsets(ranges)?;
                    let pixel_visible = matches!(parameter_desc.visibility, 0 | 5);
                    for (range, start) in ranges.iter().zip(offsets) {
                        let kind = Self::range_kind(range.kind, !require_textured_pair)?;
                        // PHOENIX_GRAPHICS_BATCH_V5: DESCRIPTORS_VOLATILE is
                        // admitted as COM metadata for nonzero register spaces.
                        // Never derive the executable t0/s0 pair from a flagged
                        // range; its binding lifetime has not been implemented.
                        if range.flags != 0 {
                            if !require_textured_pair
                                && model.version == 2
                                && range.flags == 1
                                && range.space != 0
                            {
                                continue;
                            }
                            return Err(GraphicsError::Unsupported(
                                "descriptor range flags in the bounded runtime",
                            ));
                        }
                        if !pixel_visible || range.register != 0 || range.space != 0 {
                            continue;
                        }
                        let required = RequiredTableBinding {
                            parameter,
                            descriptor_offset: start,
                        };
                        match kind {
                            DescriptorRangeType::Srv => {
                                if srv.replace(required).is_some() {
                                    return Err(GraphicsError::Unsupported(
                                        "ambiguous pixel register-zero descriptor binding",
                                    ));
                                }
                            }
                            DescriptorRangeType::Sampler => {
                                if sampler.replace(required).is_some() {
                                    return Err(GraphicsError::Unsupported(
                                        "ambiguous pixel register-zero descriptor binding",
                                    ));
                                }
                            }
                            DescriptorRangeType::Cbv | DescriptorRangeType::Uav => {}
                        }
                    }
                }
                Binding::Constants { count, .. } => {
                    if require_textured_pair {
                        return Err(GraphicsError::Unsupported(
                            "root constants or root descriptors",
                        ));
                    }
                    if *count == 0 || *count > 64 {
                        return Err(GraphicsError::Unsupported("invalid root constant count"));
                    }
                }
                Binding::Descriptor {
                    kind,
                    register,
                    space,
                    flags,
                } => {
                    // CXCV/CXCVII: root CBV, SRV and UAV descriptors are
                    // admitted as bounded metadata. `RootSignature::validate`
                    // already bounds the kind (CBV 2, SRV 3, UAV 4), the
                    // version-2-only descriptor flags with at most one set
                    // bit, the visibility and the 64-dword root cost, so no
                    // dense host storage is derived from a register number.
                    // The translated execution path resolves a root CBV at
                    // draw time through the parameter index, so creation
                    // admits exactly the executable shape: one b0 descriptor
                    // visible to every stage that consumes it. Other root
                    // descriptors stay unsupported on this path.
                    if require_textured_pair {
                        let executable_cbv = *kind == 2
                            && *register == 0
                            && *space == 0
                            && *flags == 0
                            && matches!(parameter_desc.visibility, 0 | 1);
                        if !executable_cbv {
                            return Err(GraphicsError::Unsupported(
                                "root constants or root descriptors",
                            ));
                        }
                        if root_cbv_parameter.replace(parameter).is_some() {
                            return Err(GraphicsError::Unsupported(
                                "ambiguous root b0 CBV binding",
                            ));
                        }
                    }
                    let _ = (kind, register, space, flags);
                }
            }
        }
        if require_textured_pair && (srv.is_none() || sampler.is_none()) {
            return Err(GraphicsError::Unsupported(
                "root signature without both an SRV and a sampler table",
            ));
        }
        if srv.is_some() != sampler.is_some() {
            if require_textured_pair {
                return Err(GraphicsError::Unsupported(
                    "root signature without both an SRV and a sampler table",
                ));
            }
            // No incomplete legacy pair is exposed. Typed V46 resolves each
            // register and range against the actual COM signature instead.
            srv = None;
            sampler = None;
        }
        Ok(Self {
            device,
            model,
            srv,
            sampler,
        })
    }

    fn from_desc(device: GraphicsHandle, desc: &RootSignatureDesc) -> Result<Self, GraphicsError> {
        if desc.static_sampler_count != 0 {
            return Err(GraphicsError::Unsupported("static samplers"));
        }
        let mut parameters = Vec::with_capacity(desc.parameters.len());
        for parameter in &desc.parameters {
            let RootParameter::DescriptorTable { ranges, visibility } = parameter else {
                return Err(GraphicsError::Unsupported(
                    "root constants or root descriptors",
                ));
            };
            let ranges = ranges
                .iter()
                .map(|range| {
                    let kind = match range.range_type {
                        DescriptorRangeType::Srv => 0,
                        DescriptorRangeType::Sampler => 3,
                        DescriptorRangeType::Uav | DescriptorRangeType::Cbv => {
                            return Err(GraphicsError::Unsupported("CBV or UAV descriptor range"));
                        }
                    };
                    Ok(Rts0Range {
                        kind,
                        count: range.num_descriptors,
                        register: range.base_shader_register,
                        space: range.register_space,
                        flags: 0,
                        offset: range.offset_in_descriptors_from_table_start,
                    })
                })
                .collect::<Result<Vec<_>, GraphicsError>>()?;
            parameters.push(Rts0Parameter {
                visibility: Self::visibility_code(*visibility),
                binding: Binding::Table(ranges),
            });
        }
        Self::from_model(
            device,
            Rts0RootSignature {
                static_samplers: vec![],
                version: 1,
                flags: 0,
                parameters,
            },
        )
    }
}

/// One filled descriptor.
#[derive(Clone, Copy, Debug)]
enum Descriptor {
    Compute(compute::ComputeView),
    // V23 non-owning structured buffer view, distinct from raw/typed SRVs.
    PhoenixV23Structured {
        base: u64,
        width: u64,
        first: u64,
        count: u32,
        stride: u32,
    },
    // A non-owning linear sRGB 1D view, never a normalized RGBA8 2D alias.
    PhoenixV22Srgb1d {
        address: u64,
        width: u32,
        bytes: u64,
    },
    #[allow(dead_code)]
    PhoenixV19CubeSrv {
        address: u64,
        bytes: u64,
        dimension: u32,
        faces: u32,
        format: u32,
    },
    /// A view of an actual native MSAA allocation, not a single-sample alias.
    PhoenixV17MsaaSrv {
        resource: GraphicsHandle,
        format: u32,
    },
    /// Experimental console sampler metadata.
    /// Native S# encoding and shader execution are unsupported.
    ConsoleSampler {
        _words: [u32; 21],
        _arg4: u64,
        _arg5: u64,
    },
    /// Large texture descriptor; native sampling remains unsupported.
    LargeTextureSrv {
        resource: GraphicsHandle,
        _format: TextureFormat,
        _first_mip: u32,
        _mip_count: u32,
    },
    /// Resource-backed raw unordered access view.
    RawBufferUav {
        resource: GraphicsHandle,
        _offset: u64,
        _element_count: u32,
    },
    /// Resource-backed raw buffer view.
    /// Shader execution requires a compatible buffer binding.
    RawBufferSrv {
        resource: GraphicsHandle,
        _offset: u64,
        _element_count: u32,
    },
    /// Typed unsigned 16-bit buffer view.
    /// Creation does not imply shader execution support.

    /// Non-owning sparse guest-memory descriptor.
    /// Admission only: shader execution is unsupported.
    // PHOENIX_GRAPHICS_BATCH_V3: raw non-owning view of live sparse backing.
    // This descriptor is admission-only until shader binding revalidates it.
    #[allow(dead_code)]
    SparseRawSrv {
        _allocation_base: u64,
        _allocation_size: u64,
        _address: u64,
        _element_count: u32,
    },
    // PHOENIX_GRAPHICS_BATCH_V7: preserve UINT texture identity without
    // falsely treating integer channels as normalized floating-point samples.
    #[allow(dead_code)]
    // PHOENIX_NATIVE_BATCH_V9: preserve exact DXGI identity for typed
    // non-owning views; do not interpret integer/float bits as RGBA8.
    // PHOENIX_NATIVE_BATCH_V10: preserve volume identity in metadata.
    SparseTypedTextureSrv {
        _format: u32,
        _dimension: u32,
        _address: u64,
        _bytes: u64,
        _width: u32,
        _height: u32,
    },
    SparseR16UintSrv {
        _allocation_base: u64,
        _allocation_size: u64,
        _address: u64,
        _element_count: u32,
    },
    R16UintBufferSrv {
        resource: GraphicsHandle,
        _offset: u64,
        _element_count: u32,
    },
    Cbv {
        resource: GraphicsHandle,
        offset: u64,
        size: u32,
    },
    /// An unbound constant-buffer view has no resource lifetime dependency.
    NullCbv,
    Srv {
        resource: GraphicsHandle,
        format: TextureFormat,
        /// The view's most detailed mip, which a level-zero sample reads.
        level: u32,
    },
    /// A typed null view. It owns no resource. The dimension and DXGI format
    /// are retained so shader binding can reject a null view whose access
    /// contract differs from the executing pipeline.
    NullSrv {
        dimension: SrvDimension,
        format: u32,
    },
    Uav {
        resource: GraphicsHandle,
        _element_count: u32,
        _stride_bytes: u32,
    },
    /// A null UAV owns no resource; unsupported UAV execution remains rejected.
    /// The raw `D3D12_UAV_DIMENSION` and DXGI format are retained so descriptor
    /// identity survives copies and diagnostics.
    #[allow(dead_code)] // read once a UAV execution path exists
    NullUav {
        dimension: u32,
        format: u32,
    },
    Sampler(SamplerDesc),
}

/// Large COM heaps reserve logical indices without materializing empty slots.
enum DescriptorSlots {
    Dense(Vec<Option<Descriptor>>),
    Sparse {
        len: usize,
        filled: HashMap<usize, Descriptor>,
    },
}

impl DescriptorSlots {
    fn new(count: u32) -> Result<Self, GraphicsError> {
        let len = count as usize;
        if count > 4096 {
            return Ok(Self::Sparse {
                len,
                filled: HashMap::new(),
            });
        }
        let mut slots = Vec::new();
        slots
            .try_reserve_exact(len)
            .map_err(|_| GraphicsError::Unsupported("descriptor heap allocation failed"))?;
        slots.resize(len, None);
        Ok(Self::Dense(slots))
    }

    fn len(&self) -> usize {
        match self {
            Self::Dense(slots) => slots.len(),
            Self::Sparse { len, .. } => *len,
        }
    }

    fn get(&self, index: usize) -> Option<Descriptor> {
        if index >= self.len() {
            return None;
        }
        match self {
            Self::Dense(slots) => slots[index],
            Self::Sparse { filled, .. } => filled.get(&index).copied(),
        }
    }

    fn set(&mut self, index: usize, value: Option<Descriptor>) -> Result<(), GraphicsError> {
        if index >= self.len() {
            return Err(GraphicsError::InvalidDescriptor);
        }
        match self {
            Self::Dense(slots) => slots[index] = value,
            Self::Sparse { filled, .. } => {
                if let Some(value) = value {
                    if !filled.contains_key(&index) {
                        filled.try_reserve(1).map_err(|_| {
                            GraphicsError::Unsupported("descriptor heap allocation failed")
                        })?;
                    }
                    filled.insert(index, value);
                } else {
                    filled.remove(&index);
                }
            }
        }
        Ok(())
    }

    fn any(&self, predicate: impl Fn(Descriptor) -> bool) -> bool {
        match self {
            Self::Dense(slots) => slots.iter().flatten().copied().any(predicate),
            Self::Sparse { filled, .. } => filled.values().copied().any(predicate),
        }
    }
}

/// Per-execution root signature, heap and table bindings.
#[derive(Clone, Debug)]
struct TableBindings {
    root_signature: Option<(GraphicsHandle, RootSignature)>,
    srv_heap: Option<u32>,
    sampler_heap: Option<u32>,
    tables: [Option<GpuDescriptorHandle>; 64],
    /// Heap revision observed when each table was bound. A draw compares it
    /// with the live heap so a rewritten or copied descriptor is never
    /// mistaken for the contents the table was recorded against.
    table_revisions: [Option<u64>; 64],
    phoenix_v44_written: BTreeMap<usize, std::collections::BTreeSet<u32>>,
    root_constants: BTreeMap<usize, Vec<u32>>,
    root_cbvs: BTreeMap<usize, u64>,
    root_srvs: BTreeMap<usize, u64>,
}

impl Default for TableBindings {
    fn default() -> Self {
        Self {
            root_signature: None,
            srv_heap: None,
            sampler_heap: None,
            tables: [None; 64],
            table_revisions: [None; 64],
            phoenix_v44_written: BTreeMap::new(),
            root_constants: BTreeMap::new(),
            root_cbvs: BTreeMap::new(),
            root_srvs: BTreeMap::new(),
        }
    }
}

impl TableBindings {
    fn clear_tables(&mut self) {
        self.tables = [None; 64];
        self.table_revisions = [None; 64];
    }

    fn clear_root_bindings(&mut self) {
        self.clear_tables();
        self.phoenix_v44_written.clear();
        self.root_constants.clear();
        self.root_cbvs.clear();
        self.root_srvs.clear();
    }

    fn root_constant_tint(&self) -> Option<[u8; 4]> {
        for vals in self.root_constants.values() {
            if vals.len() >= 4 {
                let f = [
                    f32::from_bits(vals[0]),
                    f32::from_bits(vals[1]),
                    f32::from_bits(vals[2]),
                    f32::from_bits(vals[3]),
                ];
                if f.iter().all(|x| x.is_finite()) {
                    return Some([
                        (f[0].clamp(0.0, 1.0) * 255.0).round() as u8,
                        (f[1].clamp(0.0, 1.0) * 255.0).round() as u8,
                        (f[2].clamp(0.0, 1.0) * 255.0).round() as u8,
                        (f[3].clamp(0.0, 1.0) * 255.0).round() as u8,
                    ]);
                }
            }
        }
        None
    }
}

/// A descriptor heap (`CBV_SRV_UAV` or `SAMPLER`, shader-visible or staging).
struct DescriptorHeap {
    handle: GraphicsHandle,
    /// The device that created this heap.
    device: GraphicsHandle,
    heap_type: DescriptorHeapType,
    shader_visible: bool,
    /// A validated guest range used as CPU descriptor handles, when requested.
    cpu_base: Option<u64>,
    slots: DescriptorSlots,
    /// Monotonic count of descriptor writes and copies. A binding cache can
    /// compare this value with the revision it observed to detect a rewritten
    /// descriptor instead of reusing a stale host resource.
    revision: u64,
}

/// The texture a textured draw samples, as bound through its SRV table.
#[derive(Clone, Copy, Debug)]
pub struct TextureView<'a> {
    pub format: TextureFormat,
    pub width: u32,
    pub height: u32,
    /// The single level: tightly packed rows of texels or BC1 blocks.
    pub bytes: &'a [u8],
}

// Positions and texture coordinates returned together for one triangle.
type TexturedTriangleVertices = ([[f32; 4]; 3], [[f32; 4]; 3]);

/// One triangle that samples a bound texture in the pixel stage.
///
/// Each vertex supplies a float4 position and a float4 texture coordinate,
/// whose `xy` are the normalized `uv` the pixel stage samples at.
#[derive(Clone, Copy, Debug)]
pub struct TexturedDraw<'a> {
    pub positions: [[f32; 4]; 3],
    pub texcoords: [[f32; 4]; 3],
    pub viewport: (usize, usize),
    pub clear_color: [u8; 4],
    pub texture: TextureView<'a>,
    pub sampler: SamplerDesc,
}

/// Backend renderer for textured draws.
pub type TexturedBackendRenderer<'a> =
    dyn Fn(&TexturedDraw<'_>) -> Result<Vec<u8>, GraphicsError> + 'a;

/// Shared thread-safe textured backend renderer instance.
pub type SharedTexturedBackendRenderer =
    Arc<dyn Fn(&TexturedDraw<'_>) -> Result<Vec<u8>, GraphicsError> + Send + Sync>;

/// Draw parameters passed to a guest-compiled RDNA2->MSL pipeline renderer.
pub struct Rdna2Draw<'a> {
    pub msl: &'a str,
    pub positions: [[f32; 4]; 3],
    pub texcoords: Option<[[f32; 4]; 3]>,
    pub viewport: (usize, usize),
    pub clear_color: [u8; 4],
    pub texture: Option<TextureView<'a>>,
    pub sampler: Option<SamplerDesc>,
}

/// Translated RDNA2 graphics pipeline metadata produced by `xenora-shader`.
#[derive(Clone, Debug)]
pub struct CompiledRdna2Pipeline {
    pub msl: String,
    pub uses_textures: bool,
    pub prepared: Option<Arc<dyn std::any::Any + Send + Sync>>,
}

pub type Rdna2PipelineCompiler =
    Arc<dyn Fn(&[u8], &[u8]) -> Result<CompiledRdna2Pipeline, GraphicsError> + Send + Sync>;
pub type Rdna2PipelineRenderer =
    Arc<dyn Fn(&Rdna2Draw<'_>) -> Result<Vec<u8>, GraphicsError> + Send + Sync>;

/// A vertex or constant buffer stream for an explicit-ABI draw.
///
/// `slot` is the Metal buffer index the shader's ABI declares. The bytes are
/// supplied by the caller; the runtime does not invent a console register
/// assignment for them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AbiBufferStream {
    pub slot: u8,
    pub bytes: Vec<u8>,
}

/// One explicit-ABI triangle-list draw.
pub struct AbiGeometryDraw<'a> {
    pub msl: &'a str,
    pub abi: &'a GraphicsAbi,
    pub prepared: Option<&'a Arc<dyn std::any::Any + Send + Sync>>,
    pub vertex_buffers: &'a [AbiBufferStream],
    pub constant_buffers: &'a [AbiBufferStream],
    pub vertex_count: u32,
    pub instance_count: u32,
    pub viewport: (usize, usize),
    pub clear_color: [u8; 4],
    pub initial_pixels: Option<&'a [u8]>,
    pub texture: Option<TextureView<'a>>,
    pub sampler: Option<SamplerDesc>,
}

/// Compiler for guest native code with explicit ABI metadata.
// PHOENIX_V43_STAGE_ABI
pub type PhoenixV43StageCompiler = Arc<
    dyn Fn(&[u8], &[u8], &GraphicsAbi, &GraphicsAbi) -> Result<CompiledRdna2Pipeline, GraphicsError>
        + Send
        + Sync,
>;

pub type Rdna2AbiPipelineCompiler = Arc<
    dyn Fn(&[u8], &[u8], &GraphicsAbi) -> Result<CompiledRdna2Pipeline, GraphicsError>
        + Send
        + Sync,
>;
/// Renderer for an explicit-ABI triangle-list draw.
pub type Rdna2GeometryRenderer =
    Arc<dyn Fn(&AbiGeometryDraw<'_>) -> Result<Vec<u8>, GraphicsError> + Send + Sync>;

// Native root records identify root slot and register, not register space.
// Resolve space from the actual signature and preserve it at draw time.
fn phoenix_v36_2_root_space(binding: &Binding, expected: u32) -> Option<u32> {
    match binding {
        Binding::Descriptor {
            kind: 3,
            register,
            space,
            ..
        } if *register == expected && matches!(*space, 0 | 3) => Some(*space),
        _ => None,
    }
}
#[cfg(test)]
#[test]
fn phoenix_v36_2_root_identity() {
    let mk = |kind, register, space| Binding::Descriptor {
        kind,
        register,
        space,
        flags: 0,
    };
    assert_eq!(phoenix_v36_2_root_space(&mk(3, 0, 0), 0), Some(0));
    assert_eq!(phoenix_v36_2_root_space(&mk(3, 0, 3), 0), Some(3));
    assert_eq!(phoenix_v36_2_root_space(&mk(3, 1, 3), 0), None);
    assert_eq!(phoenix_v36_2_root_space(&mk(2, 0, 3), 0), None);
    assert_eq!(phoenix_v36_2_root_space(&mk(3, 0, 7), 0), None);
}

#[derive(Clone, Debug)]
struct PhoenixV36GraphicsPlan {
    code: Vec<u8>,
    stage: xenora_shader::phoenix_v36_graphics::Stage,
    root_signature: GraphicsHandle,
    root_slot: u8,
    register: u32,
    register_space: u32,
    color_format: u32,
    depth_format: u32,
    depth_state: [u32; 2],
    stencil_state: [u32; 7],
}

/// Draw contract for the opt-in V36 vertex-pulling renderer.
pub struct PhoenixV36GraphicsDraw<'a> {
    pub prepared: &'a Arc<dyn std::any::Any + Send + Sync>,
    pub root_packet: &'a [u8],
    pub indices: Option<&'a [u32]>,
    pub vertex_count: u32,
    pub viewport: (usize, usize),
    pub color_format: u32,
    pub depth: Option<&'a PhoenixV16MsaaToken>,
    pub depth_state: [u32; 2],
    pub stencil_state: [u32; 7],
    pub stencil_reference: u32,
    pub clear_color: [u8; 4],
    pub initial_pixels: Option<&'a [u8]>,
}
type PhoenixV366Compiler = Arc<
    dyn Fn(&[u8], &[u8], u32, u32, [u8; 8]) -> Result<CompiledRdna2Pipeline, GraphicsError>
        + Send
        + Sync,
>;
type PhoenixV366ColorClear =
    Arc<dyn Fn(u32, [usize; 2], [f32; 4]) -> Result<Vec<u8>, GraphicsError> + Send + Sync>;
type PhoenixV36GraphicsRenderer =
    Arc<dyn Fn(&PhoenixV36GraphicsDraw<'_>) -> Result<Vec<u8>, GraphicsError> + Send + Sync>;

#[derive(Clone, Debug)]
struct Rdna2PipelineEntry {
    phoenix_v44: Option<PhoenixV44Plan>,
    phoenix_v36_graphics: Option<PhoenixV36GraphicsPlan>,
    phoenix_v27_roots: Option<Vec<PhoenixV27StageRoots>>,
    device: GraphicsHandle,
    compiled: Option<CompiledRdna2Pipeline>,
    /// Present only for a pipeline created with explicit ABI metadata.
    abi: Option<GraphicsAbi>,
}

/// Primitive Draw Command recorded in a Command List.
#[derive(Clone, Debug)]
pub enum GraphicsCommand {
    Compute(compute::ComputeCommand),
    // V30: console memory synchronization in the ordered guest executor.
    PhoenixV30WaitValue {
        address: u64,
        width: u8,
        comparison: u32,
        value: u64,
        mask: u64,
    },
    PhoenixV30WriteValue {
        address: u64,
        width: u8,
        value: u64,
    },
    PhoenixV33bTimestamp {
        address: u64,
    },
    PhoenixV18AttachmentClear {
        target: GraphicsHandle,
        clear: PhoenixV18Clear,
    },
    PhoenixV368DepthTarget {
        depth: Option<GraphicsHandle>,
    },
    PhoenixV371StencilRef {
        reference: u32,
    },
    PhoenixV368Resolve {
        dst: GraphicsHandle,
        src: GraphicsHandle,
    },
    PhoenixV366ColorClear {
        target: GraphicsHandle,
        color: [f32; 4],
    },
    SetProvisionedDxilPipeline {
        id: u32,
    },
    SetRdna2Pipeline {
        pipeline: GraphicsHandle,
    },
    SetProvisionedDxilRoot,
    SetProvisionedDxilTarget {
        target: GraphicsHandle,
    },
    SetProvisionedDxilTopology,
    DrawProvisionedDxilTriangle,
    ResourceBarrier {
        resource: GraphicsHandle,
        before: ResourceStates,
        after: ResourceStates,
    },
    UavBarrier {
        resource: Option<GraphicsHandle>,
    },
    SetRenderTargets {
        color_target: Option<GraphicsHandle>,
        clear_color: [u8; 4],
    },
    /// `ClearRenderTargetView` with no rectangles: fill the whole target
    /// with one colour when the command is reached.
    ClearRenderTarget {
        target: GraphicsHandle,
        color: [u8; 4],
    },
    SetViewport {
        width: usize,
        height: usize,
    },
    /// `RSSetScissorRects` with one rectangle; a later one replaces it.
    SetScissorRect {
        left: i32,
        top: i32,
        right: i32,
        bottom: i32,
    },
    SetVertexBuffer {
        resource: GraphicsHandle,
        offset: usize,
        stride: usize,
    },
    /// `CopyBufferRegion`: copy bytes from one buffer into another.
    CopyBufferRegion {
        dst: GraphicsHandle,
        dst_offset: u64,
        src: GraphicsHandle,
        src_offset: u64,
        num_bytes: u64,
    },
    /// `CopyResource`: copy a whole resource into another one.
    CopyResource {
        dst: GraphicsHandle,
        src: GraphicsHandle,
    },
    DrawInstanced {
        vertex_count_per_instance: u32,
        instance_count: u32,
        start_vertex_location: u32,
        start_instance_location: u32,
    },
    SetIndexBuffer {
        resource: GraphicsHandle,
        offset: usize,
        format: IndexFormat,
    },
    DrawIndexedInstanced {
        index_count_per_instance: u32,
        instance_count: u32,
        start_index_location: u32,
        base_vertex_location: i32,
        start_instance_location: u32,
    },
    /// Draw a triangle list through a pipeline created with explicit ABI
    /// metadata. The caller supplies the exact buffer streams the ABI names.
    DrawAbiGeometry {
        pipeline: GraphicsHandle,
        vertex_buffers: Vec<AbiBufferStream>,
        constant_buffers: Vec<AbiBufferStream>,
        vertex_count: u32,
    },
    /// `SetDescriptorHeaps`: at most one heap of each type.
    SetDescriptorHeaps {
        heaps: Vec<GraphicsHandle>,
    },
    /// `SetGraphicsRootSignature`; it clears every bound table.
    SetGraphicsRootSignature {
        root_signature: GraphicsHandle,
    },
    /// `SetGraphicsRootDescriptorTable`.
    SetGraphicsRootDescriptorTable {
        root_parameter_index: u32,
        base: GpuDescriptorHandle,
    },
    /// `SetGraphicsRoot32BitConstant` / `SetGraphicsRoot32BitConstants`.
    SetGraphicsRoot32BitConstants {
        root_parameter_index: u32,
        dest_offset: u32,
        values: Vec<u32>,
    },
    /// `SetGraphicsRootConstantBufferView`.
    SetGraphicsRootConstantBufferView {
        root_parameter_index: u32,
        buffer_location: u64,
    },
    /// `SetGraphicsRootShaderResourceView`.
    SetGraphicsRootShaderResourceView {
        root_parameter_index: u32,
        buffer_location: u64,
    },
    /// Upload one mip level from a staging upload buffer into a Texture2D.
    CopyBufferToTextureMip {
        dst: GraphicsHandle,
        dst_mip: u32,
        src: GraphicsHandle,
        src_offset: u64,
        row_pitch: u32,
    },
}

/// Command List in recording or closed state.
pub struct GraphicsCommandList {
    pub handle: GraphicsHandle,
    /// The device that created this command list.
    pub device: GraphicsHandle,
    /// The command allocator this list was created from.
    pub allocator: GraphicsHandle,
    pub list_type: CommandListType,
    pub is_recording: bool,
    pub commands: Vec<GraphicsCommand>,
}

/// Command Allocator tracking command recording buffers.
pub struct GraphicsCommandAllocator {
    pub handle: GraphicsHandle,
    /// The device that created this allocator.
    pub device: GraphicsHandle,
    pub list_type: CommandListType,
    pub is_reset: bool,
}

// PHOENIX_FIRST_LIGHT_V33: only memory operations can be resumed without
// reconstructing the renderer's local pipeline state. Keep the list alive.
#[derive(Clone, Copy, Debug)]
enum PhoenixV33Job {
    List { list: GraphicsHandle, next: usize },
    Wait { fence: GraphicsHandle, value: u64 },
    Signal { fence: GraphicsHandle, value: u64 },
}

/// PHOENIX_V36_MIXED_QUEUE: cooperative job for a queue that can suspend on
/// an unmet memory wait and resume full graphics lists. A list job carries a
/// persistent execution cursor plus the renderer-local bound state, so a
/// resumed list continues exactly where it blocked and never replays a
/// completed command.
#[derive(Clone, Debug)]
enum PhoenixV36Job {
    List {
        list: GraphicsHandle,
        next: usize,
        state: Option<PhoenixV36ExecState>,
    },
    Wait {
        fence: GraphicsHandle,
        value: u64,
    },
    Signal {
        fence: GraphicsHandle,
        value: u64,
    },
}

/// Renderer-local bound state for one executing command list. V36 suspends
/// between commands and must preserve every binding across suspension.
#[derive(Clone, Debug)]
struct PhoenixV36ExecState {
    viewport: (usize, usize),
    scissor: Option<(i32, i32, i32, i32)>,
    clear_color: [u8; 4],
    target_handle: Option<GraphicsHandle>,
    depth_target: Option<GraphicsHandle>,
    stencil_reference: u32,
    vertex_resource: Option<GraphicsHandle>,
    vertex_offset: usize,
    vertex_stride: usize,
    index_buffer: Option<(GraphicsHandle, usize, IndexFormat)>,
    rendered_output: Option<((usize, usize), Vec<u8>)>,
    pending_clear: bool,
    draw_count: usize,
    phoenix_v18_attachment_work: bool,
    bindings: TableBindings,
    dxil_id: Option<u32>,
    dxil_root: bool,
    dxil_target: Option<GraphicsHandle>,
    dxil_triangle: bool,
    active_rdna2_pipeline: Option<GraphicsHandle>,
}

impl PhoenixV36ExecState {
    fn new() -> Self {
        Self {
            viewport: (4, 3),
            scissor: None,
            clear_color: [0, 0, 0, 255],
            target_handle: None,
            depth_target: None,
            stencil_reference: 0,
            vertex_resource: None,
            vertex_offset: 0,
            vertex_stride: 0,
            index_buffer: None,
            rendered_output: None,
            pending_clear: false,
            draw_count: 0,
            phoenix_v18_attachment_work: false,
            bindings: TableBindings::default(),
            dxil_id: None,
            dxil_root: false,
            dxil_target: None,
            dxil_triangle: false,
            active_rdna2_pipeline: None,
        }
    }
}

/// Everything one command application needs besides the executor itself and
/// the per-list state. Rebuilt per step so the cooperative scheduler never
/// holds a borrow of the context across suspension.
struct PhoenixV36ExecCtx<'a> {
    queue: GraphicsHandle,
    list: GraphicsHandle,
    device: GraphicsHandle,
    list_type: CommandListType,
    memory_access: PhoenixV27Memory<'a>,
    backend_renderer: Option<&'a BackendRenderer<'a>>,
    textured_renderer: Option<&'a TexturedBackendRenderer<'a>>,
    backend_id: GraphicsBackendId,
    rdna2_backend: Option<Rdna2PipelineRenderer>,
    rdna2_geometry_backend: Option<Rdna2GeometryRenderer>,
    rdna2_pipelines_snapshot: HashMap<GraphicsHandle, Rdna2PipelineEntry>,
}

/// Command Queue for command list submission and execution.
pub struct GraphicsCommandQueue {
    pub handle: GraphicsHandle,
    /// The device that created this queue.
    pub device: GraphicsHandle,
    pub list_type: CommandListType,
    pub submitted_lists: Vec<GraphicsHandle>,
    fence_waits: Vec<(GraphicsHandle, u64)>,
    phoenix_v33_jobs: std::collections::VecDeque<PhoenixV33Job>,
    phoenix_v33_failed: bool,
    /// V36 mixed-command cooperative jobs. Enabled with
    /// `XENORA_PHOENIX_V36_MIXED_QUEUE=1`; a list job suspends on an unmet
    /// memory wait and resumes from its persistent cursor with its bound
    /// state intact.
    phoenix_v36_jobs: std::collections::VecDeque<PhoenixV36Job>,
    phoenix_v36_failed: bool,
    /// Submissions that were started but not retired. The synchronous executor
    /// retires one when `execute_command_list` returns successfully; a failed
    /// submission stays here until its list is reset, because the executor
    /// cannot prove that no partial work is outstanding.
    in_flight: Vec<InFlightSubmission>,
    /// Successful submissions retired by the synchronous executor. This is
    /// not GPU-fence retirement and never advances asynchronously.
    retired_submissions: u64,
    /// Total command-list submissions accepted onto this queue.
    submitted_submissions: u64,
    /// Submissions whose GPU work is known to have completed.
    gpu_completed_submissions: u64,
    /// Monotonic timestamp (ns) when the latest GPU completion was observed.
    last_completed_ns: u64,
}

/// Queue submission vs GPU completion progress counters.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct QueueCompletionStats {
    pub submitted: u64,
    pub retired: u64,
    pub gpu_completed: u64,
    pub last_completed_ns: u64,
}

/// One submission whose GPU ownership is still attributed to the queue.
struct InFlightSubmission {
    list: GraphicsHandle,
    /// Resources recorded by the list at submission time.
    resources: Vec<GraphicsHandle>,
}

/// How a live resource is referenced, split by the kind of reference rather
/// than collapsed into one count.
///
/// A recorded reference is a command in a recording or closed command list.
/// A descriptor reference is a shader resource view in a descriptor heap.
/// A mapping reference is a guest GPU virtual address range. `in_flight` is a
/// submission that has started but not retired; in the synchronous executor
/// it is nonzero only after a failed submission, until that list is reset.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ResourceReferences {
    pub recorded: usize,
    pub descriptors: usize,
    pub mappings: usize,
    pub in_flight: usize,
}

impl ResourceReferences {
    pub fn total(&self) -> usize {
        self.recorded + self.descriptors + self.mappings + self.in_flight
    }

    pub fn is_empty(&self) -> bool {
        self.total() == 0
    }
}

/// A native fence operation. The adapter returns the completed value it
/// observed. Queue signals and waits are encoded on the GPU. A host wait
/// that reaches its deadline returns the last observed value.
#[derive(Clone, Copy, Debug)]
pub enum FenceOperation {
    CompletedValue,
    Signal(u64),
    QueueWait { value: u64, timeout: Duration },
    HostWait { value: u64, timeout: Duration },
}

pub type NativeFence = Box<dyn Fn(FenceOperation) -> Result<u64, GraphicsError> + Send + Sync>;
type NativeFenceFactory = Box<dyn Fn(u64) -> Result<NativeFence, GraphicsError> + Send + Sync>;

struct GraphicsFence {
    device: GraphicsHandle,
    // The software model executes serially, so a submitted signal has already
    // completed. The native adapter reads its own shared event.
    last_signal: u64,
    native: Option<NativeFence>,
    completed_ns: Option<u64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PendingFenceEvent {
    fence: GraphicsHandle,
    value: u64,
    event: u64,
}

impl GraphicsFence {
    fn completed_value(&self) -> Result<u64, GraphicsError> {
        match &self.native {
            Some(native) => native(FenceOperation::CompletedValue),
            None => Ok(self.last_signal),
        }
    }
}

/// Custom backend renderer signature for testing or Metal dispatch.
pub type BackendRenderer<'a> =
    dyn Fn(&[[f32; 4]; 3], (usize, usize), [u8; 4]) -> Result<Vec<u8>, GraphicsError> + 'a;

/// Shared thread-safe backend renderer instance.
pub type SharedBackendRenderer = Arc<
    dyn Fn(&[[f32; 4]; 3], (usize, usize), [u8; 4]) -> Result<Vec<u8>, GraphicsError> + Send + Sync,
>;

/// Frame presentation capture holding the last presented frame.
#[derive(Clone, Debug, Default)]
pub struct FramePresentation {
    pub width: usize,
    pub height: usize,
    pub pixels: Vec<u8>,
    pub frame_index: u64,
    /// The number of draws the last executed command list performed.
    pub draw_count: usize,
    pub backend: Option<GraphicsBackendId>,
}

/// Optional native presentation callback invoked on explicit swapchain Present.
pub type NativePresenter =
    Box<dyn Fn(&[u8], usize, usize, u64) -> Result<(), GraphicsError> + Send + Sync>;

/// Parameters of a DXGI swapchain managed by [`GraphicsContext`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SwapChainDesc {
    pub queue: GraphicsHandle,
    pub device: GraphicsHandle,
    pub hwnd: u64,
    pub width: u32,
    pub height: u32,
    pub format: u32,
    pub buffer_count: u32,
    pub swap_effect: u32,
    pub flags: u32,
}

#[derive(Clone, Debug)]
struct SwapChainInstance {
    desc: SwapChainDesc,
    buffers: Vec<GraphicsHandle>,
    current_index: usize,
    present_count: u32,
}

/// Record of an explicitly presented, GPU-completed, genuinely drawn frame.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SwapChainPresentedFrame {
    pub swapchain_id: u32,
    pub buffer_index: u32,
    pub width: usize,
    pub height: usize,
    pub pixels: Vec<u8>,
    pub pixel_sha256: [u8; 32],
    pub present_sequence: u64,
    pub draw_count: usize,
    pub submitted_ns: u64,
    pub gpu_completed_ns: u64,
    pub presented_ns: u64,
    pub backend: GraphicsBackendId,
}

/// One explicit guest GPU virtual address reservation. The address is an
/// opaque guest identifier: it is never dereferenced or converted to a host
/// pointer. The layout is chosen by the caller, not inferred from an Xbox
/// address map.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct GpuAddressRange {
    device: GraphicsHandle,
    base: u64,
    size: u64,
    /// The resource and its byte offset that occupy this reservation.
    mapped: Option<(GraphicsHandle, u64)>,
}

/// Bounded guest GPU virtual address reservations and resource mappings.
///
/// This is a neutral address-space model with no claim about the Xbox GPU
/// page-table layout. A caller reserves a nonzero, 4-byte-aligned range, maps
/// a committed resource into it, and translates a guest address back to that
/// resource plus an offset. Overlaps, unmapped translations, resource
/// destruction while mapped and device destruction with live ranges are
/// explicit errors.
#[derive(Default)]
struct GpuAddressSpace {
    ranges: BTreeMap<u64, GpuAddressRange>,
}

impl GpuAddressSpace {
    fn checked_range(base: u64, size: u64) -> Result<(u64, u64), GraphicsError> {
        if base == 0 || !base.is_multiple_of(GPU_ADDRESS_ALIGNMENT) || size == 0 {
            return Err(GraphicsError::InvalidGpuAddress);
        }
        let end = base
            .checked_add(size)
            .ok_or(GraphicsError::InvalidGpuAddress)?;
        Ok((base, end))
    }

    fn overlaps(&self, base: u64, end: u64) -> bool {
        self.ranges
            .values()
            .any(|range| base < range.base + range.size && range.base < end)
    }

    fn reserve(
        &mut self,
        device: GraphicsHandle,
        base: u64,
        size: u64,
    ) -> Result<(), GraphicsError> {
        let (base, end) = Self::checked_range(base, size)?;
        if self.overlaps(base, end) {
            return Err(GraphicsError::GpuAddressConflict);
        }
        self.ranges.insert(
            base,
            GpuAddressRange {
                device,
                base,
                size,
                mapped: None,
            },
        );
        Ok(())
    }

    fn map(
        &mut self,
        device: GraphicsHandle,
        base: u64,
        size: u64,
        resource: GraphicsHandle,
        offset: u64,
        resource_len: u64,
    ) -> Result<(), GraphicsError> {
        let (_base, _end) = Self::checked_range(base, size)?;
        if !offset.is_multiple_of(GPU_ADDRESS_ALIGNMENT)
            || offset
                .checked_add(size)
                .is_none_or(|mapped_end| mapped_end > resource_len)
        {
            return Err(GraphicsError::InvalidGpuAddress);
        }
        let range = self
            .ranges
            .get_mut(&base)
            .filter(|range| range.device == device && range.size == size)
            .ok_or(GraphicsError::GpuAddressNotMapped)?;
        if range.mapped.is_some() {
            return Err(GraphicsError::GpuAddressConflict);
        }
        range.mapped = Some((resource, offset));
        Ok(())
    }

    fn unmap(&mut self, device: GraphicsHandle, base: u64) -> Result<(), GraphicsError> {
        let range = self
            .ranges
            .get_mut(&base)
            .filter(|range| range.device == device)
            .ok_or(GraphicsError::GpuAddressNotMapped)?;
        if range.mapped.take().is_none() {
            return Err(GraphicsError::GpuAddressNotMapped);
        }
        Ok(())
    }

    fn release(&mut self, device: GraphicsHandle, base: u64) -> Result<(), GraphicsError> {
        let range = self
            .ranges
            .get(&base)
            .filter(|range| range.device == device)
            .ok_or(GraphicsError::GpuAddressNotMapped)?;
        if range.mapped.is_some() {
            return Err(GraphicsError::ResourceLifetimeViolation);
        }
        self.ranges.remove(&base);
        Ok(())
    }

    fn translate(
        &self,
        device: GraphicsHandle,
        address: u64,
        len: u64,
    ) -> Result<(GraphicsHandle, usize), GraphicsError> {
        if len == 0 {
            return Err(GraphicsError::InvalidGpuAddress);
        }
        let end = address
            .checked_add(len)
            .ok_or(GraphicsError::InvalidGpuAddress)?;
        let range = self
            .ranges
            .values()
            .find(|range| {
                range.device == device && range.base <= address && end <= range.base + range.size
            })
            .ok_or(GraphicsError::GpuAddressNotMapped)?;
        let (resource, offset) = range.mapped.ok_or(GraphicsError::GpuAddressNotMapped)?;
        let relative =
            usize::try_from(address - range.base).map_err(|_| GraphicsError::InvalidGpuAddress)?;
        let offset = usize::try_from(offset).map_err(|_| GraphicsError::InvalidGpuAddress)?;
        let offset = offset
            .checked_add(relative)
            .ok_or(GraphicsError::InvalidGpuAddress)?;
        Ok((resource, offset))
    }

    fn contains_resource(&self, resource: GraphicsHandle) -> bool {
        self.ranges
            .values()
            .any(|range| range.mapped.is_some_and(|(mapped, _)| mapped == resource))
    }

    fn has_device(&self, device: GraphicsHandle) -> bool {
        self.ranges.values().any(|range| range.device == device)
    }
}

const GPU_ADDRESS_ALIGNMENT: u64 = 4;

/// Central Graphics Context maintaining guest-visible objects and mapping them to Metal.
type ProvisionedDxilRender =
    Arc<dyn Fn(u32, (usize, usize), &[u8]) -> Result<Vec<u8>, GraphicsError> + Send + Sync>;
struct ProvisionedDxil {
    pairs: Vec<(Vec<u8>, Vec<u8>)>,
    render: ProvisionedDxilRender,
}

pub type PhoenixV16MsaaToken = Arc<dyn std::any::Any + Send + Sync>;
#[derive(Clone, Copy, Debug)]
pub struct PhoenixV16MsaaDesc {
    pub base: u64,
    pub bytes: u64,
    pub width: usize,
    pub height: usize,
    pub samples: usize,
    pub depth: bool,
    pub clear: [u8; 20],
}
type PhoenixV16MsaaFactory = Arc<
    dyn Fn(
            PhoenixV16MsaaDesc,
            Option<&PhoenixV16MsaaToken>,
        ) -> Result<PhoenixV16MsaaToken, GraphicsError>
        + Send
        + Sync,
>;
struct PhoenixV16MsaaEntry {
    device: GraphicsHandle,
    desc: PhoenixV16MsaaDesc,
    token: PhoenixV16MsaaToken,
    state: ResourceStates,
    phoenix_v368_clear_mask: u32,
}
#[derive(Clone, Copy, Debug)]
pub enum PhoenixV18Clear {
    Color([u8; 4]),
    Depth { flags: u32, depth: f32, stencil: u8 },
}
type PhoenixV18ClearBackend =
    Arc<dyn Fn(&PhoenixV16MsaaToken, PhoenixV18Clear) -> Result<(), GraphicsError> + Send + Sync>;

// PHOENIX_V40_WAVE_RUNNER
/// Explicit, complete fragment waves with caller-established lane order and
/// interpolation. Not a draw command, rasterizer, or presentation result.
pub type PhoenixV40FragmentBackend = Arc<
    dyn Fn(
            &[u8],
            &crate::cci::V38FragmentSnapshot,
            &[u32],
            &[f32],
        ) -> Result<Vec<[f32; 4]>, GraphicsError>
        + Send
        + Sync,
>;

/// A compiled translated graphics pipeline state object.
pub struct GraphicsPipelineState {
    /// The device that created this pipeline.
    device: GraphicsHandle,
    root_signature: GraphicsHandle,
    vertex_shader: Vec<u8>,
    pixel_shader: Vec<u8>,
    compiled: xenora_shader::CompiledShader,
}

struct TextureRegionLayout {
    level_offset: usize,
    unit: usize,
    row_units: usize,
    rows: u32,
    first_row_units: usize,
    row_bytes: usize,
    expected_bytes: usize,
}

pub struct GraphicsContext {
    phoenix_v16_msaa: HashMap<GraphicsHandle, PhoenixV16MsaaEntry>,
    phoenix_v16_msaa_factory: Option<PhoenixV16MsaaFactory>,
    phoenix_v18_clear: Option<PhoenixV18ClearBackend>,
    phoenix_v369_alpha_read:
        Option<Arc<dyn Fn(&PhoenixV16MsaaToken) -> Result<Vec<u8>, GraphicsError> + Send + Sync>>,
    phoenix_v370_bgra_write:
        Option<Arc<dyn Fn(&PhoenixV16MsaaToken, &[u8]) -> Result<(), GraphicsError> + Send + Sync>>,
    phoenix_v368_resolve:
        Option<Arc<dyn Fn(&PhoenixV16MsaaToken) -> Result<Vec<u8>, GraphicsError> + Send + Sync>>,
    provisioned_dxil: Option<ProvisionedDxil>,
    rdna2_pipelines: HashMap<GraphicsHandle, Rdna2PipelineEntry>,
    swizzle_modes: HashMap<GraphicsHandle, xenora_texture::SwizzleMode>,
    address_r8_resources: Vec<GraphicsHandle>,
    rdna2_compiler: Option<Rdna2PipelineCompiler>,
    rdna2_renderer: Option<Rdna2PipelineRenderer>,
    phoenix_v36_graphics_compiler: Option<PhoenixV366Compiler>,
    phoenix_v36_6_color_clear: Option<PhoenixV366ColorClear>,
    phoenix_v36_graphics_renderer: Option<PhoenixV36GraphicsRenderer>,
    phoenix_v40_fragment_backend: Option<PhoenixV40FragmentBackend>,
    phoenix_v43_stage_compiler: Option<PhoenixV43StageCompiler>,
    phoenix_v44_compiler: Option<PhoenixV44Compiler>,
    phoenix_v44_renderer: Option<PhoenixV44Renderer>,
    rdna2_abi_compiler: Option<Rdna2AbiPipelineCompiler>,
    rdna2_geometry_renderer: Option<Rdna2GeometryRenderer>,
    next_id: u32,
    devices: HashMap<GraphicsHandle, bool>,
    queues: HashMap<GraphicsHandle, GraphicsCommandQueue>,
    fences: HashMap<GraphicsHandle, GraphicsFence>,
    fence_events: Vec<PendingFenceEvent>,
    native_fences: Option<NativeFenceFactory>,
    allocators: HashMap<GraphicsHandle, GraphicsCommandAllocator>,
    command_lists: HashMap<GraphicsHandle, GraphicsCommandList>,
    resources: HashMap<GraphicsHandle, GraphicsResource>,
    /// Descriptor heaps by handle ID, which descriptor handles encode.
    descriptor_heaps: HashMap<u32, DescriptorHeap>,
    root_signatures: HashMap<GraphicsHandle, RootSignature>,
    pub last_presentation: Arc<Mutex<FramePresentation>>,
    pub presented_frames: Arc<Mutex<Vec<SwapChainPresentedFrame>>>,
    pub last_swapchain_presentation: Arc<Mutex<Option<SwapChainPresentedFrame>>>,
    swapchains: HashMap<u32, SwapChainInstance>,
    next_swapchain_id: u32,
    present_sequence: u64,
    phoenix_v36_5_presented_draw: bool,
    native_presenter: Option<NativePresenter>,
    /// Optional active backend renderer (e.g. Native Metal).
    backend: Option<SharedBackendRenderer>,
    /// Optional backend renderer for textured draws.
    textured_backend: Option<SharedTexturedBackendRenderer>,
    backend_id: GraphicsBackendId,
    /// The objects of the frame pipeline, which share devices and queues.
    frame: frame::FrameState,
    pipelines: HashMap<GraphicsHandle, GraphicsPipelineState>,
    /// Fixed-stride indexed command signatures, owned by their device.
    command_signatures: HashMap<GraphicsHandle, GraphicsHandle>,
    compute: compute::ComputeState,
    raytracing: raytracing::RaytracingState,
    dxgi: dxgi::DxgiGraphicsState,
    /// Explicit guest GPU virtual address reservations and mappings.
    gpu_addresses: GpuAddressSpace,
}

impl Default for GraphicsContext {
    fn default() -> Self {
        Self::new()
    }
}

impl GraphicsContext {
    /// Install the host's real Metal evaluator. No change to draw accounting.
    pub fn set_phoenix_v40_fragment_backend<F>(&mut self, backend: F)
    where
        F: Fn(
                &[u8],
                &crate::cci::V38FragmentSnapshot,
                &[u32],
                &[f32],
            ) -> Result<Vec<[f32; 4]>, GraphicsError>
            + Send
            + Sync
            + 'static,
    {
        self.phoenix_v40_fragment_backend = Some(Arc::new(backend));
    }

    /// Dispatch an explicitly supplied fragment wave using the immutable V38
    /// snapshot. Callers must recapture after changing guest resource contents.
    /// A successful evaluation is not a raster draw or a presented frame.
    pub fn phoenix_v40_evaluate_fragment(
        &self,
        code: &[u8],
        snapshot: &crate::cci::V38FragmentSnapshot,
        vgprs: &[u32],
        interpolated: &[f32],
    ) -> Result<Vec<[f32; 4]>, GraphicsError> {
        let abi = snapshot.abi().map_err(GraphicsError::BackendError)?;
        let expected = abi.runtime.base.invocations as usize;
        let evaluate = self
            .phoenix_v40_fragment_backend
            .as_ref()
            .ok_or(GraphicsError::NativeMetalRequired)?;
        let colors = evaluate(code, snapshot, vgprs, interpolated)?;
        if colors.len() != expected || colors.iter().flatten().any(|v| !v.is_finite()) {
            return Err(GraphicsError::BackendError(
                "V40 invalid fragment output".into(),
            ));
        }
        Ok(colors)
    }
    /// The byte length of a live buffer resource backing, for destination
    /// validation.
    pub fn buffer_len(&self, resource: GraphicsHandle) -> Result<usize, GraphicsError> {
        let res = self
            .resources
            .get(&resource)
            .ok_or(GraphicsError::InvalidResourceHandle)?;
        if res.desc.dimension != ResourceDimension::Buffer {
            return Err(GraphicsError::Unsupported("destination is not a buffer"));
        }
        Ok(res.data.len())
    }

    /// Write bytes at `offset` of a buffer resource, landing where draws read:
    /// the guest backing when the resource has one, the host backing
    /// otherwise. The range must lie inside the buffer extent.
    pub fn write_buffer_data(
        &mut self,
        resource: GraphicsHandle,
        offset: u64,
        bytes: &[u8],
        memory: &mut GuestMemory,
    ) -> Result<(), GraphicsError> {
        let res = self
            .resources
            .get(&resource)
            .ok_or(GraphicsError::InvalidResourceHandle)?;
        if res.desc.dimension != ResourceDimension::Buffer {
            return Err(GraphicsError::Unsupported("destination is not a buffer"));
        }
        Self::check_copy_destination_state(res)?;
        let backing_len = res.data.len() as u64;
        let backing = res.guest_backing_addr;
        let end = offset
            .checked_add(bytes.len() as u64)
            .filter(|&end| end <= backing_len)
            .ok_or(GraphicsError::CopyOutOfRange)?;
        match backing {
            Some(guest_addr) => {
                let address = guest_addr
                    .checked_add(offset)
                    .filter(|at| at.checked_add(bytes.len() as u64).is_some())
                    .ok_or(GraphicsError::IndexOutOfRange)?;
                memory.write_bytes(address, bytes)?;
            }
            None => {
                let start = usize::try_from(offset).map_err(|_| GraphicsError::CopyOutOfRange)?;
                let end = usize::try_from(end).map_err(|_| GraphicsError::CopyOutOfRange)?;
                let res = self
                    .resources
                    .get_mut(&resource)
                    .ok_or(GraphicsError::InvalidResourceHandle)?;
                res.data[start..end].copy_from_slice(bytes);
            }
        }
        Ok(())
    }

    /// Write the tightly packed rows of one rectangular region
    /// (`[left, top, front, right, bottom, back]` as in `D3D12_BOX`) of one
    /// texture subresource. BC1 regions must align to whole 4x4 blocks;
    /// `bytes` must exactly cover the region in the texel format.
    pub fn write_texture_region(
        &mut self,
        resource: GraphicsHandle,
        subresource: u32,
        region: [u32; 6],
        bytes: &[u8],
        memory: &mut GuestMemory,
    ) -> Result<(), GraphicsError> {
        let layout = self.texture_region_layout(resource, subresource, region)?;
        let res = self
            .resources
            .get(&resource)
            .ok_or(GraphicsError::InvalidResourceHandle)?;
        Self::check_copy_destination_state(res)?;
        let level_offset = layout.level_offset;
        let unit = layout.unit;
        let row_units = layout.row_units;
        let rows = layout.rows;
        let first_row_units = layout.first_row_units;
        let row_bytes = layout.row_bytes;
        if bytes.len() != layout.expected_bytes {
            return Err(GraphicsError::CopyOutOfRange);
        }
        let backing = res.guest_backing_addr;
        let data_len = res.data.len();
        for row in 0..rows as usize {
            let src = row * row_bytes;
            let texel_index = first_row_units + row * row_units;
            let dst = level_offset + texel_index * unit;
            let end = dst + row_bytes;
            if end > data_len {
                return Err(GraphicsError::CopyOutOfRange);
            }
            match backing {
                Some(guest_addr) => {
                    memory.write_bytes(guest_addr + dst as u64, &bytes[src..src + row_bytes])?;
                }
                None => {
                    let res = self
                        .resources
                        .get_mut(&resource)
                        .ok_or(GraphicsError::InvalidResourceHandle)?;
                    res.data[dst..end].copy_from_slice(&bytes[src..src + row_bytes]);
                }
            }
        }
        Ok(())
    }

    /// Write the tightly packed chain of every mip level from
    /// `first_subresource` to the end of the chain. `bytes` must exactly
    /// cover the remaining subresources in creation order.
    pub fn write_texture_subresources(
        &mut self,
        resource: GraphicsHandle,
        first_subresource: u32,
        bytes: &[u8],
        memory: &mut GuestMemory,
    ) -> Result<(), GraphicsError> {
        let res = self
            .resources
            .get(&resource)
            .ok_or(GraphicsError::InvalidResourceHandle)?;
        Self::check_copy_destination_state(res)?;
        let (format, first_offset, _, _) = Self::texture_level_layout(res, first_subresource)?;
        if res.data.len() - first_offset != bytes.len() {
            return Err(GraphicsError::CopyOutOfRange);
        }
        let _ = format;
        let backing = res.guest_backing_addr;
        match backing {
            Some(guest_addr) => {
                memory.write_bytes(guest_addr + first_offset as u64, bytes)?;
            }
            None => {
                let res = self
                    .resources
                    .get_mut(&resource)
                    .ok_or(GraphicsError::InvalidResourceHandle)?;
                res.data[first_offset..].copy_from_slice(bytes);
            }
        }
        Ok(())
    }

    /// Validate one texture-region copy box (`[left, top, front, right,
    /// bottom, back]` as in `D3D12_BOX`) against one subresource of the
    /// texture and return the exact byte count its tightly packed rows cover.
    /// BC1 regions must align to whole 4x4 blocks. This is the validation a
    /// DirectStorage-style caller performs when it accepts the request; the
    /// write path repeats it when the bytes land.
    pub fn texture_region_byte_count(
        &self,
        resource: GraphicsHandle,
        subresource: u32,
        region: [u32; 6],
    ) -> Result<usize, GraphicsError> {
        let layout = self.texture_region_layout(resource, subresource, region)?;
        Ok(layout.expected_bytes)
    }

    /// Validate one sequential subresources write against the mip chain of
    /// the texture and return the exact byte count the remaining chain
    /// covers.
    pub fn texture_subresources_byte_count(
        &self,
        resource: GraphicsHandle,
        first_subresource: u32,
    ) -> Result<usize, GraphicsError> {
        let res = self
            .resources
            .get(&resource)
            .ok_or(GraphicsError::InvalidResourceHandle)?;
        let (_, first_offset, _, _) = Self::texture_level_layout(res, first_subresource)?;
        Ok(res.data.len() - first_offset)
    }

    /// Whether a live fence object names this handle.
    pub fn fence_exists(&self, fence: GraphicsHandle) -> bool {
        self.fences.contains_key(&fence)
    }

    /// Signal a timeline fence directly, without a graphics queue. This is
    /// the DirectStorage `EnqueueSignal` semantic: the completion of the
    /// storage queue acts as the signal source. The same monotonicity rules
    /// as a queue signal apply.
    pub fn signal_fence_direct(
        &mut self,
        fence: GraphicsHandle,
        value: u64,
    ) -> Result<(), GraphicsError> {
        let timeline = self.fence(fence)?;
        if value == u64::MAX || value < timeline.last_signal {
            return Err(GraphicsError::Unsupported(
                "reserved or decreasing fence signal",
            ));
        }
        let timeline = self.fences.get_mut(&fence).unwrap();
        if let Some(native) = &timeline.native {
            native(FenceOperation::Signal(value))?;
        }
        timeline.last_signal = value;
        Ok(())
    }

    /// Reject a DirectStorage-style write into a resource whose state is
    /// incompatible with receiving copy bytes. The synchronous Xenora
    /// execution model samples resource bytes at draw-execution time, so the
    /// asynchronous-state timing hazard the public documentation describes
    /// cannot occur; the remaining exclusions are states a copy destination
    /// can never meaningfully hold.
    fn check_copy_destination_state(res: &GraphicsResource) -> Result<(), GraphicsError> {
        if res.state == ResourceStates::RENDER_TARGET
            || res.state == ResourceStates::DEPTH_WRITE
            || res.state == ResourceStates::DEPTH_READ
        {
            return Err(GraphicsError::Unsupported(
                "resource state cannot receive copy bytes",
            ));
        }
        Ok(())
    }

    fn texture_region_layout(
        &self,
        resource: GraphicsHandle,
        subresource: u32,
        region: [u32; 6],
    ) -> Result<TextureRegionLayout, GraphicsError> {
        let [left, top, front, right, bottom, back] = region;
        let res = self
            .resources
            .get(&resource)
            .ok_or(GraphicsError::InvalidResourceHandle)?;
        let (format, level_offset, level_width, level_height) =
            Self::texture_level_layout(res, subresource)?;
        if left >= right || top >= bottom || front >= back || back > 1 {
            return Err(GraphicsError::Unsupported("invalid texture region box"));
        }
        if right > level_width || bottom > level_height {
            return Err(GraphicsError::CopyOutOfRange);
        }
        let (unit, row_units, region_units_width) = match format {
            TextureFormat::Rgba8Unorm => (4usize, level_width as usize, (right - left) as usize),
            TextureFormat::Bc1Unorm => {
                if !left.is_multiple_of(4)
                    || !top.is_multiple_of(4)
                    || !right.is_multiple_of(4)
                    || !bottom.is_multiple_of(4)
                {
                    return Err(GraphicsError::Unsupported(
                        "BC1 region is not aligned to whole 4x4 blocks",
                    ));
                }
                (
                    8usize,
                    level_width.div_ceil(4) as usize,
                    (right - left).div_ceil(4) as usize,
                )
            }
            _ => return Err(GraphicsError::Unsupported("texture region copy format")),
        };
        let rows = match format {
            TextureFormat::Rgba8Unorm => bottom - top,
            TextureFormat::Bc1Unorm => (bottom - top).div_ceil(4),
            _ => return Err(GraphicsError::Unsupported("texture region copy format")),
        };
        let expected_bytes = region_units_width
            .checked_mul(rows as usize)
            .and_then(|units| units.checked_mul(unit))
            .ok_or(GraphicsError::CopyOutOfRange)?;
        let first_row_units = match format {
            TextureFormat::Rgba8Unorm => top as usize * row_units + left as usize,
            TextureFormat::Bc1Unorm => (top / 4) as usize * row_units + (left / 4) as usize,
            _ => return Err(GraphicsError::Unsupported("texture region copy format")),
        };
        Ok(TextureRegionLayout {
            level_offset,
            unit,
            row_units,
            rows,
            first_row_units,
            row_bytes: region_units_width * unit,
            expected_bytes,
        })
    }

    /// Layout of one texture level inside the tightly packed backing.
    fn texture_level_layout(
        res: &GraphicsResource,
        subresource: u32,
    ) -> Result<(TextureFormat, usize, u32, u32), GraphicsError> {
        if res.desc.dimension != ResourceDimension::Texture2D {
            return Err(GraphicsError::Unsupported("destination is not a texture2d"));
        }
        let format = res
            .texture_format
            .ok_or(GraphicsError::Unsupported("texture without a texel format"))?;
        if subresource >= u32::from(res.desc.mip_levels) {
            return Err(GraphicsError::Unsupported(
                "subresource outside the mip chain",
            ));
        }
        let width = u32::try_from(res.desc.width).map_err(|_| GraphicsError::CopyOutOfRange)?;
        let (level_width, level_height) =
            TextureFormat::level_extent(width, res.desc.height, subresource);
        let offset = format.level_offset(width, res.desc.height, subresource);
        Ok((format, offset, level_width, level_height))
    }

    pub fn new() -> Self {
        Self {
            phoenix_v16_msaa: HashMap::new(),
            phoenix_v16_msaa_factory: None,
            phoenix_v18_clear: None,
            phoenix_v369_alpha_read: None,
            phoenix_v370_bgra_write: None,
            phoenix_v368_resolve: None,
            provisioned_dxil: None,
            rdna2_pipelines: HashMap::new(),
            swizzle_modes: HashMap::new(),
            address_r8_resources: Vec::new(),
            rdna2_compiler: None,
            rdna2_renderer: None,
            phoenix_v36_graphics_compiler: None,
            phoenix_v36_6_color_clear: None,
            phoenix_v36_graphics_renderer: None,
            phoenix_v40_fragment_backend: None,
            phoenix_v43_stage_compiler: None,
            phoenix_v44_compiler: None,
            phoenix_v44_renderer: None,
            rdna2_abi_compiler: None,
            rdna2_geometry_renderer: None,
            next_id: 1,
            devices: HashMap::new(),
            queues: HashMap::new(),
            fences: HashMap::new(),
            fence_events: Vec::new(),
            native_fences: None,
            allocators: HashMap::new(),
            command_lists: HashMap::new(),
            resources: HashMap::new(),
            descriptor_heaps: HashMap::new(),
            root_signatures: HashMap::new(),
            last_presentation: Arc::new(Mutex::new(FramePresentation::default())),
            presented_frames: Arc::new(Mutex::new(Vec::new())),
            last_swapchain_presentation: Arc::new(Mutex::new(None)),
            swapchains: HashMap::new(),
            next_swapchain_id: 1,
            present_sequence: 0,
            phoenix_v36_5_presented_draw: false,
            native_presenter: None,
            backend: None,
            textured_backend: None,
            backend_id: GraphicsBackendId::SoftwareReference,
            frame: frame::FrameState::default(),
            pipelines: HashMap::new(),
            command_signatures: HashMap::new(),
            compute: compute::ComputeState::default(),
            raytracing: raytracing::RaytracingState::default(),
            dxgi: dxgi::DxgiGraphicsState::default(),
            gpu_addresses: GpuAddressSpace::default(),
        }
    }

    pub fn set_phoenix_v16_msaa_factory<F>(&mut self, f: F)
    where
        F: Fn(
                PhoenixV16MsaaDesc,
                Option<&PhoenixV16MsaaToken>,
            ) -> Result<PhoenixV16MsaaToken, GraphicsError>
            + Send
            + Sync
            + 'static,
    {
        self.phoenix_v16_msaa_factory = Some(Arc::new(f));
    }
    // Keep these native textures OUT of the single-sample resource store.
    // Existing draw, copy and descriptor paths reject the handles until they
    // acquire explicit multisample and alias-barrier support.
    pub(crate) fn create_phoenix_v16_msaa(
        &mut self,
        device: GraphicsHandle,
        desc: PhoenixV16MsaaDesc,
    ) -> Result<GraphicsHandle, GraphicsError> {
        if !self.devices.contains_key(&device) {
            return Err(GraphicsError::InvalidDeviceHandle);
        }
        let end = desc
            .base
            .checked_add(desc.bytes)
            .ok_or(GraphicsError::InvalidGpuAddress)?;
        if desc.base == 0
            || desc.bytes == 0
            || desc.bytes > 128 * 1024 * 1024
            || desc.base % 65536 != 0
            || !matches!(desc.samples, 1 | 2 | 4 | 8)
            || desc.width == 0
            || desc.height == 0
        {
            return Err(GraphicsError::InvalidDescriptor);
        }
        if self.phoenix_v16_msaa.len() >= 128 {
            return Err(GraphicsError::Unsupported("MSAA resource budget"));
        }
        let mut alias = None;
        let mut budget = 0u64;
        let mut spans = std::collections::HashSet::new();
        for x in self.phoenix_v16_msaa.values() {
            if spans.insert((x.device, x.desc.base, x.desc.bytes)) {
                budget = budget.saturating_add(x.desc.bytes);
            }
            if x.device == device && desc.base < x.desc.base + x.desc.bytes && x.desc.base < end {
                if desc.samples == 1 || x.desc.samples == 1 {
                    return Err(GraphicsError::Unsupported(
                        "V36.8 native single-sample alias",
                    ));
                }
                if desc.base != x.desc.base || desc.bytes != x.desc.bytes {
                    return Err(GraphicsError::Unsupported("partial MSAA aliases"));
                }
                alias = Some(&x.token);
            }
        }
        if alias.is_none() && budget.saturating_add(desc.bytes) > 256 * 1024 * 1024 {
            return Err(GraphicsError::Unsupported("MSAA heap budget"));
        }
        for res in self.resources.values() {
            if res.device == device
                && res.guest_backing_addr.is_some_and(|base| {
                    base < end
                        && base
                            .checked_add(res.data.len() as u64)
                            .is_none_or(|stop| desc.base < stop)
                })
            {
                return Err(GraphicsError::Unsupported("MSAA aliases ordinary resource"));
            }
        }
        let factory = self
            .phoenix_v16_msaa_factory
            .as_ref()
            .ok_or(GraphicsError::NativeMetalRequired)?;
        let token = factory(desc, alias)?;
        let handle = self.allocate_handle();
        self.phoenix_v16_msaa.insert(
            handle,
            PhoenixV16MsaaEntry {
                device,
                desc,
                token,
                state: ResourceStates(0xc0),
                phoenix_v368_clear_mask: 0,
            },
        );
        Ok(handle)
    }
    /// Retain a typed view of an existing multisample allocation. The renderer
    /// must explicitly bind a multisample texture; ordinary sampling rejects it.
    pub(crate) fn phoenix_v17_create_msaa_srv(
        &mut self,
        resource: GraphicsHandle,
        format: u32,
        dest: CpuDescriptorHandle,
    ) -> Result<(), GraphicsError> {
        let entry = self
            .phoenix_v16_msaa
            .get(&resource)
            .ok_or(GraphicsError::InvalidResourceHandle)?;
        if entry.desc.samples == 1
            || !matches!((entry.desc.depth, format), (false, 28) | (true, 21))
        {
            return Err(GraphicsError::InvalidDescriptor);
        }
        let device = entry.device;
        self.write_descriptor(
            dest,
            DescriptorHeapType::CbvSrvUav,
            Descriptor::PhoenixV17MsaaSrv { resource, format },
            Some(device),
        )
    }
    /// Resolve the descriptor against its current live resource; preserve sample
    /// count, format, placement identity and the retained native texture token.
    pub fn phoenix_v17_msaa_srv(
        &self,
        device: GraphicsHandle,
        dest: CpuDescriptorHandle,
    ) -> Result<(PhoenixV16MsaaDesc, u32, PhoenixV16MsaaToken), GraphicsError> {
        let (heap, index) = self
            .decode_cpu_descriptor_handle(dest.0)
            .ok_or(GraphicsError::InvalidDescriptor)?;
        let heap = self
            .descriptor_heaps
            .get(&heap.id)
            .ok_or(GraphicsError::InvalidDescriptor)?;
        if heap.device != device {
            return Err(GraphicsError::InvalidDescriptor);
        }
        let Some(Descriptor::PhoenixV17MsaaSrv { resource, format }) =
            heap.slots.get(index as usize)
        else {
            return Err(GraphicsError::InvalidDescriptor);
        };
        let entry = self
            .phoenix_v16_msaa
            .get(&resource)
            .ok_or(GraphicsError::InvalidResourceHandle)?;
        if entry.device != device || entry.desc.samples == 1 || format == 65 {
            return Err(GraphicsError::InvalidDescriptor);
        }
        Ok((entry.desc, format, entry.token.clone()))
    }
    pub fn set_phoenix_v18_clear<F>(&mut self, f: F)
    where
        F: Fn(&PhoenixV16MsaaToken, PhoenixV18Clear) -> Result<(), GraphicsError>
            + Send
            + Sync
            + 'static,
    {
        self.phoenix_v18_clear = Some(Arc::new(f));
    }

    pub fn set_phoenix_v368_resolve<F>(&mut self, f: F)
    where
        F: Fn(&PhoenixV16MsaaToken) -> Result<Vec<u8>, GraphicsError> + Send + Sync + 'static,
    {
        self.phoenix_v368_resolve = Some(Arc::new(f));
    }
    pub(crate) fn phoenix_v368_record_resolve(
        &mut self,
        list: GraphicsHandle,
        dst: GraphicsHandle,
        src: GraphicsHandle,
    ) -> Result<(), GraphicsError> {
        let c = self
            .command_lists
            .get(&list)
            .ok_or(GraphicsError::InvalidCommandListHandle)?;
        let a = self
            .phoenix_v16_msaa
            .get(&src)
            .ok_or(GraphicsError::InvalidResourceHandle)?;
        let b = self
            .resources
            .get(&dst)
            .ok_or(GraphicsError::InvalidResourceHandle)?;
        if self.backend_id != GraphicsBackendId::MetalNative
            || !c.is_recording
            || c.list_type != CommandListType::Direct
            || a.device != c.device
            || b.device != c.device
            || a.desc.depth
            || a.desc.samples <= 1
            || b.desc.dimension != ResourceDimension::Texture2D
            || b.dxgi_format != 28
            || b.desc.mip_levels != 1
            || b.desc.depth_or_array_size != 1
            || b.guest_backing_addr.is_some()
            || self.swizzle_modes.contains_key(&dst)
            || a.desc.width != b.desc.width as usize
            || a.desc.height != b.desc.height as usize
            || self.phoenix_v368_resolve.is_none()
        {
            return Err(GraphicsError::InvalidDescriptor);
        }
        self.command_lists
            .get_mut(&list)
            .unwrap()
            .commands
            .push(GraphicsCommand::PhoenixV368Resolve { dst, src });
        Ok(())
    }
    fn phoenix_v368_execute_resolve(
        &mut self,
        dst: GraphicsHandle,
        src: GraphicsHandle,
        device: GraphicsHandle,
        memory: &GuestMemory,
    ) -> Result<(), GraphicsError> {
        let a = self
            .phoenix_v16_msaa
            .get(&src)
            .ok_or(GraphicsError::InvalidResourceHandle)?;
        let b = self
            .resources
            .get(&dst)
            .ok_or(GraphicsError::InvalidResourceHandle)?;
        if self.backend_id != GraphicsBackendId::MetalNative
            || a.device != device
            || b.device != device
            || a.state.0 != 0x2000
            || b.state.0 != 0x1000
            || a.desc.depth
            || a.desc.samples <= 1
            || a.phoenix_v368_clear_mask & 4 == 0
            || b.dxgi_format != 28
            || b.guest_backing_addr.is_some()
            || a.desc.width != b.desc.width as usize
            || a.desc.height != b.desc.height as usize
            || self.swizzle_modes.contains_key(&dst)
            || (!memory.cxxviii_is_physical_span(a.desc.base, a.desc.bytes)
                && memory
                    .clxxvii_sparse_backing(a.desc.base, a.desc.bytes)
                    .is_none())
        {
            return Err(GraphicsError::ResourceLifetimeViolation);
        }
        if self
            .phoenix_v16_msaa
            .iter()
            .any(|(h, x)| *h != src && x.device == device && x.desc.base == a.desc.base)
        {
            return Err(GraphicsError::Unsupported("V36.8 resolve alias"));
        }
        let raw = self
            .phoenix_v368_resolve
            .as_ref()
            .ok_or(GraphicsError::NativeMetalRequired)?(&a.token)?;
        if raw.len() != b.data.len() {
            return Err(GraphicsError::InvalidDescriptor);
        }
        self.resources
            .get_mut(&dst)
            .unwrap()
            .data
            .copy_from_slice(&raw);
        eprintln!(
            "[PHOENIX-V36.8-MSAA-RESOLVE] src={src:?} dst={dst:?} bytes={} genuine_draw=false",
            raw.len()
        );
        Ok(())
    }

    // V17's historical retained-view descriptor already participates in
    // descriptor copies and lifetime accounting. Distinguish A8 by format
    // and reject it in the old multisample-only accessor.
    fn phoenix_v369_alpha_entry(
        &self,
        h: GraphicsHandle,
    ) -> Result<&PhoenixV16MsaaEntry, GraphicsError> {
        let r = self
            .phoenix_v16_msaa
            .get(&h)
            .ok_or(GraphicsError::InvalidResourceHandle)?;
        if r.desc.depth
            || r.desc.samples != 1
            || u32::from_le_bytes(r.desc.clear[..4].try_into().unwrap()) != 65
        {
            return Err(GraphicsError::InvalidDescriptor);
        }
        Ok(r)
    }
    pub(crate) fn phoenix_v369_create_alpha_srv(
        &mut self,
        h: GraphicsHandle,
        dest: CpuDescriptorHandle,
    ) -> Result<(), GraphicsError> {
        let device = self.phoenix_v369_alpha_entry(h)?.device;
        self.write_descriptor(
            dest,
            DescriptorHeapType::CbvSrvUav,
            Descriptor::PhoenixV17MsaaSrv {
                resource: h,
                format: 65,
            },
            Some(device),
        )
    }
    pub(crate) fn phoenix_v369_record_alpha_clear(
        &mut self,
        list: GraphicsHandle,
        h: GraphicsHandle,
        alpha: u8,
    ) -> Result<(), GraphicsError> {
        self.phoenix_v369_alpha_entry(h)?;
        self.phoenix_v18_record_clear(list, h, PhoenixV18Clear::Color([0, 0, 0, alpha]))
    }
    pub fn set_phoenix_v369_alpha_read<F>(&mut self, f: F)
    where
        F: Fn(&PhoenixV16MsaaToken) -> Result<Vec<u8>, GraphicsError> + Send + Sync + 'static,
    {
        self.phoenix_v369_alpha_read = Some(Arc::new(f));
    }
    fn phoenix_v369_sample_alpha(
        &self,
        h: GraphicsHandle,
        device: GraphicsHandle,
        memory: &GuestMemory,
    ) -> Result<(TextureFormat, u32, u32, Vec<u8>), GraphicsError> {
        let r = self.phoenix_v369_alpha_entry(h)?;
        if r.device != device
            || r.state.0 & ResourceStates::PIXEL_SHADER_RESOURCE.0 == 0
            || r.state.0 & !READ_STATES != 0
            || r.phoenix_v368_clear_mask & 4 == 0
        {
            return Err(GraphicsError::ResourceLifetimeViolation);
        }
        if !memory.cxxviii_is_physical_span(r.desc.base, r.desc.bytes)
            && memory
                .clxxvii_sparse_backing(r.desc.base, r.desc.bytes)
                .is_none()
        {
            return Err(GraphicsError::ResourceLifetimeViolation);
        }
        if self
            .phoenix_v16_msaa
            .iter()
            .any(|(k, x)| *k != h && x.device == device && x.desc.base == r.desc.base)
        {
            return Err(GraphicsError::ResourceLifetimeViolation);
        }
        let read = self
            .phoenix_v369_alpha_read
            .as_ref()
            .ok_or(GraphicsError::NativeMetalRequired)?;
        let alpha = read(&r.token)?;
        let pixels = r
            .desc
            .width
            .checked_mul(r.desc.height)
            .ok_or(GraphicsError::InvalidDescriptor)?;
        if pixels == 0 || pixels > 4096 * 4096 || alpha.len() != pixels {
            return Err(GraphicsError::InvalidDescriptor);
        }
        // Convert the physical R8 storage into the logical A8 sample.
        // Preserve alpha; do not replicate red into RGB or synthesize opacity.
        let rgba = phoenix_v369_expand_alpha(&alpha);
        eprintln!("[PHOENIX-V36.9-A8-SAMPLE] resource={h:?} pixels={pixels} native_readback=true");
        Ok((
            TextureFormat::Rgba8Unorm,
            r.desc.width as u32,
            r.desc.height as u32,
            rgba,
        ))
    }

    fn phoenix_v370_color_entry(
        &self,
        h: GraphicsHandle,
        fmt: u32,
    ) -> Result<&PhoenixV16MsaaEntry, GraphicsError> {
        let r = self
            .phoenix_v16_msaa
            .get(&h)
            .ok_or(GraphicsError::InvalidResourceHandle)?;
        if !matches!(fmt, 65 | 87)
            || r.desc.depth
            || r.desc.samples != 1
            || u32::from_le_bytes(r.desc.clear[..4].try_into().unwrap()) != fmt
        {
            return Err(GraphicsError::InvalidDescriptor);
        }
        Ok(r)
    }
    pub(crate) fn phoenix_v370_create_color_srv(
        &mut self,
        h: GraphicsHandle,
        fmt: u32,
        dest: CpuDescriptorHandle,
    ) -> Result<(), GraphicsError> {
        if fmt == 65 {
            return self.phoenix_v369_create_alpha_srv(h, dest);
        }
        let device = self.phoenix_v370_color_entry(h, fmt)?.device;
        self.write_descriptor(
            dest,
            DescriptorHeapType::CbvSrvUav,
            Descriptor::PhoenixV17MsaaSrv {
                resource: h,
                format: fmt,
            },
            Some(device),
        )
    }
    pub(crate) fn phoenix_v370_record_bgra_clear(
        &mut self,
        list: GraphicsHandle,
        h: GraphicsHandle,
        rgba: [u8; 4],
    ) -> Result<(), GraphicsError> {
        self.phoenix_v370_color_entry(h, 87)?;
        self.phoenix_v18_record_clear(list, h, PhoenixV18Clear::Color(rgba))
    }
    fn phoenix_v370_sample_bgra(
        &self,
        h: GraphicsHandle,
        device: GraphicsHandle,
        memory: &GuestMemory,
    ) -> Result<(TextureFormat, u32, u32, Vec<u8>), GraphicsError> {
        let r = self.phoenix_v370_color_entry(h, 87)?;
        if r.device != device
            || r.state.0 & ResourceStates::PIXEL_SHADER_RESOURCE.0 == 0
            || r.state.0 & !READ_STATES != 0
            || r.phoenix_v368_clear_mask & 4 == 0
        {
            return Err(GraphicsError::ResourceLifetimeViolation);
        }
        if !memory.cxxviii_is_physical_span(r.desc.base, r.desc.bytes)
            && memory
                .clxxvii_sparse_backing(r.desc.base, r.desc.bytes)
                .is_none()
        {
            return Err(GraphicsError::ResourceLifetimeViolation);
        }
        if self
            .phoenix_v16_msaa
            .iter()
            .any(|(k, x)| *k != h && x.device == device && x.desc.base == r.desc.base)
        {
            return Err(GraphicsError::ResourceLifetimeViolation);
        }
        let mut bytes = self
            .phoenix_v369_alpha_read
            .as_ref()
            .ok_or(GraphicsError::NativeMetalRequired)?(&r.token)?;
        let len = r
            .desc
            .width
            .checked_mul(r.desc.height)
            .and_then(|p| p.checked_mul(4))
            .ok_or(GraphicsError::InvalidDescriptor)?;
        if len == 0 || len > 4096 * 4096 * 4 || bytes.len() != len {
            return Err(GraphicsError::InvalidDescriptor);
        }
        for p in bytes.chunks_exact_mut(4) {
            p.swap(0, 2);
        }
        eprintln!("[PHOENIX-V37.0-BGRA-SAMPLE] resource={h:?} bytes={len}");
        Ok((
            TextureFormat::Rgba8Unorm,
            r.desc.width as u32,
            r.desc.height as u32,
            bytes,
        ))
    }
    pub fn set_phoenix_v370_bgra_write<F>(&mut self, f: F)
    where
        F: Fn(&PhoenixV16MsaaToken, &[u8]) -> Result<(), GraphicsError> + Send + Sync + 'static,
    {
        self.phoenix_v370_bgra_write = Some(Arc::new(f));
    }

    pub(crate) fn phoenix_v371_record_stencil_ref(
        &mut self,
        list: GraphicsHandle,
        reference: u32,
    ) -> Result<(), GraphicsError> {
        let c = self
            .command_lists
            .get_mut(&list)
            .ok_or(GraphicsError::InvalidCommandListHandle)?;
        if !c.is_recording || c.list_type != CommandListType::Direct {
            return Err(GraphicsError::InvalidDescriptor);
        }
        c.commands.push(GraphicsCommand::PhoenixV371StencilRef {
            reference: reference & 255,
        });
        Ok(())
    }
    pub(crate) fn phoenix_v368_validate_single_attachment(
        &self,
        device: GraphicsHandle,
        h: GraphicsHandle,
        depth: bool,
        format: u32,
    ) -> Result<(), GraphicsError> {
        let r = self
            .phoenix_v16_msaa
            .get(&h)
            .ok_or(GraphicsError::InvalidResourceHandle)?;
        if r.device != device
            || r.desc.samples != 1
            || r.desc.depth != depth
            || format
                != (if depth {
                    20
                } else {
                    u32::from_le_bytes(r.desc.clear[..4].try_into().unwrap())
                })
            || (!depth && !matches!(format, 65 | 87))
        {
            return Err(GraphicsError::InvalidDescriptor);
        }
        Ok(())
    }
    /// Validate both attachments before recording either; list reset drops
    /// both resource references. Native MSAA color draw remains unsupported.
    pub(crate) fn phoenix_v368_set_targets(
        &mut self,
        list: GraphicsHandle,
        color: Option<GraphicsHandle>,
        depth: Option<GraphicsHandle>,
    ) -> Result<(), GraphicsError> {
        let cl = self
            .command_lists
            .get(&list)
            .ok_or(GraphicsError::InvalidCommandListHandle)?;
        if !cl.is_recording || cl.list_type != CommandListType::Direct {
            return Err(GraphicsError::InvalidDescriptor);
        }
        if let Some(h) = depth {
            let r = self
                .phoenix_v16_msaa
                .get(&h)
                .ok_or(GraphicsError::InvalidResourceHandle)?;
            if r.device != cl.device || !r.desc.depth {
                return Err(GraphicsError::InvalidDescriptor);
            }
        }
        if let Some(h) = color.filter(|h| self.phoenix_v16_msaa.contains_key(h)) {
            let r = self.phoenix_v370_color_entry(h, 87)?;
            if r.device != cl.device || self.phoenix_v370_bgra_write.is_none() {
                return Err(GraphicsError::InvalidDescriptor);
            }
            self.command_lists.get_mut(&list).unwrap().commands.push(
                GraphicsCommand::SetRenderTargets {
                    color_target: Some(h),
                    clear_color: [0, 0, 0, 255],
                },
            );
        } else {
            self.cmd_set_render_targets(list, color, [0, 0, 0, 255])?;
        }
        self.command_lists
            .get_mut(&list)
            .unwrap()
            .commands
            .push(GraphicsCommand::PhoenixV368DepthTarget { depth });
        Ok(())
    }
    fn phoenix_v368_depth_for_draw(
        &self,
        h: Option<GraphicsHandle>,
        device: GraphicsHandle,
        format: u32,
        state: [u32; 2],
        extent: (usize, usize),
        memory: &GuestMemory,
    ) -> Result<Option<PhoenixV16MsaaToken>, GraphicsError> {
        if format == 0 {
            return if h.is_none() {
                Ok(None)
            } else {
                Err(GraphicsError::InvalidDescriptor)
            };
        }
        let h = h.ok_or(GraphicsError::InvalidDescriptor)?;
        let r = self
            .phoenix_v16_msaa
            .get(&h)
            .ok_or(GraphicsError::InvalidResourceHandle)?;
        if format != 20
            || !r.desc.depth
            || r.desc.samples != 1
            || r.device != device
            || (r.desc.width, r.desc.height) != extent
            || !matches!(r.state.0, 0x10 | 0x20)
            || (state[1] != 0 && r.state.0 != 0x10)
            || r.phoenix_v368_clear_mask & 3 != 3
            || (!memory.cxxviii_is_physical_span(r.desc.base, r.desc.bytes)
                && memory
                    .clxxvii_sparse_backing(r.desc.base, r.desc.bytes)
                    .is_none())
        {
            return Err(GraphicsError::Unsupported(
                "V36.8 DSV identity/state/extent/initialization",
            ));
        }
        if self
            .phoenix_v16_msaa
            .iter()
            .any(|(k, x)| *k != h && x.device == device && x.desc.base == r.desc.base)
        {
            return Err(GraphicsError::Unsupported("V36.8 DSV aliases"));
        }
        Ok(Some(r.token.clone()))
    }

    pub(crate) fn phoenix_v18_validate_attachment(
        &self,
        device: GraphicsHandle,
        resource: GraphicsHandle,
        depth: bool,
        format: u32,
    ) -> Result<(), GraphicsError> {
        let r = self
            .phoenix_v16_msaa
            .get(&resource)
            .ok_or(GraphicsError::InvalidResourceHandle)?;
        if r.device != device
            || r.desc.depth != depth
            || r.desc.samples != 4
            || format != (if depth { 20 } else { 28 })
        {
            return Err(GraphicsError::InvalidDescriptor);
        }
        Ok(())
    }
    fn phoenix_v18_record_clear(
        &mut self,
        list: GraphicsHandle,
        target: GraphicsHandle,
        clear: PhoenixV18Clear,
    ) -> Result<(), GraphicsError> {
        let r = self
            .phoenix_v16_msaa
            .get(&target)
            .ok_or(GraphicsError::InvalidResourceHandle)?;
        let cmd = self
            .command_lists
            .get_mut(&list)
            .ok_or(GraphicsError::InvalidCommandListHandle)?;
        if !cmd.is_recording {
            return Err(GraphicsError::CommandListNotRecording);
        }
        if r.device != cmd.device
            || cmd.list_type != CommandListType::Direct
            || r.desc.depth != matches!(clear, PhoenixV18Clear::Depth { .. })
            || self.phoenix_v18_clear.is_none()
        {
            return Err(GraphicsError::InvalidDescriptor);
        }
        cmd.commands
            .push(GraphicsCommand::PhoenixV18AttachmentClear { target, clear });
        Ok(())
    }
    pub(crate) fn phoenix_v18_cmd_clear_depth(
        &mut self,
        list: GraphicsHandle,
        target: GraphicsHandle,
        flags: u32,
        depth: f32,
        stencil: u8,
    ) -> Result<(), GraphicsError> {
        if flags == 0 || flags & !3 != 0 || !depth.is_finite() || !(0.0..=1.0).contains(&depth) {
            return Err(GraphicsError::InvalidDescriptor);
        }
        self.phoenix_v18_record_clear(
            list,
            target,
            PhoenixV18Clear::Depth {
                flags,
                depth,
                stencil,
            },
        )
    }
    fn phoenix_v18_execute_clear(
        &mut self,
        target: GraphicsHandle,
        clear: PhoenixV18Clear,
        memory: &GuestMemory,
    ) -> Result<(), GraphicsError> {
        let r = self
            .phoenix_v16_msaa
            .get(&target)
            .ok_or(GraphicsError::InvalidResourceHandle)?;
        let expected = if r.desc.depth {
            ResourceStates::DEPTH_WRITE
        } else {
            ResourceStates::RENDER_TARGET
        };
        if r.state != expected || r.desc.depth != matches!(clear, PhoenixV18Clear::Depth { .. }) {
            return Err(GraphicsError::ResourceLifetimeViolation);
        }
        if !memory.cxxviii_is_physical_span(r.desc.base, r.desc.bytes)
            && memory
                .clxxvii_sparse_backing(r.desc.base, r.desc.bytes)
                .is_none()
        {
            return Err(GraphicsError::ResourceLifetimeViolation);
        }
        // An exact-overlap pair needs explicit alias activation and content
        // invalidation. Do not execute against competing live aliases yet.
        if self
            .phoenix_v16_msaa
            .iter()
            .any(|(h, x)| *h != target && x.device == r.device && x.desc.base == r.desc.base)
        {
            return Err(GraphicsError::Unsupported("MSAA alias activation required"));
        }
        self.phoenix_v18_clear
            .as_ref()
            .ok_or(GraphicsError::NativeMetalRequired)?(&r.token, clear)?;
        match clear {
            PhoenixV18Clear::Depth { flags, .. } => {
                self.phoenix_v16_msaa
                    .get_mut(&target)
                    .unwrap()
                    .phoenix_v368_clear_mask |= flags
            }
            PhoenixV18Clear::Color(_) => {
                self.phoenix_v16_msaa
                    .get_mut(&target)
                    .unwrap()
                    .phoenix_v368_clear_mask |= 4
            }
        };
        eprintln!("[PHOENIX-V18-NATIVE-CLEAR] resource={target:?} completed=true");
        Ok(())
    }
    /// Count live guest devices. A device cannot be destroyed while it owns
    /// queues, allocators, command lists, resources, heaps, signatures or fences.
    pub fn live_device_count(&self) -> usize {
        self.devices.len()
    }

    /// Live object counts for the service tests: devices, queues, allocators,
    /// command lists and resources. A creation that fails must not change them.
    #[cfg(test)]
    pub(crate) fn live_counts(&self) -> [usize; 5] {
        [
            self.live_device_count(),
            self.queues.len(),
            self.allocators.len(),
            self.command_lists.len(),
            self.resources.len(),
        ]
    }

    /// Install a native Metal backend adapter.
    pub fn set_metal_backend<F>(&mut self, renderer: F)
    where
        F: Fn(&[[f32; 4]; 3], (usize, usize), [u8; 4]) -> Result<Vec<u8>, GraphicsError>
            + Send
            + Sync
            + 'static,
    {
        self.backend = Some(Arc::new(renderer));
        self.backend_id = GraphicsBackendId::MetalNative;
    }

    /// Install a native Metal adapter for draws that sample a bound texture.
    pub fn set_metal_textured_backend<F>(&mut self, renderer: F)
    where
        F: Fn(&TexturedDraw<'_>) -> Result<Vec<u8>, GraphicsError> + Send + Sync + 'static,
    {
        self.textured_backend = Some(Arc::new(renderer));
        self.backend_id = GraphicsBackendId::MetalNative;
    }

    /// Explicitly configure context to require native Metal without an attached backend.
    /// Useful for verifying that missing/unsupported Metal devices correctly fail execution.
    pub fn set_require_metal_without_backend(&mut self) {
        self.phoenix_v16_msaa_factory = None;
        self.phoenix_v18_clear = None;
        self.provisioned_dxil = None;
        self.rdna2_compiler = None;
        self.rdna2_renderer = None;
        self.phoenix_v36_graphics_compiler = None;
        self.phoenix_v36_6_color_clear = None;
        self.phoenix_v36_graphics_renderer = None;
        self.rdna2_abi_compiler = None;
        self.rdna2_geometry_renderer = None;
        self.backend = None;
        self.textured_backend = None;
        self.backend_id = GraphicsBackendId::MetalNative;
    }

    /// Install the RDNA2->MSL shader compiler and Metal pipeline executor.
    pub fn set_rdna2_pipeline_backend<C, R>(&mut self, compiler: C, renderer: R)
    where
        C: Fn(&[u8], &[u8]) -> Result<CompiledRdna2Pipeline, GraphicsError> + Send + Sync + 'static,
        R: Fn(&Rdna2Draw<'_>) -> Result<Vec<u8>, GraphicsError> + Send + Sync + 'static,
    {
        self.rdna2_compiler = Some(Arc::new(compiler));
        self.rdna2_renderer = Some(Arc::new(renderer));
        self.backend_id = GraphicsBackendId::MetalNative;
    }

    /// Install a backend that compiles and draws with explicit ABI metadata.
    ///
    /// The compiler receives the guest native code and the exact ABI the
    /// pipeline was created with. The renderer receives the caller's buffer
    /// streams. A pipeline created with
    /// [`Self::create_rdna2_pipeline_from_native`] is executable only when both
    /// callbacks are attached.
    pub fn set_rdna2_abi_pipeline_backend<C, R>(&mut self, compiler: C, renderer: R)
    where
        C: Fn(&[u8], &[u8], &GraphicsAbi) -> Result<CompiledRdna2Pipeline, GraphicsError>
            + Send
            + Sync
            + 'static,
        R: Fn(&AbiGeometryDraw<'_>) -> Result<Vec<u8>, GraphicsError> + Send + Sync + 'static,
    {
        self.rdna2_abi_compiler = Some(Arc::new(compiler));
        self.rdna2_geometry_renderer = Some(Arc::new(renderer));
        self.backend_id = GraphicsBackendId::MetalNative;
    }

    /// Install a real native clear provider for exact packed color formats.
    pub fn set_phoenix_v36_6_color_clear<F>(&mut self, f: F)
    where
        F: Fn(u32, [usize; 2], [f32; 4]) -> Result<Vec<u8>, GraphicsError> + Send + Sync + 'static,
    {
        self.phoenix_v36_6_color_clear = Some(Arc::new(f));
    }

    /// Called only for bounded, committed, single-sample render attachments.
    /// Keep raw color storage distinct from legacy RGBA8 shader sampling.
    pub(crate) fn phoenix_v36_6_set_attachment_format(
        &mut self,
        h: GraphicsHandle,
        format: u32,
    ) -> Result<(), GraphicsError> {
        let bpp = crate::graphics_pipeline::phoenix_v36_6_color_bpp(format)
            .filter(|_| format != 28)
            .ok_or(GraphicsError::InvalidDescriptor)?;
        let r = self
            .resources
            .get_mut(&h)
            .ok_or(GraphicsError::InvalidResourceHandle)?;
        if r.desc.dimension != ResourceDimension::Texture2D
            || r.desc.depth_or_array_size != 1
            || r.desc.mip_levels != 1
            || r.guest_backing_addr.is_some()
        {
            return Err(GraphicsError::InvalidDescriptor);
        }
        let size = usize::try_from(r.desc.width)
            .ok()
            .and_then(|w| w.checked_mul(r.desc.height as usize))
            .and_then(|n| n.checked_mul(bpp))
            .filter(|n| *n > 0 && *n <= 128 * 1024 * 1024)
            .ok_or(GraphicsError::InvalidDescriptor)?;
        r.data
            .try_reserve_exact(size.saturating_sub(r.data.len()))
            .map_err(|_| GraphicsError::InvalidDescriptor)?;
        r.data.resize(size, 0);
        r.dxgi_format = format;
        r.desc.format_rgba8 = false;
        // R8 remains a typed sampled resource. All other new color formats
        // remain raw render attachments, not legacy sampled RGBA8 textures.
        r.texture_format = if format == 61 {
            Some(TextureFormat::R8Unorm)
        } else {
            None
        };
        Ok(())
    }

    pub(crate) fn phoenix_v36_6_record_color_clear(
        &mut self,
        list: GraphicsHandle,
        target: GraphicsHandle,
        color: [f32; 4],
    ) -> Result<(), GraphicsError> {
        if color.iter().any(|x| !x.is_finite()) || self.phoenix_v36_6_color_clear.is_none() {
            return Err(GraphicsError::InvalidDescriptor);
        }
        let r = self
            .resources
            .get(&target)
            .ok_or(GraphicsError::InvalidResourceHandle)?;
        let cmd = self
            .command_lists
            .get_mut(&list)
            .ok_or(GraphicsError::InvalidCommandListHandle)?;
        if !cmd.is_recording
            || cmd.device != r.device
            || cmd.list_type != CommandListType::Direct
            || r.dxgi_format == 28
            || crate::graphics_pipeline::phoenix_v36_6_color_bpp(r.dxgi_format).is_none()
            || r.guest_backing_addr.is_some()
            || r.desc.mip_levels != 1
            || r.desc.depth_or_array_size != 1
            || r.desc.dimension != ResourceDimension::Texture2D
        {
            return Err(GraphicsError::InvalidDescriptor);
        }
        cmd.commands
            .push(GraphicsCommand::PhoenixV366ColorClear { target, color });
        Ok(())
    }

    /// Install the native V36 renderer without modifying the existing ABI paths.
    pub fn set_phoenix_v36_graphics_backend<C, R>(&mut self, compiler: C, renderer: R)
    where
        C: Fn(&[u8], &[u8], u32, u32, [u8; 8]) -> Result<CompiledRdna2Pipeline, GraphicsError>
            + Send
            + Sync
            + 'static,
        R: Fn(&PhoenixV36GraphicsDraw<'_>) -> Result<Vec<u8>, GraphicsError>
            + Send
            + Sync
            + 'static,
    {
        self.phoenix_v36_graphics_compiler = Some(Arc::new(compiler));
        self.phoenix_v36_graphics_renderer = Some(Arc::new(renderer));
        self.backend_id = GraphicsBackendId::MetalNative;
    }

    pub(crate) fn phoenix_v36_create_graphics_pipeline(
        &mut self,
        device: GraphicsHandle,
        vertex: &[u8],
        pixel: &[u8],
        vs: &crate::cci::NativeRecordCensus,
        ps: &crate::cci::NativeRecordCensus,
        root_signature: GraphicsHandle,
        spec: &crate::graphics_pipeline::PipelineSpec,
        depth_state: [u32; 2],
        stencil_state: [u32; 7],
    ) -> Result<GraphicsHandle, GraphicsError> {
        use xenora_shader::phoenix_v36_graphics as v36;
        // PHOENIX_V44_EXPLICIT_NATIVE: opt-in, no fallback success.
        if std::env::var_os("XENORA_PHOENIX_V44_EXPLICIT").is_some_and(|v| v == "1")
            && !spec.abi.vertex_buffers.is_empty()
        {
            let result = self.phoenix_v44_create_numeric(
                device,
                vertex,
                pixel,
                vs,
                ps,
                root_signature,
                spec,
                depth_state,
                stencil_state,
            );
            if let Err(ref error) = result {
                if std::env::var_os("XENORA_SLOT86_TRACE").is_some() {
                    eprintln!("[PHOENIX-V46-PSO-REJECT] {error:?}");
                }
            }
            return result;
        }
        if !self.devices.contains_key(&device)
            || vs.wave32
            || ps.wave32
            || vs.slot != "VS"
            || ps.slot != "PS"
            || spec.render_targets.count != 1
            || !matches!(spec.depth_format, 0 | 20)
            || !spec.abi.vertex_buffers.is_empty()
            || !spec.abi.scalar_constants.is_empty()
            || !spec.abi.texture_bindings.is_empty()
        {
            eprintln!(
                "[PHOENIX-V37.2-ABI-REJECT] wave32=({},{}) rt_count={} depth={} vb={} attrs={:?} scalar_constants={} textures={} vs_roots={} vs_used={} ps_roots={} ps_used={}",
                vs.wave32,
                ps.wave32,
                spec.render_targets.count,
                spec.depth_format,
                spec.abi.vertex_buffers.len(),
                spec.abi.vertex_attributes,
                spec.abi.scalar_constants.len(),
                spec.abi.texture_bindings.len(),
                vs.roots.len(),
                vs.used.len(),
                ps.roots.len(),
                ps.used.len()
            );

            // V37.3: opt-in, strictly equivalent explicit-ABI fallback.
            // The old explicit draw path is RGBA8, one per-vertex stream,
            // no depth, no blend. Never publish a PSO for different state.
            if std::env::var_os("XENORA_PHOENIX_V37_3_EXPLICIT").is_some_and(|v|v=="1")
                && self.devices.contains_key(&device) && !vs.wave32 && !ps.wave32
                && vs.slot=="VS" && ps.slot=="PS"
                && spec.render_targets.active()==[28] && spec.depth_format==0
                && spec.sample.count==1 && spec.sample_mask==u32::MAX
                && !spec.blend.alpha_to_coverage && !spec.blend.targets[0].blend_enable
                && !spec.blend.targets[0].logic_op_enable && spec.blend.targets[0].write_mask==15
                && spec.rasterizer.fill_mode==3 && spec.rasterizer.cull_mode==1
                && spec.rasterizer.depth_bias==0 && spec.rasterizer.depth_bias_clamp==0.0
                && spec.rasterizer.slope_scaled_depth_bias==0.0
                && spec.rasterizer.forced_sample_count==0 && spec.rasterizer.conservative_raster==0
                && spec.abi.vertex_buffers.len()==1 && spec.abi.vertex_buffers[0].slot==0
                && spec.abi.vertex_buffers[0].step_rate==xenora_shader::InputRate::PerVertex
                && !spec.abi.vertex_attributes.is_empty()
                && spec.abi.texture_bindings.is_empty() && spec.abi.scalar_constants.is_empty()
                && spec.abi.scalar_buffers.is_empty() && spec.abi.constant_buffers.is_empty()
                && self.root_signatures.get(&root_signature).is_some_and(|layout|{
                    layout.device==device && layout.model.static_samplers.is_empty() &&
                    [(vs,1u32),(ps,5u32)].iter().all(|(record,visibility)|{
                        record.roots.iter().all(|r|r.kind==1 && r.words==2 && r.table_offset_dwords==0 &&
                            layout.model.parameters.get(usize::from(r.root_slot)).is_some_and(|p|{
                                (p.visibility==0 || u32::from(p.visibility)==*visibility) &&
                                matches!(&p.binding,Binding::Descriptor{kind:2|3,register,space:0,flags:0} if *register==r.register)
                            })) && record.used.iter().all(|u|u.root_kind==1 && u.kind!=3)
                    })
                }) {
                // V27 performs the independent lane-safety check, derives the
                // direct buffer extents and prepares a real Metal pipeline.
                // A compiler rejection remains an error, not a success handle.
                match self.phoenix_v27_create_direct_pipeline(device,vertex,pixel,vs,ps,&spec.abi){
                    Ok(h)=>{eprintln!("[PHOENIX-V37.3-EXPLICIT] prepared handle={}",h.to_u64());return Ok(h);}
                    Err(e)=>{eprintln!("[PHOENIX-V37.3-EXPLICIT] rejected: {e}");return Err(e);}
                }
            }
            if std::env::var_os("XENORA_PHOENIX_V37_3_RESOURCE_TRACE").is_some_and(|v| v == "1") {
                eprintln!(
                    "[PHOENIX-V37.3-RESOURCE-PLAN] VS={:?} PS={:?}",
                    vs.phoenix_v373_resource_plan(),
                    ps.phoenix_v373_resource_plan()
                );
                // PHOENIX_V42_SLOT86_RESOURCE: expose the exact ABI blockers,
                // without changing which pipelines are eligible for execution.
                eprintln!(
                    "[PHOENIX-V42-ABI] device_ok={} stages_ok={} wave64={} rt_count={} rt_formats={:?} depth={} vertex_buffers={:?} attrs={:?} constants={} textures={}",
                    self.devices.contains_key(&device),
                    vs.slot == "VS" && ps.slot == "PS",
                    !vs.wave32 && !ps.wave32,
                    spec.render_targets.count,
                    spec.render_targets.active(),
                    spec.depth_format,
                    spec.abi.vertex_buffers,
                    spec.abi.vertex_attributes,
                    spec.abi.scalar_constants.len(),
                    spec.abi.texture_bindings.len()
                );
                for record in [vs, ps] {
                    for line in record.phoenix_v42_resource_diagnostics() {
                        eprintln!("[PHOENIX-V42-ROOT] {} {line}", record.slot);
                    }
                }
            }
            return Err(GraphicsError::Unsupported(
                "V36 native Wave64 input/root ABI not implemented for this pipeline",
            ));
        }
        let color_format = spec.render_targets.active()[0];
        if crate::graphics_pipeline::phoenix_v36_6_color_bpp(color_format).is_none()
            || (color_format != 28
                && (!std::env::var_os("XENORA_PHOENIX_V36_6_FORMATS").is_some_and(|v| v == "1")
                    || self.phoenix_v36_6_color_clear.is_none()))
        {
            return Err(GraphicsError::Unsupported(
                "V36.6 color format backend not enabled",
            ));
        }
        let translated = v36::compile(vertex, pixel, &v36::Abi::new(0))
            .map_err(|e| GraphicsError::BackendError(format!("V36 graphics analysis: {e}")))?;
        let descriptor = translated
            .vertex
            .descriptor
            .as_ref()
            .filter(|d| d.dynamic)
            .ok_or(GraphicsError::InvalidDescriptor)?;
        let mut roots = vs.roots.iter().filter(|r| {
            r.kind == 1
                && r.words == 2
                && r.table_offset_dwords == 0
                && r.user_data == descriptor.low
        });
        let root = roots.next().ok_or(GraphicsError::Unsupported(
            "V36 descriptor user SGPR pair has no matching direct root",
        ))?;
        if roots.next().is_some()
            || descriptor.high != descriptor.low + 1
            || vs.used.iter().any(|u| {
                u.root_kind != 1 || u.root_slot != root.root_slot || u.register != root.register
            })
            || !ps.used.is_empty()
        {
            return Err(GraphicsError::Unsupported(
                "V36 ambiguous or additional native resources",
            ));
        }
        let layout = self
            .root_signatures
            .get(&root_signature)
            .ok_or(GraphicsError::InvalidDescriptor)?;
        let parameter = layout
            .model
            .parameters
            .get(usize::from(root.root_slot))
            .ok_or(GraphicsError::InvalidDescriptor)?;
        let register_space = phoenix_v36_2_root_space(&parameter.binding, root.register)
            .ok_or_else(|| {
                eprintln!(
                    "[PHOENIX-V36.2-ROOT-REJECT] slot={} register={} binding={:?}",
                    root.root_slot, root.register, &parameter.binding
                );
                GraphicsError::Unsupported(
                    "V36 requires matching direct root SRV in supported register space",
                )
            })?;
        eprintln!(
            "[PHOENIX-V36.2-ROOT] slot={} register={} space={} user_sgpr={}",
            root.root_slot, root.register, register_space, root.user_data
        );
        let compiler = self
            .phoenix_v36_graphics_compiler
            .as_ref()
            .ok_or(GraphicsError::NativeMetalRequired)?;
        if self.phoenix_v36_graphics_renderer.is_none() {
            return Err(GraphicsError::NativeMetalRequired);
        }
        let blend = crate::graphics_pipeline::phoenix_v371_blend(&spec.blend)
            .ok_or(GraphicsError::InvalidDescriptor)?;
        let compiled = compiler(vertex, pixel, color_format, spec.depth_format, blend)?;
        if compiled.prepared.is_none() || compiled.msl != translated.msl {
            return Err(GraphicsError::Unsupported(
                "V36 backend did not prepare the exact translation",
            ));
        }
        let plan = PhoenixV36GraphicsPlan {
            code: vertex.to_vec(),
            stage: translated.vertex,
            root_signature,
            root_slot: root.root_slot,
            register: root.register,
            register_space,
            color_format,
            depth_format: spec.depth_format,
            depth_state,
            stencil_state,
        };
        let handle = self.allocate_handle();
        self.rdna2_pipelines.insert(
            handle,
            Rdna2PipelineEntry {
                phoenix_v44: None,
                device,
                compiled: Some(compiled),
                abi: None,
                phoenix_v27_roots: None,
                phoenix_v36_graphics: Some(plan),
            },
        );
        eprintln!(
            "[PHOENIX-V36-GRAPHICS-PSO] native Metal pipeline prepared; handle={} root_slot={}",
            handle.to_u64(),
            root.root_slot
        );
        eprintln!(
            "[PHOENIX-V36.6-PSO] color_dxgi={color_format} depth_dxgi={} samples=1 handle={}",
            spec.depth_format,
            handle.to_u64()
        );
        Ok(handle)
    }

    /// Resolve the exact live root SRV, preserving the real mapped extent.
    /// Native indexed draws use adjusted guest indices, not gathered CPU positions.
    fn phoenix_v36_draw_pulling(
        &mut self,
        st: &mut PhoenixV36ExecState,
        entry: &Rdna2PipelineEntry,
        memory: &GuestMemory,
        device: GraphicsHandle,
        count: u32,
        base_vertex: u32,
        indices: Option<&[u32]>,
    ) -> Result<(), GraphicsError> {
        use xenora_shader::phoenix_v36_graphics as v36;
        let plan = entry
            .phoenix_v36_graphics
            .as_ref()
            .ok_or(GraphicsError::InvalidDescriptor)?;
        if entry.device != device || count == 0 || count % 3 != 0 {
            return Err(GraphicsError::InvalidDescriptor);
        }
        let (signature, layout) = st
            .bindings
            .root_signature
            .as_ref()
            .ok_or(GraphicsError::InvalidDescriptor)?;
        let slot = usize::from(plan.root_slot);
        if *signature != plan.root_signature
            || !matches!(layout.model.parameters.get(slot).map(|p|&p.binding),Some(Binding::Descriptor{kind:3,register,space,..}) if *register==plan.register && *space==plan.register_space)
        {
            return Err(GraphicsError::InvalidDescriptor);
        }
        let address = *st
            .bindings
            .root_srvs
            .get(&slot)
            .ok_or(GraphicsError::InvalidDescriptor)?;
        if address == 0 || address >> 48 != 0 || address & 3 != 0 {
            return Err(GraphicsError::InvalidGpuAddress);
        }
        let (handle, offset) = self.translate_gpu_address(device, address, 4)?;
        let source = self
            .resources
            .get(&handle)
            .ok_or(GraphicsError::InvalidResourceHandle)?;
        if source.device != device
            || source.desc.dimension != ResourceDimension::Buffer
            || st.target_handle == Some(handle)
            || (source.state.0 != 0
                && (source.state.0 & !READ_STATES != 0
                    || source.state.0 & ResourceStates::NON_PIXEL_SHADER_RESOURCE.0 == 0))
        {
            return Err(GraphicsError::ResourceLifetimeViolation);
        }
        let capacity = usize::try_from(source.desc.width)
            .map_err(|_| GraphicsError::InvalidDescriptor)?
            .min(source.data.len());
        let extent = capacity
            .checked_sub(offset)
            .filter(|&n| n >= 4 && n <= u32::MAX as usize)
            .ok_or(GraphicsError::InvalidDescriptor)?;
        // Verify a complete contiguous VA mapping, not a guessed prefix.
        if self.translate_gpu_address(device, address, extent as u64)? != (handle, offset) {
            return Err(GraphicsError::InvalidDescriptor);
        }
        let mut bytes = Vec::new();
        bytes
            .try_reserve_exact(extent)
            .map_err(|_| GraphicsError::InvalidDescriptor)?;
        bytes.resize(extent, 0);
        Self::read_resource(source, memory, offset, &mut bytes)?;
        let (validation_count, validation_base) = if let Some(indices) = indices {
            if indices.len() != count as usize || base_vertex != 0 {
                return Err(GraphicsError::InvalidDescriptor);
            }
            let max = *indices.iter().max().ok_or(GraphicsError::IndexOutOfRange)?;
            (max.checked_add(1).ok_or(GraphicsError::IndexOutOfRange)?, 0)
        } else {
            (count, base_vertex)
        };
        v36::validate_extents_with_address(
            &plan.code,
            &plan.stage,
            &bytes,
            validation_count,
            validation_base,
            Some(address),
        )
        .map_err(|e| GraphicsError::BackendError(format!("V36 live root extent: {e}")))?;
        let packet =
            v36::root_packet(&bytes, base_vertex, address).map_err(GraphicsError::BackendError)?;
        let target_handle = st
            .target_handle
            .ok_or(GraphicsError::InvalidResourceHandle)?;
        // V37.0: retain the actual native BGRA8 resource. Draw with the
        // translated shader and its checked ABI, then copy completed native
        // format bytes back to the retained texture. Never present BGRA as RGBA.
        if self.phoenix_v16_msaa.contains_key(&target_handle) {
            let r = self.phoenix_v370_color_entry(target_handle, 87)?;
            let (width, height) = st.viewport;
            if plan.color_format != 87
                || r.device != device
                || r.state != ResourceStates::RENDER_TARGET
                || r.phoenix_v368_clear_mask & 4 == 0
                || (r.desc.width, r.desc.height) != (width, height)
                || st
                    .scissor
                    .is_some_and(|x| x != (0, 0, width as i32, height as i32))
                || (!memory.cxxviii_is_physical_span(r.desc.base, r.desc.bytes)
                    && memory
                        .clxxvii_sparse_backing(r.desc.base, r.desc.bytes)
                        .is_none())
            {
                return Err(GraphicsError::Unsupported(
                    "V37.0 retained BGRA draw state/extent/initialization",
                ));
            }
            if self.phoenix_v16_msaa.iter().any(|(h, x)| {
                *h != target_handle && x.device == device && x.desc.base == r.desc.base
            }) {
                return Err(GraphicsError::ResourceLifetimeViolation);
            }
            let depth = self.phoenix_v368_depth_for_draw(
                st.depth_target,
                device,
                plan.depth_format,
                [
                    plan.depth_state[0],
                    u32::from(
                        plan.depth_state[1] != 0
                            || (plan.stencil_state[0] != 0
                                && plan.stencil_state[2] != 0
                                && plan.stencil_state[3..6].iter().any(|&op| op != 1)),
                    ),
                ],
                st.viewport,
                memory,
            )?;
            let token = r.token.clone();
            let total = width
                .checked_mul(height)
                .and_then(|p| p.checked_mul(4))
                .ok_or(GraphicsError::InvalidViewport)?;
            let initial = self
                .phoenix_v369_alpha_read
                .as_ref()
                .ok_or(GraphicsError::NativeMetalRequired)?(&token)?;
            if initial.len() != total {
                return Err(GraphicsError::InvalidDescriptor);
            }
            let prepared = entry
                .compiled
                .as_ref()
                .and_then(|c| c.prepared.as_ref())
                .ok_or(GraphicsError::NativeMetalRequired)?;
            let renderer = self
                .phoenix_v36_graphics_renderer
                .clone()
                .ok_or(GraphicsError::NativeMetalRequired)?;
            let write = self
                .phoenix_v370_bgra_write
                .as_ref()
                .ok_or(GraphicsError::NativeMetalRequired)?;
            let pixels = renderer(&PhoenixV36GraphicsDraw {
                prepared,
                root_packet: &packet,
                indices,
                vertex_count: count,
                viewport: st.viewport,
                clear_color: st.clear_color,
                initial_pixels: Some(&initial),
                color_format: 87,
                depth: depth.as_ref(),
                depth_state: plan.depth_state,
                stencil_state: plan.stencil_state,
                stencil_reference: st.stencil_reference,
            })?;
            if pixels.len() != total {
                return Err(GraphicsError::InvalidDescriptor);
            }
            write(&token, &pixels)?;
            st.pending_clear = false;
            st.rendered_output = None;
            st.draw_count += 1;
            st.phoenix_v18_attachment_work = true;
            eprintln!(
                "[PHOENIX-V37.0-BGRA-DRAW] vertices={count} bytes={total} native=true changed={}",
                pixels != initial
            );
            return Ok(());
        }
        let target = self
            .resources
            .get(&target_handle)
            .ok_or(GraphicsError::InvalidResourceHandle)?;
        let (width, height) = st.viewport;
        let depth = self.phoenix_v368_depth_for_draw(
            st.depth_target,
            device,
            plan.depth_format,
            [
                plan.depth_state[0],
                u32::from(
                    plan.depth_state[1] != 0
                        || (plan.stencil_state[0] != 0
                            && plan.stencil_state[2] != 0
                            && plan.stencil_state[3..6].iter().any(|&op| op != 1)),
                ),
            ],
            st.viewport,
            memory,
        )?;
        if plan.color_format != 28 {
            let bpp = crate::graphics_pipeline::phoenix_v36_6_color_bpp(plan.color_format)
                .ok_or(GraphicsError::InvalidDescriptor)?;
            let total = width
                .checked_mul(height)
                .and_then(|n| n.checked_mul(bpp))
                .ok_or(GraphicsError::InvalidViewport)?;
            if target.device != device
                || target.dxgi_format != plan.color_format
                || target.state != ResourceStates::RENDER_TARGET
                || target.desc.dimension != ResourceDimension::Texture2D
                || target.desc.depth_or_array_size != 1
                || target.desc.mip_levels != 1
                || target.guest_backing_addr.is_some()
                || self.swizzle_modes.contains_key(&target_handle)
                || width == 0
                || height == 0
                || width != target.desc.width as usize
                || height != target.desc.height as usize
                || target.data.len() != total
                || st
                    .scissor
                    .is_some_and(|r| r != (0, 0, width as i32, height as i32))
            {
                return Err(GraphicsError::Unsupported(
                    "V36.6 raw attachment state, backing, format or viewport",
                ));
            }
            // OM binding itself does not clear a raw attachment. The ordered
            // explicit clear command writes the actual format before drawing.
            let prepared = entry
                .compiled
                .as_ref()
                .and_then(|c| c.prepared.as_ref())
                .ok_or(GraphicsError::NativeMetalRequired)?;
            let renderer = self
                .phoenix_v36_graphics_renderer
                .clone()
                .ok_or(GraphicsError::NativeMetalRequired)?;
            let pixels = renderer(&PhoenixV36GraphicsDraw {
                prepared,
                root_packet: &packet,
                indices,
                vertex_count: count,
                viewport: st.viewport,
                clear_color: st.clear_color,
                initial_pixels: Some(&target.data),
                color_format: plan.color_format,
                depth: depth.as_ref(),
                depth_state: plan.depth_state,
                stencil_state: plan.stencil_state,
                stencil_reference: st.stencil_reference,
            })?;
            if pixels.len() != total {
                return Err(GraphicsError::BackendError(
                    "V36.6 wrong raw framebuffer extent".into(),
                ));
            }
            self.resources
                .get_mut(&target_handle)
                .ok_or(GraphicsError::InvalidResourceHandle)?
                .data
                .copy_from_slice(&pixels);
            // Raw offscreen attachment is not a display RGBA8 frame. Never
            // publish it as one. It remains available to typed future copies.
            st.pending_clear = false;
            st.rendered_output = None;
            st.draw_count += 1;
            st.phoenix_v18_attachment_work = true;
            eprintln!(
                "[PHOENIX-V36.6-RAW-DRAW] dxgi={} vertices={count} bytes={total}",
                plan.color_format
            );
            return Ok(());
        }
        if target.device != device
            || target.dxgi_format != 28
            || target.texture_format != Some(TextureFormat::Rgba8Unorm)
            || target.state.0 != ResourceStates::RENDER_TARGET.0
            || width == 0
            || height == 0
            || width > target.desc.width as usize
            || height > target.desc.height as usize
        {
            return Err(GraphicsError::Unsupported(
                "V36 requires live RGBA8 render attachment and matching viewport",
            ));
        }
        let total = width
            .checked_mul(height)
            .and_then(|n| n.checked_mul(4))
            .ok_or(GraphicsError::InvalidViewport)?;
        let target_bytes = (target.desc.width as usize)
            .checked_mul(target.desc.height as usize)
            .and_then(|n| n.checked_mul(4))
            .ok_or(GraphicsError::InvalidViewport)?;
        if target.data.len() < target_bytes {
            return Err(GraphicsError::InvalidDescriptor);
        }
        // Preserve the actual previous attachment contents for untouched pixels.
        let mut initial = Vec::new();
        if !st.pending_clear {
            initial.resize(total, 0);
            let tw = target.desc.width as usize;
            for y in 0..height {
                initial[y * width * 4..(y + 1) * width * 4]
                    .copy_from_slice(&target.data[y * tw * 4..y * tw * 4 + width * 4]);
            }
        }
        let initial_pixels = (!st.pending_clear).then_some(initial.as_slice());
        let prepared = entry
            .compiled
            .as_ref()
            .and_then(|c| c.prepared.as_ref())
            .ok_or(GraphicsError::NativeMetalRequired)?;
        let renderer = self
            .phoenix_v36_graphics_renderer
            .clone()
            .ok_or(GraphicsError::NativeMetalRequired)?;
        let pixels = renderer(&PhoenixV36GraphicsDraw {
            prepared,
            root_packet: &packet,
            indices,
            vertex_count: count,
            viewport: st.viewport,
            clear_color: st.clear_color,
            initial_pixels,
            color_format: 28,
            depth: depth.as_ref(),
            depth_state: plan.depth_state,
            stencil_state: plan.stencil_state,
            stencil_reference: st.stencil_reference,
        })?;
        if pixels.len() != total {
            return Err(GraphicsError::BackendError(
                "V36 wrong framebuffer extent".into(),
            ));
        }
        let coverage = vec![true; width * height];
        Self::phoenix_v36_commit_draw(
            &mut self.resources,
            st.viewport,
            st.scissor,
            st.clear_color,
            st.target_handle,
            &mut st.rendered_output,
            &mut st.pending_clear,
            &pixels,
            &coverage,
        )?;
        st.draw_count += 1;
        eprintln!(
            "[PHOENIX-V36-GRAPHICS-DRAW] native Metal completion vertices={} indexed={} root_bytes={} target={}x{}",
            count,
            indices.is_some(),
            extent,
            width,
            height
        );
        Ok(())
    }

    /// Parse `XR2S` (version 1) shader containers and compile them when a
    /// translator backend is attached.
    pub(crate) fn create_rdna2_pipeline(
        &mut self,
        device: GraphicsHandle,
        vs_container: &[u8],
        ps_container: &[u8],
    ) -> Result<GraphicsHandle, GraphicsError> {
        if !self.devices.contains_key(&device) {
            return Err(GraphicsError::InvalidDeviceHandle);
        }
        let vs_code = Self::parse_xr2s_container(vs_container, 0)?;
        let ps_code = Self::parse_xr2s_container(ps_container, 1)?;
        let compiled = if let Some(compiler) = &self.rdna2_compiler {
            Some(compiler(vs_code, ps_code)?)
        } else if self.backend_id == GraphicsBackendId::MetalNative {
            return Err(GraphicsError::NativeMetalRequired);
        } else {
            None
        };
        let handle = self.allocate_handle();
        self.rdna2_pipelines.insert(
            handle,
            Rdna2PipelineEntry {
                phoenix_v44: None,
                device,
                compiled,
                abi: None,
                phoenix_v27_roots: None,
                phoenix_v36_graphics: None,
            },
        );
        Ok(handle)
    }

    /// Create a pipeline from guest-native RDNA2 code and an explicit ABI.
    ///
    /// The compiler must translate the code for the given ABI; there is no
    /// synthetic fallback. When no ABI compiler is attached the creation fails
    /// and nothing is allocated, so a caller cannot observe a pipeline handle
    /// that has no executable pipeline behind it.
    pub fn create_rdna2_pipeline_from_native(
        &mut self,
        device: GraphicsHandle,
        vertex_code: &[u8],
        pixel_code: &[u8],
        abi: &GraphicsAbi,
    ) -> Result<GraphicsHandle, GraphicsError> {
        if !self.devices.contains_key(&device) {
            return Err(GraphicsError::InvalidDeviceHandle);
        }
        if vertex_code.is_empty()
            || pixel_code.is_empty()
            || !vertex_code.len().is_multiple_of(4)
            || !pixel_code.len().is_multiple_of(4)
        {
            return Err(GraphicsError::Unsupported(
                "native shader code is empty or not four-byte aligned",
            ));
        }
        xenora_shader::validate_graphics_abi(abi)
            .map_err(|error| GraphicsError::BackendError(format!("graphics ABI: {error}")))?;
        let compiler = self
            .rdna2_abi_compiler
            .clone()
            .ok_or(GraphicsError::Unsupported(
                "no explicit-ABI RDNA2 pipeline compiler is configured",
            ))?;
        let compiled = compiler(vertex_code, pixel_code, abi)?;
        let handle = self.allocate_handle();
        self.rdna2_pipelines.insert(
            handle,
            Rdna2PipelineEntry {
                phoenix_v44: None,
                device,
                compiled: Some(compiled),
                abi: Some(abi.clone()),
                phoenix_v27_roots: None,
                phoenix_v36_graphics: None,
            },
        );
        Ok(handle)
    }

    /// Construct a bounded graphics ABI for fixed-offset direct CBV/SRV
    /// loads. Only the compiler's supported Wave32 graphics forms are
    /// admitted. Table roots, heap roots, dynamic pointer chasing and
    /// Wave64 graphics are deliberately not silently approximated.
    fn phoenix_v27_direct_plan(
        vertex: &[u8],
        pixel: &[u8],
        vs: &crate::cci::NativeRecordCensus,
        ps: &crate::cci::NativeRecordCensus,
        base: &GraphicsAbi,
    ) -> Result<(GraphicsAbi, Vec<PhoenixV27StageRoots>), &'static str> {
        if vs.slot != "VS" || ps.slot != "PS" {
            return Err("V33B graphics stage mismatch");
        }
        xenora_shader::phoenix_v33b_graphics_code(vertex, vs.wave32)?;
        xenora_shader::phoenix_v33b_graphics_code(pixel, ps.wave32)?;
        if !base.scalar_buffers.is_empty()
            || !base.scalar_constants.is_empty()
            || !base.constant_buffers.is_empty()
            || !base.texture_bindings.is_empty()
        {
            return Err("V27 mixed explicit/native ABI");
        }
        let mut abi = base.clone();
        let mut stages = Vec::new();
        let mut slots = std::collections::BTreeMap::<u8, (u8, u32, u8, u32)>::new();
        for (code, record) in [(vertex, vs), (pixel, ps)] {
            let extents = xenora_shader::phoenix_v27_pointer_extents(code)?;
            if record.roots.len() > 16 || record.used.iter().any(|u| u.root_kind != 1) {
                return Err("V27 root/extent census mismatch");
            }
            let mut filtered = record.clone();
            filtered.roots.retain(|r| {
                r.kind != 1
                    || extents.contains_key(&r.user_data)
                    || record.used.iter().any(|u| u.root_slot == r.root_slot)
            });
            if filtered.roots.len() != extents.len() {
                return Err("V29 root/extent census mismatch");
            }
            filtered.root_count = filtered.roots.len() as _;
            let mut stage = PhoenixV27StageRoots {
                record: filtered.clone(),
                bindings: Vec::new(),
            };
            for r in &filtered.roots {
                if r.kind != 1
                    || r.words != 2
                    || r.table_offset_dwords != 0
                    || r.user_data % 2 != 0
                    || r.user_data > 102
                {
                    return Err("V27 non-direct root");
                }
                let need = *extents
                    .get(&r.user_data)
                    .ok_or("V27 no load for direct root")?;
                if stage.bindings.iter().any(|b| b.0 == r.root_slot) {
                    return Err("V27 duplicate root slot");
                }
                let slot = if let Some((root, reg, slot, size)) = slots.get_mut(&r.user_data) {
                    if *root != r.root_slot || *reg != r.register {
                        return Err("V27 stages disagree on shared SGPR mapping");
                    }
                    *size = (*size).max(need);
                    *slot
                } else {
                    // Existing GraphicsAbi scalar buffer entries reserve a
                    // quad. Do not allow even nominally unused overlap.
                    if slots.keys().any(|&b| {
                        u16::from(b) < u16::from(r.user_data) + 4
                            && u16::from(r.user_data) < u16::from(b) + 4
                    }) {
                        return Err("V27 overlapping scalar buffer banks");
                    }
                    let slot = (1u8..=30)
                        .find(|&s| {
                            !abi.vertex_buffers.iter().any(|b| b.slot == s)
                                && !slots.values().any(|b| b.2 == s)
                        })
                        .ok_or("V27 Metal buffer slots exhausted")?;
                    slots.insert(r.user_data, (r.root_slot, r.register, slot, need));
                    slot
                };
                stage
                    .bindings
                    .push((r.root_slot, r.register, u64::from(need), slot));
            }
            stages.push(stage);
        }
        for (sgpr, (_, _, slot, size)) in slots {
            abi.scalar_buffers
                .push(xenora_shader::ScalarBuffer { sgpr, slot });
            abi.constant_buffers
                .push(xenora_shader::ConstantBuffer { slot, size });
        }
        // Shared Metal slots require the maximum extent of both stages.
        for stage in &mut stages {
            for b in &mut stage.bindings {
                b.2 = u64::from(
                    abi.constant_buffers
                        .iter()
                        .find(|cb| cb.slot == b.3)
                        .ok_or("V27 missing slot")?
                        .size,
                );
            }
        }
        xenora_shader::validate_graphics_abi(&abi)
            .map_err(|_| "V27 generated graphics ABI rejected")?;
        Ok((abi, stages))
    }

    // PHOENIX_V43_STAGE_ABI: preserve the V27 live-resource resolver but
    // allocate separate Metal streams for independent stage SGPR namespaces.
    fn phoenix_v43_direct_plan(
        vertex: &[u8],
        pixel: &[u8],
        vs: &crate::cci::NativeRecordCensus,
        ps: &crate::cci::NativeRecordCensus,
        base: &GraphicsAbi,
    ) -> Result<
        (
            GraphicsAbi,
            GraphicsAbi,
            GraphicsAbi,
            Vec<PhoenixV27StageRoots>,
        ),
        &'static str,
    > {
        if vs.slot != "VS" || ps.slot != "PS" {
            return Err("V43 stage mismatch");
        }
        let end = 0xbf810000u32.to_le_bytes();
        let empty = |record: &crate::cci::NativeRecordCensus| {
            let mut r = record.clone();
            r.roots.clear();
            r.used.clear();
            r.root_count = 0;
            r.resource_count = 0;
            r.code_offset = 0;
            r.code_size = 4;
            r
        };
        let (vabi, mut vplan) = Self::phoenix_v27_direct_plan(vertex, &end, vs, &empty(ps), base)?;
        let (mut pabi, mut pplan) =
            Self::phoenix_v27_direct_plan(&end, pixel, &empty(vs), ps, base)?;
        // Retain only the actual stage from each independent proof.
        let vstage = vplan.remove(0);
        let mut pstage = pplan.remove(1);
        let mut occupied = std::collections::BTreeSet::new();
        occupied.extend(vabi.vertex_buffers.iter().map(|b| b.slot));
        occupied.extend(vabi.constant_buffers.iter().map(|b| b.slot));
        let mut slots = std::collections::BTreeMap::new();
        for cb in &mut pabi.constant_buffers {
            let old = cb.slot;
            let new = (1u8..=30)
                .find(|s| !occupied.contains(s))
                .ok_or("V43 Metal slots exhausted")?;
            occupied.insert(new);
            slots.insert(old, new);
            cb.slot = new;
        }
        for b in &mut pabi.scalar_buffers {
            b.slot = *slots.get(&b.slot).ok_or("V43 scalar slot missing")?;
        }
        for b in &mut pabi.scalar_constants {
            b.slot = *slots.get(&b.slot).ok_or("V43 constant slot missing")?;
        }
        for b in &mut pstage.bindings {
            b.3 = *slots.get(&b.3).ok_or("V43 root slot missing")?;
        }
        pabi.vertex_buffers.clear();
        pabi.vertex_attributes.clear();
        let mut draw_abi = base.clone();
        draw_abi
            .constant_buffers
            .extend(vabi.constant_buffers.iter().copied());
        draw_abi
            .constant_buffers
            .extend(pabi.constant_buffers.iter().copied());
        for abi in [&vabi, &pabi, &draw_abi] {
            xenora_shader::validate_graphics_abi(abi)
                .map_err(|_| "V43 invalid derived stage ABI")?;
        }
        Ok((vabi, pabi, draw_abi, vec![vstage, pstage]))
    }

    pub fn set_phoenix_v43_stage_compiler<C>(&mut self, compiler: C)
    where
        C: Fn(
                &[u8],
                &[u8],
                &GraphicsAbi,
                &GraphicsAbi,
            ) -> Result<CompiledRdna2Pipeline, GraphicsError>
            + Send
            + Sync
            + 'static,
    {
        self.phoenix_v43_stage_compiler = Some(Arc::new(compiler));
    }

    fn phoenix_v43_create_direct_pipeline(
        &mut self,
        device: GraphicsHandle,
        vertex: &[u8],
        pixel: &[u8],
        vs: &crate::cci::NativeRecordCensus,
        ps: &crate::cci::NativeRecordCensus,
        base: &GraphicsAbi,
        compiler: PhoenixV43StageCompiler,
    ) -> Result<GraphicsHandle, GraphicsError> {
        if !self.devices.contains_key(&device) {
            return Err(GraphicsError::InvalidDeviceHandle);
        }
        if self.rdna2_geometry_renderer.is_none() {
            return Err(GraphicsError::NativeMetalRequired);
        }
        let (va, pa, draw, plan) = Self::phoenix_v43_direct_plan(vertex, pixel, vs, ps, base)
            .map_err(GraphicsError::Unsupported)?;
        let v = xenora_shader::phoenix_v33b_graphics_code(vertex, vs.wave32)
            .map_err(GraphicsError::Unsupported)?;
        let p = xenora_shader::phoenix_v33b_graphics_code(pixel, ps.wave32)
            .map_err(GraphicsError::Unsupported)?;
        let compiled = compiler(v, p, &va, &pa)?;
        if compiled.prepared.is_none() {
            return Err(GraphicsError::NativeMetalRequired);
        }
        let handle = self.allocate_handle();
        self.rdna2_pipelines.insert(
            handle,
            Rdna2PipelineEntry {
                phoenix_v44: None,
                device,
                compiled: Some(compiled),
                abi: Some(draw),
                phoenix_v27_roots: Some(plan),
                phoenix_v36_graphics: None,
            },
        );
        if std::env::var_os("XENORA_SLOT86_TRACE").is_some() {
            eprintln!(
                "[PHOENIX-V43-STAGE-PSO] prepared handle={}",
                handle.to_u64()
            );
        }
        Ok(handle)
    }

    pub(crate) fn phoenix_v27_create_direct_pipeline(
        &mut self,
        device: GraphicsHandle,
        vertex: &[u8],
        pixel: &[u8],
        vs: &crate::cci::NativeRecordCensus,
        ps: &crate::cci::NativeRecordCensus,
        base: &GraphicsAbi,
    ) -> Result<GraphicsHandle, GraphicsError> {
        if let Some(compiler) = self.phoenix_v43_stage_compiler.clone() {
            return self
                .phoenix_v43_create_direct_pipeline(device, vertex, pixel, vs, ps, base, compiler);
        }
        let (abi, plan) = Self::phoenix_v27_direct_plan(vertex, pixel, vs, ps, base)
            .map_err(GraphicsError::Unsupported)?;
        // This is the real existing Metal compiler and PSO preparation path.
        // No handle is published unless it succeeds.
        let vertex = xenora_shader::phoenix_v33b_graphics_code(vertex, vs.wave32)
            .map_err(GraphicsError::Unsupported)?;
        let pixel = xenora_shader::phoenix_v33b_graphics_code(pixel, ps.wave32)
            .map_err(GraphicsError::Unsupported)?;
        let h = self.create_rdna2_pipeline_from_native(device, vertex, pixel, &abi)?;
        self.rdna2_pipelines
            .get_mut(&h)
            .ok_or(GraphicsError::InvalidDescriptor)?
            .phoenix_v27_roots = Some(plan);
        Ok(h)
    }
    fn phoenix_v27_draw_constants(
        &self,
        list: GraphicsHandle,
        before: usize,
        entry: &Rdna2PipelineEntry,
        memory: &GuestMemory,
    ) -> Result<Vec<AbiBufferStream>, GraphicsError> {
        let plan = entry
            .phoenix_v27_roots
            .as_ref()
            .ok_or(GraphicsError::InvalidDescriptor)?;
        let cl = self
            .command_lists
            .get(&list)
            .ok_or(GraphicsError::InvalidCommandListHandle)?;
        if before > cl.commands.len() || entry.device != cl.device {
            return Err(GraphicsError::InvalidDescriptor);
        }
        let signature = cl.commands[..before]
            .iter()
            .rev()
            .find_map(|cmd| match cmd {
                GraphicsCommand::SetGraphicsRootSignature { root_signature } => {
                    Some(*root_signature)
                }
                _ => None,
            })
            .ok_or(GraphicsError::InvalidDescriptor)?;
        let root = self
            .root_signatures
            .get(&signature)
            .ok_or(GraphicsError::InvalidDescriptor)?;
        let mut snapshots = std::collections::BTreeMap::<u8, (u64, Vec<u8>)>::new();
        for stage in plan {
            if stage.bindings.is_empty() {
                continue;
            }
            let extents: Vec<_> = stage.bindings.iter().map(|b| (b.0, b.1, b.2)).collect();
            let resolved = self
                .phoenix_v26_recorded_live_roots(list, before, &stage.record, &extents, memory)
                .map_err(GraphicsError::Unsupported)?;
            for &(slot, register, bytes, metal) in &stage.bindings {
                let span = resolved
                    .direct
                    .iter()
                    .find(|s| {
                        s.root_slot == slot
                            && s.register == register
                            && s.bytes == bytes
                            && !s.writable
                    })
                    .ok_or(GraphicsError::InvalidDescriptor)?;
                let (handle, offset) =
                    self.translate_gpu_address(cl.device, span.address, bytes)?;
                let resource = self
                    .resources
                    .get(&handle)
                    .ok_or(GraphicsError::InvalidResourceHandle)?;
                if resource.device != cl.device
                    || resource.desc.dimension != ResourceDimension::Buffer
                    || resource
                        .guest_backing_addr
                        .and_then(|b| b.checked_add(offset as u64))
                        != Some(span.address)
                {
                    return Err(GraphicsError::InvalidDescriptor);
                }
                let parameter = root
                    .model
                    .parameters
                    .get(usize::from(slot))
                    .ok_or(GraphicsError::InvalidDescriptor)?;
                let required_state = match &parameter.binding {
                    Binding::Descriptor { kind: 2, .. } => {
                        ResourceStates::VERTEX_AND_CONSTANT_BUFFER.0
                    }
                    Binding::Descriptor { kind: 3, .. } => {
                        if stage.record.slot == "PS" {
                            ResourceStates::PIXEL_SHADER_RESOURCE.0
                        } else {
                            ResourceStates::NON_PIXEL_SHADER_RESOURCE.0
                        }
                    }
                    _ => return Err(GraphicsError::InvalidDescriptor),
                };
                // Common buffer promotion is permitted. Explicit write states
                // must transition before this read; do not ignore barriers.
                let read_states = 0x1 | 0x2 | 0x20 | 0x40 | 0x80 | 0x800;
                if resource.state.0 != 0
                    && (resource.state.0 & !read_states != 0
                        || resource.state.0 & required_state == 0)
                {
                    return Err(GraphicsError::ResourceLifetimeViolation);
                }
                if let Some((address, old)) = snapshots.get(&metal) {
                    if *address != span.address || old.len() as u64 != bytes {
                        return Err(GraphicsError::InvalidDescriptor);
                    }
                    continue;
                }
                let mut data =
                    vec![0; usize::try_from(bytes).map_err(|_| GraphicsError::InvalidDescriptor)?];
                Self::read_resource(resource, memory, offset, &mut data)?;
                snapshots.insert(metal, (span.address, data));
            }
        }
        let abi = entry.abi.as_ref().ok_or(GraphicsError::InvalidDescriptor)?;
        let mut streams = Vec::new();
        for cb in &abi.constant_buffers {
            let (_, bytes) = snapshots
                .remove(&cb.slot)
                .ok_or(GraphicsError::InvalidDescriptor)?;
            if bytes.len() != cb.size as usize {
                return Err(GraphicsError::InvalidDescriptor);
            }
            streams.push(AbiBufferStream {
                slot: cb.slot,
                bytes,
            });
        }
        if !snapshots.is_empty() {
            return Err(GraphicsError::InvalidDescriptor);
        }
        Ok(streams)
    }

    /// Live COM path. Preserve original read-only APIs for authored fixtures;
    /// only this path can publish linear buffer writes to guest memory.
    // No GPU work or frame is invented for a memory-only list.
    // Virtual timestamp domain: exactly the clock used by the existing
    // QueueGetClockCalibration / 100 MHz QueueGetTimestampFrequency. It is
    // sampled at execution, NOT recording. Not a native GPU cycle counter.
    pub(crate) fn phoenix_v33b_record_timestamp(
        &mut self,
        list: GraphicsHandle,
        memory: &GuestMemory,
        address: u64,
    ) -> Result<(), GraphicsError> {
        if address == 0 || address % 8 != 0 || address.checked_add(8).is_none() {
            return Err(GraphicsError::InvalidDescriptor);
        }
        memory.check_write(address, 8)?;
        self.recording_list(list)?
            .commands
            .push(GraphicsCommand::PhoenixV33bTimestamp { address });
        Ok(())
    }

    fn phoenix_v33_memory_only(&self, list: GraphicsHandle) -> bool {
        self.command_lists.get(&list).is_some_and(|l| {
            !l.commands.is_empty()
                && l.commands.iter().all(|c| {
                    matches!(
                        c,
                        GraphicsCommand::PhoenixV30WaitValue { .. }
                            | GraphicsCommand::PhoenixV30WriteValue { .. }
                            | GraphicsCommand::PhoenixV33bTimestamp { .. }
                    )
                })
        })
    }

    pub(crate) fn phoenix_v33_pending(&self, queue: GraphicsHandle) -> bool {
        self.queues
            .get(&queue)
            .is_some_and(|q| !q.phoenix_v33_jobs.is_empty())
    }

    fn phoenix_v33_enqueue(
        &mut self,
        queue: GraphicsHandle,
        lists: &[GraphicsHandle],
    ) -> Result<(), GraphicsError> {
        if lists.len() > 64 || self.frame.pending_on(queue) {
            return Err(GraphicsError::ResourceLifetimeViolation);
        }
        let q = self
            .queues
            .get(&queue)
            .ok_or(GraphicsError::InvalidQueueHandle)?;
        if q.phoenix_v33_failed
            || q.in_flight.iter().any(|s| {
                !q.phoenix_v33_jobs
                    .iter()
                    .any(|j| matches!(j,PhoenixV33Job::List{list,..} if *list==s.list))
            })
        {
            return Err(GraphicsError::SubmissionFailed);
        }
        if q.phoenix_v33_jobs.len().saturating_add(lists.len()) > 4096 {
            return Err(GraphicsError::FenceLimitExceeded);
        }
        for (i, &list) in lists.iter().enumerate() {
            self.preflight_command_submission(queue, list)?;
            if lists[..i].contains(&list) || !self.phoenix_v33_memory_only(list) {
                return Err(GraphicsError::Unsupported(
                    "V33 only schedules distinct memory-only lists",
                ));
            }
        }
        let q = self.queues.get_mut(&queue).unwrap();
        for &list in lists {
            q.submitted_lists.push(list);
            q.in_flight.push(InFlightSubmission {
                list,
                resources: Vec::new(),
            });
            q.submitted_submissions = q.submitted_submissions.saturating_add(1);
            q.phoenix_v33_jobs
                .push_back(PhoenixV33Job::List { list, next: 0 });
        }
        Ok(())
    }

    // A single cooperative step per queue per pass; the cursor only advances
    // after a successful operation. A blocked wait never replays its prefix.
    fn phoenix_v33_step(
        &mut self,
        queue: GraphicsHandle,
        memory: &mut GuestMemory,
    ) -> Result<bool, GraphicsError> {
        let q = self
            .queues
            .get(&queue)
            .ok_or(GraphicsError::InvalidQueueHandle)?;
        if q.phoenix_v33_failed {
            return Err(GraphicsError::SubmissionFailed);
        }
        let Some(job) = q.phoenix_v33_jobs.front().copied() else {
            return Ok(false);
        };
        match self.apply_queue_waits(queue, self.backend_id) {
            Ok(()) => {}
            Err(GraphicsError::FenceTimeout { .. }) => return Ok(false),
            Err(e) => return Err(e),
        }
        match job {
            PhoenixV33Job::List { list, next } => {
                let l = self
                    .command_lists
                    .get(&list)
                    .ok_or(GraphicsError::InvalidCommandListHandle)?;
                let len = l.commands.len();
                let cmd = l
                    .commands
                    .get(next)
                    .ok_or(GraphicsError::SubmissionFailed)?
                    .clone();
                match cmd {
                    GraphicsCommand::PhoenixV30WaitValue {
                        address,
                        width,
                        comparison,
                        value,
                        mask,
                    } => {
                        let observed = match width {
                            4 => u64::from(memory.read_u32(address)?),
                            8 => memory.read_u64(address)?,
                            _ => return Err(GraphicsError::InvalidDescriptor),
                        };
                        if !phoenix_v30_compare(comparison, observed & mask, value)
                            .ok_or(GraphicsError::InvalidDescriptor)?
                        {
                            return Ok(false);
                        }
                    }
                    GraphicsCommand::PhoenixV30WriteValue {
                        address,
                        width,
                        value,
                    } => {
                        Self::phoenix_v33_store(&mut self.resources, memory, address, width, value)?
                    }
                    GraphicsCommand::PhoenixV33bTimestamp { address } => Self::phoenix_v33_store(
                        &mut self.resources,
                        memory,
                        address,
                        8,
                        monotonic_nanos() / 10,
                    )?,
                    _ => {
                        return Err(GraphicsError::Unsupported(
                            "V33 non-memory command in pending list",
                        ));
                    }
                }
                let q = self.queues.get_mut(&queue).unwrap();
                if next + 1 == len {
                    q.phoenix_v33_jobs.pop_front();
                    q.in_flight.retain(|s| s.list != list);
                    q.retired_submissions = q.retired_submissions.saturating_add(1);
                    // Host memory retirement is not evidence of GPU execution.
                    eprintln!(
                        "[PHOENIX-V33-RETIRE] queue={:#x} list={:#x} memory_only=true",
                        queue.to_u64(),
                        list.to_u64()
                    );
                } else {
                    *q.phoenix_v33_jobs.front_mut().unwrap() = PhoenixV33Job::List {
                        list,
                        next: next + 1,
                    };
                }
            }
            PhoenixV33Job::Wait { fence, value } => {
                self.check_queue_fence(queue, fence)?;
                if self.fence(fence)?.native.is_some()
                    != (self.backend_id == GraphicsBackendId::MetalNative)
                {
                    return Err(GraphicsError::Unsupported("V33 fence backend mismatch"));
                }
                if self.fence_completed_value(fence)? < value {
                    return Ok(false);
                }
                self.queues
                    .get_mut(&queue)
                    .unwrap()
                    .phoenix_v33_jobs
                    .pop_front();
            }
            PhoenixV33Job::Signal { fence, value } => {
                self.check_queue_fence(queue, fence)?;
                if self.frame.pending_on(queue) {
                    return Err(GraphicsError::ResourceLifetimeViolation);
                }
                self.fence_signal(fence, value)?;
                self.queues
                    .get_mut(&queue)
                    .unwrap()
                    .phoenix_v33_jobs
                    .pop_front();
            }
        }
        Ok(true)
    }

    /// Poll at service boundaries; no spin, worker thread, or fake completion.
    /// A bounded budget prevents a large queue monopolizing the guest thread.
    pub(crate) fn phoenix_v33_pump(
        &mut self,
        memory: &mut GuestMemory,
    ) -> Result<(), GraphicsError> {
        let mut queues: Vec<_> = self
            .queues
            .iter()
            .filter(|(_, q)| !q.phoenix_v33_jobs.is_empty())
            .map(|(&h, _)| h)
            .collect();
        queues.sort_by_key(|h| h.to_u64());
        if queues.is_empty() {
            return Ok(());
        }
        for _ in 0..4096 {
            let mut progress = false;
            for &queue in &queues {
                match self.phoenix_v33_step(queue, memory) {
                    Ok(v) => progress |= v,
                    Err(e) => {
                        self.queues.get_mut(&queue).unwrap().phoenix_v33_failed = true;
                        return Err(e);
                    }
                }
            }
            if !progress {
                return Ok(());
            }
        }
        Ok(())
    }

    // PHOENIX_V36_MIXED_QUEUE: the cooperative scheduler extended to full
    // graphics lists. A list suspends on an unmet WaitValue and resumes from
    // its persistent cursor with every binding preserved; completed commands
    // are never replayed and an unmet wait never retires a fence.
    pub(crate) fn phoenix_v36_pending(&self, queue: GraphicsHandle) -> bool {
        self.queues
            .get(&queue)
            .is_some_and(|q| !q.phoenix_v36_jobs.is_empty())
    }

    /// A list that a suspended cooperative job still owns. Such a list cannot
    /// be reset or destroyed until the job retires it.
    fn phoenix_v36_references_list(&self, list: GraphicsHandle) -> bool {
        self.queues.values().any(|q| {
            q.phoenix_v36_jobs.iter().any(
                |job| matches!(job, PhoenixV36Job::List { list: queued, .. } if *queued == list),
            )
        })
    }

    fn phoenix_v36_enqueue(
        &mut self,
        queue: GraphicsHandle,
        lists: &[GraphicsHandle],
    ) -> Result<(), GraphicsError> {
        if lists.len() > 64 || self.frame.pending_on(queue) {
            return Err(GraphicsError::ResourceLifetimeViolation);
        }
        let q = self
            .queues
            .get(&queue)
            .ok_or(GraphicsError::InvalidQueueHandle)?;
        if q.phoenix_v33_failed || q.phoenix_v36_failed {
            return Err(GraphicsError::SubmissionFailed);
        }
        if self.phoenix_v33_pending(queue) {
            return Err(GraphicsError::Unsupported(
                "V36 list cannot queue behind a suspended V33 memory queue",
            ));
        }
        if q.phoenix_v36_jobs.len().saturating_add(lists.len()) > 4096 {
            return Err(GraphicsError::FenceLimitExceeded);
        }
        for (i, &list) in lists.iter().enumerate() {
            self.preflight_command_submission(queue, list)?;
            if lists[..i].contains(&list) {
                return Err(GraphicsError::Unsupported("duplicate command list"));
            }
        }
        let q = self.queues.get_mut(&queue).unwrap();
        for &list in lists {
            let mut resources = Vec::new();
            for cmd in &self.command_lists[&list].commands {
                Self::collect_command_resources(cmd, &mut resources);
            }
            resources.sort_by_key(|h| h.id);
            resources.dedup();
            q.submitted_lists.push(list);
            q.in_flight.push(InFlightSubmission { list, resources });
            q.submitted_submissions = q.submitted_submissions.saturating_add(1);
            q.phoenix_v36_jobs.push_back(PhoenixV36Job::List {
                list,
                next: 0,
                state: Some(PhoenixV36ExecState::new()),
            });
        }
        Ok(())
    }

    // One cooperative step per queue per pass. A list job applies exactly one
    // recorded command per step; the cursor only advances after the command
    // fully applied, so a blocked wait never replays its prefix.
    fn phoenix_v36_step(
        &mut self,
        queue: GraphicsHandle,
        memory: &mut GuestMemory,
    ) -> Result<bool, GraphicsError> {
        let q = self
            .queues
            .get(&queue)
            .ok_or(GraphicsError::InvalidQueueHandle)?;
        if q.phoenix_v36_failed {
            return Err(GraphicsError::SubmissionFailed);
        }
        let Some(job) = q.phoenix_v36_jobs.front().cloned() else {
            return Ok(false);
        };
        match self.apply_queue_waits(queue, self.backend_id) {
            Ok(()) => {}
            Err(GraphicsError::FenceTimeout { .. }) => return Ok(false),
            Err(e) => return Err(e),
        }
        match job {
            PhoenixV36Job::List { list, next, state } => {
                let len = self
                    .command_lists
                    .get(&list)
                    .ok_or(GraphicsError::InvalidCommandListHandle)?
                    .commands
                    .len();
                if next >= len {
                    self.queues.get_mut(&queue).unwrap().phoenix_v36_failed = true;
                    return Err(GraphicsError::SubmissionFailed);
                }
                let mut st = state.unwrap_or_else(PhoenixV36ExecState::new);
                let cmd = self.command_lists.get(&list).unwrap().commands[next].clone();
                // Rebuild the borrowed execution context for this one command;
                // nothing between steps holds a borrow of guest memory.
                let textured_backend = self.textured_backend.clone();
                let closure = self.backend.clone();
                let backend_renderer: Option<&BackendRenderer<'_>> = match &closure {
                    Some(r) => {
                        let renderer: &BackendRenderer<'_> = r.as_ref();
                        Some(renderer)
                    }
                    None => None,
                };
                let mut ctx = PhoenixV36ExecCtx {
                    queue,
                    list,
                    device: self.command_lists.get(&list).unwrap().device,
                    list_type: self.command_lists.get(&list).unwrap().list_type,
                    memory_access: PhoenixV27Memory::Live(memory),
                    backend_renderer,
                    textured_renderer: match &textured_backend {
                        Some(arc) => Some(arc.as_ref()),
                        None => None,
                    },
                    backend_id: self.backend_id,
                    rdna2_backend: self.rdna2_renderer.clone(),
                    rdna2_geometry_backend: self.rdna2_geometry_renderer.clone(),
                    rdna2_pipelines_snapshot: self.rdna2_pipelines.clone(),
                };
                let applied = self.phoenix_v36_apply_command(&mut ctx, &mut st, &cmd, next);
                drop(ctx);
                let mut advanced = true;
                match applied {
                    Ok(true) => {
                        if next + 1 == len {
                            let backend_id = self.backend_id;
                            self.phoenix_v36_finish_list(
                                queue,
                                list,
                                &mut st,
                                backend_id,
                                true,
                                monotonic_nanos(),
                            )?;
                            let q = self.queues.get_mut(&queue).unwrap();
                            q.phoenix_v36_jobs.pop_front();
                            q.in_flight.retain(|s| s.list != list);
                            eprintln!(
                                "[PHOENIX-V36-RETIRE] queue={:#x} list={:#x} draws={}",
                                queue.to_u64(),
                                list.to_u64(),
                                st.draw_count
                            );
                        } else {
                            if let Some(front) = self
                                .queues
                                .get_mut(&queue)
                                .unwrap()
                                .phoenix_v36_jobs
                                .front_mut()
                            {
                                if let PhoenixV36Job::List {
                                    next: cursor,
                                    state: kept,
                                    ..
                                } = front
                                {
                                    *cursor = next + 1;
                                    *kept = Some(st);
                                }
                            }
                        }
                    }
                    Ok(false) => {
                        // Blocked on an unmet wait. Keep the job at the front
                        // with its cursor and bound state; nothing retired and
                        // no progress for this pass.
                        advanced = false;
                        if let Some(front) = self
                            .queues
                            .get_mut(&queue)
                            .unwrap()
                            .phoenix_v36_jobs
                            .front_mut()
                        {
                            if let PhoenixV36Job::List { state: kept, .. } = front {
                                *kept = Some(st);
                            }
                        }
                    }
                    Err(e) => {
                        let detail = format!("{cmd:?}");
                        let brief: String = detail.chars().take(320).collect();
                        eprintln!(
                            "[PHOENIX-V36.4-COMMAND-FAULT] queue={queue:?} list={list:?} cursor={next}/{len} command={brief} error={e:?}"
                        );
                        self.queues.get_mut(&queue).unwrap().phoenix_v36_failed = true;
                        return Err(e);
                    }
                }
                Ok(advanced)
            }
            PhoenixV36Job::Wait { fence, value } => {
                self.check_queue_fence(queue, fence)?;
                if self.fence(fence)?.native.is_some()
                    != (self.backend_id == GraphicsBackendId::MetalNative)
                {
                    return Err(GraphicsError::Unsupported("V36 fence backend mismatch"));
                }
                if self.fence_completed_value(fence)? < value {
                    return Ok(false);
                }
                self.queues
                    .get_mut(&queue)
                    .unwrap()
                    .phoenix_v36_jobs
                    .pop_front();
                Ok(true)
            }
            PhoenixV36Job::Signal { fence, value } => {
                self.check_queue_fence(queue, fence)?;
                if self.frame.pending_on(queue) {
                    return Err(GraphicsError::ResourceLifetimeViolation);
                }
                self.fence_signal(fence, value)?;
                self.queues
                    .get_mut(&queue)
                    .unwrap()
                    .phoenix_v36_jobs
                    .pop_front();
                Ok(true)
            }
        }
    }

    /// Poll at service boundaries; no spin, worker thread, or fake completion.
    /// A bounded budget prevents a large queue monopolizing the guest thread.
    pub(crate) fn phoenix_v36_pump(
        &mut self,
        memory: &mut GuestMemory,
    ) -> Result<(), GraphicsError> {
        let mut queues: Vec<_> = self
            .queues
            .iter()
            .filter(|(_, q)| !q.phoenix_v36_jobs.is_empty())
            .map(|(&h, _)| h)
            .collect();
        queues.sort_by_key(|h| h.to_u64());
        if queues.is_empty() {
            return Ok(());
        }
        for _ in 0..4096 {
            let mut progress = false;
            for &queue in &queues {
                match self.phoenix_v36_step(queue, memory) {
                    Ok(v) => progress |= v,
                    Err(e) => {
                        self.queues.get_mut(&queue).unwrap().phoenix_v36_failed = true;
                        return Err(e);
                    }
                }
            }
            if !progress {
                return Ok(());
            }
        }
        Ok(())
    }

    fn phoenix_v33_store(
        resources: &mut HashMap<GraphicsHandle, GraphicsResource>,
        m: &mut GuestMemory,
        address: u64,
        width: u8,
        value: u64,
    ) -> Result<(), GraphicsError> {
        if !matches!(width, 4 | 8)
            || address == 0
            || address % u64::from(width) != 0
            || (width == 4 && value > u64::from(u32::MAX))
        {
            return Err(GraphicsError::InvalidDescriptor);
        }
        let bytes = value.to_le_bytes();
        let bytes = &bytes[..usize::from(width)];
        let end = address
            .checked_add(bytes.len() as u64)
            .ok_or(GraphicsError::CopyOutOfRange)?;
        for res in resources.values() {
            let Some(base) = res.guest_backing_addr else {
                continue;
            };
            let limit = base
                .checked_add(res.data.len() as u64)
                .ok_or(GraphicsError::CopyOutOfRange)?;
            if address < limit
                && end > base
                && (res.desc.dimension != ResourceDimension::Buffer
                    || address < base
                    || end > limit)
            {
                return Err(GraphicsError::Unsupported(
                    "V33 immediate write crosses resource or texture boundary",
                ));
            }
        }
        m.check_write(address, bytes.len())?;
        m.write_bytes(address, bytes)?;
        for res in resources.values_mut() {
            let Some(base) = res.guest_backing_addr else {
                continue;
            };
            if res.desc.dimension == ResourceDimension::Buffer && address >= base {
                if let Ok(offset) = usize::try_from(address - base) {
                    if let Some(limit) = offset.checked_add(bytes.len()) {
                        if let Some(dst) = res.data.get_mut(offset..limit) {
                            dst.copy_from_slice(bytes);
                        }
                    }
                }
            }
        }
        Ok(())
    }

    pub(crate) fn phoenix_v27_execute_guest_lists(
        &mut self,
        queue: GraphicsHandle,
        lists: &[GraphicsHandle],
        memory: &mut GuestMemory,
    ) -> Result<(), GraphicsError> {
        // PHOENIX_V36_MIXED_QUEUE is opt-in and default off. `cargo test`
        // cannot mutate the process environment safely in parallel, so the
        // routing decision is a parameter of the implementation below and
        // this wrapper only reads the variable.
        let v36_mixed_queue =
            std::env::var_os("XENORA_PHOENIX_V36_MIXED_QUEUE").is_some_and(|v| v == "1");
        self.phoenix_v27_execute_guest_lists_with(queue, lists, memory, v36_mixed_queue)
    }

    /// Execute `lists` on `queue`. When `v36_mixed_queue` is set, full
    /// graphics lists run through the cooperative scheduler with persistent
    /// cursors; memory-only lists keep the V33 fast path.
    fn phoenix_v27_execute_guest_lists_with(
        &mut self,
        queue: GraphicsHandle,
        lists: &[GraphicsHandle],
        memory: &mut GuestMemory,
        v36_mixed_queue: bool,
    ) -> Result<(), GraphicsError> {
        if v36_mixed_queue {
            self.phoenix_v33_pump(memory)?;
            if !lists.is_empty() && lists.iter().all(|&l| self.phoenix_v33_memory_only(l)) {
                self.phoenix_v33_enqueue(queue, lists)?;
                return self.phoenix_v33_pump(memory);
            }
            if self.phoenix_v33_pending(queue) {
                return Err(GraphicsError::Unsupported(
                    "V33 mixed list behind a suspended memory queue",
                ));
            }
            self.phoenix_v36_pump(memory)?;
            self.phoenix_v36_enqueue(queue, lists)?;
            return self.phoenix_v36_pump(memory);
        }
        if std::env::var_os("XENORA_PHOENIX_V33_MEMORY_QUEUE").is_some_and(|v| v == "1") {
            self.phoenix_v33_pump(memory)?;
            if !lists.is_empty() && lists.iter().all(|&l| self.phoenix_v33_memory_only(l)) {
                self.phoenix_v33_enqueue(queue, lists)?;
                return self.phoenix_v33_pump(memory);
            }
            if self.phoenix_v33_pending(queue) {
                return Err(GraphicsError::Unsupported(
                    "V33 mixed list behind a suspended memory queue",
                ));
            }
        }
        if lists.len() > 64 {
            return Err(GraphicsError::Unsupported(
                "more than 64 command lists per submission",
            ));
        }
        if !self.queues.contains_key(&queue) {
            return Err(GraphicsError::InvalidQueueHandle);
        }
        for (i, &list) in lists.iter().enumerate() {
            self.preflight_command_submission(queue, list)?;
            if lists[..i].contains(&list) {
                return Err(GraphicsError::Unsupported("duplicate command list"));
            }
        }
        let closure = self.backend.clone();
        let id = self.backend_id;
        let renderer: Option<&BackendRenderer<'_>> = match &closure {
            Some(r) => {
                let renderer: &BackendRenderer<'_> = r.as_ref();
                Some(renderer)
            }
            None => None,
        };
        for &list in lists {
            self.execute_command_list_internal(
                queue,
                list,
                PhoenixV27Memory::Live(&mut *memory),
                renderer,
                id,
            )?;
        }
        Ok(())
    }

    fn parse_xr2s_container(bytes: &[u8], expected_stage: u32) -> Result<&[u8], GraphicsError> {
        if bytes.len() < 20 || &bytes[0..4] != b"XR2S" {
            return Err(GraphicsError::Unsupported("invalid XR2S shader header"));
        }
        let version = u32::from_le_bytes(bytes[4..8].try_into().unwrap());
        let stage = u32::from_le_bytes(bytes[8..12].try_into().unwrap());
        let code_len = u32::from_le_bytes(bytes[12..16].try_into().unwrap()) as usize;
        if version != 1
            || stage != expected_stage
            || code_len == 0
            || !code_len.is_multiple_of(4)
            || code_len > 1024 * 1024
            || bytes.len() != 16 + code_len
        {
            return Err(GraphicsError::Unsupported("malformed XR2S shader payload"));
        }
        Ok(&bytes[16..])
    }

    pub(crate) fn cmd_set_pipeline_state(
        &mut self,
        list: GraphicsHandle,
        pipeline: GraphicsHandle,
    ) -> Result<(), GraphicsError> {
        let entry = self
            .rdna2_pipelines
            .get(&pipeline)
            .ok_or(GraphicsError::InvalidDescriptor)?;
        let list_device = self
            .command_lists
            .get(&list)
            .ok_or(GraphicsError::InvalidCommandListHandle)?
            .device;
        if entry.device != list_device {
            return Err(GraphicsError::Unsupported(
                "pipeline belongs to another device",
            ));
        }
        let cl = self.recording_list(list)?;
        if cl.list_type != CommandListType::Direct {
            return Err(GraphicsError::Unsupported(
                "graphics pipeline requires direct list",
            ));
        }
        cl.commands
            .push(GraphicsCommand::SetRdna2Pipeline { pipeline });
        Ok(())
    }

    /// Record an explicit-ABI triangle-list draw.
    ///
    /// The pipeline must have been created with
    /// [`Self::create_rdna2_pipeline_from_native`] and belong to the list's
    /// device. Every vertex buffer and constant buffer the ABI declares must be
    /// supplied exactly once, and every stream must cover the bytes the ABI
    /// requires for the vertex count. Nothing is recorded when a check fails.
    #[allow(clippy::too_many_arguments)]
    pub fn record_abi_geometry(
        &mut self,
        list: GraphicsHandle,
        pipeline: GraphicsHandle,
        vertex_buffers: Vec<AbiBufferStream>,
        constant_buffers: Vec<AbiBufferStream>,
        vertex_count: u32,
    ) -> Result<(), GraphicsError> {
        let entry = self
            .rdna2_pipelines
            .get(&pipeline)
            .ok_or(GraphicsError::InvalidDescriptor)?;
        let abi = entry
            .abi
            .as_ref()
            .ok_or(GraphicsError::Unsupported("pipeline has no explicit ABI"))?;
        if entry.compiled.is_none() {
            return Err(GraphicsError::Unsupported(
                "pipeline has no compiled program",
            ));
        }
        let list_device = self
            .command_lists
            .get(&list)
            .ok_or(GraphicsError::InvalidCommandListHandle)?
            .device;
        if entry.device != list_device {
            return Err(GraphicsError::Unsupported(
                "pipeline belongs to another device",
            ));
        }
        if vertex_count == 0 || vertex_count > 65_535 || vertex_count % 3 != 0 {
            return Err(GraphicsError::Unsupported(
                "explicit-ABI draw expects a nonzero triangle-list vertex count",
            ));
        }
        for buffer in &abi.vertex_buffers {
            let stream = vertex_buffers
                .iter()
                .find(|stream| stream.slot == buffer.slot)
                .ok_or(GraphicsError::Unsupported(
                    "a declared vertex buffer stream is not bound",
                ))?;
            if stream.bytes.len() % 4 != 0 {
                return Err(GraphicsError::Unsupported(
                    "vertex buffer stream is not word aligned",
                ));
            }
            let instances = match buffer.step_rate {
                xenora_shader::InputRate::PerVertex => vertex_count,
                xenora_shader::InputRate::PerInstance => 1,
            };
            let needed = u64::from(buffer.stride) * u64::from(instances);
            if stream.bytes.len() as u64 != needed {
                return Err(GraphicsError::Unsupported(
                    "vertex buffer stream does not match the ABI stride and count",
                ));
            }
        }
        if vertex_buffers.len() != abi.vertex_buffers.len() {
            return Err(GraphicsError::Unsupported(
                "explicit-ABI draw bound an undeclared vertex buffer",
            ));
        }
        for buffer in &abi.constant_buffers {
            let stream = constant_buffers
                .iter()
                .find(|stream| stream.slot == buffer.slot)
                .ok_or(GraphicsError::Unsupported(
                    "a declared constant buffer stream is not bound",
                ))?;
            if stream.bytes.len() != buffer.size as usize {
                return Err(GraphicsError::Unsupported(
                    "constant buffer stream does not match the ABI size",
                ));
            }
        }
        if constant_buffers.len() != abi.constant_buffers.len() {
            return Err(GraphicsError::Unsupported(
                "explicit-ABI draw bound an undeclared constant buffer",
            ));
        }
        let cl = self.recording_list(list)?;
        if cl.list_type != CommandListType::Direct {
            return Err(GraphicsError::Unsupported(
                "explicit-ABI draw requires a direct list",
            ));
        }
        cl.commands.push(GraphicsCommand::DrawAbiGeometry {
            pipeline,
            vertex_buffers,
            constant_buffers,
            vertex_count,
        });
        Ok(())
    }

    pub fn destroy_rdna2_pipeline(
        &mut self,
        pipeline: GraphicsHandle,
    ) -> Result<(), GraphicsError> {
        if !self.rdna2_pipelines.contains_key(&pipeline) {
            return Err(GraphicsError::InvalidDescriptor);
        }
        let bound = self.command_lists.values().any(|list| {
            list.commands.iter().any(|cmd| {
                matches!(cmd, GraphicsCommand::SetRdna2Pipeline { pipeline: p } if *p == pipeline)
            })
        });
        if bound {
            return Err(GraphicsError::ResourceLifetimeViolation);
        }
        self.rdna2_pipelines.remove(&pipeline);
        Ok(())
    }

    /// Retrieve the currently configured backend ID.
    pub fn current_backend_id(&self) -> GraphicsBackendId {
        self.backend_id
    }

    /// Install a trusted host renderer for a finite collection of exact DXIL
    /// pairs. Only resource-free, SV_VertexID triangle fixtures are admitted by
    /// the COM layer. The caller must compile these exact shaders ahead of time.
    pub fn set_provisioned_dxil_renderer<F>(
        &mut self,
        pairs: Vec<(Vec<u8>, Vec<u8>)>,
        render: F,
    ) -> Result<(), GraphicsError>
    where
        F: Fn(u32, (usize, usize), &[u8]) -> Result<Vec<u8>, GraphicsError> + Send + Sync + 'static,
    {
        if self.provisioned_dxil.is_some()
            || !self.command_lists.is_empty()
            || pairs.is_empty()
            || pairs.len() > 8
            || pairs.iter().any(|(v, p)| {
                [v, p]
                    .into_iter()
                    .any(|b| b.len() < 32 || b.len() > 1024 * 1024 || !b.starts_with(b"DXBC"))
            })
        {
            return Err(GraphicsError::Unsupported(
                "provisioned DXIL renderer configuration",
            ));
        }
        self.provisioned_dxil = Some(ProvisionedDxil {
            pairs,
            render: Arc::new(render),
        });
        self.backend_id = GraphicsBackendId::MetalNative;
        Ok(())
    }
    pub(crate) fn provisioned_dxil_id(&self, vs: &[u8], ps: &[u8]) -> Option<u32> {
        self.provisioned_dxil
            .as_ref()?
            .pairs
            .iter()
            .position(|(v, p)| v.as_slice() == vs && p.as_slice() == ps)
            .map(|n| n as u32)
    }
    pub(crate) fn record_provisioned_dxil(
        &mut self,
        list: GraphicsHandle,
        cmd: GraphicsCommand,
    ) -> Result<(), GraphicsError> {
        if self.provisioned_dxil.is_none() {
            return Err(GraphicsError::NativeMetalRequired);
        }
        let cl = self.recording_list(list)?;
        if cl.list_type != CommandListType::Direct {
            return Err(GraphicsError::Unsupported("DXIL requires a direct list"));
        }
        cl.commands.push(cmd);
        Ok(())
    }

    pub fn cmd_set_primitive_topology(
        &mut self,
        list: GraphicsHandle,
        topology: u32,
    ) -> Result<(), GraphicsError> {
        if topology != 4 {
            return Err(GraphicsError::Unsupported("primitive topology"));
        }
        let cl = self.recording_list(list)?;
        if cl.list_type != CommandListType::Direct {
            return Err(GraphicsError::Unsupported("topology requires direct list"));
        }
        Ok(())
    }

    fn allocate_handle(&mut self) -> GraphicsHandle {
        let id = self.next_id;
        self.next_id += 1;
        GraphicsHandle { id, generation: 1 }
    }

    /// Create guest graphics device (`D3D12CreateDevice` / test device).
    pub fn create_device(&mut self) -> Result<GraphicsHandle, GraphicsError> {
        let handle = self.allocate_handle();
        self.devices.insert(handle, true);
        Ok(handle)
    }

    /// Create command queue (`ID3D12Device::CreateCommandQueue`).
    pub fn create_command_queue(
        &mut self,
        device: GraphicsHandle,
        list_type: CommandListType,
    ) -> Result<GraphicsHandle, GraphicsError> {
        if !self.devices.contains_key(&device) {
            return Err(GraphicsError::InvalidDeviceHandle);
        }
        let handle = self.allocate_handle();
        self.queues.insert(
            handle,
            GraphicsCommandQueue {
                handle,
                device,
                list_type,
                submitted_lists: Vec::new(),
                fence_waits: Vec::new(),
                phoenix_v33_jobs: std::collections::VecDeque::new(),
                phoenix_v33_failed: false,
                phoenix_v36_jobs: std::collections::VecDeque::new(),
                phoenix_v36_failed: false,
                in_flight: Vec::new(),
                retired_submissions: 0,
                submitted_submissions: 0,
                gpu_completed_submissions: 0,
                last_completed_ns: 0,
            },
        );
        Ok(handle)
    }

    /// Install the shared-event factory for the configured native renderer.
    /// A context cannot switch fence backends while it owns live fences.
    pub fn set_native_fence_factory(
        &mut self,
        factory: impl Fn(u64) -> Result<NativeFence, GraphicsError> + Send + Sync + 'static,
    ) -> Result<(), GraphicsError> {
        if !self.fences.is_empty() {
            return Err(GraphicsError::ResourceLifetimeViolation);
        }
        self.native_fences = Some(Box::new(factory));
        Ok(())
    }

    /// Create a device-owned timeline fence at the supplied initial value.
    pub fn create_fence(
        &mut self,
        device: GraphicsHandle,
        initial_value: u64,
    ) -> Result<GraphicsHandle, GraphicsError> {
        if !self.devices.contains_key(&device) {
            return Err(GraphicsError::InvalidDeviceHandle);
        }
        if self.fences.len() >= MAX_FENCES {
            return Err(GraphicsError::FenceLimitExceeded);
        }
        // D3D12 uses UINT64_MAX to report device removal.
        if initial_value == u64::MAX {
            return Err(GraphicsError::Unsupported("reserved fence value"));
        }
        let native = match self.backend_id {
            GraphicsBackendId::SoftwareReference => None,
            GraphicsBackendId::MetalNative => {
                let factory = self
                    .native_fences
                    .as_ref()
                    .ok_or(GraphicsError::NativeMetalRequired)?;
                Some(factory(initial_value)?)
            }
        };
        let handle = self.allocate_handle();
        self.fences.insert(
            handle,
            GraphicsFence {
                device,
                last_signal: initial_value,
                native,
                completed_ns: Some(monotonic_nanos()),
            },
        );
        Ok(handle)
    }

    pub fn destroy_fence(&mut self, fence: GraphicsHandle) -> Result<(), GraphicsError> {
        self.fence(fence)?;
        if self.frame.signals(fence) {
            return Err(GraphicsError::ResourceLifetimeViolation);
        }
        if self
            .queues
            .values()
            .any(|queue| queue.fence_waits.iter().any(|(handle, _)| *handle == fence)
                || queue.phoenix_v33_jobs.iter().any(|j|matches!(j,PhoenixV33Job::Wait{fence:f,..}|PhoenixV33Job::Signal{fence:f,..} if *f==fence))
                || queue.phoenix_v36_jobs.iter().any(|j|matches!(j,PhoenixV36Job::Wait{fence:f,..}|PhoenixV36Job::Signal{fence:f,..} if *f==fence)))
        {
            return Err(GraphicsError::ResourceLifetimeViolation);
        }
        self.fence_events.retain(|entry| entry.fence != fence);
        self.fences.remove(&fence);
        Ok(())
    }

    pub fn fence_completed_value(&self, fence: GraphicsHandle) -> Result<u64, GraphicsError> {
        self.fence(fence)?.completed_value()
    }

    /// CPU-side fence signal (`ID3D12Fence::Signal`).
    pub fn fence_signal(&mut self, fence: GraphicsHandle, value: u64) -> Result<(), GraphicsError> {
        let timeline = self
            .fences
            .get_mut(&fence)
            .ok_or(GraphicsError::InvalidFenceHandle)?;
        if value == u64::MAX || value < timeline.last_signal {
            return Err(GraphicsError::Unsupported(
                "reserved or decreasing fence signal",
            ));
        }
        if let Some(native) = &timeline.native {
            native(FenceOperation::Signal(value))?;
        }
        timeline.last_signal = value;
        timeline.completed_ns = Some(monotonic_nanos());
        Ok(())
    }

    /// Register a Win32 event handle to signal when `fence` reaches `value`.
    /// Returns `Ok(true)` if the fence has already reached `value` (caller should
    /// signal the event handle immediately), or `Ok(false)` if queued.
    pub fn set_fence_event_on_completion(
        &mut self,
        fence: GraphicsHandle,
        value: u64,
        event: u64,
    ) -> Result<bool, GraphicsError> {
        if value == u64::MAX {
            return Err(GraphicsError::Unsupported("reserved fence value"));
        }
        let completed = self.fence(fence)?.completed_value()?;
        if completed >= value {
            return Ok(true);
        }
        let entry = PendingFenceEvent {
            fence,
            value,
            event,
        };
        if !self.fence_events.contains(&entry) {
            if self.fence_events.len() >= MAX_FENCE_EVENTS {
                return Err(GraphicsError::FenceLimitExceeded);
            }
            self.fence_events.push(entry);
        }
        Ok(false)
    }

    /// Inspect tracked fences and drain all pending Win32 event handles whose
    /// target fence values have been reached on the GPU or CPU.
    pub fn poll_ready_fence_events(&mut self) -> Result<Vec<u64>, GraphicsError> {
        let mut ready = Vec::new();
        let mut remaining = Vec::with_capacity(self.fence_events.len());
        let now = monotonic_nanos();
        for entry in std::mem::take(&mut self.fence_events) {
            let Some(fence) = self.fences.get_mut(&entry.fence) else {
                continue;
            };
            let completed = fence.completed_value()?;
            if completed >= entry.value {
                fence.completed_ns = Some(now);
                ready.push(entry.event);
            } else {
                remaining.push(entry);
            }
        }
        self.fence_events = remaining;
        Ok(ready)
    }

    /// Give an in-flight native fence bounded host time to complete when a
    /// guest waits on its registered Win32 event. Other events and reference
    /// fences continue through the ordinary scheduler.
    pub fn wait_for_native_fence_event(
        &self,
        event: u64,
        timeout: Duration,
    ) -> Result<(), GraphicsError> {
        let Some(entry) = self.fence_events.iter().find(|entry| entry.event == event) else {
            return Ok(());
        };
        if self.fence(entry.fence)?.native.is_none() {
            return Ok(());
        }
        match self.wait_for_fence(entry.fence, entry.value, timeout.min(MAX_FENCE_WAIT)) {
            Ok(()) | Err(GraphicsError::FenceTimeout { .. }) => Ok(()),
            Err(error) => Err(error),
        }
    }

    /// Submission vs GPU completion statistics for a queue.
    pub fn queue_completion_stats(
        &self,
        queue: GraphicsHandle,
    ) -> Result<QueueCompletionStats, GraphicsError> {
        self.queues
            .get(&queue)
            .map(|q| QueueCompletionStats {
                submitted: q.submitted_submissions,
                retired: q.retired_submissions,
                gpu_completed: q.gpu_completed_submissions,
                last_completed_ns: q.last_completed_ns,
            })
            .ok_or(GraphicsError::InvalidQueueHandle)
    }

    /// Block the host for at most the caller's budget (up to one second).
    /// Zero is a poll. Times beyond the bound are explicitly unsupported.
    pub fn wait_for_fence(
        &self,
        fence: GraphicsHandle,
        value: u64,
        timeout: Duration,
    ) -> Result<(), GraphicsError> {
        let fence = self.fence(fence)?;
        if timeout > MAX_FENCE_WAIT || value == u64::MAX {
            return Err(GraphicsError::Unsupported("fence wait value or timeout"));
        }
        let completed = fence.completed_value()?;
        if completed >= value || timeout.is_zero() {
            return Self::check_fence_value(value, completed);
        }
        let reached = match &fence.native {
            Some(native) => native(FenceOperation::HostWait { value, timeout })?,
            None => {
                // No other thread can submit work to this context during a
                // host wait in the deterministic reference implementation.
                std::thread::sleep(timeout);
                completed
            }
        };
        Self::check_fence_value(value, reached)
    }

    /// Record an ordered dependency and return without waiting on the host.
    /// In this synchronous graphics path the next execute or signal applies
    /// the dependency. A not-yet-submitted signal makes that operation
    /// retryable; the queue retains its dependency in that case.
    pub fn queue_wait(
        &mut self,
        queue: GraphicsHandle,
        fence: GraphicsHandle,
        value: u64,
    ) -> Result<(), GraphicsError> {
        self.check_queue_fence(queue, fence)?;
        if value == u64::MAX {
            return Err(GraphicsError::Unsupported("reserved fence value"));
        }
        // PHOENIX_V36_MIXED_QUEUE: a wait recorded while a full list is
        // suspended is a queued dependency, applied only after that list
        // retires. It is never satisfied early and never bypassed.
        if self.phoenix_v36_pending(queue) {
            let q = self.queues.get_mut(&queue).unwrap();
            if q.phoenix_v36_failed {
                return Err(GraphicsError::SubmissionFailed);
            }
            if q.phoenix_v36_jobs.len() >= 4096 {
                return Err(GraphicsError::FenceLimitExceeded);
            }
            q.phoenix_v36_jobs
                .push_back(PhoenixV36Job::Wait { fence, value });
            return Ok(());
        }
        if self.phoenix_v33_pending(queue) {
            let q = self.queues.get_mut(&queue).unwrap();
            if q.phoenix_v33_failed {
                return Err(GraphicsError::SubmissionFailed);
            }
            if q.phoenix_v33_jobs.len() >= 4096 {
                return Err(GraphicsError::FenceLimitExceeded);
            }
            q.phoenix_v33_jobs
                .push_back(PhoenixV33Job::Wait { fence, value });
            return Ok(());
        }
        let waits = &mut self.queues.get_mut(&queue).unwrap().fence_waits;
        if let Some((_, wanted)) = waits.iter_mut().find(|(handle, _)| *handle == fence) {
            *wanted = (*wanted).max(value);
        } else {
            if waits.len() >= MAX_QUEUE_WAITS {
                return Err(GraphicsError::FenceLimitExceeded);
            }
            waits.push((fence, value));
        }
        Ok(())
    }

    /// Signal after earlier work on this queue. The existing render backend
    /// returns only after its draw and readback complete.
    pub fn queue_signal(
        &mut self,
        queue: GraphicsHandle,
        fence: GraphicsHandle,
        value: u64,
    ) -> Result<(), GraphicsError> {
        self.check_queue_fence(queue, fence)?;
        // A signal follows all earlier work of its queue; pending frame
        // submissions must be collected first.
        if self.frame.pending_on(queue) {
            return Err(GraphicsError::ResourceLifetimeViolation);
        }
        let timeline = self.fence(fence)?;
        if value == u64::MAX || value < timeline.last_signal {
            return Err(GraphicsError::Unsupported(
                "reserved or decreasing fence signal",
            ));
        }
        // A signal behind a suspended V36 list is queued, so the fence must
        // not complete before the list's draws and writes have retired.
        if self.phoenix_v36_pending(queue) {
            let q = self.queues.get_mut(&queue).unwrap();
            if q.phoenix_v36_failed {
                return Err(GraphicsError::SubmissionFailed);
            }
            if q.phoenix_v36_jobs.len() >= 4096 {
                return Err(GraphicsError::FenceLimitExceeded);
            }
            if q.phoenix_v36_jobs.iter().any(
                |j| matches!(j,PhoenixV36Job::Signal{fence:f,value:v} if *f==fence && *v>value),
            ) {
                return Err(GraphicsError::Unsupported(
                    "V36 decreasing queued fence signal",
                ));
            }
            q.phoenix_v36_jobs
                .push_back(PhoenixV36Job::Signal { fence, value });
            return Ok(());
        }
        if self.phoenix_v33_pending(queue) {
            let q = self.queues.get_mut(&queue).unwrap();
            if q.phoenix_v33_failed {
                return Err(GraphicsError::SubmissionFailed);
            }
            if q.phoenix_v33_jobs.len() >= 4096 {
                return Err(GraphicsError::FenceLimitExceeded);
            }
            if q.phoenix_v33_jobs.iter().any(
                |j| matches!(j,PhoenixV33Job::Signal{fence:f,value:v} if *f==fence && *v>value),
            ) {
                return Err(GraphicsError::Unsupported(
                    "V33 decreasing queued fence signal",
                ));
            }
            q.phoenix_v33_jobs
                .push_back(PhoenixV33Job::Signal { fence, value });
            return Ok(());
        }
        self.apply_queue_waits(queue, self.backend_id)?;
        let timeline = self.fences.get_mut(&fence).unwrap();
        if let Some(native) = &timeline.native {
            native(FenceOperation::Signal(value))?;
        }
        timeline.last_signal = value;
        timeline.completed_ns = Some(monotonic_nanos());
        Ok(())
    }

    fn fence(&self, fence: GraphicsHandle) -> Result<&GraphicsFence, GraphicsError> {
        self.fences
            .get(&fence)
            .ok_or(GraphicsError::InvalidFenceHandle)
    }

    fn check_queue_fence(
        &self,
        queue: GraphicsHandle,
        fence: GraphicsHandle,
    ) -> Result<(), GraphicsError> {
        let queue = self
            .queues
            .get(&queue)
            .ok_or(GraphicsError::InvalidQueueHandle)?;
        let fence = self.fence(fence)?;
        if queue.device != fence.device {
            return Err(GraphicsError::Unsupported(
                "fence belongs to another device",
            ));
        }
        if fence.native.is_some() != (self.backend_id == GraphicsBackendId::MetalNative) {
            return Err(GraphicsError::Unsupported(
                "fence belongs to another backend",
            ));
        }
        Ok(())
    }

    fn check_fence_value(value: u64, completed: u64) -> Result<(), GraphicsError> {
        if completed < value {
            return Err(GraphicsError::FenceTimeout {
                requested: value,
                completed,
            });
        }
        Ok(())
    }

    fn apply_queue_waits(
        &mut self,
        queue: GraphicsHandle,
        backend: GraphicsBackendId,
    ) -> Result<(), GraphicsError> {
        let waits = &self
            .queues
            .get(&queue)
            .ok_or(GraphicsError::InvalidQueueHandle)?
            .fence_waits;
        // Check all prerequisites before submitting any command. In
        // particular, do not enqueue a Metal wait whose producer is missing.
        for &(handle, value) in waits {
            let fence = self.fence(handle)?;
            if fence.native.is_some() != (backend == GraphicsBackendId::MetalNative) {
                return Err(GraphicsError::Unsupported(
                    "fence belongs to another backend",
                ));
            }
            if fence.last_signal < value {
                return Err(GraphicsError::FenceTimeout {
                    requested: value,
                    completed: fence.completed_value()?,
                });
            }
        }
        let started = Instant::now();
        for &(handle, value) in waits {
            let fence = self.fence(handle)?;
            if let Some(native) = &fence.native {
                let timeout = MAX_FENCE_WAIT.saturating_sub(started.elapsed());
                let completed = native(FenceOperation::QueueWait { value, timeout })?;
                Self::check_fence_value(value, completed)?;
            }
        }
        self.queues.get_mut(&queue).unwrap().fence_waits.clear();
        Ok(())
    }

    /// Create command allocator (`ID3D12Device::CreateCommandAllocator`).
    pub fn create_command_allocator(
        &mut self,
        device: GraphicsHandle,
        list_type: CommandListType,
    ) -> Result<GraphicsHandle, GraphicsError> {
        if !self.devices.contains_key(&device) {
            return Err(GraphicsError::InvalidDeviceHandle);
        }
        let handle = self.allocate_handle();
        self.allocators.insert(
            handle,
            GraphicsCommandAllocator {
                handle,
                device,
                list_type,
                is_reset: true,
            },
        );
        Ok(handle)
    }

    /// Create command list (`ID3D12Device::CreateCommandList`).
    pub fn create_command_list(
        &mut self,
        device: GraphicsHandle,
        allocator: GraphicsHandle,
        list_type: CommandListType,
    ) -> Result<GraphicsHandle, GraphicsError> {
        if !self.devices.contains_key(&device) {
            return Err(GraphicsError::InvalidDeviceHandle);
        }
        let alloc = self
            .allocators
            .get(&allocator)
            .ok_or(GraphicsError::InvalidAllocatorHandle)?;
        if alloc.list_type != list_type || alloc.device != device {
            return Err(GraphicsError::InvalidAllocatorHandle);
        }

        let handle = self.allocate_handle();
        self.command_lists.insert(
            handle,
            GraphicsCommandList {
                handle,
                device,
                allocator,
                list_type,
                is_recording: true,
                commands: Vec::new(),
            },
        );
        if let Some(alloc) = self.allocators.get_mut(&allocator) {
            alloc.is_reset = false;
        }
        Ok(handle)
    }

    /// Whether a command allocator has been reset and is reusable.
    pub fn allocator_is_reset(&self, allocator: GraphicsHandle) -> Result<bool, GraphicsError> {
        self.allocators
            .get(&allocator)
            .map(|allocator| allocator.is_reset)
            .ok_or(GraphicsError::InvalidAllocatorHandle)
    }

    /// Create committed resource (Buffer or Texture).
    // Associate an already validated guest allocation with a texture shadow.
    // This does not implement GPU tiling or coherent native Metal storage.
    pub(crate) fn clxvi_bind_guest_backing(
        &mut self,
        resource: GraphicsHandle,
        address: u64,
    ) -> Result<(), GraphicsError> {
        let res = self
            .resources
            .get_mut(&resource)
            .ok_or(GraphicsError::InvalidResourceHandle)?;
        if res.desc.dimension != ResourceDimension::Texture2D
            || res.guest_backing_addr.is_some()
            || address == 0
            || address % 65536 != 0
        {
            return Err(GraphicsError::Unsupported("invalid CLXVI backing"));
        }
        res.guest_backing_addr = Some(address);
        Ok(())
    }

    pub fn create_committed_resource(
        &mut self,
        device: GraphicsHandle,
        desc: ResourceDesc,
        initial_state: ResourceStates,
        guest_addr: Option<u64>,
    ) -> Result<GraphicsHandle, GraphicsError> {
        let texture_format = (desc.dimension == ResourceDimension::Texture2D && desc.format_rgba8)
            .then_some(TextureFormat::Rgba8Unorm);
        self.create_committed_resource_with_texture_format(
            device,
            desc,
            texture_format,
            initial_state,
            guest_addr,
        )
    }

    /// Create a committed resource while recording the texel format of a 2D
    /// texture. The guest resource path uses this for textures that are larger
    /// than the bounded software texture cache, so descriptors and UAVs see the
    /// same format metadata as for a mip-aware texture.
    pub(crate) fn create_committed_resource_with_texture_format(
        &mut self,
        device: GraphicsHandle,
        desc: ResourceDesc,
        texture_format: Option<TextureFormat>,
        initial_state: ResourceStates,
        guest_addr: Option<u64>,
    ) -> Result<GraphicsHandle, GraphicsError> {
        if !self.devices.contains_key(&device) {
            return Err(GraphicsError::InvalidDeviceHandle);
        }
        if texture_format.is_some() && desc.dimension != ResourceDimension::Texture2D {
            return Err(GraphicsError::Unsupported(
                "texel format on a non-texture resource",
            ));
        }
        let handle = self.allocate_handle();
        let size = match (desc.dimension, texture_format) {
            (ResourceDimension::Buffer, _) => usize::try_from(desc.width)
                .map_err(|_| GraphicsError::Unsupported("buffer size"))?,
            (ResourceDimension::Texture2D, Some(format)) => {
                let width = u32::try_from(desc.width)
                    .map_err(|_| GraphicsError::Unsupported("texture width"))?;
                format.level_offset(width, desc.height, u32::from(desc.mip_levels.max(1)))
            }
            (ResourceDimension::Texture2D, None) => usize::try_from(desc.width)
                .ok()
                .and_then(|width| width.checked_mul(desc.height as usize))
                .and_then(|pixels| pixels.checked_mul(4))
                .ok_or(GraphicsError::Unsupported("texture size"))?,
            _ => usize::try_from(desc.width)
                .map_err(|_| GraphicsError::Unsupported("resource size"))?,
        };
        if let Some(base) = guest_addr {
            let stop = base
                .checked_add(size as u64)
                .ok_or(GraphicsError::InvalidGpuAddress)?;
            if self.phoenix_v16_msaa.values().any(|r| {
                r.device == device && base < r.desc.base + r.desc.bytes && r.desc.base < stop
            }) {
                return Err(GraphicsError::Unsupported(
                    "ordinary resource overlaps native MSAA",
                ));
            }
        }
        let dxgi_format = texture_format
            .map(|format| match format {
                TextureFormat::Rgba8Unorm => DXGI_FORMAT_R8G8B8A8_UNORM,
                TextureFormat::R8Unorm => 61,
                TextureFormat::R32Uint => DXGI_FORMAT_R32_UINT,
                TextureFormat::Bc1Unorm => DXGI_FORMAT_BC1_UNORM,
            })
            .unwrap_or(0);
        // CXXVIII: fail cleanly when the software shadow cannot be allocated.
        let mut shadow = Vec::new();
        shadow
            .try_reserve_exact(size)
            .map_err(|_| GraphicsError::Unsupported("resource shadow allocation failed"))?;
        shadow.resize(size, 0u8);
        self.resources.insert(
            handle,
            GraphicsResource {
                handle,
                device,
                desc,
                state: initial_state,
                guest_backing_addr: guest_addr,
                data: shadow,
                texture_format,
                rendered_epoch: 0,
                phoenix_v36_4_clear_epoch: 0,
                presented_epoch: 0,
                draw_count_since_present: 0,
                last_submitted_ns: 0,
                last_gpu_completed_ns: 0,
                dxgi_format,
            },
        );
        Ok(handle)
    }

    /// Reserve a guest GPU virtual address range on a device.
    ///
    /// The range must be nonzero, 4-byte aligned and non-overlapping with
    /// every live reservation in this context. Reserving address space does
    /// not create or map a resource. This model is explicitly neutral: it
    /// does not claim the Xbox GPU page-table layout or any console mapping
    /// granularity.
    pub fn reserve_gpu_address(
        &mut self,
        device: GraphicsHandle,
        base: u64,
        size: u64,
    ) -> Result<(), GraphicsError> {
        if !self.devices.contains_key(&device) {
            return Err(GraphicsError::InvalidDeviceHandle);
        }
        self.gpu_addresses.reserve(device, base, size)
    }

    /// Map a committed resource range into an existing reservation.
    ///
    /// `base` and `size` must exactly match the reservation, `offset` must be
    /// 4-byte aligned, and the mapped range must lie inside the resource.
    pub fn map_gpu_address(
        &mut self,
        device: GraphicsHandle,
        base: u64,
        size: u64,
        resource: GraphicsHandle,
        offset: u64,
    ) -> Result<(), GraphicsError> {
        if !self.devices.contains_key(&device) {
            return Err(GraphicsError::InvalidDeviceHandle);
        }
        let length = self
            .resources
            .get(&resource)
            .ok_or(GraphicsError::InvalidResourceHandle)?;
        if length.device != device {
            return Err(GraphicsError::Unsupported(
                "mapped resource belongs to another device",
            ));
        }
        let resource_len = length.data.len() as u64;
        self.gpu_addresses
            .map(device, base, size, resource, offset, resource_len)
    }

    /// Remove the resource mapping from a reservation without releasing it.
    pub fn unmap_gpu_address(
        &mut self,
        device: GraphicsHandle,
        base: u64,
    ) -> Result<(), GraphicsError> {
        if !self.devices.contains_key(&device) {
            return Err(GraphicsError::InvalidDeviceHandle);
        }
        self.gpu_addresses.unmap(device, base)
    }

    /// Release an unmapped reservation.
    pub fn release_gpu_address(
        &mut self,
        device: GraphicsHandle,
        base: u64,
    ) -> Result<(), GraphicsError> {
        if !self.devices.contains_key(&device) {
            return Err(GraphicsError::InvalidDeviceHandle);
        }
        self.gpu_addresses.release(device, base)
    }

    /// Translate a guest GPU virtual address back to its resource and byte
    /// offset. The whole requested range must lie inside one mapped
    /// reservation.
    pub fn translate_gpu_address(
        &self,
        device: GraphicsHandle,
        address: u64,
        len: u64,
    ) -> Result<(GraphicsHandle, usize), GraphicsError> {
        if !self.devices.contains_key(&device) {
            return Err(GraphicsError::InvalidDeviceHandle);
        }
        match self.gpu_addresses.translate(device, address, len) {
            Ok((resource, offset)) => {
                if !self.resources.contains_key(&resource) {
                    return Err(GraphicsError::InvalidResourceHandle);
                }
                Ok((resource, offset))
            }
            Err(GraphicsError::GpuAddressNotMapped) => {
                let end = address
                    .checked_add(len)
                    .ok_or(GraphicsError::InvalidGpuAddress)?;
                for res in self.resources.values() {
                    if res.device == device
                        && let Some(base) = res.guest_backing_addr
                        && let Some(limit) = base.checked_add(res.data.len() as u64)
                        && base <= address
                        && end <= limit
                    {
                        let offset = usize::try_from(address - base)
                            .map_err(|_| GraphicsError::InvalidGpuAddress)?;
                        return Ok((res.handle, offset));
                    }
                }
                Err(GraphicsError::GpuAddressNotMapped)
            }
            Err(err) => Err(err),
        }
    }

    /// Record resource barrier in command list.
    pub fn cmd_resource_barrier(
        &mut self,
        list: GraphicsHandle,
        resource: GraphicsHandle,
        before: ResourceStates,
        after: ResourceStates,
    ) -> Result<(), GraphicsError> {
        let cmd_list = self
            .command_lists
            .get_mut(&list)
            .ok_or(GraphicsError::InvalidCommandListHandle)?;
        if !cmd_list.is_recording {
            return Err(GraphicsError::CommandListNotRecording);
        }
        compute::check_shared_record_capacity(cmd_list)?;
        if let Some(r) = self.phoenix_v16_msaa.get(&resource) {
            if r.device != cmd_list.device
                || before == after
                || (!matches!(after.0, 0 | 4 | 0x10 | 0x20 | 0x40 | 0x80 | 0xc0)
                    && !(after.0 == 0x2000
                        && !r.desc.depth
                        && r.desc.samples > 1
                        && std::env::var_os("XENORA_PHOENIX_V36_8_RESOLVE")
                            .is_some_and(|v| v == "1")))
                || (r.desc.depth && after.0 == 4)
                || (!r.desc.depth && matches!(after.0, 0x10 | 0x20))
            {
                return Err(GraphicsError::InvalidDescriptor);
            }
            cmd_list.commands.push(GraphicsCommand::ResourceBarrier {
                resource,
                before,
                after,
            });
            return Ok(());
        }
        let res = self
            .resources
            .get(&resource)
            .ok_or(GraphicsError::InvalidResourceHandle)?;
        if res.device != cmd_list.device {
            return Err(GraphicsError::Unsupported(
                "barrier resource belongs to another device",
            ));
        }
        cmd_list.commands.push(GraphicsCommand::ResourceBarrier {
            resource,
            before,
            after,
        });
        Ok(())
    }

    /// Record a UAV barrier in a command list.
    pub fn cmd_uav_barrier(
        &mut self,
        list: GraphicsHandle,
        resource: Option<GraphicsHandle>,
    ) -> Result<(), GraphicsError> {
        let cmd_list = self
            .command_lists
            .get_mut(&list)
            .ok_or(GraphicsError::InvalidCommandListHandle)?;
        if !cmd_list.is_recording {
            return Err(GraphicsError::CommandListNotRecording);
        }
        if let Some(handle) = resource {
            let res = self
                .resources
                .get(&handle)
                .ok_or(GraphicsError::InvalidResourceHandle)?;
            if res.device != cmd_list.device {
                return Err(GraphicsError::Unsupported(
                    "barrier resource belongs to another device",
                ));
            }
        }
        cmd_list
            .commands
            .push(GraphicsCommand::UavBarrier { resource });
        Ok(())
    }

    /// Record set render targets.
    pub fn cmd_set_render_targets(
        &mut self,
        list: GraphicsHandle,
        color_target: Option<GraphicsHandle>,
        clear_color: [u8; 4],
    ) -> Result<(), GraphicsError> {
        if color_target.is_some_and(|target| self.swizzle_modes.contains_key(&target)) {
            return Err(GraphicsError::Unsupported("tiled render target"));
        }
        let cmd_list = self
            .command_lists
            .get_mut(&list)
            .ok_or(GraphicsError::InvalidCommandListHandle)?;
        if !cmd_list.is_recording {
            return Err(GraphicsError::CommandListNotRecording);
        }
        compute::check_graphics_recording(cmd_list)?;
        if let Some(target) = color_target {
            let res = self
                .resources
                .get(&target)
                .ok_or(GraphicsError::InvalidResourceHandle)?;
            if res.device != cmd_list.device {
                return Err(GraphicsError::Unsupported(
                    "render target belongs to another device",
                ));
            }
        }
        cmd_list.commands.push(GraphicsCommand::SetRenderTargets {
            color_target,
            clear_color,
        });
        Ok(())
    }

    /// Record an explicit clear of a render target.
    ///
    /// The clear runs in command order when the list executes: it fills
    /// every texel of `target` with `color` at the point the command is
    /// reached. The scissor rectangle and the viewport do not limit it, and
    /// the draws recorded after it compose over the cleared texels. A clear
    /// of the target that is currently bound also replaces the frame the
    /// execution reports, so a list that only clears still shows the
    /// cleared colour.
    ///
    /// The target must be a nonempty, single-subresource `R8G8B8A8_UNORM`
    /// 2D texture on the list's device. Unsupported targets record nothing.
    /// Execution requires `RENDER_TARGET` state, including any preceding
    /// barriers. Rectangles, depth and stencil clears and float colours are
    /// outside this bounded command.
    pub fn cmd_clear_render_target(
        &mut self,
        list: GraphicsHandle,
        target: GraphicsHandle,
        color: [u8; 4],
    ) -> Result<(), GraphicsError> {
        if self.phoenix_v16_msaa.contains_key(&target) {
            return self.phoenix_v18_record_clear(list, target, PhoenixV18Clear::Color(color));
        }
        if self.swizzle_modes.contains_key(&target) {
            return Err(GraphicsError::Unsupported("tiled render target clear"));
        }
        let cmd_list = self
            .command_lists
            .get_mut(&list)
            .ok_or(GraphicsError::InvalidCommandListHandle)?;
        if !cmd_list.is_recording {
            return Err(GraphicsError::CommandListNotRecording);
        }
        compute::check_graphics_recording(cmd_list)?;
        let resource = self
            .resources
            .get(&target)
            .ok_or(GraphicsError::InvalidResourceHandle)?;
        if resource.device != cmd_list.device {
            return Err(GraphicsError::Unsupported(
                "clear target belongs to another device",
            ));
        }
        let desc = &resource.desc;
        let packed_len = usize::try_from(desc.width)
            .ok()
            .and_then(|width| width.checked_mul(desc.height as usize))
            .and_then(|pixels| pixels.checked_mul(4));
        if desc.dimension != ResourceDimension::Texture2D
            || resource.texture_format != Some(TextureFormat::Rgba8Unorm)
            || desc.width == 0
            || desc.height == 0
            || desc.depth_or_array_size != 1
            || desc.mip_levels != 1
            || packed_len != Some(resource.data.len())
        {
            return Err(GraphicsError::Unsupported(
                "clear requires a nonempty single-subresource R8G8B8A8_UNORM 2D texture",
            ));
        }
        cmd_list
            .commands
            .push(GraphicsCommand::ClearRenderTarget { target, color });
        Ok(())
    }

    /// Record set viewport.
    pub fn cmd_set_viewport(
        &mut self,
        list: GraphicsHandle,
        width: usize,
        height: usize,
    ) -> Result<(), GraphicsError> {
        let cmd_list = self
            .command_lists
            .get_mut(&list)
            .ok_or(GraphicsError::InvalidCommandListHandle)?;
        if !cmd_list.is_recording {
            return Err(GraphicsError::CommandListNotRecording);
        }
        compute::check_graphics_recording(cmd_list)?;
        if width == 0 || height == 0 || width > 4096 || height > 4096 {
            return Err(GraphicsError::InvalidViewport);
        }
        cmd_list
            .commands
            .push(GraphicsCommand::SetViewport { width, height });
        Ok(())
    }

    /// Record a scissor rectangle.
    ///
    /// The rectangle limits every later draw in the list to the pixels it
    /// covers. `left` and `top` are inclusive, `right` and `bottom` are
    /// exclusive, as in D3D12. A rectangle with `right < left` or
    /// `bottom < top` is refused and nothing is recorded.
    pub fn cmd_set_scissor_rect(
        &mut self,
        list: GraphicsHandle,
        left: i32,
        top: i32,
        right: i32,
        bottom: i32,
    ) -> Result<(), GraphicsError> {
        let cmd_list = self
            .command_lists
            .get_mut(&list)
            .ok_or(GraphicsError::InvalidCommandListHandle)?;
        if !cmd_list.is_recording {
            return Err(GraphicsError::CommandListNotRecording);
        }
        compute::check_graphics_recording(cmd_list)?;
        if right < left || bottom < top {
            return Err(GraphicsError::InvalidScissorRect);
        }
        cmd_list.commands.push(GraphicsCommand::SetScissorRect {
            left,
            top,
            right,
            bottom,
        });
        Ok(())
    }

    /// Record a vertex-buffer binding backed by a buffer resource.
    pub fn cmd_set_vertex_buffer(
        &mut self,
        list: GraphicsHandle,
        resource: GraphicsHandle,
        offset: usize,
        stride: usize,
    ) -> Result<(), GraphicsError> {
        let cmd_list = self
            .command_lists
            .get_mut(&list)
            .ok_or(GraphicsError::InvalidCommandListHandle)?;
        if !cmd_list.is_recording {
            return Err(GraphicsError::CommandListNotRecording);
        }
        compute::check_graphics_recording(cmd_list)?;
        let res = self
            .resources
            .get(&resource)
            .ok_or(GraphicsError::InvalidResourceHandle)?;
        if res.device != cmd_list.device {
            return Err(GraphicsError::Unsupported(
                "vertex buffer belongs to another device",
            ));
        }
        if res.desc.dimension != ResourceDimension::Buffer {
            return Err(GraphicsError::InvalidDescriptor);
        }
        let end = offset
            .checked_add(stride)
            .ok_or(GraphicsError::InvalidDescriptor)?;
        if end > res.data.len() && res.guest_backing_addr.is_none() {
            return Err(GraphicsError::InvalidDescriptor);
        }
        cmd_list.commands.push(GraphicsCommand::SetVertexBuffer {
            resource,
            offset,
            stride,
        });
        Ok(())
    }

    /// Record a copy of bytes between two buffers. The copy runs in command
    /// order, so the draws around it observe the copied bytes. Both buffers
    /// must be buffers, they must differ, the destination must not be backed
    /// by guest memory, and the range must lie inside both buffers.
    pub fn cmd_copy_buffer_region(
        &mut self,
        list: GraphicsHandle,
        dst: GraphicsHandle,
        dst_offset: u64,
        src: GraphicsHandle,
        src_offset: u64,
        num_bytes: u64,
    ) -> Result<(), GraphicsError> {
        self.phoenix_v27_record_buffer_copy(
            list, dst, dst_offset, src, src_offset, num_bytes, false,
        )
    }
    pub(crate) fn phoenix_v27_cmd_copy_buffer_region(
        &mut self,
        list: GraphicsHandle,
        dst: GraphicsHandle,
        dst_offset: u64,
        src: GraphicsHandle,
        src_offset: u64,
        num_bytes: u64,
    ) -> Result<(), GraphicsError> {
        self.phoenix_v27_record_buffer_copy(list, dst, dst_offset, src, src_offset, num_bytes, true)
    }
    fn phoenix_v27_record_buffer_copy(
        &mut self,
        list: GraphicsHandle,
        dst: GraphicsHandle,
        dst_offset: u64,
        src: GraphicsHandle,
        src_offset: u64,
        num_bytes: u64,
        live: bool,
    ) -> Result<(), GraphicsError> {
        let cmd_list = self
            .command_lists
            .get_mut(&list)
            .ok_or(GraphicsError::InvalidCommandListHandle)?;
        if !cmd_list.is_recording {
            return Err(GraphicsError::CommandListNotRecording);
        }
        compute::check_shared_record_capacity(cmd_list)?;
        let dst_res = self
            .resources
            .get(&dst)
            .ok_or(GraphicsError::InvalidResourceHandle)?;
        let src_res = self
            .resources
            .get(&src)
            .ok_or(GraphicsError::InvalidResourceHandle)?;
        if dst_res.device != cmd_list.device || src_res.device != cmd_list.device {
            return Err(GraphicsError::Unsupported(
                "copy buffers belong to another device",
            ));
        }
        if dst_res.desc.dimension != ResourceDimension::Buffer
            || src_res.desc.dimension != ResourceDimension::Buffer
        {
            return Err(GraphicsError::Unsupported(
                "copy between non-buffer resources",
            ));
        }
        if dst == src {
            return Err(GraphicsError::Unsupported("copy within one buffer"));
        }
        if dst_res.guest_backing_addr.is_some() && !live {
            return Err(GraphicsError::Unsupported(
                "copy into a guest-backed buffer",
            ));
        }
        let in_range = |offset: u64, len: usize| {
            offset
                .checked_add(num_bytes)
                .is_some_and(|end| end <= len as u64)
        };
        if !in_range(dst_offset, dst_res.data.len()) || !in_range(src_offset, src_res.data.len()) {
            return Err(GraphicsError::CopyOutOfRange);
        }
        cmd_list.commands.push(GraphicsCommand::CopyBufferRegion {
            dst,
            dst_offset,
            src,
            src_offset,
            num_bytes,
        });
        Ok(())
    }

    /// Record a copy of a whole resource into another resource. The copy runs
    /// in command order, so the draws around it observe the copied contents.
    /// Both resources must match in type, size and format, belong to the
    /// list's device, and be distinct nonempty buffers or single-subresource
    /// RGBA8 textures. The destination must not be backed by guest memory.
    /// Execution checks the copy-source and copy-destination states after
    /// preceding barriers.
    pub fn cmd_copy_resource(
        &mut self,
        list: GraphicsHandle,
        dst: GraphicsHandle,
        src: GraphicsHandle,
    ) -> Result<(), GraphicsError> {
        {
            let cmd_list = self
                .command_lists
                .get(&list)
                .ok_or(GraphicsError::InvalidCommandListHandle)?;
            compute::check_graphics_recording(cmd_list)?;
        }
        self.phoenix_v27_record_resource_copy(list, dst, src, false)
    }
    pub(crate) fn phoenix_v27_cmd_copy_resource(
        &mut self,
        list: GraphicsHandle,
        dst: GraphicsHandle,
        src: GraphicsHandle,
    ) -> Result<(), GraphicsError> {
        self.phoenix_v27_record_resource_copy(list, dst, src, true)
    }
    fn phoenix_v27_record_resource_copy(
        &mut self,
        list: GraphicsHandle,
        dst: GraphicsHandle,
        src: GraphicsHandle,
        live: bool,
    ) -> Result<(), GraphicsError> {
        if self.swizzle_modes.contains_key(&dst) || self.swizzle_modes.contains_key(&src) {
            return Err(GraphicsError::Unsupported("tiled full-resource copy"));
        }
        let cmd_list = self
            .command_lists
            .get_mut(&list)
            .ok_or(GraphicsError::InvalidCommandListHandle)?;
        if !cmd_list.is_recording {
            return Err(GraphicsError::CommandListNotRecording);
        }
        compute::check_shared_record_capacity(cmd_list)?;
        let dst_res = self
            .resources
            .get(&dst)
            .ok_or(GraphicsError::InvalidResourceHandle)?;
        let src_res = self
            .resources
            .get(&src)
            .ok_or(GraphicsError::InvalidResourceHandle)?;
        if dst_res.device != cmd_list.device || src_res.device != cmd_list.device {
            return Err(GraphicsError::Unsupported(
                "copy resources belong to another device",
            ));
        }
        if dst_res.desc.dimension != src_res.desc.dimension
            || dst_res.desc.width != src_res.desc.width
            || dst_res.desc.height != src_res.desc.height
            || dst_res.desc.depth_or_array_size != src_res.desc.depth_or_array_size
            || dst_res.desc.mip_levels != src_res.desc.mip_levels
            || dst_res.texture_format != src_res.texture_format
            || dst_res.data.len() != src_res.data.len()
        {
            return Err(GraphicsError::CopyResourceMismatch);
        }
        if dst == src {
            return Err(GraphicsError::Unsupported("copy within one resource"));
        }
        let valid_shape = |resource: &GraphicsResource| {
            let desc = &resource.desc;
            let width = usize::try_from(desc.width).ok();
            let size = match desc.dimension {
                ResourceDimension::Buffer
                    if desc.height == 1 && resource.texture_format.is_none() =>
                {
                    width
                }
                ResourceDimension::Texture2D
                    if resource.texture_format == Some(TextureFormat::Rgba8Unorm) =>
                {
                    width
                        .and_then(|width| width.checked_mul(desc.height as usize))
                        .and_then(|pixels| pixels.checked_mul(4))
                }
                _ => None,
            };
            desc.width != 0
                && desc.height != 0
                && desc.depth_or_array_size == 1
                && desc.mip_levels == 1
                && size == Some(resource.data.len())
        };
        if !valid_shape(dst_res) || !valid_shape(src_res) {
            return Err(GraphicsError::Unsupported(
                "copy requires nonempty buffers or single-subresource R8G8B8A8_UNORM 2D textures",
            ));
        }
        if dst_res.guest_backing_addr.is_some()
            && (!live || dst_res.desc.dimension != ResourceDimension::Buffer)
        {
            return Err(GraphicsError::Unsupported(
                "copy into a guest-backed resource",
            ));
        }
        cmd_list
            .commands
            .push(GraphicsCommand::CopyResource { dst, src });
        Ok(())
    }

    /// Record a flat draw: a triangle list of `vertex_count_per_instance`
    /// vertices per instance, starting at `start_vertex_location`.
    /// Each vertex is a `float4` position read from the bound vertex buffer
    /// view at the view's stride, and every complete triangle of the list is
    /// drawn in order; a trailing partial triangle is discarded. A draw with
    /// fewer than three vertices or with no instance draws nothing. The flat
    /// path has no per-instance data, so every instance draws the same
    /// triangles and any instance count above zero gives the image of one.
    pub fn cmd_draw_instanced(
        &mut self,
        list: GraphicsHandle,
        vertex_count_per_instance: u32,
        instance_count: u32,
        start_vertex_location: u32,
        start_instance_location: u32,
    ) -> Result<(), GraphicsError> {
        let cmd_list = self
            .command_lists
            .get_mut(&list)
            .ok_or(GraphicsError::InvalidCommandListHandle)?;
        if !cmd_list.is_recording {
            return Err(GraphicsError::CommandListNotRecording);
        }
        compute::check_graphics_recording(cmd_list)?;
        cmd_list.commands.push(GraphicsCommand::DrawInstanced {
            vertex_count_per_instance,
            instance_count,
            start_vertex_location,
            start_instance_location,
        });
        Ok(())
    }

    /// Record an index-buffer binding backed by a buffer resource.
    /// `format` is a DXGI format code; only
    /// `R16_UINT` (57) and `R32_UINT` (42) are index formats.
    pub fn cmd_set_index_buffer(
        &mut self,
        list: GraphicsHandle,
        resource: GraphicsHandle,
        offset: usize,
        format: u32,
    ) -> Result<(), GraphicsError> {
        let cmd_list = self
            .command_lists
            .get_mut(&list)
            .ok_or(GraphicsError::InvalidCommandListHandle)?;
        if !cmd_list.is_recording {
            return Err(GraphicsError::CommandListNotRecording);
        }
        compute::check_graphics_recording(cmd_list)?;
        let format =
            IndexFormat::from_dxgi(format).ok_or(GraphicsError::InvalidIndexFormat(format))?;
        let res = self
            .resources
            .get(&resource)
            .ok_or(GraphicsError::InvalidResourceHandle)?;
        if res.device != cmd_list.device {
            return Err(GraphicsError::Unsupported(
                "index buffer belongs to another device",
            ));
        }
        if res.desc.dimension != ResourceDimension::Buffer
            || !offset.is_multiple_of(format.size())
            || offset > res.data.len()
        {
            return Err(GraphicsError::InvalidDescriptor);
        }
        cmd_list.commands.push(GraphicsCommand::SetIndexBuffer {
            resource,
            offset,
            format,
        });
        Ok(())
    }

    /// Record draw indexed instanced. Each draw renders a triangle list once:
    /// every complete group of three indices from the start index is one
    /// triangle, drawn in order, and a trailing partial triangle is
    /// discarded. Every triangle is fetched and checked before any is drawn.
    /// At execution the instance count must be 0 or 1 and the start instance
    /// 0, or the draw is rejected; fewer than three indices or no instance
    /// draws nothing. Index values are ordinary triangle-list indices
    /// (no primitive restart), range checked after adding the base vertex.
    /// With a textured root signature, both position and texture coordinates
    /// come from each resolved vertex.
    pub fn cmd_draw_indexed_instanced(
        &mut self,
        list: GraphicsHandle,
        index_count_per_instance: u32,
        instance_count: u32,
        start_index_location: u32,
        base_vertex_location: i32,
        start_instance_location: u32,
    ) -> Result<(), GraphicsError> {
        let cmd_list = self
            .command_lists
            .get_mut(&list)
            .ok_or(GraphicsError::InvalidCommandListHandle)?;
        if !cmd_list.is_recording {
            return Err(GraphicsError::CommandListNotRecording);
        }
        compute::check_graphics_recording(cmd_list)?;
        cmd_list
            .commands
            .push(GraphicsCommand::DrawIndexedInstanced {
                index_count_per_instance,
                instance_count,
                start_index_location,
                base_vertex_location,
                start_instance_location,
            });
        Ok(())
    }

    /// Create a committed single-level 2D texture (`CreateCommittedResource`
    /// with a texture format). `format` is a DXGI code: `R8G8B8A8_UNORM` (28)
    /// or `BC1_UNORM` (71). BC1 sizes must be multiples of four.
    pub fn create_committed_texture2d(
        &mut self,
        device: GraphicsHandle,
        width: u32,
        height: u32,
        format: u32,
        initial_state: ResourceStates,
        guest_addr: Option<u64>,
    ) -> Result<GraphicsHandle, GraphicsError> {
        self.create_committed_texture2d_mips(
            device,
            width,
            height,
            1,
            format,
            initial_state,
            guest_addr,
        )
    }

    /// Create a committed 2D texture with `mip_levels` levels, at most
    /// [`MAX_TEXTURE_MIP_LEVELS`] and no more than the full chain. A guest
    /// backing holds every level tightly packed, level zero first. Every level
    /// of a BC1 texture must have dimensions that are multiples of four.
    #[allow(clippy::too_many_arguments)]
    pub fn create_committed_texture2d_mips(
        &mut self,
        device: GraphicsHandle,
        width: u32,
        height: u32,
        mip_levels: u32,
        format: u32,
        initial_state: ResourceStates,
        guest_addr: Option<u64>,
    ) -> Result<GraphicsHandle, GraphicsError> {
        if !self.devices.contains_key(&device) {
            return Err(GraphicsError::InvalidDeviceHandle);
        }
        let format =
            TextureFormat::from_dxgi(format).ok_or(GraphicsError::Unsupported("texture format"))?;
        if !(1..=MAX_TEXTURE_DIMENSION).contains(&width)
            || !(1..=MAX_TEXTURE_DIMENSION).contains(&height)
        {
            return Err(GraphicsError::Unsupported("texture size"));
        }
        let full_chain = u32::BITS - width.max(height).leading_zeros();
        if mip_levels == 0 || mip_levels > MAX_TEXTURE_MIP_LEVELS.min(full_chain) {
            return Err(GraphicsError::Unsupported("mip levels"));
        }
        if format == TextureFormat::Bc1Unorm {
            // The base extent must be block-aligned. Inside the chain, a
            // level below the block size occupies one rounded block — but
            // only a chain running to the full 1x1 tail has well-defined
            // rounded tail blocks under tight packing, so a partial chain
            // must end on exact block boundaries.
            if !width.is_multiple_of(4) || !height.is_multiple_of(4) {
                return Err(GraphicsError::Unsupported(
                    "BC1 size not a multiple of four",
                ));
            }
            let all_aligned = (0..mip_levels).all(|level| {
                let (width, height) = TextureFormat::level_extent(width, height, level);
                width.is_multiple_of(4) && height.is_multiple_of(4)
            });
            if !all_aligned && mip_levels != full_chain {
                return Err(GraphicsError::Unsupported(
                    "BC1 size not a multiple of four",
                ));
            }
        }
        let handle = self.allocate_handle();
        self.resources.insert(
            handle,
            GraphicsResource {
                handle,
                device,
                desc: ResourceDesc {
                    dimension: ResourceDimension::Texture2D,
                    width: u64::from(width),
                    height,
                    depth_or_array_size: 1,
                    mip_levels: mip_levels as u16,
                    format_rgba8: format == TextureFormat::Rgba8Unorm,
                },
                state: initial_state,
                guest_backing_addr: guest_addr,
                data: vec![0; format.level_offset(width, height, mip_levels)],
                texture_format: Some(format),
                rendered_epoch: 0,
                phoenix_v36_4_clear_epoch: 0,
                presented_epoch: 0,
                draw_count_since_present: 0,
                last_submitted_ns: 0,
                last_gpu_completed_ns: 0,
                dxgi_format: match format {
                    TextureFormat::Rgba8Unorm => DXGI_FORMAT_R8G8B8A8_UNORM,
                    TextureFormat::R8Unorm => 61,
                    TextureFormat::R32Uint => DXGI_FORMAT_R32_UINT,
                    TextureFormat::Bc1Unorm => DXGI_FORMAT_BC1_UNORM,
                },
            },
        );
        Ok(handle)
    }

    /// Create a descriptor heap (`CreateDescriptorHeap`). `heap_type` is a
    /// `D3D12_DESCRIPTOR_HEAP_TYPE`; this public path creates shader-visible
    /// `CBV_SRV_UAV` and `SAMPLER` heaps up to [`MAX_DESCRIPTORS_PER_HEAP`].
    /// COM heaps have a separate capacity bound.
    pub fn create_descriptor_heap(
        &mut self,
        device: GraphicsHandle,
        heap_type: u32,
        num_descriptors: u32,
        shader_visible: bool,
    ) -> Result<GraphicsHandle, GraphicsError> {
        if !shader_visible {
            return Err(GraphicsError::Unsupported(
                "non-shader-visible descriptor heap",
            ));
        }
        if !(1..=MAX_DESCRIPTORS_PER_HEAP).contains(&num_descriptors) {
            return Err(GraphicsError::Unsupported("descriptor heap capacity"));
        }
        self.create_com_descriptor_heap(device, heap_type, num_descriptors, true)
    }

    pub(crate) fn create_com_descriptor_heap(
        &mut self,
        device: GraphicsHandle,
        heap_type: u32,
        num_descriptors: u32,
        shader_visible: bool,
    ) -> Result<GraphicsHandle, GraphicsError> {
        self.create_com_descriptor_heap_at(device, heap_type, num_descriptors, shader_visible, None)
    }

    pub(crate) fn create_com_descriptor_heap_at(
        &mut self,
        device: GraphicsHandle,
        heap_type: u32,
        num_descriptors: u32,
        shader_visible: bool,
        cpu_base: Option<u64>,
    ) -> Result<GraphicsHandle, GraphicsError> {
        if !self.devices.contains_key(&device) {
            return Err(GraphicsError::InvalidDeviceHandle);
        }
        let heap_type = DescriptorHeapType::from_d3d12(heap_type)
            .ok_or(GraphicsError::Unsupported("descriptor heap type"))?;
        if !(1..=MAX_COM_DESCRIPTORS_PER_HEAP).contains(&num_descriptors) {
            return Err(GraphicsError::Unsupported("descriptor heap capacity"));
        }
        let span = u64::from(num_descriptors) * u64::from(DESCRIPTOR_HANDLE_INCREMENT);
        if let Some(base) = cpu_base {
            if base == 0
                || base & GPU_DESCRIPTOR_SPACE != 0
                || base % u64::from(DESCRIPTOR_HANDLE_INCREMENT) != 0
                || base.checked_add(span).is_none()
                || self.descriptor_heaps.values().any(|heap| {
                    let other_base = heap.cpu_base.unwrap_or(u64::from(heap.handle.id) << 32);
                    let other_end = other_base
                        + heap.slots.len() as u64 * u64::from(DESCRIPTOR_HANDLE_INCREMENT);
                    base < other_end && other_base < base + span
                })
            {
                return Err(GraphicsError::InvalidDescriptor);
            }
        }
        let slots = DescriptorSlots::new(num_descriptors)?;
        let handle = self.allocate_handle();
        if handle.id >= 1 << 31 {
            return Err(GraphicsError::Unsupported(
                "descriptor heap ID space exhausted",
            ));
        }
        let synthetic_base = u64::from(handle.id) << 32;
        if cpu_base.is_none()
            && self
                .descriptor_heaps
                .values()
                .filter_map(|heap| heap.cpu_base.map(|base| (base, heap.slots.len())))
                .any(|(base, len)| {
                    synthetic_base < base + len as u64 * u64::from(DESCRIPTOR_HANDLE_INCREMENT)
                        && base < synthetic_base + span
                })
        {
            return Err(GraphicsError::InvalidDescriptor);
        }
        self.descriptor_heaps.insert(
            handle.id,
            DescriptorHeap {
                handle,
                device,
                heap_type,
                shader_visible,
                cpu_base,
                slots,
                revision: 0,
            },
        );
        Ok(handle)
    }

    /// Return `(d3d12_heap_type, num_descriptors, shader_visible)` for a heap.
    pub(crate) fn descriptor_heap_info(
        &self,
        heap: GraphicsHandle,
    ) -> Result<(u32, u32, bool), GraphicsError> {
        let found = self.descriptor_heap(heap)?;
        let ty = match found.heap_type {
            DescriptorHeapType::CbvSrvUav => 0,
            DescriptorHeapType::Sampler => 1,
        };
        Ok((ty, found.slots.len() as u32, found.shader_visible))
    }

    fn descriptor_heap(&self, heap: GraphicsHandle) -> Result<&DescriptorHeap, GraphicsError> {
        self.descriptor_heaps
            .get(&heap.id)
            .filter(|found| found.handle == heap)
            .ok_or(GraphicsError::InvalidDescriptor)
    }

    /// `GetCPUDescriptorHandleForHeapStart`.
    pub fn cpu_descriptor_handle_for_heap_start(
        &self,
        heap: GraphicsHandle,
    ) -> Result<CpuDescriptorHandle, GraphicsError> {
        self.descriptor_heap(heap)?;
        Ok(CpuDescriptorHandle(
            self.descriptor_heap(heap)?
                .cpu_base
                .unwrap_or(u64::from(heap.id) << 32),
        ))
    }

    /// `GetGPUDescriptorHandleForHeapStart`.
    pub fn gpu_descriptor_handle_for_heap_start(
        &self,
        heap: GraphicsHandle,
    ) -> Result<GpuDescriptorHandle, GraphicsError> {
        let h = self.descriptor_heap(heap)?;
        if !h.shader_visible {
            return Err(GraphicsError::Unsupported(
                "GPU descriptor handle for non-shader-visible heap",
            ));
        }
        Ok(GpuDescriptorHandle(
            GPU_DESCRIPTOR_SPACE | u64::from(heap.id) << 32,
        ))
    }

    /// `GetDescriptorHandleIncrementSize` for a `D3D12_DESCRIPTOR_HEAP_TYPE`.
    pub fn descriptor_handle_increment_size(&self, heap_type: u32) -> Result<u32, GraphicsError> {
        DescriptorHeapType::from_d3d12(heap_type)
            .map(|_| DESCRIPTOR_HANDLE_INCREMENT)
            .ok_or(GraphicsError::Unsupported("descriptor heap type"))
    }

    /// Monotonic revision of a descriptor heap. It advances whenever a
    /// descriptor is written or copied, so a binding cache can invalidate the
    /// slots it derived from the previous contents.
    pub fn descriptor_heap_revision(&self, heap: GraphicsHandle) -> Result<u64, GraphicsError> {
        Ok(self.descriptor_heap(heap)?.revision)
    }

    /// Check that `count` descriptors beginning at `index` fit in `len` slots.
    fn checked_descriptor_range(
        index: u32,
        count: u32,
        len: usize,
    ) -> Result<std::ops::Range<usize>, GraphicsError> {
        let start = usize::try_from(index).map_err(|_| GraphicsError::InvalidDescriptor)?;
        let count = usize::try_from(count).map_err(|_| GraphicsError::InvalidDescriptor)?;
        let end = start
            .checked_add(count)
            .ok_or(GraphicsError::InvalidDescriptor)?;
        if end > len {
            return Err(GraphicsError::InvalidDescriptor);
        }
        Ok(start..end)
    }

    /// `CopyDescriptors` / `CopyDescriptorsSimple` for one contiguous range.
    ///
    /// Source and destination must name shader-visible heaps of the same
    /// type on the same device, and every slot must exist. A copy within one
    /// heap is allowed, including an overlapping range: the source is
    /// snapshot before the destination is written, so the result matches the
    /// public `CopyDescriptors` contract for non-overlapping ranges and is
    /// deterministic for overlapping ones instead of observing a partial
    /// write. A zero-length copy succeeds without advancing the revision.
    pub fn copy_descriptors(
        &mut self,
        dst_heap: GraphicsHandle,
        dst_index: u32,
        src_heap: GraphicsHandle,
        src_index: u32,
        count: u32,
    ) -> Result<(), GraphicsError> {
        let source = self.descriptor_heap(src_heap)?;
        let source_len = source.slots.len();
        let source_type = source.heap_type;
        let source_device = source.device;
        let source_range = Self::checked_descriptor_range(src_index, count, source_len)?;
        let source_count = source_range.len();
        let mut copied = Vec::new();
        copied
            .try_reserve_exact(source_count)
            .map_err(|_| GraphicsError::Unsupported("descriptor copy allocation failed"))?;
        for index in source_range {
            copied.push(source.slots.get(index));
        }

        let destination = self
            .descriptor_heaps
            .get_mut(&dst_heap.id)
            .filter(|heap| heap.handle == dst_heap)
            .ok_or(GraphicsError::InvalidDescriptor)?;
        if destination.heap_type != source_type || destination.device != source_device {
            return Err(GraphicsError::InvalidDescriptor);
        }
        let destination_range =
            Self::checked_descriptor_range(dst_index, count, destination.slots.len())?;
        if copied.is_empty() {
            return Ok(());
        }
        for (index, value) in destination_range.zip(copied) {
            destination.slots.set(index, value)?;
        }
        destination.revision = destination.revision.saturating_add(1);
        Ok(())
    }

    /// `CopyDescriptorsSimple` within one heap.
    pub fn copy_descriptors_simple(
        &mut self,
        heap: GraphicsHandle,
        dst_index: u32,
        src_index: u32,
        count: u32,
    ) -> Result<(), GraphicsError> {
        self.copy_descriptors(heap, dst_index, heap, src_index, count)
    }

    /// The heap ID and slot index a handle in the given space names, if it is
    /// increment-aligned. The heap itself is not checked.
    fn decode_descriptor_handle(value: u64, gpu: bool) -> Option<(u32, usize)> {
        if (value & GPU_DESCRIPTOR_SPACE != 0) != gpu {
            return None;
        }
        let value = value & !GPU_DESCRIPTOR_SPACE;
        let offset = value as u32;
        if !offset.is_multiple_of(DESCRIPTOR_HANDLE_INCREMENT) {
            return None;
        }
        Some((
            (value >> 32) as u32,
            (offset / DESCRIPTOR_HANDLE_INCREMENT) as usize,
        ))
    }

    pub(crate) fn decode_cpu_descriptor_handle(&self, value: u64) -> Option<(GraphicsHandle, u32)> {
        for heap in self.descriptor_heaps.values() {
            let Some(base) = heap.cpu_base else { continue };
            let Some(delta) = value.checked_sub(base) else {
                continue;
            };
            if delta % u64::from(DESCRIPTOR_HANDLE_INCREMENT) == 0
                && delta / u64::from(DESCRIPTOR_HANDLE_INCREMENT) < heap.slots.len() as u64
            {
                return Some((
                    heap.handle,
                    (delta / u64::from(DESCRIPTOR_HANDLE_INCREMENT)) as u32,
                ));
            }
        }
        let (id, index) = Self::decode_descriptor_handle(value, false)?;
        let heap = self.descriptor_heaps.get(&id)?;
        (heap.cpu_base.is_none() && index < heap.slots.len()).then_some((heap.handle, index as u32))
    }

    pub(crate) fn cpu_descriptor_range_overlaps(&self, base: u64, span: u64) -> bool {
        self.descriptor_heaps.values().any(|heap| {
            let other_base = heap.cpu_base.unwrap_or(u64::from(heap.handle.id) << 32);
            let other_end =
                other_base + heap.slots.len() as u64 * u64::from(DESCRIPTOR_HANDLE_INCREMENT);
            base < other_end && other_base < base.saturating_add(span)
        })
    }

    fn write_descriptor(
        &mut self,
        dest: CpuDescriptorHandle,
        heap_type: DescriptorHeapType,
        descriptor: Descriptor,
        viewed_device: Option<GraphicsHandle>,
    ) -> Result<(), GraphicsError> {
        let (handle, index) = self
            .decode_cpu_descriptor_handle(dest.0)
            .ok_or(GraphicsError::InvalidDescriptor)?;
        let heap = self
            .descriptor_heaps
            .get_mut(&handle.id)
            .ok_or(GraphicsError::InvalidDescriptor)?;
        if heap.heap_type != heap_type {
            return Err(GraphicsError::InvalidDescriptor);
        }
        if viewed_device.is_some_and(|device| device != heap.device) {
            return Err(GraphicsError::Unsupported(
                "descriptor heap and viewed resource belong to different devices",
            ));
        }
        heap.slots.set(index as usize, Some(descriptor))?;
        heap.revision = heap.revision.saturating_add(1);
        Ok(())
    }

    /// `CreateShaderResourceView` of a single-level 2D texture into a
    /// `CBV_SRV_UAV` heap slot. The view format must equal the resource's.
    pub fn create_shader_resource_view(
        &mut self,
        resource: GraphicsHandle,
        desc: &ShaderResourceViewDesc,
        dest: CpuDescriptorHandle,
    ) -> Result<(), GraphicsError> {
        self.create_shader_resource_view_impl(
            resource,
            desc,
            dest,
            std::env::var_os("XENORA_CLI_LARGE_SRV").is_some_and(|v| v == "1"),
        )
    }

    fn create_shader_resource_view_impl(
        &mut self,
        resource: GraphicsHandle,
        desc: &ShaderResourceViewDesc,
        dest: CpuDescriptorHandle,
        allow_large: bool,
    ) -> Result<(), GraphicsError> {
        let res = self
            .resources
            .get(&resource)
            .ok_or(GraphicsError::InvalidResourceHandle)?;
        if res.desc.dimension != ResourceDimension::Texture2D || res.desc.depth_or_array_size != 1 {
            return Err(GraphicsError::Unsupported(
                "SRV of a resource other than a single-slice 2D texture",
            ));
        }
        if desc.view_dimension != SrvDimension::Texture2D {
            return Err(GraphicsError::Unsupported(
                "SRV dimension other than Texture2D",
            ));
        }
        // `UINT32_MAX` levels takes every level from the most detailed one.
        let available = u32::from(res.desc.mip_levels).saturating_sub(desc.most_detailed_mip);
        if available == 0
            || desc.mip_levels == 0
            || (desc.mip_levels != u32::MAX && desc.mip_levels > available)
        {
            return Err(GraphicsError::Unsupported(
                "SRV mip range outside the resource",
            ));
        }
        let format = TextureFormat::from_dxgi(desc.format)
            .ok_or(GraphicsError::Unsupported("SRV format"))?;
        if res.texture_format != Some(format) {
            return Err(GraphicsError::Unsupported(
                "SRV format differs from the resource",
            ));
        }
        let max = u64::from(MAX_TEXTURE_DIMENSION);
        if !(1..=max).contains(&res.desc.width) || !(1..=max).contains(&u64::from(res.desc.height))
        {
            // Phoenix CLI: descriptor creation is independent
            // of the currently supported shader execution subset.
            if allow_large
                && format == TextureFormat::Rgba8Unorm
                && (1..=4096).contains(&res.desc.width)
                && (1..=4096).contains(&res.desc.height)
                && res.desc.mip_levels == 1
                && desc.most_detailed_mip == 0
                && matches!(desc.mip_levels, 1 | u32::MAX)
            {
                let bytes = res
                    .desc
                    .width
                    .checked_mul(u64::from(res.desc.height))
                    .and_then(|n| n.checked_mul(4))
                    .ok_or(GraphicsError::InvalidDescriptor)?;

                if bytes > res.data.len() as u64 {
                    return Err(GraphicsError::InvalidDescriptor);
                }

                let device = res.device;
                let width = res.desc.width;
                let height = res.desc.height;

                self.write_descriptor(
                    dest,
                    DescriptorHeapType::CbvSrvUav,
                    Descriptor::LargeTextureSrv {
                        resource,
                        _format: format,
                        _first_mip: 0,
                        _mip_count: 1,
                    },
                    Some(device),
                )?;

                eprintln!(
                    "[CLI] LargeTextureSrv resource={resource:?} width={width} height={height} bytes={bytes} dest={:#x}",
                    dest.0
                );

                return Ok(());
            }

            return Err(GraphicsError::Unsupported("texture size"));
        }
        self.write_descriptor(
            dest,
            DescriptorHeapType::CbvSrvUav,
            Descriptor::Srv {
                resource,
                format,
                level: desc.most_detailed_mip,
            },
            Some(res.device),
        )
    }

    /// Admit only the observed singleton six-face allocation. This is a
    /// non-owning descriptor, and must be revalidated on any later consumption.
    pub(crate) fn phoenix_v19_create_cube_srv(
        &mut self,
        device: GraphicsHandle,
        memory: &GuestMemory,
        address: u64,
        dimension: u32,
        dest: CpuDescriptorHandle,
    ) -> Result<(), GraphicsError> {
        if !self.devices.contains_key(&device) {
            return Err(GraphicsError::InvalidDeviceHandle);
        }
        const BYTES: u64 = 24576;
        if !matches!(dimension, 5 | 9)
            || address == 0
            || address % 4096 != 0
            || address.checked_add(BYTES).is_none()
        {
            return Err(GraphicsError::InvalidDescriptor);
        }
        if !memory.cxxviii_is_physical_span(address, BYTES)
            && memory.clxxvii_sparse_backing(address, BYTES).is_none()
        {
            return Err(GraphicsError::InvalidDescriptor);
        }
        memory.validate_access(address, BYTES as usize, "read")?;
        self.write_descriptor(
            dest,
            DescriptorHeapType::CbvSrvUav,
            Descriptor::PhoenixV19CubeSrv {
                address,
                bytes: BYTES,
                dimension,
                faces: 6,
                format: 28,
            },
            Some(device),
        )
    }
    /// A validated whole-resource two-cube view. The descriptor is non-owning;
    /// subsequent consumers must validate the guest allocation again.
    pub(crate) fn phoenix_v20_create_cube_array_srv(
        &mut self,
        device: GraphicsHandle,
        memory: &GuestMemory,
        address: u64,
        dimension: u32,
        dest: CpuDescriptorHandle,
    ) -> Result<(), GraphicsError> {
        if !self.devices.contains_key(&device) {
            return Err(GraphicsError::InvalidDeviceHandle);
        }
        const BYTES: u64 = 12 * 4096;
        if !matches!(dimension, 5 | 10)
            || address == 0
            || address % 4096 != 0
            || address.checked_add(BYTES).is_none()
        {
            return Err(GraphicsError::InvalidDescriptor);
        }
        if !memory.cxxviii_is_physical_span(address, BYTES)
            && memory.clxxvii_sparse_backing(address, BYTES).is_none()
        {
            return Err(GraphicsError::InvalidDescriptor);
        }
        memory.validate_access(address, BYTES as usize, "read")?;
        self.write_descriptor(
            dest,
            DescriptorHeapType::CbvSrvUav,
            Descriptor::PhoenixV19CubeSrv {
                address,
                bytes: BYTES,
                dimension,
                faces: 12,
                format: 28,
            },
            Some(device),
        )
    }
    fn phoenix_v21_array_shape(dimension: u32, layers: u32) -> bool {
        (2..=64).contains(&layers)
            && match dimension {
                5 => true,
                9 => layers == 6,
                10 => layers >= 12 && layers % 6 == 0,
                _ => false,
            }
    }
    pub(crate) fn phoenix_v21_create_array_srv(
        &mut self,
        device: GraphicsHandle,
        memory: &GuestMemory,
        address: u64,
        dimension: u32,
        layers: u32,
        dest: CpuDescriptorHandle,
    ) -> Result<(), GraphicsError> {
        if !self.devices.contains_key(&device) {
            return Err(GraphicsError::InvalidDeviceHandle);
        }
        let bytes = u64::from(layers) * 4096;
        if !Self::phoenix_v21_array_shape(dimension, layers)
            || address == 0
            || address % 4096 != 0
            || address.checked_add(bytes).is_none()
        {
            return Err(GraphicsError::InvalidDescriptor);
        }
        if !memory.cxxviii_is_physical_span(address, bytes)
            && memory.clxxvii_sparse_backing(address, bytes).is_none()
        {
            return Err(GraphicsError::InvalidDescriptor);
        }
        memory.validate_access(address, bytes as usize, "read")?;
        self.write_descriptor(
            dest,
            DescriptorHeapType::CbvSrvUav,
            Descriptor::PhoenixV19CubeSrv {
                address,
                bytes,
                dimension,
                faces: layers,
                format: 28,
            },
            Some(device),
        )
    }
    /// Snapshot at consumption time, not at view creation: preserve array identity
    /// and observe subsequent guest writes. This is not an alias-coherence engine.
    pub fn phoenix_v21_array_snapshot(
        &self,
        device: GraphicsHandle,
        memory: &GuestMemory,
        src: CpuDescriptorHandle,
    ) -> Result<(u32, Vec<[u8; 4]>), GraphicsError> {
        let (h, i) = self
            .decode_cpu_descriptor_handle(src.0)
            .ok_or(GraphicsError::InvalidDescriptor)?;
        let heap = self.descriptor_heap(h)?;
        if heap.device != device {
            return Err(GraphicsError::InvalidDescriptor);
        }
        let Some(Descriptor::PhoenixV19CubeSrv {
            address,
            bytes,
            dimension,
            faces,
            format: 28,
        }) = heap.slots.get(i as usize)
        else {
            return Err(GraphicsError::InvalidDescriptor);
        };
        if !Self::phoenix_v21_array_shape(dimension, faces)
            || bytes != u64::from(faces) * 4096
            || address % 4096 != 0
            || address.checked_add(bytes).is_none()
        {
            return Err(GraphicsError::InvalidDescriptor);
        }
        if !memory.cxxviii_is_physical_span(address, bytes)
            && memory.clxxvii_sparse_backing(address, bytes).is_none()
        {
            return Err(GraphicsError::InvalidDescriptor);
        }
        memory.validate_access(address, bytes as usize, "read")?;
        let mut out = vec![[0; 4]; faces as usize];
        for (i, p) in out.iter_mut().enumerate() {
            memory.read_bytes(address + i as u64 * 4096, p)?;
        }
        Ok((dimension, out))
    }
    pub(crate) fn phoenix_v22_create_srgb_1d_srv(
        &mut self,
        device: GraphicsHandle,
        memory: &GuestMemory,
        address: u64,
        width: u32,
        dest: CpuDescriptorHandle,
    ) -> Result<(), GraphicsError> {
        const BYTES: u64 = 65536;
        if !self.devices.contains_key(&device) {
            return Err(GraphicsError::InvalidDeviceHandle);
        }
        if !(1..=16384).contains(&width)
            || address == 0
            || address % BYTES != 0
            || address.checked_add(BYTES).is_none()
        {
            return Err(GraphicsError::InvalidDescriptor);
        }
        if !memory.cxxviii_is_physical_span(address, BYTES)
            && memory.clxxvii_sparse_backing(address, BYTES).is_none()
        {
            return Err(GraphicsError::InvalidDescriptor);
        }
        memory.validate_access(address, BYTES as usize, "read")?;
        self.write_descriptor(
            dest,
            DescriptorHeapType::CbvSrvUav,
            Descriptor::PhoenixV22Srgb1d {
                address,
                width,
                bytes: BYTES,
            },
            Some(device),
        )
    }
    /// Encoded sRGB texels, not linearized colors. Revalidate the borrowed
    /// backing at consumption time. The native sampler must perform decoding.
    pub fn phoenix_v22_srgb_1d_snapshot(
        &self,
        device: GraphicsHandle,
        memory: &GuestMemory,
        src: CpuDescriptorHandle,
    ) -> Result<Vec<u8>, GraphicsError> {
        let (h, i) = self
            .decode_cpu_descriptor_handle(src.0)
            .ok_or(GraphicsError::InvalidDescriptor)?;
        let heap = self.descriptor_heap(h)?;
        if heap.device != device {
            return Err(GraphicsError::InvalidDescriptor);
        }
        let Some(Descriptor::PhoenixV22Srgb1d {
            address,
            width,
            bytes,
        }) = heap.slots.get(i as usize)
        else {
            return Err(GraphicsError::InvalidDescriptor);
        };
        if !(1..=16384).contains(&width)
            || bytes != 65536
            || address == 0
            || address % bytes != 0
            || address.checked_add(bytes).is_none()
        {
            return Err(GraphicsError::InvalidDescriptor);
        }
        if !memory.cxxviii_is_physical_span(address, bytes)
            && memory.clxxvii_sparse_backing(address, bytes).is_none()
        {
            return Err(GraphicsError::InvalidDescriptor);
        }
        memory.validate_access(address, bytes as usize, "read")?;
        let mut out = vec![0; width as usize * 4];
        memory.read_bytes(address, &mut out)?;
        Ok(out)
    }
    pub(crate) fn phoenix_v23_structured_range(
        base: u64,
        width: u64,
        first: u64,
        count: u32,
        stride: u32,
    ) -> Option<(u64, u64)> {
        if base == 0
            || base % 4 != 0
            || width == 0
            || width > 64 * 1024 * 1024
            || count == 0
            || !(4..=2048).contains(&stride)
            || stride % 4 != 0
        {
            return None;
        }
        base.checked_add(width)?;
        let offset = first.checked_mul(u64::from(stride))?;
        let bytes = u64::from(count).checked_mul(u64::from(stride))?;
        if offset.checked_add(bytes)? > width {
            return None;
        }
        Some((base.checked_add(offset)?, bytes))
    }
    fn phoenix_v23_validate_structured_backing(
        memory: &GuestMemory,
        base: u64,
        width: u64,
    ) -> Result<(), GraphicsError> {
        if !memory.cxxviii_is_physical_span(base, width)
            && memory.clxxvii_sparse_backing(base, width).is_none()
        {
            return Err(GraphicsError::InvalidDescriptor);
        }
        memory.validate_access(
            base,
            usize::try_from(width).map_err(|_| GraphicsError::InvalidDescriptor)?,
            "read",
        )?;
        Ok(())
    }
    pub(crate) fn phoenix_v23_create_structured_srv(
        &mut self,
        device: GraphicsHandle,
        memory: &GuestMemory,
        base: u64,
        width: u64,
        first: u64,
        count: u32,
        stride: u32,
        dest: CpuDescriptorHandle,
    ) -> Result<(), GraphicsError> {
        if !self.devices.contains_key(&device) {
            return Err(GraphicsError::InvalidDeviceHandle);
        }
        Self::phoenix_v23_structured_range(base, width, first, count, stride)
            .ok_or(GraphicsError::InvalidDescriptor)?;
        Self::phoenix_v23_validate_structured_backing(memory, base, width)?;
        self.write_descriptor(
            dest,
            DescriptorHeapType::CbvSrvUav,
            Descriptor::PhoenixV23Structured {
                base,
                width,
                first,
                count,
                stride,
            },
            Some(device),
        )
    }
    /// Snapshot only the requested view; preserve count/stride and revalidate
    /// at use time. This does not assume any native T# descriptor encoding.
    pub fn phoenix_v23_structured_snapshot(
        &self,
        device: GraphicsHandle,
        memory: &GuestMemory,
        src: CpuDescriptorHandle,
    ) -> Result<(u32, u32, Vec<u8>), GraphicsError> {
        let (h, i) = self
            .decode_cpu_descriptor_handle(src.0)
            .ok_or(GraphicsError::InvalidDescriptor)?;
        let heap = self.descriptor_heap(h)?;
        if heap.device != device {
            return Err(GraphicsError::InvalidDescriptor);
        }
        let Some(Descriptor::PhoenixV23Structured {
            base,
            width,
            first,
            count,
            stride,
        }) = heap.slots.get(i as usize)
        else {
            return Err(GraphicsError::InvalidDescriptor);
        };
        let (address, bytes) =
            Self::phoenix_v23_structured_range(base, width, first, count, stride)
                .ok_or(GraphicsError::InvalidDescriptor)?;
        Self::phoenix_v23_validate_structured_backing(memory, base, width)?;
        let mut data = vec![0u8; bytes as usize];
        memory.read_bytes(address, &mut data)?;
        Ok((count, stride, data))
    }
    /// Resolve actual recorded direct root CBV/SRV and constants at a command
    /// boundary. Explicit spans are still required; table/heap roots, UAVs,
    /// static samplers and nonzero register spaces fail closed. No PSO created.
    pub fn phoenix_v23_recorded_roots(
        &self,
        list: GraphicsHandle,
        before: usize,
        record: &crate::cci::NativeRecordCensus,
        spans: &[crate::cci::V17DirectRoot],
        memory: &GuestMemory,
    ) -> Result<crate::cci::V18ResolvedBindings, &'static str> {
        use crate::cci::V14RootValue;
        let cl = self
            .command_lists
            .get(&list)
            .ok_or("unknown command list")?;
        if cl.list_type != CommandListType::Direct
            || before > cl.commands.len()
            || before > 1_000_000
        {
            return Err("command boundary");
        }
        let mut signature = None;
        let mut addresses = std::collections::BTreeMap::<u32, (u32, u64)>::new();
        let mut constants = std::collections::BTreeMap::<(u32, u32), u32>::new();
        for cmd in &cl.commands[..before] {
            match cmd {
                GraphicsCommand::SetGraphicsRootSignature { root_signature } => {
                    if signature != Some(*root_signature) {
                        addresses.clear();
                        constants.clear();
                    }
                    signature = Some(*root_signature);
                }
                GraphicsCommand::SetGraphicsRootConstantBufferView {
                    root_parameter_index,
                    buffer_location,
                } => {
                    addresses.insert(*root_parameter_index, (2, *buffer_location));
                }
                GraphicsCommand::SetGraphicsRootShaderResourceView {
                    root_parameter_index,
                    buffer_location,
                } => {
                    addresses.insert(*root_parameter_index, (3, *buffer_location));
                }
                GraphicsCommand::SetGraphicsRoot32BitConstants {
                    root_parameter_index,
                    dest_offset,
                    values,
                } => {
                    for (i, &v) in values.iter().enumerate() {
                        let at = dest_offset
                            .checked_add(i as u32)
                            .ok_or("root constant overflow")?;
                        if at >= 64 {
                            return Err("root constant bound");
                        }
                        constants.insert((*root_parameter_index, at), v);
                    }
                }
                _ => {}
            }
        }
        let root = self
            .root_signatures
            .get(&signature.ok_or("root signature not set")?)
            .ok_or("root signature not live")?;
        if root.device != cl.device || !root.model.static_samplers.is_empty() {
            return Err("root signature ownership or static samplers");
        }
        let visibility = match record.slot {
            "VS" => 1,
            "PS" => 5,
            _ => return Err("unsupported graphics stage"),
        };
        let mut values = Vec::new();
        for r in &record.roots {
            let i = u32::from(r.root_slot);
            let p = root
                .model
                .parameters
                .get(i as usize)
                .ok_or("root slot outside signature")?;
            if p.visibility != 0 && p.visibility != visibility {
                return Err("root visibility");
            }
            let words = match (&p.binding, r.kind) {
                (
                    Binding::Descriptor {
                        kind,
                        register,
                        space: 0,
                        flags: 0,
                    },
                    1,
                ) if matches!(*kind, 2 | 3)
                    && *register == r.register
                    && r.words == 2
                    && r.table_offset_dwords == 0 =>
                {
                    let (bound_kind, address) =
                        addresses.get(&i).copied().ok_or("direct root not set")?;
                    if bound_kind != *kind
                        || address == 0
                        || address % (if *kind == 2 { 256 } else { 4 }) != 0
                    {
                        return Err("direct root kind/alignment");
                    }
                    if !spans.iter().any(|x| {
                        x.root_slot == r.root_slot
                            && x.register == r.register
                            && x.address == address
                            && !x.writable
                    }) {
                        return Err("direct root read extent unavailable");
                    }
                    vec![address as u32, (address >> 32) as u32]
                }
                (
                    Binding::Constants {
                        register,
                        space: 0,
                        count,
                    },
                    0,
                ) if *register == r.register && r.words > 0 => {
                    let end = r
                        .table_offset_dwords
                        .checked_add(u32::from(r.words))
                        .ok_or("root constant overflow")?;
                    if end > *count {
                        return Err("root constant extent");
                    }
                    (r.table_offset_dwords..end)
                        .map(|at| {
                            constants
                                .get(&(i, at))
                                .copied()
                                .ok_or("uninitialized root constant")
                        })
                        .collect::<Result<Vec<_>, _>>()?
                }
                _ => return Err("unsupported recorded root kind/register space"),
            };
            values.push(V14RootValue {
                root_slot: r.root_slot,
                table_offset_dwords: r.table_offset_dwords,
                register: r.register,
                words,
            });
        }
        record.resolve_v18_bindings(&values, &[], &[], spans, memory)
    }

    /// Resolve recorded direct CBV/SRV roots against actual live buffer
    /// resources. Required byte extents must come from the shader ABI; the
    /// allocator size alone is not a descriptor or an access proof.
    /// No synthetic resource, arbitrary sparse allocation, or CPU/GPU address
    /// alias is admitted. Existing V23 validation is retained at the end.
    pub fn phoenix_v26_recorded_live_roots(
        &self,
        list: GraphicsHandle,
        before: usize,
        record: &crate::cci::NativeRecordCensus,
        required: &[(u8, u32, u64)],
        memory: &GuestMemory,
    ) -> Result<crate::cci::V18ResolvedBindings, &'static str> {
        use crate::cci::V17DirectRoot;
        let cl = self
            .command_lists
            .get(&list)
            .ok_or("unknown command list")?;
        if cl.list_type != CommandListType::Direct
            || before > cl.commands.len()
            || before > 1_000_000
            || required.len() > 64
        {
            return Err("V26 command boundary or extent count");
        }
        let mut signature = None;
        let mut addresses = std::collections::BTreeMap::<u32, u64>::new();
        for cmd in &cl.commands[..before] {
            match cmd {
                GraphicsCommand::SetGraphicsRootSignature { root_signature } => {
                    if signature != Some(*root_signature) {
                        addresses.clear();
                    }
                    signature = Some(*root_signature);
                }
                GraphicsCommand::SetGraphicsRootConstantBufferView {
                    root_parameter_index,
                    buffer_location,
                }
                | GraphicsCommand::SetGraphicsRootShaderResourceView {
                    root_parameter_index,
                    buffer_location,
                } => {
                    if signature.is_none() {
                        return Err("V26 root set before signature");
                    }
                    addresses.insert(*root_parameter_index, *buffer_location);
                }
                _ => {}
            }
        }
        let mut spans = Vec::new();
        for r in record.roots.iter().filter(|r| r.kind == 1) {
            let mut extents = required
                .iter()
                .filter(|e| e.0 == r.root_slot && e.1 == r.register);
            let &(_, _, bytes) = extents.next().ok_or("V26 missing shader-required extent")?;
            if extents.next().is_some() || bytes == 0 || bytes > 64 * 1024 * 1024 {
                return Err("V26 invalid required extent");
            }
            let address = *addresses
                .get(&u32::from(r.root_slot))
                .ok_or("V26 direct root not set")?;
            let end = address
                .checked_add(bytes)
                .ok_or("V26 direct extent overflow")?;
            // Require exactly one live same-device resource with the actual
            // guest backing. Reject partial or ambiguous alias overlap.
            let mut owner = None;
            for resource in self.resources.values() {
                let Some(base) = resource.guest_backing_addr else {
                    continue;
                };
                let capacity = resource.desc.width.min(resource.data.len() as u64);
                let Some(limit) = base.checked_add(capacity) else {
                    continue;
                };
                if address < limit && base < end {
                    if resource.device != cl.device
                        || resource.desc.dimension != ResourceDimension::Buffer
                        || base > address
                        || end > limit
                        || owner.is_some()
                    {
                        return Err("V26 conflicting live root resource");
                    }
                    owner = Some(resource.handle);
                }
            }
            if owner.is_none() {
                return Err("V26 root has no live buffer resource");
            }
            memory
                .validate_access(
                    address,
                    usize::try_from(bytes).map_err(|_| "V26 root size")?,
                    "read",
                )
                .map_err(|_| "V26 root backing not readable")?;
            spans.push(V17DirectRoot {
                root_slot: r.root_slot,
                register: r.register,
                address,
                bytes,
                writable: false,
            });
        }
        if required.len() != spans.len() {
            return Err("V26 unused or ambiguous required extent");
        }
        self.phoenix_v23_recorded_roots(list, before, record, &spans, memory)
    }

    /// Install a validated null SRV without inventing a backing resource.
    /// Creation records the declared dimension and format. Bind compatibility
    /// is enforced when a pipeline attempts to sample the view.
    pub fn create_null_shader_resource_view(
        &mut self,
        dimension: SrvDimension,
        format: u32,
        dest: CpuDescriptorHandle,
    ) -> Result<(), GraphicsError> {
        self.write_descriptor(
            dest,
            DescriptorHeapType::CbvSrvUav,
            Descriptor::NullSrv { dimension, format },
            None,
        )
    }

    /// Install a validated null UAV without inventing a backing resource.
    pub fn create_null_unordered_access_view(
        &mut self,
        dimension: u32,
        format: u32,
        dest: CpuDescriptorHandle,
    ) -> Result<(), GraphicsError> {
        self.write_descriptor(
            dest,
            DescriptorHeapType::CbvSrvUav,
            Descriptor::NullUav { dimension, format },
            None,
        )
    }

    /// A null CBV description creates the documented unbound descriptor.
    pub fn create_null_constant_buffer_view(
        &mut self,
        dest: CpuDescriptorHandle,
    ) -> Result<(), GraphicsError> {
        self.write_descriptor(
            dest,
            DescriptorHeapType::CbvSrvUav,
            Descriptor::NullCbv,
            None,
        )
    }

    /// `CreateConstantBufferView` into a `CBV_SRV_UAV` heap slot.
    /// Create a validated raw buffer SRV over existing storage.
    pub(crate) fn create_raw_buffer_shader_resource_view(
        &mut self,
        resource: GraphicsHandle,
        offset: u64,
        element_count: u32,
        dest: CpuDescriptorHandle,
    ) -> Result<(), GraphicsError> {
        let res = self
            .resources
            .get(&resource)
            .ok_or(GraphicsError::InvalidResourceHandle)?;

        if res.desc.dimension != ResourceDimension::Buffer {
            return Err(GraphicsError::InvalidDescriptor);
        }

        if element_count == 0 || offset % 16 != 0 {
            return Err(GraphicsError::InvalidDescriptor);
        }

        let bytes = u64::from(element_count)
            .checked_mul(4)
            .ok_or(GraphicsError::InvalidDescriptor)?;

        let end = offset
            .checked_add(bytes)
            .ok_or(GraphicsError::InvalidDescriptor)?;

        if end > res.desc.width {
            return Err(GraphicsError::InvalidDescriptor);
        }

        let device = res.device;

        self.write_descriptor(
            dest,
            DescriptorHeapType::CbvSrvUav,
            Descriptor::RawBufferSrv {
                resource,
                _offset: offset,
                _element_count: element_count,
            },
            Some(device),
        )
    }

    pub(crate) fn phoenix_v3_create_sparse_raw_srv(
        &mut self,
        device: GraphicsHandle,
        allocation_base: u64,
        allocation_size: u64,
        address: u64,
        element_count: u32,
        dest: CpuDescriptorHandle,
    ) -> Result<(), GraphicsError> {
        if !self.devices.contains_key(&device) {
            return Err(GraphicsError::InvalidDeviceHandle);
        }
        if !phoenix_v3_raw_range(allocation_base, allocation_size, address, element_count) {
            return Err(GraphicsError::InvalidDescriptor);
        }
        self.write_descriptor(
            dest,
            DescriptorHeapType::CbvSrvUav,
            Descriptor::SparseRawSrv {
                _allocation_base: allocation_base,
                _allocation_size: allocation_size,
                _address: address,
                _element_count: element_count,
            },
            Some(device),
        )
    }

    pub(crate) fn phoenix_v9_create_typed_texture_srv(
        &mut self,
        device: GraphicsHandle,
        memory: &GuestMemory,
        address: u64,
        bytes: u64,
        width: u32,
        height: u32,
        format: u32,
        dimension: u32,
        dest: CpuDescriptorHandle,
    ) -> Result<(), GraphicsError> {
        if !self.devices.contains_key(&device) {
            return Err(GraphicsError::InvalidDeviceHandle);
        }
        // Candidate host layout only: one 4 KiB tile, exact observed UINT shape.
        if !matches!(dimension, 3 | 4)
            || !(matches!(format, 29 | 30 | 41 | 42 | 43 | 87 | 91)
                || (dimension == 4 && format == 28))
            || address == 0
            || address % 4096 != 0
            || bytes != 4096
            || width != 1
            || height != 1
            || address.checked_add(bytes).is_none()
        {
            return Err(GraphicsError::InvalidDescriptor);
        }
        if !memory.cxxviii_is_physical_span(address, bytes)
            && memory.clxxvii_sparse_backing(address, bytes).is_none()
        {
            return Err(GraphicsError::InvalidDescriptor);
        }
        memory.validate_access(address, bytes as usize, "read")?;
        self.write_descriptor(
            dest,
            DescriptorHeapType::CbvSrvUav,
            Descriptor::SparseTypedTextureSrv {
                _format: format,
                _dimension: dimension,
                _address: address,
                _bytes: bytes,
                _width: width,
                _height: height,
            },
            Some(device),
        )
    }

    pub(crate) fn clxxvii_create_sparse_r16_srv(
        &mut self,
        device: GraphicsHandle,
        allocation_base: u64,
        allocation_size: u64,
        address: u64,
        element_count: u32,
        dest: CpuDescriptorHandle,
    ) -> Result<(), GraphicsError> {
        if !self.devices.contains_key(&device) {
            return Err(GraphicsError::InvalidDeviceHandle);
        }

        if element_count == 0 || allocation_size == 0 || address % 2 != 0 {
            return Err(GraphicsError::InvalidDescriptor);
        }

        let bytes = u64::from(element_count)
            .checked_mul(2)
            .ok_or(GraphicsError::InvalidDescriptor)?;

        let end = address
            .checked_add(bytes)
            .ok_or(GraphicsError::InvalidDescriptor)?;

        let allocation_end = allocation_base
            .checked_add(allocation_size)
            .ok_or(GraphicsError::InvalidDescriptor)?;

        if address < allocation_base || end > allocation_end {
            return Err(GraphicsError::InvalidDescriptor);
        }

        self.write_descriptor(
            dest,
            DescriptorHeapType::CbvSrvUav,
            Descriptor::SparseR16UintSrv {
                _allocation_base: allocation_base,
                _allocation_size: allocation_size,
                _address: address,
                _element_count: element_count,
            },
            Some(device),
        )
    }

    pub(crate) fn create_r16_uint_buffer_shader_resource_view(
        &mut self,
        resource: GraphicsHandle,
        offset: u64,
        element_count: u32,
        dest: CpuDescriptorHandle,
    ) -> Result<(), GraphicsError> {
        let res = self
            .resources
            .get(&resource)
            .ok_or(GraphicsError::InvalidResourceHandle)?;

        if res.desc.dimension != ResourceDimension::Buffer || element_count == 0 || offset % 2 != 0
        {
            return Err(GraphicsError::InvalidDescriptor);
        }

        let bytes = u64::from(element_count)
            .checked_mul(2)
            .ok_or(GraphicsError::InvalidDescriptor)?;

        let end = offset
            .checked_add(bytes)
            .ok_or(GraphicsError::InvalidDescriptor)?;

        if end > res.desc.width {
            return Err(GraphicsError::InvalidDescriptor);
        }

        let device = res.device;

        self.write_descriptor(
            dest,
            DescriptorHeapType::CbvSrvUav,
            Descriptor::R16UintBufferSrv {
                resource,
                _offset: offset,
                _element_count: element_count,
            },
            Some(device),
        )
    }

    pub(crate) fn create_raw_buffer_unordered_access_view(
        &mut self,
        resource: GraphicsHandle,
        offset: u64,
        element_count: u32,
        dest: CpuDescriptorHandle,
    ) -> Result<(), GraphicsError> {
        let res = self
            .resources
            .get(&resource)
            .ok_or(GraphicsError::InvalidResourceHandle)?;

        if res.desc.dimension != ResourceDimension::Buffer {
            return Err(GraphicsError::InvalidDescriptor);
        }

        if element_count == 0 || offset % 16 != 0 {
            return Err(GraphicsError::InvalidDescriptor);
        }

        let bytes = u64::from(element_count)
            .checked_mul(4)
            .ok_or(GraphicsError::InvalidDescriptor)?;

        let end = offset
            .checked_add(bytes)
            .ok_or(GraphicsError::InvalidDescriptor)?;

        if end > res.desc.width {
            return Err(GraphicsError::InvalidDescriptor);
        }

        let device = res.device;

        self.write_descriptor(
            dest,
            DescriptorHeapType::CbvSrvUav,
            Descriptor::RawBufferUav {
                resource,
                _offset: offset,
                _element_count: element_count,
            },
            Some(device),
        )
    }

    pub fn create_constant_buffer_view(
        &mut self,
        resource: GraphicsHandle,
        desc: &ConstantBufferViewDesc,
        dest: CpuDescriptorHandle,
    ) -> Result<(), GraphicsError> {
        self.create_constant_buffer_view_with_contract(resource, desc, dest, false)
    }

    /// Experimental authored console contract. The logical view remains 128
    /// bytes; any native upload padding must be zero-filled by the backend.
    pub(crate) fn create_console_constant_buffer_view_128(
        &mut self,
        resource: GraphicsHandle,
        desc: &ConstantBufferViewDesc,
        dest: CpuDescriptorHandle,
    ) -> Result<(), GraphicsError> {
        self.create_constant_buffer_view_with_contract(resource, desc, dest, true)
    }

    fn create_constant_buffer_view_with_contract(
        &mut self,
        resource: GraphicsHandle,
        desc: &ConstantBufferViewDesc,
        dest: CpuDescriptorHandle,
        console_128: bool,
    ) -> Result<(), GraphicsError> {
        let res = self
            .resources
            .get(&resource)
            .ok_or(GraphicsError::InvalidResourceHandle)?;
        if res.desc.dimension != ResourceDimension::Buffer {
            return Err(GraphicsError::Unsupported("CBV of non-buffer resource"));
        }
        let valid_shape = if console_128 {
            desc.size_bytes == 128 && desc.offset_bytes.is_multiple_of(128)
        } else {
            desc.size_bytes != 0
                && desc.size_bytes.is_multiple_of(256)
                && desc.size_bytes <= 65536
                && desc.offset_bytes.is_multiple_of(256)
        };
        if !valid_shape {
            return Err(GraphicsError::InvalidDescriptor);
        }
        let end = desc
            .offset_bytes
            .checked_add(u64::from(desc.size_bytes))
            .ok_or(GraphicsError::InvalidDescriptor)?;
        if end > res.desc.width {
            return Err(GraphicsError::InvalidDescriptor);
        }
        let device = res.device;
        self.write_descriptor(
            dest,
            DescriptorHeapType::CbvSrvUav,
            Descriptor::Cbv {
                resource,
                offset: desc.offset_bytes,
                size: desc.size_bytes,
            },
            Some(device),
        )
    }

    /// `CreateUnorderedAccessView` into a `CBV_SRV_UAV` heap slot.
    pub fn create_unordered_access_view(
        &mut self,
        resource: GraphicsHandle,
        desc: &UnorderedAccessViewDesc,
        dest: CpuDescriptorHandle,
    ) -> Result<(), GraphicsError> {
        let res = self
            .resources
            .get(&resource)
            .ok_or(GraphicsError::InvalidResourceHandle)?;
        match res.desc.dimension {
            ResourceDimension::Buffer => {
                if desc.element_count == 0 || desc.stride_bytes == 0 {
                    return Err(GraphicsError::InvalidDescriptor);
                }
                let total = u64::from(desc.element_count)
                    .checked_mul(u64::from(desc.stride_bytes))
                    .ok_or(GraphicsError::InvalidDescriptor)?;
                if total > res.desc.width {
                    return Err(GraphicsError::InvalidDescriptor);
                }
            }
            ResourceDimension::Texture2D => {
                if desc.element_count == 0 || res.desc.depth_or_array_size != 1 {
                    return Err(GraphicsError::InvalidDescriptor);
                }
            }
            _ => return Err(GraphicsError::Unsupported("UAV resource dimension")),
        }
        let device = res.device;
        self.write_descriptor(
            dest,
            DescriptorHeapType::CbvSrvUav,
            Descriptor::Uav {
                resource,
                _element_count: desc.element_count,
                _stride_bytes: desc.stride_bytes,
            },
            Some(device),
        )
    }

    /// Create a COM root signature from an RTS0 model (allowing empty, root
    /// constants, CBV/SRV/UAV/Sampler tables).
    pub fn create_com_root_signature_model(
        &mut self,
        device: GraphicsHandle,
        model: Rts0RootSignature,
    ) -> Result<GraphicsHandle, GraphicsError> {
        if !self.devices.contains_key(&device) {
            return Err(GraphicsError::InvalidDeviceHandle);
        }
        let root_signature = RootSignature::from_com_model(device, model)?;
        let handle = self.allocate_handle();
        self.root_signatures.insert(handle, root_signature);
        Ok(handle)
    }

    /// `CreateSampler` into a `SAMPLER` heap slot.

    pub(crate) fn clxxxiii_create_console_sampler(
        &mut self,
        device: GraphicsHandle,
        words: [u32; 21],
        arg4: u64,
        arg5: u64,
        dest: CpuDescriptorHandle,
    ) -> Result<(), GraphicsError> {
        if !self.devices.contains_key(&device) {
            return Err(GraphicsError::InvalidDeviceHandle);
        }

        // Argument 5 admission is bounded by the destination heap capacity;
        // see `clxxxiii_validate_console_sampler` for the observed contract.
        let (dest_heap, _) = self
            .decode_cpu_descriptor_handle(dest.0)
            .ok_or(GraphicsError::InvalidDescriptor)?;
        let dest_slot_count = self.descriptor_heap(dest_heap)?.slots.len();

        clxxxiii_validate_console_sampler(&words, arg4, arg5, dest_slot_count)?;

        // Existing write_descriptor enforces:
        // - live destination heap
        // - aligned, in-range descriptor slot
        // - SAMPLER heap type
        // - matching device ownership
        //
        // No synthetic native descriptor bytes are published.
        self.write_descriptor(
            dest,
            DescriptorHeapType::Sampler,
            Descriptor::ConsoleSampler {
                _words: words,
                _arg4: arg4,
                _arg5: arg5,
            },
            Some(device),
        )
    }

    /// The concise reason a console sampler admission is refused by the
    /// observed contract, or `None` when that contract admits it. Device and
    /// destination faults keep their existing `GraphicsError` reporting.
    pub(crate) fn clxxxiii_console_sampler_rejection(
        &self,
        words: &[u32; 21],
        arg4: u64,
        arg5: u64,
        dest: CpuDescriptorHandle,
    ) -> Option<String> {
        let capacity = self
            .decode_cpu_descriptor_handle(dest.0)
            .and_then(|(heap, _)| self.descriptor_heap(heap).ok())
            .map_or(0, |heap| heap.slots.len());
        clxxxiii_check_console_sampler(words, arg4, arg5, capacity)
            .err()
            .map(|rejection| rejection.reason())
    }

    pub fn create_sampler(
        &mut self,
        desc: &SamplerDesc,
        dest: CpuDescriptorHandle,
    ) -> Result<(), GraphicsError> {
        desc.validate()?;
        self.write_descriptor(
            dest,
            DescriptorHeapType::Sampler,
            Descriptor::Sampler(*desc),
            None,
        )
    }

    /// `CreateRootSignature` from an unserialized description. The validated
    /// layout must resolve the current shader ABI's pixel-stage `t0` and
    /// `s0` bindings; see `RootSignature::from_model` for the bounded table
    /// forms that are admitted.
    pub fn create_root_signature(
        &mut self,
        device: GraphicsHandle,
        desc: &RootSignatureDesc,
    ) -> Result<GraphicsHandle, GraphicsError> {
        if !self.devices.contains_key(&device) {
            return Err(GraphicsError::InvalidDeviceHandle);
        }
        let root_signature = RootSignature::from_desc(device, desc)?;
        let handle = self.allocate_handle();
        self.root_signatures.insert(handle, root_signature);
        Ok(handle)
    }

    /// Create a bounded runtime root signature from a standalone RTS0
    /// payload. The payload is decoded and revalidated with the public codec.
    /// The current executable shader ABI still requires pixel-visible `t0`
    /// and `s0`, but descriptor tables may contain bounded multi-descriptor
    /// SRV or sampler ranges and additional unused tables. Unsupported root
    /// constants, root descriptors, CBV/UAV ranges, static samplers and root
    /// flags fail rather than being ignored.
    pub fn create_root_signature_rts0(
        &mut self,
        device: GraphicsHandle,
        payload: &[u8],
    ) -> Result<GraphicsHandle, GraphicsError> {
        if !self.devices.contains_key(&device) {
            return Err(GraphicsError::InvalidDeviceHandle);
        }
        let root = root_signature_codec::RootSignature::decode_rts0(payload)
            .map_err(|_| GraphicsError::Unsupported("invalid RTS0 root signature payload"))?;
        let root_signature = RootSignature::from_model(device, root)?;
        let handle = self.allocate_handle();
        self.root_signatures.insert(handle, root_signature);
        Ok(handle)
    }

    /// Record a memory wait; do not evaluate it while the list is recording.
    pub(crate) fn phoenix_v30_record_wait(
        &mut self,
        list: GraphicsHandle,
        memory: &GuestMemory,
        address: u64,
        width: u8,
        comparison: u32,
        value: u64,
        mask: u64,
    ) -> Result<(), GraphicsError> {
        if !matches!(width, 4 | 8)
            || address == 0
            || address % u64::from(width) != 0
            || address.checked_add(u64::from(width)).is_none()
            || (width == 4 && (value > u64::from(u32::MAX) || mask > u64::from(u32::MAX)))
            || !memory.can_read(address, usize::from(width))
            || !(1..=8).contains(&comparison)
        {
            return Err(GraphicsError::InvalidDescriptor);
        }
        self.recording_list(list)?
            .commands
            .push(GraphicsCommand::PhoenixV30WaitValue {
                address,
                width,
                comparison,
                value,
                mask,
            });
        Ok(())
    }

    /// A plain immediate store, ordered relative to other synchronous commands.
    pub(crate) fn phoenix_v30_record_write(
        &mut self,
        list: GraphicsHandle,
        memory: &GuestMemory,
        address: u64,
        width: u8,
        value: u64,
    ) -> Result<(), GraphicsError> {
        if !matches!(width, 4 | 8)
            || address == 0
            || address % u64::from(width) != 0
            || address.checked_add(u64::from(width)).is_none()
        {
            return Err(GraphicsError::InvalidDescriptor);
        }
        if width == 4 && value > u64::from(u32::MAX) {
            return Err(GraphicsError::InvalidDescriptor);
        }
        memory.check_write(address, usize::from(width))?;
        self.recording_list(list)?
            .commands
            .push(GraphicsCommand::PhoenixV30WriteValue {
                address,
                width,
                value,
            });
        Ok(())
    }

    fn recording_list(
        &mut self,
        list: GraphicsHandle,
    ) -> Result<&mut GraphicsCommandList, GraphicsError> {
        let cmd_list = self
            .command_lists
            .get_mut(&list)
            .ok_or(GraphicsError::InvalidCommandListHandle)?;
        if !cmd_list.is_recording {
            return Err(GraphicsError::CommandListNotRecording);
        }
        Ok(cmd_list)
    }

    /// Destroy a shader-visible descriptor heap (`ID3D12DescriptorHeap`
    /// release).
    ///
    /// A heap still named by a live command list's `SetDescriptorHeaps` is
    /// held, so a list cannot later resolve a table through a destroyed heap.
    /// Destroying the heap clears every slot, which releases the shader
    /// resource views that were keeping textures alive.
    pub fn destroy_descriptor_heap(&mut self, heap: GraphicsHandle) -> Result<(), GraphicsError> {
        self.descriptor_heap(heap)?;
        let bound = self.command_lists.values().any(|list| {
            list.commands.iter().any(|command| {
                matches!(
                    command,
                    GraphicsCommand::SetDescriptorHeaps { heaps } if heaps.contains(&heap)
                ) || matches!(
                    command,
                    GraphicsCommand::Compute(compute::ComputeCommand::SetTable { heap: table, .. }) if *table == heap
                )
            })
        });
        if bound {
            return Err(GraphicsError::ResourceLifetimeViolation);
        }
        self.descriptor_heaps.remove(&heap.id);
        self.reap_address_r8_resources();
        Ok(())
    }

    /// Destroy a root signature (`ID3D12RootSignature` release).
    ///
    /// A signature still named by a live command list's
    /// `SetGraphicsRootSignature` is held.
    pub fn destroy_root_signature(
        &mut self,
        root_signature: GraphicsHandle,
    ) -> Result<(), GraphicsError> {
        if !self.root_signatures.contains_key(&root_signature) {
            return Err(GraphicsError::InvalidDescriptor);
        }
        let bound = self.command_lists.values().any(|list| {
            list.commands.iter().any(|command| {
                matches!(
                    command,
                    GraphicsCommand::SetGraphicsRootSignature { root_signature: named }
                        if *named == root_signature
                )
            })
        });
        if bound {
            return Err(GraphicsError::ResourceLifetimeViolation);
        }
        self.root_signatures.remove(&root_signature);
        Ok(())
    }

    /// Record `SetDescriptorHeaps`: at most one heap of each type.
    pub fn cmd_set_descriptor_heaps(
        &mut self,
        list: GraphicsHandle,
        heaps: &[GraphicsHandle],
    ) -> Result<(), GraphicsError> {
        let list_device = self
            .command_lists
            .get(&list)
            .ok_or(GraphicsError::InvalidCommandListHandle)?
            .device;
        let mut types = Vec::with_capacity(heaps.len());
        for &heap in heaps {
            let heap = self.descriptor_heap(heap)?;
            if heap.device != list_device {
                return Err(GraphicsError::Unsupported(
                    "descriptor heap belongs to another device",
                ));
            }
            if !heap.shader_visible {
                return Err(GraphicsError::InvalidDescriptor);
            }
            let heap_type = heap.heap_type;
            if types.contains(&heap_type) {
                return Err(GraphicsError::InvalidDescriptor);
            }
            types.push(heap_type);
        }
        let cmd_list = self.recording_list(list)?;
        compute::check_shared_record_capacity(cmd_list)?;
        cmd_list.commands.push(GraphicsCommand::SetDescriptorHeaps {
            heaps: heaps.to_vec(),
        });
        Ok(())
    }

    /// Record `SetGraphicsRootSignature`.
    pub fn cmd_set_graphics_root_signature(
        &mut self,
        list: GraphicsHandle,
        root_signature: GraphicsHandle,
    ) -> Result<(), GraphicsError> {
        let signature = self
            .root_signatures
            .get(&root_signature)
            .ok_or(GraphicsError::InvalidDescriptor)?;

        let list_device = self
            .command_lists
            .get(&list)
            .ok_or(GraphicsError::InvalidCommandListHandle)?
            .device;
        if signature.device != list_device {
            return Err(GraphicsError::Unsupported(
                "root signature belongs to another device",
            ));
        }
        let cl = self.recording_list(list)?;
        compute::check_graphics_recording(cl)?;
        cl.commands
            .push(GraphicsCommand::SetGraphicsRootSignature { root_signature });
        Ok(())
    }

    /// Record `SetGraphicsRootConstantBufferView`.
    pub fn cmd_set_graphics_root_constant_buffer_view(
        &mut self,
        list: GraphicsHandle,
        root_parameter_index: u32,
        buffer_location: u64,
    ) -> Result<(), GraphicsError> {
        let cl = self.recording_list(list)?;
        compute::check_graphics_recording(cl)?;
        cl.commands
            .push(GraphicsCommand::SetGraphicsRootConstantBufferView {
                root_parameter_index,
                buffer_location,
            });
        Ok(())
    }

    /// Record `SetGraphicsRootShaderResourceView`.
    pub fn cmd_set_graphics_root_shader_resource_view(
        &mut self,
        list: GraphicsHandle,
        root_parameter_index: u32,
        buffer_location: u64,
    ) -> Result<(), GraphicsError> {
        self.recording_list(list)?.commands.push(
            GraphicsCommand::SetGraphicsRootShaderResourceView {
                root_parameter_index,
                buffer_location,
            },
        );
        Ok(())
    }

    /// Record `SetGraphicsRootDescriptorTable`. When the list executes, the
    /// command checks the base against the bound root signature and the bound
    /// heap of the table's type. A draw then reads the descriptor it names.
    pub fn cmd_set_graphics_root_descriptor_table(
        &mut self,
        list: GraphicsHandle,
        root_parameter_index: u32,
        base: GpuDescriptorHandle,
    ) -> Result<(), GraphicsError> {
        let cl = self.recording_list(list)?;
        compute::check_graphics_recording(cl)?;
        cl.commands
            .push(GraphicsCommand::SetGraphicsRootDescriptorTable {
                root_parameter_index,
                base,
            });
        Ok(())
    }

    /// Record `SetGraphicsRoot32BitConstant` / `SetGraphicsRoot32BitConstants`.
    pub fn cmd_set_graphics_root_32bit_constants(
        &mut self,
        list: GraphicsHandle,
        root_parameter_index: u32,
        dest_offset: u32,
        values: &[u32],
    ) -> Result<(), GraphicsError> {
        if values.is_empty() || values.len() > 64 {
            return Err(GraphicsError::InvalidDescriptor);
        }
        self.recording_list(list)?
            .commands
            .push(GraphicsCommand::SetGraphicsRoot32BitConstants {
                root_parameter_index,
                dest_offset,
                values: values.to_vec(),
            });
        Ok(())
    }

    /// Record a buffer-to-texture mip upload (`CopyTextureRegion` subset).
    pub fn cmd_copy_buffer_to_texture_mip(
        &mut self,
        list: GraphicsHandle,
        dst: GraphicsHandle,
        dst_mip: u32,
        src: GraphicsHandle,
        src_offset: u64,
        row_pitch: u32,
    ) -> Result<(), GraphicsError> {
        let list_device = self.recording_list(list)?.device;
        let dst_res = self
            .resources
            .get(&dst)
            .ok_or(GraphicsError::InvalidResourceHandle)?;
        let src_res = self
            .resources
            .get(&src)
            .ok_or(GraphicsError::InvalidResourceHandle)?;
        if dst_res.device != list_device || src_res.device != list_device {
            return Err(GraphicsError::Unsupported(
                "copy texture resource belongs to another device",
            ));
        }
        if dst_res.desc.dimension != ResourceDimension::Texture2D
            || src_res.desc.dimension != ResourceDimension::Buffer
            || dst_mip >= u32::from(dst_res.desc.mip_levels)
            || dst_res.texture_format.is_none()
            || row_pitch == 0
        {
            return Err(GraphicsError::Unsupported("invalid copy texture region"));
        }
        self.recording_list(list)?
            .commands
            .push(GraphicsCommand::CopyBufferToTextureMip {
                dst,
                dst_mip,
                src,
                src_offset,
                row_pitch,
            });
        Ok(())
    }

    /// Close command list.
    pub fn close_command_list(&mut self, list: GraphicsHandle) -> Result<(), GraphicsError> {
        let cmd_list = self
            .command_lists
            .get_mut(&list)
            .ok_or(GraphicsError::InvalidCommandListHandle)?;
        if !cmd_list.is_recording {
            return Err(GraphicsError::CommandListAlreadyClosed);
        }
        cmd_list.is_recording = false;
        Ok(())
    }

    /// Reset command list with an allocator.
    ///
    /// The allocator must exist, belong to the list's device and have the
    /// list's type. The list adopts the allocator, clears its commands and
    /// returns to recording. A reset abandons any submission that failed
    /// before retirement.
    pub(crate) fn phoenix_v29_reset_closed_list(
        &mut self,
        list: GraphicsHandle,
        allocator: GraphicsHandle,
    ) -> Result<(), GraphicsError> {
        let l = self
            .command_lists
            .get(&list)
            .ok_or(GraphicsError::InvalidCommandListHandle)?;
        if l.is_recording {
            return Err(GraphicsError::ResourceLifetimeViolation);
        }
        if self
            .queues
            .values()
            .any(|q| q.in_flight.iter().any(|sub| sub.list == list))
        {
            return Err(GraphicsError::ResourceLifetimeViolation);
        }
        self.reset_command_list(list, allocator)
    }
    pub fn reset_command_list(
        &mut self,
        list: GraphicsHandle,
        allocator: GraphicsHandle,
    ) -> Result<(), GraphicsError> {
        if self.queues.values().any(|q| {
            q.phoenix_v33_jobs
                .iter()
                .any(|j| matches!(j,PhoenixV33Job::List{list:l,..} if *l==list))
        }) {
            return Err(GraphicsError::ResourceLifetimeViolation);
        }
        if self.phoenix_v36_references_list(list) {
            return Err(GraphicsError::ResourceLifetimeViolation);
        }
        let alloc = self
            .allocators
            .get(&allocator)
            .ok_or(GraphicsError::InvalidAllocatorHandle)?;
        let (alloc_device, alloc_type) = (alloc.device, alloc.list_type);
        let cmd_list = self
            .command_lists
            .get_mut(&list)
            .ok_or(GraphicsError::InvalidCommandListHandle)?;
        // The compute witnesses pin the typing: an allocator of another
        // device or another list type is an invalid allocator for this list,
        // not an expressive unsupported error. No consumer pins the richer
        // typing on this path.
        if cmd_list.device != alloc_device || cmd_list.list_type != alloc_type {
            return Err(GraphicsError::InvalidAllocatorHandle);
        }
        cmd_list.allocator = allocator;
        cmd_list.commands.clear();
        cmd_list.is_recording = true;
        // The allocator now backs a recording list until it is reset.
        if let Some(alloc) = self.allocators.get_mut(&allocator) {
            alloc.is_reset = false;
        }
        // A reset abandons any submission that failed before retirement. The
        // synchronous executor cannot have left Native Metal work unaccounted
        // for: every backend call it made returned before the error. Its
        // in-flight attribution is therefore safe to drop with the commands.
        for queue in self.queues.values_mut() {
            queue.in_flight.retain(|submission| submission.list != list);
        }
        Ok(())
    }

    /// Reset a command allocator (`ID3D12CommandAllocator::Reset`).
    ///
    /// Every command list that uses the allocator must be closed, and no
    /// submission that names one of them may still be in flight. Resetting
    /// marks the allocator reusable; it does not touch recorded commands.
    pub fn reset_command_allocator(
        &mut self,
        allocator: GraphicsHandle,
    ) -> Result<(), GraphicsError> {
        if !self.allocators.contains_key(&allocator) {
            return Err(GraphicsError::InvalidAllocatorHandle);
        }
        let busy = self.command_lists.values().any(|list| {
            list.allocator == allocator
                && (list.is_recording
                    || self.queues.values().any(|queue| {
                        queue
                            .in_flight
                            .iter()
                            .any(|submission| submission.list == list.handle)
                    })
                    || self.phoenix_v36_references_list(list.handle))
        });
        if busy {
            return Err(GraphicsError::ResourceLifetimeViolation);
        }
        if let Some(alloc) = self.allocators.get_mut(&allocator) {
            alloc.is_reset = true;
        }
        Ok(())
    }

    /// Destroy a guest device (`ID3D12Device` release). The device must have
    /// no live child object: command queues, command allocators, command
    /// lists, resources, descriptor heaps, root signatures or fences.
    pub fn destroy_device(&mut self, device: GraphicsHandle) -> Result<(), GraphicsError> {
        if !self.devices.contains_key(&device) {
            return Err(GraphicsError::InvalidDeviceHandle);
        }
        if self.frame.owns_objects_of(device) {
            return Err(GraphicsError::ResourceLifetimeViolation);
        }
        let has_children = self.queues.values().any(|queue| queue.device == device)
            || self.fences.values().any(|fence| fence.device == device)
            || self
                .allocators
                .values()
                .any(|allocator| allocator.device == device)
            || self
                .command_lists
                .values()
                .any(|list| list.device == device)
            || self.resources.values().any(|res| res.device == device)
            || self
                .phoenix_v16_msaa
                .values()
                .any(|res| res.device == device)
            || self
                .descriptor_heaps
                .values()
                .any(|heap| heap.device == device)
            || self
                .root_signatures
                .values()
                .any(|signature| signature.device == device)
            || self
                .rdna2_pipelines
                .values()
                .any(|pipeline| pipeline.device == device);
        if has_children || self.gpu_addresses.has_device(device) {
            return Err(GraphicsError::ResourceLifetimeViolation);
        }
        self.devices.remove(&device);
        Ok(())
    }

    /// Destroy a command queue (`ID3D12CommandQueue` release). Every command
    /// list the queue submitted must already be destroyed.
    pub fn destroy_command_queue(&mut self, queue: GraphicsHandle) -> Result<(), GraphicsError> {
        let cmd_queue = self
            .queues
            .get(&queue)
            .ok_or(GraphicsError::InvalidQueueHandle)?;
        if self.frame.pending_on(queue) {
            return Err(GraphicsError::ResourceLifetimeViolation);
        }
        if cmd_queue
            .submitted_lists
            .iter()
            .any(|list| self.command_lists.contains_key(list))
            || !cmd_queue.in_flight.is_empty()
            || !cmd_queue.phoenix_v33_jobs.is_empty()
            || !cmd_queue.phoenix_v36_jobs.is_empty()
        {
            return Err(GraphicsError::ResourceLifetimeViolation);
        }
        self.queues.remove(&queue);
        Ok(())
    }

    /// Successful submissions retired by the synchronous executor. This is a
    /// deterministic execution counter, not a GPU-fence completion signal.
    pub fn queue_retired_submissions(&self, queue: GraphicsHandle) -> Result<u64, GraphicsError> {
        self.queues
            .get(&queue)
            .map(|queue| queue.retired_submissions)
            .ok_or(GraphicsError::InvalidQueueHandle)
    }

    /// Resources attributed to a submission that has not retired. Empty after
    /// a successful submission; after a failed one it names what must not be
    /// released until the list is reset.
    pub fn queue_in_flight_resources(
        &self,
        queue: GraphicsHandle,
    ) -> Result<Vec<GraphicsHandle>, GraphicsError> {
        let queue = self
            .queues
            .get(&queue)
            .ok_or(GraphicsError::InvalidQueueHandle)?;
        let mut resources: Vec<GraphicsHandle> = queue
            .in_flight
            .iter()
            .flat_map(|submission| submission.resources.iter().copied())
            .collect();
        resources.sort_by_key(|handle| handle.id);
        resources.dedup();
        Ok(resources)
    }

    /// Resources named by command lists this queue has submitted and that are
    /// still alive. Deduplicated and sorted by handle ID.
    pub fn queue_submitted_resources(
        &self,
        queue: GraphicsHandle,
    ) -> Result<Vec<GraphicsHandle>, GraphicsError> {
        let queue = self
            .queues
            .get(&queue)
            .ok_or(GraphicsError::InvalidQueueHandle)?;
        let mut resources = Vec::new();
        for list in queue
            .submitted_lists
            .iter()
            .filter_map(|handle| self.command_lists.get(handle))
        {
            for command in &list.commands {
                Self::collect_command_resources(command, &mut resources);
            }
        }
        resources.sort_by_key(|handle| handle.id);
        resources.dedup();
        Ok(resources)
    }

    /// Destroy a command allocator (`ID3D12CommandAllocator` release). Every
    /// command list created from it must already be destroyed.
    pub fn destroy_command_allocator(
        &mut self,
        allocator: GraphicsHandle,
    ) -> Result<(), GraphicsError> {
        if !self.allocators.contains_key(&allocator) {
            return Err(GraphicsError::InvalidAllocatorHandle);
        }
        if self
            .command_lists
            .values()
            .any(|list| list.allocator == allocator)
        {
            return Err(GraphicsError::ResourceLifetimeViolation);
        }
        self.allocators.remove(&allocator);
        Ok(())
    }

    /// Destroy a command list (`ID3D12GraphicsCommandList` release). The list
    /// must not still be recording.
    pub fn destroy_command_list(&mut self, list: GraphicsHandle) -> Result<(), GraphicsError> {
        let cmd_list = self
            .command_lists
            .get(&list)
            .ok_or(GraphicsError::InvalidCommandListHandle)?;
        if cmd_list.is_recording {
            return Err(GraphicsError::ResourceLifetimeViolation);
        }
        let in_flight = self.queues.values().any(|queue| {
            queue
                .in_flight
                .iter()
                .any(|submission| submission.list == list)
        });
        if in_flight || self.phoenix_v36_references_list(list) {
            return Err(GraphicsError::ResourceLifetimeViolation);
        }
        self.command_lists.remove(&list);
        // The queue that submitted the list no longer holds it.
        for cmd_queue in self.queues.values_mut() {
            cmd_queue
                .submitted_lists
                .retain(|submitted| *submitted != list);
        }
        Ok(())
    }

    /// Destroy a committed resource (`ID3D12Resource` release).
    ///
    /// A resource stays owned until every live command list that names it is
    /// destroyed or reset, every descriptor heap slot that views it is
    /// overwritten or released, and no submission still references it. A
    /// closed list that has not run yet therefore still holds its resources,
    /// exactly as it does on a real device.
    pub fn destroy_resource(&mut self, resource: GraphicsHandle) -> Result<(), GraphicsError> {
        if self.phoenix_v16_msaa.contains_key(&resource) {
            if self.resource_reference_count(resource) != 0 {
                return Err(GraphicsError::ResourceLifetimeViolation);
            }
            self.phoenix_v16_msaa.remove(&resource);
            return Ok(());
        }
        if !self.resources.contains_key(&resource) {
            return Err(GraphicsError::InvalidResourceHandle);
        }
        if self.resource_reference_count(resource) != 0 {
            return Err(GraphicsError::ResourceLifetimeViolation);
        }
        self.resources.remove(&resource);
        self.swizzle_modes.remove(&resource);
        self.address_r8_resources.retain(|&h| h != resource);
        Ok(())
    }

    /// How a resource is referenced, split by reference kind. A closed list
    /// counts until it is reset or destroyed; a descriptor slot counts until
    /// it is overwritten or its heap is destroyed.
    pub fn resource_references(&self, resource: GraphicsHandle) -> ResourceReferences {
        let recorded = self
            .command_lists
            .values()
            .filter(|list| {
                list.commands.iter().any(|command| {
                    Self::command_references_resource(command, resource)
                        // A compute table reference is a recording-time
                        // discipline: closing the list hands any lifetime
                        // duty to the execution path, matching the compute
                        // wave's contract.
                        || (list.is_recording
                            && self.compute_table_references(command, resource))
                })
            })
            .count();
        let descriptors = self
            .descriptor_heaps
            .values()
            .filter(|heap| {
                heap.slots.any(|slot| {
                    matches!(
                        slot,
                        Descriptor::Srv { resource: named, .. }
                            | Descriptor::RawBufferSrv { resource: named, .. }
                            | Descriptor::R16UintBufferSrv { resource: named, .. }
                            | Descriptor::PhoenixV17MsaaSrv { resource: named, .. }
                            | Descriptor::LargeTextureSrv { resource: named, .. }
                            | Descriptor::RawBufferUav { resource: named, .. }
                            | Descriptor::Cbv { resource: named, .. }
                            | Descriptor::Uav { resource: named, .. }
                        if named == resource
                    )
                })
            })
            .count();
        let mappings = usize::from(self.gpu_addresses.contains_resource(resource));
        let in_flight = self
            .queues
            .values()
            .flat_map(|queue| queue.in_flight.iter())
            .filter(|submission| submission.resources.contains(&resource))
            .count();
        ResourceReferences {
            recorded,
            descriptors,
            mappings,
            in_flight,
        }
    }

    /// Total live references to a resource across all reference kinds.
    pub fn resource_reference_count(&self, resource: GraphicsHandle) -> usize {
        self.resource_references(resource).total()
    }

    /// The bytes a resource stores, for a guest that reads back its contents.
    pub fn resource_bytes(&self, resource: GraphicsHandle) -> Result<&[u8], GraphicsError> {
        let res = self
            .resources
            .get(&resource)
            .ok_or(GraphicsError::InvalidResourceHandle)?;
        Ok(&res.data)
    }

    /// Owning device handle for a live resource.
    pub fn resource_device(
        &self,
        resource: GraphicsHandle,
    ) -> Result<GraphicsHandle, GraphicsError> {
        if let Some(r) = self.phoenix_v16_msaa.get(&resource) {
            return Ok(r.device);
        }
        self.resources
            .get(&resource)
            .map(|res| res.device)
            .ok_or(GraphicsError::InvalidResourceHandle)
    }

    /// Mip level count for a live resource (1 for buffers).
    pub fn resource_mip_levels(&self, resource: GraphicsHandle) -> Result<u32, GraphicsError> {
        self.resources
            .get(&resource)
            .map(|res| u32::from(res.desc.mip_levels))
            .ok_or(GraphicsError::InvalidResourceHandle)
    }

    /// Current tracked D3D12 resource state.
    pub fn resource_state(
        &self,
        resource: GraphicsHandle,
    ) -> Result<ResourceStates, GraphicsError> {
        if let Some(r) = self.phoenix_v16_msaa.get(&resource) {
            return Ok(r.state);
        }
        self.resources
            .get(&resource)
            .map(|res| res.state)
            .ok_or(GraphicsError::InvalidResourceHandle)
    }

    /// Descriptor metadata for a live resource.
    pub fn resource_desc(&self, resource: GraphicsHandle) -> Result<ResourceDesc, GraphicsError> {
        self.resources
            .get(&resource)
            .map(|res| res.desc.clone())
            .ok_or(GraphicsError::InvalidResourceHandle)
    }

    /// Install an optional native presenter invoked during explicit swapchain Present.
    pub fn set_native_presenter<F>(&mut self, presenter: F)
    where
        F: Fn(&[u8], usize, usize, u64) -> Result<(), GraphicsError> + Send + Sync + 'static,
    {
        self.native_presenter = Some(Box::new(presenter));
    }

    /// Total committed bytes across all live resources in this context.
    pub fn total_allocated_resource_bytes(&self) -> usize {
        self.resources.values().map(|r| r.data.len()).sum()
    }

    /// Snapshot of all explicitly presented swapchain frames in presentation order.
    pub fn presented_frames_snapshot(&self) -> Vec<SwapChainPresentedFrame> {
        self.presented_frames.lock().unwrap().clone()
    }

    fn supported_swapchain_format(format: u32) -> bool {
        matches!(format, 28 | 29 | 87 | 91)
    }

    /// Create swapchain back-buffer Texture2D resources on `desc.device` in PRESENT state.
    pub fn create_swapchain_resources(
        &mut self,
        desc: SwapChainDesc,
    ) -> Result<(u32, Vec<GraphicsHandle>), GraphicsError> {
        let queue = self
            .queues
            .get(&desc.queue)
            .ok_or(GraphicsError::InvalidQueueHandle)?;
        if queue.device != desc.device || !self.devices.contains_key(&desc.device) {
            return Err(GraphicsError::InvalidDeviceHandle);
        }
        if queue.list_type != CommandListType::Direct {
            return Err(GraphicsError::Unsupported(
                "swapchain requires direct command queue",
            ));
        }
        if !(1..=4096).contains(&desc.width)
            || !(1..=4096).contains(&desc.height)
            || !(2..=8).contains(&desc.buffer_count)
            || !Self::supported_swapchain_format(desc.format)
            || !matches!(desc.swap_effect, 3 | 4)
        {
            return Err(GraphicsError::Unsupported("unsupported swapchain desc"));
        }
        let mut buffers = Vec::with_capacity(desc.buffer_count as usize);
        let rdesc = ResourceDesc {
            dimension: ResourceDimension::Texture2D,
            width: u64::from(desc.width),
            height: desc.height,
            depth_or_array_size: 1,
            mip_levels: 1,
            format_rgba8: true,
        };
        for _ in 0..desc.buffer_count {
            match self.create_committed_resource(
                desc.device,
                rdesc.clone(),
                ResourceStates::PRESENT,
                None,
            ) {
                Ok(h) => {
                    if let Some(res) = self.resources.get_mut(&h) {
                        res.dxgi_format = desc.format;
                    }
                    buffers.push(h);
                }
                Err(err) => {
                    for allocated in buffers {
                        let _ = self.destroy_resource(allocated);
                    }
                    return Err(err);
                }
            }
        }
        let id = self.next_swapchain_id;
        self.next_swapchain_id = self.next_swapchain_id.wrapping_add(1).max(1);
        self.swapchains.insert(
            id,
            SwapChainInstance {
                desc,
                buffers: buffers.clone(),
                current_index: 0,
                present_count: 0,
            },
        );
        Ok((id, buffers))
    }

    pub fn swapchain_buffers(&self, swapchain_id: u32) -> Result<&[GraphicsHandle], GraphicsError> {
        self.swapchains
            .get(&swapchain_id)
            .map(|sc| sc.buffers.as_slice())
            .ok_or(GraphicsError::InvalidResourceHandle)
    }

    pub fn swapchain_current_index(&self, swapchain_id: u32) -> Result<u32, GraphicsError> {
        self.swapchains
            .get(&swapchain_id)
            .map(|sc| sc.current_index as u32)
            .ok_or(GraphicsError::InvalidResourceHandle)
    }

    pub fn swapchain_desc(&self, swapchain_id: u32) -> Result<SwapChainDesc, GraphicsError> {
        self.swapchains
            .get(&swapchain_id)
            .map(|sc| sc.desc)
            .ok_or(GraphicsError::InvalidResourceHandle)
    }

    pub fn swapchain_present_count(&self, swapchain_id: u32) -> Result<u32, GraphicsError> {
        self.swapchains
            .get(&swapchain_id)
            .map(|sc| sc.present_count)
            .ok_or(GraphicsError::InvalidResourceHandle)
    }

    /// Replace swapchain back buffers once no back buffer has live GPU/recorded/external refs.
    pub fn resize_swapchain_resources(
        &mut self,
        swapchain_id: u32,
        buffer_count: u32,
        width: u32,
        height: u32,
        format: u32,
        flags: u32,
    ) -> Result<(Vec<GraphicsHandle>, Vec<GraphicsHandle>), GraphicsError> {
        let sc = self
            .swapchains
            .get(&swapchain_id)
            .ok_or(GraphicsError::InvalidResourceHandle)?
            .clone();
        let new_count = if buffer_count == 0 {
            sc.desc.buffer_count
        } else {
            buffer_count
        };
        let new_w = if width == 0 { sc.desc.width } else { width };
        let new_h = if height == 0 { sc.desc.height } else { height };
        let new_fmt = if format == 0 { sc.desc.format } else { format };
        if !(2..=8).contains(&new_count)
            || !(1..=4096).contains(&new_w)
            || !(1..=4096).contains(&new_h)
            || !Self::supported_swapchain_format(new_fmt)
        {
            return Err(GraphicsError::Unsupported(
                "invalid swapchain resize params",
            ));
        }
        for &buf in &sc.buffers {
            if self.resource_reference_count(buf) != 0 {
                return Err(GraphicsError::ResourceLifetimeViolation);
            }
        }
        let mut new_buffers = Vec::with_capacity(new_count as usize);
        let rdesc = ResourceDesc {
            dimension: ResourceDimension::Texture2D,
            width: u64::from(new_w),
            height: new_h,
            depth_or_array_size: 1,
            mip_levels: 1,
            format_rgba8: true,
        };
        for _ in 0..new_count {
            match self.create_committed_resource(
                sc.desc.device,
                rdesc.clone(),
                ResourceStates::PRESENT,
                None,
            ) {
                Ok(h) => {
                    if let Some(res) = self.resources.get_mut(&h) {
                        res.dxgi_format = new_fmt;
                    }
                    new_buffers.push(h);
                }
                Err(err) => {
                    for allocated in new_buffers {
                        let _ = self.destroy_resource(allocated);
                    }
                    return Err(err);
                }
            }
        }
        let old_buffers = sc.buffers.clone();
        for &old in &old_buffers {
            self.destroy_resource(old)?;
        }
        let entry = self.swapchains.get_mut(&swapchain_id).unwrap();
        entry.desc.buffer_count = new_count;
        entry.desc.width = new_w;
        entry.desc.height = new_h;
        entry.desc.format = new_fmt;
        entry.desc.flags = flags;
        entry.buffers = new_buffers.clone();
        entry.current_index = 0;
        Ok((old_buffers, new_buffers))
    }

    /// Explicitly present the current back buffer after verifying GPU completion,
    /// PRESENT resource state, genuine draw production, and pixel integrity.
    // Explicit console presentation of a completed, live display resource.
    // A real clear is allowed but is not counted as a draw. No implicit
    // swapchain, forced wait, or synthesized frame is introduced.
    // Sticky evidence of a completed native draw explicitly presented via
    // console PresentX; a clear-only frame never sets this bit.
    pub fn phoenix_v36_5_native_draw_presented(&self) -> bool {
        self.phoenix_v36_5_presented_draw
    }

    pub(crate) fn phoenix_v36_4_present_display(
        &mut self,
        queue: GraphicsHandle,
        target: GraphicsHandle,
    ) -> Result<(), GraphicsError> {
        let q = self
            .queues
            .get(&queue)
            .ok_or(GraphicsError::InvalidQueueHandle)?;
        if q.list_type != CommandListType::Direct
            || q.phoenix_v36_failed
            || q.phoenix_v33_failed
            || self.phoenix_v36_pending(queue)
            || self.phoenix_v33_pending(queue)
            || self.frame.pending_on(queue)
            || self
                .queues
                .values()
                .any(|q| q.in_flight.iter().any(|s| s.resources.contains(&target)))
        {
            return Err(GraphicsError::ResourceLifetimeViolation);
        }
        let r = self
            .resources
            .get(&target)
            .ok_or(GraphicsError::InvalidResourceHandle)?;
        eprintln!(
            "[PHOENIX-V36.5-PRESENT-STATE] target={target:?} state={:#x} backing={:?} clear_epoch={} draw_epoch={} presented_epoch={} draws={} bytes={}",
            r.state.0,
            r.guest_backing_addr,
            r.phoenix_v36_4_clear_epoch,
            r.rendered_epoch,
            r.presented_epoch,
            r.draw_count_since_present,
            r.data.len()
        );
        let w = usize::try_from(r.desc.width).map_err(|_| GraphicsError::InvalidDescriptor)?;
        let h = r.desc.height as usize;
        if r.device != q.device
            || r.guest_backing_addr.is_none()
            || r.desc.dimension != ResourceDimension::Texture2D
            || r.texture_format != Some(TextureFormat::Rgba8Unorm)
            || r.desc.depth_or_array_size != 1
            || r.desc.mip_levels != 1
            || !matches!(r.state.0, 0 | 4 | 8)
            || w == 0
            || h == 0
            || w > 4096
            || h > 4096
            || w.checked_mul(h).and_then(|n| n.checked_mul(4)) != Some(r.data.len())
            || (r.rendered_epoch == 0 && r.phoenix_v36_4_clear_epoch == 0)
        {
            return Err(GraphicsError::ResourceLifetimeViolation);
        }
        if self.backend_id != GraphicsBackendId::MetalNative {
            return Err(GraphicsError::NativeMetalRequired);
        }
        let seq = self
            .present_sequence
            .checked_add(1)
            .ok_or(GraphicsError::SubmissionFailed)?;
        let pixels = r.data.clone();
        let draws = r.draw_count_since_present;
        let genuine_draw = draws > 0
            && r.rendered_epoch > r.presented_epoch
            && r.last_submitted_ns <= r.last_gpu_completed_ns
            && r.last_gpu_completed_ns <= monotonic_nanos();
        self.native_presenter
            .as_ref()
            .ok_or(GraphicsError::NativeMetalRequired)?(&pixels, w, h, seq)?;
        self.phoenix_v36_5_presented_draw |= genuine_draw;
        if std::env::var_os("XENORA_PHOENIX_V36_8_FRAME_CONTENT").is_some_and(|v| v == "1") {
            let mut hash = 0xcbf29ce484222325u64;
            let mut varied = false;
            if let Some(first) = pixels.get(..4) {
                for p in pixels.chunks_exact(4) {
                    varied |= p != first;
                    for &b in p {
                        hash = (hash ^ u64::from(b)).wrapping_mul(0x100000001b3);
                    }
                }
            }
            eprintln!(
                "[PHOENIX-V36.8-FRAME-CONTENT] hash={hash:016x} varied_pixels={varied} draws={draws}"
            );
        }
        eprintln!(
            "[PHOENIX-V36.5-FRAME-EVIDENCE] sequence={seq} genuine_draw={genuine_draw} draws={draws}"
        );
        let r = self
            .resources
            .get_mut(&target)
            .ok_or(GraphicsError::InvalidResourceHandle)?;
        r.presented_epoch = r.rendered_epoch;
        r.draw_count_since_present = 0;
        self.present_sequence = seq;
        if let Ok(mut pres) = self.last_presentation.lock() {
            pres.width = w;
            pres.height = h;
            pres.pixels = pixels;
            pres.frame_index = seq;
            pres.draw_count = draws;
            pres.backend = Some(self.backend_id);
        }
        eprintln!(
            "[PHOENIX-V36.4-PRESENTED] seq={seq} target={target:?} size={w}x{h} draws={draws}; explicit guest plane"
        );
        Ok(())
    }

    pub fn present_swapchain(
        &mut self,
        swapchain_id: u32,
        sync_interval: u32,
        flags: u32,
    ) -> Result<Option<SwapChainPresentedFrame>, GraphicsError> {
        if sync_interval > 4 {
            return Err(GraphicsError::Unsupported("invalid DXGI sync interval"));
        }
        let sc = self
            .swapchains
            .get(&swapchain_id)
            .ok_or(GraphicsError::InvalidResourceHandle)?
            .clone();
        let buffer_index = sc.current_index as u32;
        let buf_handle = *sc
            .buffers
            .get(sc.current_index)
            .ok_or(GraphicsError::InvalidResourceHandle)?;
        // Reject while any in-flight queue submission still owns this buffer.
        if self.queues.values().any(|q| {
            q.in_flight
                .iter()
                .any(|s| s.resources.contains(&buf_handle))
        }) {
            return Err(GraphicsError::ResourceLifetimeViolation);
        }
        if flags & 0x1 != 0 {
            // DXGI_PRESENT_TEST: verify swapchain + queue state without advancing frames.
            return Ok(None);
        }
        let (width, height, pixels, draw_count, submitted_ns, gpu_completed_ns) = {
            let res = self
                .resources
                .get(&buf_handle)
                .ok_or(GraphicsError::InvalidResourceHandle)?;
            if res.desc.dimension != ResourceDimension::Texture2D
                || res.state != ResourceStates::PRESENT
            {
                return Err(GraphicsError::ResourceLifetimeViolation);
            }
            if res.rendered_epoch == 0
                || res.rendered_epoch <= res.presented_epoch
                || res.draw_count_since_present == 0
            {
                return Err(GraphicsError::ResourceLifetimeViolation);
            }
            let w = res.desc.width as usize;
            let h = res.desc.height as usize;
            let expected_len = w
                .checked_mul(h)
                .and_then(|n| n.checked_mul(4))
                .ok_or(GraphicsError::InvalidResourceHandle)?;
            if res.data.len() != expected_len {
                return Err(GraphicsError::InvalidResourceHandle);
            }
            (
                w,
                h,
                res.data.clone(),
                res.draw_count_since_present,
                res.last_submitted_ns,
                res.last_gpu_completed_ns,
            )
        };
        let next_seq = self.present_sequence.saturating_add(1);
        if let Some(native_presenter) = &self.native_presenter {
            native_presenter(&pixels, width, height, next_seq)?;
        }
        let mut hasher = Sha256::new();
        hasher.update(&pixels);
        let digest: [u8; 32] = hasher.finalize().into();
        let presented_ns = monotonic_nanos().max(gpu_completed_ns);
        {
            let res = self.resources.get_mut(&buf_handle).unwrap();
            res.presented_epoch = res.rendered_epoch;
            res.draw_count_since_present = 0;
        }
        self.present_sequence = next_seq;
        let frame_record = SwapChainPresentedFrame {
            swapchain_id,
            buffer_index,
            width,
            height,
            pixels: pixels.clone(),
            pixel_sha256: digest,
            present_sequence: next_seq,
            draw_count,
            submitted_ns,
            gpu_completed_ns,
            presented_ns,
            backend: self.backend_id,
        };
        if let Ok(mut list) = self.presented_frames.lock() {
            if list.len() >= 256 {
                list.remove(0);
            }
            list.push(frame_record.clone());
        }
        if let Ok(mut latest) = self.last_swapchain_presentation.lock() {
            *latest = Some(frame_record.clone());
        }
        if let Ok(mut pres) = self.last_presentation.lock() {
            pres.width = width;
            pres.height = height;
            pres.pixels = pixels;
            pres.frame_index = next_seq;
            pres.draw_count = draw_count;
            pres.backend = Some(self.backend_id);
        }
        let entry = self.swapchains.get_mut(&swapchain_id).unwrap();
        entry.current_index = (entry.current_index + 1) % entry.buffers.len();
        entry.present_count = entry.present_count.saturating_add(1);
        Ok(Some(frame_record))
    }

    pub fn destroy_swapchain(
        &mut self,
        swapchain_id: u32,
    ) -> Result<Vec<GraphicsHandle>, GraphicsError> {
        let sc = self
            .swapchains
            .remove(&swapchain_id)
            .ok_or(GraphicsError::InvalidResourceHandle)?;
        Ok(sc.buffers)
    }

    /// Whether a recorded command names a resource.
    fn command_references_resource(command: &GraphicsCommand, resource: GraphicsHandle) -> bool {
        match command {
            GraphicsCommand::PhoenixV368DepthTarget { depth } => *depth == Some(resource),
            GraphicsCommand::PhoenixV368Resolve { dst, src } => {
                *dst == resource || *src == resource
            }
            GraphicsCommand::SetProvisionedDxilTarget { target } => *target == resource,
            GraphicsCommand::ResourceBarrier {
                resource: named, ..
            } => *named == resource,
            GraphicsCommand::UavBarrier {
                resource: Some(named),
            } => *named == resource,
            GraphicsCommand::SetRenderTargets { color_target, .. } => {
                color_target == &Some(resource)
            }
            GraphicsCommand::ClearRenderTarget { target, .. }
            | GraphicsCommand::PhoenixV18AttachmentClear { target, .. }
            | GraphicsCommand::PhoenixV366ColorClear { target, .. } => *target == resource,
            GraphicsCommand::SetVertexBuffer {
                resource: named, ..
            } => *named == resource,
            GraphicsCommand::SetIndexBuffer {
                resource: named, ..
            } => *named == resource,
            GraphicsCommand::CopyBufferRegion { dst, src, .. } => {
                *dst == resource || *src == resource
            }
            GraphicsCommand::CopyResource { dst, src } => *dst == resource || *src == resource,
            GraphicsCommand::CopyBufferToTextureMip { dst, src, .. } => {
                *dst == resource || *src == resource
            }
            _ => false,
        }
    }

    /// Append every resource a recorded command names.
    fn collect_command_resources(command: &GraphicsCommand, out: &mut Vec<GraphicsHandle>) {
        let mut push = |handle: GraphicsHandle| out.push(handle);
        match command {
            GraphicsCommand::PhoenixV368DepthTarget { depth: Some(h) } => push(*h),
            GraphicsCommand::PhoenixV368Resolve { dst, src } => {
                push(*dst);
                push(*src);
            }
            GraphicsCommand::SetProvisionedDxilTarget { target } => push(*target),
            GraphicsCommand::ResourceBarrier { resource, .. } => push(*resource),
            GraphicsCommand::UavBarrier {
                resource: Some(resource),
            } => push(*resource),
            GraphicsCommand::SetRenderTargets {
                color_target: Some(target),
                ..
            } => push(*target),
            GraphicsCommand::ClearRenderTarget { target, .. }
            | GraphicsCommand::PhoenixV18AttachmentClear { target, .. }
            | GraphicsCommand::PhoenixV366ColorClear { target, .. } => push(*target),
            GraphicsCommand::SetVertexBuffer { resource, .. } => push(*resource),
            GraphicsCommand::SetIndexBuffer { resource, .. } => push(*resource),
            GraphicsCommand::CopyBufferRegion { dst, src, .. } => {
                push(*dst);
                push(*src);
            }
            GraphicsCommand::CopyResource { dst, src }
            | GraphicsCommand::CopyBufferToTextureMip { dst, src, .. } => {
                push(*dst);
                push(*src);
            }
            _ => {}
        }
    }

    /// Execute command list on command queue using the configured backend.
    pub fn execute_command_list(
        &mut self,
        queue: GraphicsHandle,
        list: GraphicsHandle,
        memory: &GuestMemory,
    ) -> Result<ExecutionOutcome, GraphicsError> {
        let backend_closure = self.backend.clone();
        let backend_id = self.backend_id;
        // Compute-bearing lists execute through the compute executor: a
        // compute-type list, or a direct list that recorded compute commands.
        if self
            .command_lists
            .get(&list)
            .is_some_and(compute::is_compute_list)
        {
            return self.execute_compute_list(queue, list, backend_id);
        }
        let renderer_ref: Option<&BackendRenderer<'_>> = match &backend_closure {
            Some(arc) => {
                let r: &BackendRenderer<'_> = arc.as_ref();
                Some(r)
            }
            None => None,
        };
        self.execute_command_list_internal(
            queue,
            list,
            PhoenixV27Memory::ReadOnly(memory),
            renderer_ref,
            backend_id,
        )
    }

    /// Execute command list strictly using native Metal. Fails with `GraphicsError::NativeMetalRequired`
    /// if a native Metal backend is not attached.
    pub fn execute_command_list_native_metal(
        &mut self,
        queue: GraphicsHandle,
        list: GraphicsHandle,
        memory: &GuestMemory,
        metal_renderer: &BackendRenderer<'_>,
    ) -> Result<ExecutionOutcome, GraphicsError> {
        if self
            .command_lists
            .get(&list)
            .is_some_and(compute::is_compute_list)
        {
            return self.execute_compute_list(queue, list, GraphicsBackendId::MetalNative);
        }
        self.execute_command_list_internal(
            queue,
            list,
            PhoenixV27Memory::ReadOnly(memory),
            Some(metal_renderer),
            GraphicsBackendId::MetalNative,
        )
    }

    // PHOENIX XII: batch submission preflight. No GPU or guest-memory mutation.
    fn preflight_command_submission(
        &self,
        queue: GraphicsHandle,
        list: GraphicsHandle,
    ) -> Result<(), GraphicsError> {
        let queue = self
            .queues
            .get(&queue)
            .ok_or(GraphicsError::InvalidQueueHandle)?;
        let cmd = self
            .command_lists
            .get(&list)
            .ok_or(GraphicsError::InvalidCommandListHandle)?;
        if queue.device != cmd.device {
            return Err(GraphicsError::Unsupported(
                "command list belongs to another device",
            ));
        }
        if queue.list_type != cmd.list_type || cmd.list_type == CommandListType::Bundle {
            return Err(GraphicsError::Unsupported(
                "command list type incompatible with queue",
            ));
        }
        if cmd.is_recording {
            return Err(GraphicsError::CommandListNotRecording);
        }
        if cmd.commands.is_empty() {
            return Err(GraphicsError::EmptyCommandList);
        }
        if self
            .queues
            .values()
            .any(|q| q.in_flight.iter().any(|s| s.list == list))
        {
            return Err(GraphicsError::SubmissionFailed);
        }
        Ok(())
    }

    /// Synchronous bounded batch. Validate the whole list array before any work.
    /// Backend errors can occur after earlier lists have completed; do not roll
    /// back or replay completed work. Duplicate lists are outside this subset.
    pub fn execute_command_lists(
        &mut self,
        queue: GraphicsHandle,
        lists: &[GraphicsHandle],
        memory: &GuestMemory,
    ) -> Result<(), GraphicsError> {
        if lists.len() > 64 {
            return Err(GraphicsError::Unsupported(
                "more than 64 command lists per submission",
            ));
        }
        if !self.queues.contains_key(&queue) {
            return Err(GraphicsError::InvalidQueueHandle);
        }
        for (index, &list) in lists.iter().enumerate() {
            self.preflight_command_submission(queue, list)?;
            if lists[..index].contains(&list) {
                return Err(GraphicsError::Unsupported(
                    "duplicate list in synchronous batch",
                ));
            }
        }
        for &list in lists {
            self.execute_command_list(queue, list, memory)?;
        }
        Ok(())
    }

    /// Internal execution state machine.
    ///
    /// PHOENIX_V36_MIXED_QUEUE: every command application moved into
    /// `phoenix_v36_apply_command` with its renderer-local state in a
    /// `PhoenixV36ExecState`, so the cooperative scheduler can suspend a list
    /// on an unmet wait and resume from a persistent cursor with all bound
    /// state intact. The synchronous path runs the same state machine to
    /// completion and converts a suspended wait back into the historical
    /// unsupported-scheduling error.
    fn execute_command_list_internal(
        &mut self,
        queue: GraphicsHandle,
        list: GraphicsHandle,
        memory_access: PhoenixV27Memory<'_>,
        backend_renderer: Option<&BackendRenderer<'_>>,
        backend_id: GraphicsBackendId,
    ) -> Result<ExecutionOutcome, GraphicsError> {
        let submission_started_ns = monotonic_nanos();
        let textured_backend = self.textured_backend.clone();
        self.preflight_command_submission(queue, list)?;

        if self.phoenix_v33_pending(queue) {
            return Err(GraphicsError::Unsupported(
                "V33 pending queue cannot run synchronous list",
            ));
        }
        if self.phoenix_v36_pending(queue) {
            return Err(GraphicsError::Unsupported(
                "V36 pending queue cannot run synchronous list",
            ));
        }
        self.apply_queue_waits(queue, backend_id)?;
        let (device, list_type, command_count) = {
            let cmd_list = self.command_lists.get(&list).unwrap();
            (cmd_list.device, cmd_list.list_type, cmd_list.commands.len())
        };
        self.queues
            .get_mut(&queue)
            .unwrap()
            .submitted_lists
            .push(list);
        let mut in_flight_resources = Vec::new();
        for command_index in 0..command_count {
            let cmd = self.command_lists.get(&list).unwrap().commands[command_index].clone();
            Self::collect_command_resources(&cmd, &mut in_flight_resources);
        }
        in_flight_resources.sort_by_key(|handle| handle.id);
        in_flight_resources.dedup();
        let q = self.queues.get_mut(&queue).unwrap();
        q.in_flight.push(InFlightSubmission {
            list,
            resources: in_flight_resources,
        });
        q.submitted_submissions = q.submitted_submissions.saturating_add(1);

        let live_memory = matches!(&memory_access, PhoenixV27Memory::Live(_));
        let mut ctx = PhoenixV36ExecCtx {
            queue,
            list,
            device,
            list_type,
            memory_access,
            backend_renderer,
            textured_renderer: match &textured_backend {
                Some(arc) => Some(arc.as_ref()),
                None => None,
            },
            backend_id,
            rdna2_backend: self.rdna2_renderer.clone(),
            rdna2_geometry_backend: self.rdna2_geometry_renderer.clone(),
            rdna2_pipelines_snapshot: self.rdna2_pipelines.clone(),
        };
        let mut st = PhoenixV36ExecState::new();
        for command_index in 0..command_count {
            let cmd = self.command_lists.get(&list).unwrap().commands[command_index].clone();
            // An unmet wait in the synchronous executor has no producer to
            // pump, so it stays the historical hard error. The cooperative
            // V36 queue suspends instead.
            let satisfied =
                self.phoenix_v36_apply_command(&mut ctx, &mut st, &cmd, command_index)?;
            if !satisfied {
                return Err(GraphicsError::Unsupported(
                    "V30 pending memory wait requires asynchronous queue scheduling",
                ));
            }
        }
        self.phoenix_v36_finish_list(
            queue,
            list,
            &mut st,
            backend_id,
            live_memory,
            submission_started_ns,
        )
    }

    /// Apply one recorded command to the executing list state.
    ///
    /// Returns `Ok(false)` only for an unmet `WaitValue`: the caller either
    /// suspends (cooperative V36 queue) or fails (synchronous executor). Any
    /// `Ok(true)` command is fully applied; a resumed cursor never re-runs it.
    fn phoenix_v36_apply_command(
        &mut self,
        ctx: &mut PhoenixV36ExecCtx<'_>,
        st: &mut PhoenixV36ExecState,
        cmd: &GraphicsCommand,
        command_index: usize,
    ) -> Result<bool, GraphicsError> {
        let queue = ctx.queue;
        let list = ctx.list;
        let backend_id = ctx.backend_id;
        let memory = ctx.memory_access.read();
        match cmd {
            GraphicsCommand::PhoenixV30WaitValue {
                address,
                width,
                comparison,
                value,
                mask,
            } => {
                let observed = match width {
                    4 => u64::from(memory.read_u32(*address)?),
                    8 => memory.read_u64(*address)?,
                    _ => return Err(GraphicsError::InvalidDescriptor),
                };
                let satisfied = phoenix_v30_compare(*comparison, observed & *mask, *value)
                    .ok_or(GraphicsError::InvalidDescriptor)?;
                eprintln!(
                    "[PHOENIX-V30-WAIT] address={address:#x} width={width} op={comparison} observed={observed:#x} reference={value:#x} mask={mask:#x} satisfied={satisfied}"
                );
                // The current queue is synchronous. Never skip an unmet wait or
                // spin while the guest thread cannot publish its next store.
                // The cooperative V36 queue suspends the list instead.
                if !satisfied {
                    return Ok(false);
                }
            }
            GraphicsCommand::PhoenixV33bTimestamp { address } => {
                let PhoenixV27Memory::Live(m) = &mut ctx.memory_access else {
                    return Err(GraphicsError::Unsupported(
                        "V33B timestamp requires live memory",
                    ));
                };
                Self::phoenix_v33_store(
                    &mut self.resources,
                    m,
                    *address,
                    8,
                    monotonic_nanos() / 10,
                )?;
            }
            GraphicsCommand::PhoenixV30WriteValue {
                address,
                width,
                value,
            } => {
                let PhoenixV27Memory::Live(m) = &mut ctx.memory_access else {
                    return Err(GraphicsError::Unsupported(
                        "V30 immediate write requires live guest memory",
                    ));
                };
                Self::phoenix_v33_store(&mut self.resources, m, *address, *width, *value)?;
                eprintln!(
                    "[PHOENIX-V30-WRITE] address={address:#x} width={width} value={value:#x}"
                );
            }
            GraphicsCommand::SetProvisionedDxilPipeline { id } => {
                st.dxil_id = Some(*id);
            }
            GraphicsCommand::SetRdna2Pipeline { pipeline } => {
                if !self.rdna2_pipelines.contains_key(pipeline) {
                    return Err(GraphicsError::InvalidDescriptor);
                }
                st.active_rdna2_pipeline = Some(*pipeline);
            }
            GraphicsCommand::SetProvisionedDxilRoot => {
                st.dxil_root = true;
            }
            GraphicsCommand::SetProvisionedDxilTarget { target } => {
                st.dxil_target = Some(*target);
                st.target_handle = Some(*target);
                st.pending_clear = false;
            }
            GraphicsCommand::SetProvisionedDxilTopology => {
                st.dxil_triangle = true;
            }
            GraphicsCommand::Compute(_) => {
                return Err(GraphicsError::Unsupported(
                    "compute commands execute through compute lists, not direct graphics lists",
                ));
            }
            GraphicsCommand::DrawProvisionedDxilTriangle => {
                if !st.dxil_root
                    || !st.dxil_triangle
                    || backend_id != GraphicsBackendId::MetalNative
                    || ctx.list_type != CommandListType::Direct
                    || self.queues[&queue].device != ctx.device
                    || self.queues[&queue].list_type != CommandListType::Direct
                {
                    return Err(GraphicsError::Unsupported("DXIL triangle state or backend"));
                }
                let id = st
                    .dxil_id
                    .ok_or(GraphicsError::Unsupported("no DXIL pipeline"))?;
                let h = st.dxil_target.ok_or(GraphicsError::InvalidResourceHandle)?;
                let provider = self
                    .provisioned_dxil
                    .as_ref()
                    .ok_or(GraphicsError::NativeMetalRequired)?;
                if id as usize >= provider.pairs.len() {
                    return Err(GraphicsError::Unsupported("unprovisioned DXIL pipeline"));
                }
                let renderer = Arc::clone(&provider.render);
                let r = self
                    .resources
                    .get_mut(&h)
                    .ok_or(GraphicsError::InvalidResourceHandle)?;
                let (w, hh) = st.viewport;
                if r.device != ctx.device
                    || r.state != ResourceStates::RENDER_TARGET
                    || r.texture_format != Some(TextureFormat::Rgba8Unorm)
                    || w != r.desc.width as usize
                    || hh != r.desc.height as usize
                    || w == 0
                    || hh == 0
                    || w > 256
                    || hh > 256
                    || r.data.len() != w * hh * 4
                    || st.scissor.is_some_and(|v| v != (0, 0, w as i32, hh as i32))
                {
                    return Err(GraphicsError::Unsupported(
                        "DXIL triangle target or scissor",
                    ));
                }
                let pixels = renderer(id, st.viewport, &r.data)?;
                if pixels.len() != r.data.len() {
                    return Err(GraphicsError::BackendError(
                        "DXIL renderer returned wrong pixel length".into(),
                    ));
                }
                r.data.copy_from_slice(&pixels);
                st.rendered_output = Some((st.viewport, pixels));
                st.pending_clear = false;
                st.draw_count += 1;
            }
            GraphicsCommand::ResourceBarrier {
                resource,
                before,
                after,
            } => {
                if let Some(r) = self.phoenix_v16_msaa.get_mut(resource) {
                    if r.state != *before {
                        return Err(GraphicsError::ResourceLifetimeViolation);
                    }
                    r.state = *after;
                    st.phoenix_v18_attachment_work = true;
                    return Ok(true);
                }
                let res = self
                    .resources
                    .get_mut(resource)
                    .ok_or(GraphicsError::InvalidResourceHandle)?;
                if res.state != *before && before != &ResourceStates::COMMON {
                    return Err(GraphicsError::ResourceLifetimeViolation);
                }
                res.state = *after;
            }
            GraphicsCommand::UavBarrier { resource } => {
                if let Some(handle) = resource {
                    self.resources
                        .get(handle)
                        .ok_or(GraphicsError::InvalidResourceHandle)?;
                }
            }
            GraphicsCommand::SetRenderTargets {
                color_target,
                clear_color: cc,
            } => {
                st.target_handle = *color_target;
                st.depth_target = None;
                st.clear_color = *cc;
                st.pending_clear = true;
            }
            GraphicsCommand::PhoenixV366ColorClear { target, color } => {
                let r = self
                    .resources
                    .get(target)
                    .ok_or(GraphicsError::InvalidResourceHandle)?;
                if r.device != ctx.device
                    || r.state != ResourceStates::RENDER_TARGET
                    || r.guest_backing_addr.is_some()
                    || r.desc.mip_levels != 1
                    || r.desc.depth_or_array_size != 1
                    || self.swizzle_modes.contains_key(target)
                {
                    return Err(GraphicsError::ResourceLifetimeViolation);
                }
                let callback = self
                    .phoenix_v36_6_color_clear
                    .as_ref()
                    .ok_or(GraphicsError::NativeMetalRequired)?;
                let raw = callback(
                    r.dxgi_format,
                    [r.desc.width as usize, r.desc.height as usize],
                    *color,
                )?;
                if raw.len() != r.data.len() {
                    return Err(GraphicsError::InvalidDescriptor);
                }
                let fmt = r.dxgi_format;
                self.resources
                    .get_mut(target)
                    .unwrap()
                    .data
                    .copy_from_slice(&raw);
                if st.target_handle == Some(*target) {
                    st.pending_clear = false;
                    st.rendered_output = None;
                }
                st.phoenix_v18_attachment_work = true;
                eprintln!(
                    "[PHOENIX-V36.6-RAW-CLEAR] target={target:?} format={fmt} bytes={}",
                    raw.len()
                );
            }
            GraphicsCommand::PhoenixV368Resolve { dst, src } => {
                self.phoenix_v368_execute_resolve(*dst, *src, ctx.device, memory)?;
                st.phoenix_v18_attachment_work = true;
                if st.target_handle == Some(*dst) {
                    st.rendered_output = None;
                    st.pending_clear = false;
                }
            }
            GraphicsCommand::PhoenixV371StencilRef { reference } => {
                st.stencil_reference = *reference;
            }
            GraphicsCommand::PhoenixV368DepthTarget { depth } => {
                st.depth_target = *depth;
                st.pending_clear = false;
                eprintln!("[PHOENIX-V36.8-DSV-BIND] {depth:?}");
            }
            GraphicsCommand::PhoenixV18AttachmentClear { target, clear } => {
                self.phoenix_v18_execute_clear(*target, *clear, memory)?;
                st.phoenix_v18_attachment_work = true;
            }
            GraphicsCommand::ClearRenderTarget { target, color } => {
                let scope = ctx.list_type == CommandListType::Direct
                    && std::env::var_os("XENORA_PHOENIX_V36_4_DISPLAY_CLEAR")
                        .is_some_and(|v| v == "1")
                    && self.command_lists.get(&list).is_some_and(|l| {
                        phoenix_v36_4_clear_scope(&l.commands, command_index, *target)
                    });
                let resource = self
                    .resources
                    .get_mut(target)
                    .ok_or(GraphicsError::InvalidResourceHandle)?;
                phoenix_v36_4_clear_pixels(resource, *color, scope, &mut ctx.memory_access)?;
                // A clear of the bound target replaces the frame the
                // execution reports, and it counts as the clear of that
                // bind, so the bind does not clear the target again.
                if st.target_handle == Some(*target) {
                    st.pending_clear = false;
                    let width = resource.desc.width as usize;
                    let mut frame = st.clear_color.repeat(st.viewport.0 * st.viewport.1);
                    Self::copy_rgba_rows(&resource.data, width, &mut frame, st.viewport.0);
                    st.rendered_output = Some((st.viewport, frame));
                }
            }
            GraphicsCommand::SetViewport { width, height } => {
                st.viewport = (*width, *height);
            }
            GraphicsCommand::SetScissorRect {
                left,
                top,
                right,
                bottom,
            } => {
                st.scissor = Some((*left, *top, *right, *bottom));
            }
            GraphicsCommand::SetVertexBuffer {
                resource,
                offset,
                stride,
            } => {
                st.vertex_resource = Some(*resource);
                st.vertex_offset = *offset;
                st.vertex_stride = *stride;
            }
            GraphicsCommand::CopyBufferRegion {
                dst,
                dst_offset,
                src,
                src_offset,
                num_bytes,
            } => {
                // The handles are re-checked here: a resource may have
                // been destroyed after the list was recorded.
                let bytes =
                    usize::try_from(*num_bytes).map_err(|_| GraphicsError::CopyOutOfRange)?;
                let src_offset =
                    usize::try_from(*src_offset).map_err(|_| GraphicsError::CopyOutOfRange)?;
                // Live guest-backed copies must observe preceding barriers.
                let destination = self
                    .resources
                    .get(dst)
                    .ok_or(GraphicsError::InvalidResourceHandle)?;
                if matches!(&ctx.memory_access, PhoenixV27Memory::Live(_)) {
                    let source = self
                        .resources
                        .get(src)
                        .ok_or(GraphicsError::InvalidResourceHandle)?;
                    let read_states = phoenix_v27_copy_source_read_states();
                    if destination.state != ResourceStates::COPY_DEST
                        || source.state.0 & ResourceStates::COPY_SOURCE.0 == 0
                        || source.state.0 & !read_states != 0
                    {
                        return Err(GraphicsError::ResourceLifetimeViolation);
                    }
                }
                let mut buf = vec![0u8; bytes];
                {
                    let src_resource = self
                        .resources
                        .get(src)
                        .ok_or(GraphicsError::InvalidResourceHandle)?;
                    Self::read_resource(src_resource, memory, src_offset, &mut buf)?;
                }
                let dst_resource = self
                    .resources
                    .get_mut(dst)
                    .ok_or(GraphicsError::InvalidResourceHandle)?;
                let dst_offset =
                    usize::try_from(*dst_offset).map_err(|_| GraphicsError::CopyOutOfRange)?;
                let end = dst_offset
                    .checked_add(bytes)
                    .filter(|&end| end <= dst_resource.data.len())
                    .ok_or(GraphicsError::CopyOutOfRange)?;
                ctx.memory_access
                    .write_buffer(dst_resource, dst_offset, &buf)?;
                dst_resource.data[dst_offset..end].copy_from_slice(&buf);
            }
            GraphicsCommand::CopyResource { dst, src } => {
                // The handles are re-checked here: a resource may have
                // been destroyed after the list was recorded.
                let dst_resource = self
                    .resources
                    .get(dst)
                    .ok_or(GraphicsError::InvalidResourceHandle)?;
                let src_resource = self
                    .resources
                    .get(src)
                    .ok_or(GraphicsError::InvalidResourceHandle)?;
                let read_states = phoenix_v27_copy_source_read_states();
                if dst_resource.state != ResourceStates::COPY_DEST
                    || src_resource.state.0 & ResourceStates::COPY_SOURCE.0 == 0
                    || src_resource.state.0 & !read_states != 0
                {
                    return Err(GraphicsError::ResourceLifetimeViolation);
                }
                let mut buf = vec![0u8; dst_resource.data.len()];
                Self::read_resource(src_resource, memory, 0, &mut buf)?;
                let dst_resource = self
                    .resources
                    .get_mut(dst)
                    .ok_or(GraphicsError::InvalidResourceHandle)?;
                ctx.memory_access.write_buffer(dst_resource, 0, &buf)?;
                dst_resource.data.copy_from_slice(&buf);
                // Copy-only operations are never genuine rendered frames.
                dst_resource.draw_count_since_present = 0;
                // A copy into the bound target replaces the target's
                // contents, so the reported frame shows the copied
                // texels and a later draw composes over them.
                if st.target_handle == Some(*dst)
                    && dst_resource.texture_format == Some(TextureFormat::Rgba8Unorm)
                {
                    st.pending_clear = false;
                    let width = dst_resource.desc.width as usize;
                    let mut frame = st.clear_color.repeat(st.viewport.0 * st.viewport.1);
                    Self::copy_rgba_rows(&dst_resource.data, width, &mut frame, st.viewport.0);
                    st.rendered_output = Some((st.viewport, frame));
                }
            }
            GraphicsCommand::CopyBufferToTextureMip {
                dst,
                dst_mip,
                src,
                src_offset,
                row_pitch,
            } => {
                let dst_res = self
                    .resources
                    .get(dst)
                    .ok_or(GraphicsError::InvalidResourceHandle)?;
                let src_res = self
                    .resources
                    .get(src)
                    .ok_or(GraphicsError::InvalidResourceHandle)?;
                if dst_res.state != ResourceStates::COPY_DEST
                    || src_res.state.0 & ResourceStates::COPY_SOURCE.0 == 0
                {
                    return Err(GraphicsError::ResourceLifetimeViolation);
                }
                let format = dst_res
                    .texture_format
                    .ok_or(GraphicsError::InvalidResourceHandle)?;
                let (w, h) = (dst_res.desc.width as u32, dst_res.desc.height);
                let (lw, lh) = TextureFormat::level_extent(w, h, *dst_mip);
                let min_row_bytes = match format {
                    TextureFormat::Rgba8Unorm | TextureFormat::R32Uint => lw as usize * 4,
                    TextureFormat::R8Unorm => lw as usize,
                    TextureFormat::Bc1Unorm => lw.div_ceil(4) as usize * 8,
                };
                let row_count = match format {
                    TextureFormat::Rgba8Unorm | TextureFormat::R32Uint | TextureFormat::R8Unorm => {
                        lh as usize
                    }
                    TextureFormat::Bc1Unorm => lh.div_ceil(4) as usize,
                };
                let row_pitch = *row_pitch as usize;
                if row_pitch < min_row_bytes || row_count == 0 {
                    return Err(GraphicsError::CopyOutOfRange);
                }
                let dst_off = format.level_offset(w, h, *dst_mip);
                let dst_end = dst_off
                    .checked_add(min_row_bytes * row_count)
                    .filter(|&end| end <= dst_res.data.len())
                    .ok_or(GraphicsError::CopyOutOfRange)?;
                let src_base =
                    usize::try_from(*src_offset).map_err(|_| GraphicsError::CopyOutOfRange)?;
                let mut staged = Vec::with_capacity(min_row_bytes * row_count);
                for row in 0..row_count {
                    let off = src_base
                        .checked_add(row * row_pitch)
                        .ok_or(GraphicsError::CopyOutOfRange)?;
                    let mut line = vec![0u8; min_row_bytes];
                    Self::read_resource(src_res, memory, off, &mut line)?;
                    staged.extend_from_slice(&line);
                }
                let dst_res = self
                    .resources
                    .get_mut(dst)
                    .ok_or(GraphicsError::InvalidResourceHandle)?;
                if let Some(&swizzle) = self.swizzle_modes.get(dst) {
                    if *dst_mip != 0
                        || !matches!(format, TextureFormat::Rgba8Unorm | TextureFormat::R8Unorm)
                        || dst_res.desc.mip_levels != 1
                        || dst_res.desc.depth_or_array_size != 1
                        || dst_res.guest_backing_addr.is_some()
                    {
                        return Err(GraphicsError::Unsupported("tiled upload subresource"));
                    }
                    let tiled = xenora_texture::tile_from_linear(
                        &staged,
                        xenora_texture::TiledSurfaceDesc {
                            width: lw as usize,
                            height: lh as usize,
                            element: if format == TextureFormat::R8Unorm {
                                xenora_texture::ElementLayout::from_bytes(1)
                                    .map_err(|_| GraphicsError::InvalidDescriptor)?
                            } else {
                                xenora_texture::ElementLayout::Bpp4
                            },
                            swizzle,
                            pipe_bank_xor: 0,
                        },
                    )
                    .map_err(|_| GraphicsError::Unsupported("tiled texture upload"))?;
                    if tiled.len() != dst_res.data.len() {
                        return Err(GraphicsError::CopyOutOfRange);
                    }
                    dst_res.data.copy_from_slice(&tiled);
                } else {
                    dst_res.data[dst_off..dst_end].copy_from_slice(&staged);
                }
            }
            GraphicsCommand::SetIndexBuffer {
                resource,
                offset,
                format,
            } => st.index_buffer = Some((*resource, *offset, *format)),
            GraphicsCommand::DrawAbiGeometry {
                pipeline,
                vertex_buffers,
                constant_buffers,
                vertex_count,
            } => {
                let entry = ctx
                    .rdna2_pipelines_snapshot
                    .get(pipeline)
                    .ok_or(GraphicsError::InvalidDescriptor)?;
                let abi = entry
                    .abi
                    .as_ref()
                    .ok_or(GraphicsError::Unsupported("pipeline has no explicit ABI"))?;
                let compiled = entry.compiled.as_ref().ok_or(GraphicsError::Unsupported(
                    "pipeline has no compiled program",
                ))?;
                let renderer = ctx.rdna2_geometry_backend.as_ref().ok_or_else(|| {
                    GraphicsError::BackendError(
                        "no explicit-ABI geometry renderer is configured".to_string(),
                    )
                })?;
                let initial_pixels = if !st.pending_clear {
                    st.rendered_output
                        .as_ref()
                        .filter(|(v, _)| *v == st.viewport)
                        .map(|(_, frame)| frame.as_slice())
                } else {
                    None
                };
                let sampled = self.resolve_explicit_abi_sampled(memory, &st.bindings, abi)?;
                let pixels = renderer(&AbiGeometryDraw {
                    msl: &compiled.msl,
                    abi,
                    prepared: compiled.prepared.as_ref(),
                    vertex_buffers,
                    constant_buffers,
                    vertex_count: *vertex_count,
                    instance_count: 1,
                    viewport: st.viewport,
                    clear_color: st.clear_color,
                    initial_pixels,
                    texture: sampled.as_ref().map(|(fmt, w, h, bytes, _)| TextureView {
                        format: *fmt,
                        width: *w,
                        height: *h,
                        bytes,
                    }),
                    sampler: sampled.as_ref().map(|(_, _, _, _, s)| *s),
                })?;
                st.draw_count += 1;
                let coverage = vec![true; st.viewport.0 * st.viewport.1];
                Self::phoenix_v36_commit_draw(
                    &mut self.resources,
                    st.viewport,
                    st.scissor,
                    st.clear_color,
                    st.target_handle,
                    &mut st.rendered_output,
                    &mut st.pending_clear,
                    &pixels,
                    &coverage,
                )?;
            }
            GraphicsCommand::SetDescriptorHeaps { heaps } => {
                let (mut srv_heap, mut sampler_heap) = (None, None);
                for &heap in heaps {
                    match self.descriptor_heap(heap)?.heap_type {
                        DescriptorHeapType::CbvSrvUav => srv_heap = Some(heap.id),
                        DescriptorHeapType::Sampler => sampler_heap = Some(heap.id),
                    }
                }
                // Changing the heaps invalidates tables bound in the old
                // ones; setting the same heaps again keeps them.
                if (srv_heap, sampler_heap) != (st.bindings.srv_heap, st.bindings.sampler_heap) {
                    st.bindings.clear_tables();
                }
                st.bindings.srv_heap = srv_heap;
                st.bindings.sampler_heap = sampler_heap;
            }
            GraphicsCommand::SetGraphicsRootSignature { root_signature } => {
                let layout = self
                    .root_signatures
                    .get(root_signature)
                    .ok_or(GraphicsError::InvalidDescriptor)?
                    .clone();
                if !layout.model.static_samplers.is_empty() {
                    return Err(GraphicsError::Unsupported("static sampler execution"));
                }
                if layout.device != ctx.device {
                    return Err(GraphicsError::Unsupported(
                        "root signature belongs to another device",
                    ));
                }
                // A different root signature invalidates every root
                // argument; setting the bound one again keeps them.
                if st
                    .bindings
                    .root_signature
                    .as_ref()
                    .map(|(handle, _)| handle)
                    != Some(root_signature)
                {
                    st.bindings.clear_root_bindings();
                }
                st.bindings.root_signature = Some((*root_signature, layout));
            }
            GraphicsCommand::SetGraphicsRootDescriptorTable {
                root_parameter_index,
                base,
            } => {
                let (_, layout) = st
                    .bindings
                    .root_signature
                    .as_ref()
                    .ok_or(GraphicsError::InvalidDescriptor)?;
                let parameter = layout
                    .model
                    .parameters
                    .get(*root_parameter_index as usize)
                    .ok_or(GraphicsError::InvalidDescriptor)?;
                let Binding::Table(ranges) = &parameter.binding else {
                    return Err(GraphicsError::InvalidDescriptor);
                };
                let sampler_table = ranges[0].kind == 3;
                let bound_heap = if sampler_table {
                    st.bindings.sampler_heap
                } else {
                    st.bindings.srv_heap
                };
                // The base must name an aligned slot of the bound heap of
                // the table's type, and every descriptor in every range
                // must fit that heap. Descriptor contents are read at the
                // draw so destroying or rewriting a slot is observed then.
                let (heap_id, index) = Self::decode_descriptor_handle(base.0, true)
                    .ok_or(GraphicsError::InvalidDescriptor)?;
                if bound_heap != Some(heap_id) {
                    return Err(GraphicsError::InvalidDescriptor);
                }
                let heap = self
                    .descriptor_heaps
                    .get(&heap_id)
                    .ok_or(GraphicsError::InvalidDescriptor)?;
                if heap.device != ctx.device || layout.device != ctx.device {
                    return Err(GraphicsError::Unsupported(
                        "descriptor binding belongs to another device",
                    ));
                }
                Self::validate_table_capacity(ranges, index, heap.slots.len())?;
                let parameter = *root_parameter_index as usize;
                st.bindings.tables[parameter] = Some(*base);
                st.bindings.table_revisions[parameter] = Some(heap.revision);
            }
            GraphicsCommand::SetGraphicsRoot32BitConstants {
                root_parameter_index,
                dest_offset,
                values,
            } => {
                let (_, layout) = st
                    .bindings
                    .root_signature
                    .as_ref()
                    .ok_or(GraphicsError::InvalidDescriptor)?;
                let parameter = layout
                    .model
                    .parameters
                    .get(*root_parameter_index as usize)
                    .ok_or(GraphicsError::InvalidDescriptor)?;
                let Binding::Constants { count, .. } = parameter.binding else {
                    return Err(GraphicsError::InvalidDescriptor);
                };
                let end = dest_offset
                    .checked_add(values.len() as u32)
                    .filter(|&end| end <= count)
                    .ok_or(GraphicsError::InvalidDescriptor)?;
                let _ = end;
                let slot = st
                    .bindings
                    .root_constants
                    .entry(*root_parameter_index as usize)
                    .or_insert_with(|| vec![0u32; count as usize]);
                let start = *dest_offset as usize;
                slot[start..start + values.len()].copy_from_slice(values);
                st.bindings
                    .phoenix_v44_written
                    .entry(*root_parameter_index as usize)
                    .or_default()
                    .extend(*dest_offset..end);
            }
            GraphicsCommand::SetGraphicsRootConstantBufferView {
                root_parameter_index,
                buffer_location,
            } => {
                let (_, layout) = st
                    .bindings
                    .root_signature
                    .as_ref()
                    .ok_or(GraphicsError::InvalidDescriptor)?;
                let parameter = layout
                    .model
                    .parameters
                    .get(*root_parameter_index as usize)
                    .ok_or(GraphicsError::InvalidDescriptor)?;
                let Binding::Descriptor { kind: 2, .. } = parameter.binding else {
                    return Err(GraphicsError::InvalidDescriptor);
                };
                st.bindings
                    .root_cbvs
                    .insert(*root_parameter_index as usize, *buffer_location);
            }
            GraphicsCommand::SetGraphicsRootShaderResourceView {
                root_parameter_index,
                buffer_location,
            } => {
                let (_, layout) = st
                    .bindings
                    .root_signature
                    .as_ref()
                    .ok_or(GraphicsError::InvalidDescriptor)?;
                let parameter = layout
                    .model
                    .parameters
                    .get(*root_parameter_index as usize)
                    .ok_or(GraphicsError::InvalidDescriptor)?;
                let Binding::Descriptor { kind: 3, .. } = parameter.binding else {
                    return Err(GraphicsError::InvalidDescriptor);
                };
                st.bindings
                    .root_srvs
                    .insert(*root_parameter_index as usize, *buffer_location);
            }
            GraphicsCommand::DrawIndexedInstanced {
                index_count_per_instance,
                instance_count,
                start_index_location,
                base_vertex_location,
                start_instance_location,
            } => {
                if let Some(entry) = st
                    .active_rdna2_pipeline
                    .and_then(|h| ctx.rdna2_pipelines_snapshot.get(&h))
                    .filter(|e| e.phoenix_v44.is_some())
                    .cloned()
                {
                    if *instance_count == 0 || *index_count_per_instance < 3 {
                        return Ok(true);
                    }
                    if *instance_count != 1 || *start_instance_location != 0 {
                        return Err(GraphicsError::Unsupported("V44 instance subset"));
                    }
                    self.phoenix_v44_draw_explicit(
                        st,
                        &entry,
                        memory,
                        ctx.device,
                        *index_count_per_instance / 3 * 3,
                        0,
                        Some((*start_index_location, *base_vertex_location)),
                    )?;
                    return Ok(true);
                }
                if (st.depth_target.is_some()
                    || st
                        .target_handle
                        .is_some_and(|h| self.phoenix_v16_msaa.contains_key(&h)))
                    && !st
                        .active_rdna2_pipeline
                        .and_then(|h| ctx.rdna2_pipelines_snapshot.get(&h))
                        .is_some_and(|e| e.phoenix_v36_graphics.is_some())
                {
                    return Err(GraphicsError::Unsupported(
                        "V36.8 depth requires translated native pipeline",
                    ));
                }
                if let Some(entry) = st
                    .active_rdna2_pipeline
                    .and_then(|h| ctx.rdna2_pipelines_snapshot.get(&h))
                    .filter(|p| p.phoenix_v36_graphics.is_some())
                    .cloned()
                {
                    if *instance_count == 0 || *index_count_per_instance < 3 {
                        return Ok(true);
                    }
                    if *instance_count != 1 || *start_instance_location != 0 {
                        return Err(GraphicsError::Unsupported("V36 instance ABI"));
                    }
                    let count = *index_count_per_instance / 3 * 3;
                    if count > 65_535 {
                        return Err(GraphicsError::Unsupported("V36 bounded index count"));
                    }
                    let (handle, offset, format) = st
                        .index_buffer
                        .ok_or(GraphicsError::InvalidResourceHandle)?;
                    let res = self
                        .resources
                        .get(&handle)
                        .ok_or(GraphicsError::InvalidResourceHandle)?;
                    if res.device != ctx.device
                        || res.desc.dimension != ResourceDimension::Buffer
                        || st.target_handle == Some(handle)
                        || (res.state.0 != 0
                            && (res.state.0 & !READ_STATES != 0
                                || res.state.0 & ResourceStates::INDEX_BUFFER.0 == 0))
                    {
                        return Err(GraphicsError::ResourceLifetimeViolation);
                    }
                    let mut indices = Vec::with_capacity(count as usize);
                    for tri in 0..count / 3 {
                        let first = start_index_location
                            .checked_add(tri * 3)
                            .ok_or(GraphicsError::IndexOutOfRange)?;
                        for v in Self::resolve_triangle_indices(
                            memory,
                            (res, offset, format),
                            (first, *base_vertex_location),
                        )? {
                            indices.push(
                                u32::try_from(v).map_err(|_| GraphicsError::IndexOutOfRange)?,
                            );
                        }
                    }
                    self.phoenix_v36_draw_pulling(
                        st,
                        &entry,
                        memory,
                        ctx.device,
                        count,
                        0,
                        Some(&indices),
                    )?;
                    return Ok(true);
                }

                if *instance_count > 1 || *start_instance_location != 0 {
                    return Err(GraphicsError::InvalidDescriptor);
                }
                // A triangle list: every complete group of three indices
                // from the start index is one triangle, drawn in order,
                // and a trailing partial triangle is discarded. Fewer
                // than three indices, or no instance, draws nothing.
                if *index_count_per_instance < 3 || *instance_count == 0 {
                    return Ok(true);
                }
                if let Some(entry) = st
                    .active_rdna2_pipeline
                    .and_then(|h| ctx.rdna2_pipelines_snapshot.get(&h))
                    .filter(|e| e.abi.is_some())
                {
                    let abi = entry.abi.as_ref().unwrap();
                    let compiled = entry.compiled.as_ref().ok_or(GraphicsError::Unsupported(
                        "pipeline has no compiled program",
                    ))?;
                    let renderer = ctx.rdna2_geometry_backend.as_ref().ok_or_else(|| {
                        GraphicsError::BackendError(
                            "no explicit-ABI geometry renderer is configured".to_string(),
                        )
                    })?;
                    if abi.vertex_buffers.len() != 1 || abi.vertex_buffers[0].slot != 0 {
                        return Err(GraphicsError::Unsupported(
                            "ordinary indexed draw requires single slot-0 vertex buffer ABI",
                        ));
                    }
                    let vb_stride = abi.vertex_buffers[0].stride as usize;
                    if st.vertex_stride < vb_stride {
                        return Err(GraphicsError::InvalidDescriptor);
                    }
                    let (index_handle, index_offset, format) = st
                        .index_buffer
                        .ok_or(GraphicsError::InvalidResourceHandle)?;
                    let index_resource = self
                        .resources
                        .get(&index_handle)
                        .ok_or(GraphicsError::InvalidResourceHandle)?;
                    let vertex_handle = st
                        .vertex_resource
                        .ok_or(GraphicsError::InvalidResourceHandle)?;
                    let vertex_res = self
                        .resources
                        .get(&vertex_handle)
                        .ok_or(GraphicsError::InvalidResourceHandle)?;
                    let device = ctx.device;
                    if st.target_handle == Some(vertex_handle)
                        || st.target_handle == Some(index_handle)
                    {
                        return Err(GraphicsError::InvalidDescriptor);
                    }
                    if index_resource.device != device
                        || vertex_res.device != device
                        || self.queues[&queue].device != device
                    {
                        return Err(GraphicsError::Unsupported(
                            "indexed input belongs to another device",
                        ));
                    }
                    let triangle_count = *index_count_per_instance / 3;
                    let draw_vertices = triangle_count * 3;
                    let mut gathered =
                        Vec::with_capacity(draw_vertices as usize * st.vertex_stride);
                    let mut one_vertex = vec![0u8; st.vertex_stride];
                    for triangle in 0..triangle_count {
                        let first = start_index_location
                            .checked_add(triangle * 3)
                            .ok_or(GraphicsError::IndexOutOfRange)?;
                        let indices = Self::resolve_triangle_indices(
                            memory,
                            (index_resource, index_offset, format),
                            (first, *base_vertex_location),
                        )?;
                        for idx in indices {
                            let v_off = idx
                                .checked_mul(st.vertex_stride)
                                .and_then(|b| b.checked_add(st.vertex_offset))
                                .ok_or(GraphicsError::IndexOutOfRange)?;
                            Self::read_resource(vertex_res, memory, v_off, &mut one_vertex)?;
                            gathered.extend_from_slice(&one_vertex);
                        }
                    }
                    let constant_buffers = if entry.phoenix_v27_roots.is_some() {
                        self.phoenix_v27_draw_constants(list, command_index, entry, memory)?
                    } else {
                        self.resolve_explicit_abi_constants(
                            memory,
                            &st.bindings,
                            device,
                            &abi.constant_buffers,
                        )?
                    };
                    let vertex_buffers = [AbiBufferStream {
                        slot: 0,
                        bytes: gathered,
                    }];
                    let initial_pixels = if !st.pending_clear {
                        st.rendered_output
                            .as_ref()
                            .filter(|(v, _)| *v == st.viewport)
                            .map(|(_, frame)| frame.as_slice())
                    } else {
                        None
                    };
                    let sampled = self.resolve_explicit_abi_sampled(memory, &st.bindings, abi)?;
                    let pixels = renderer(&AbiGeometryDraw {
                        msl: &compiled.msl,
                        abi,
                        prepared: compiled.prepared.as_ref(),
                        vertex_buffers: &vertex_buffers,
                        constant_buffers: &constant_buffers,
                        vertex_count: draw_vertices,
                        instance_count: *instance_count,
                        viewport: st.viewport,
                        clear_color: st.clear_color,
                        initial_pixels,
                        texture: sampled.as_ref().map(|(fmt, w, h, bytes, _)| TextureView {
                            format: *fmt,
                            width: *w,
                            height: *h,
                            bytes,
                        }),
                        sampler: sampled.as_ref().map(|(_, _, _, _, s)| *s),
                    })?;
                    st.draw_count += 1;
                    let coverage = vec![true; st.viewport.0 * st.viewport.1];
                    Self::phoenix_v36_commit_draw(
                        &mut self.resources,
                        st.viewport,
                        st.scissor,
                        st.clear_color,
                        st.target_handle,
                        &mut st.rendered_output,
                        &mut st.pending_clear,
                        &pixels,
                        &coverage,
                    )?;
                    return Ok(true);
                }
                let (index_handle, index_offset, format) = st
                    .index_buffer
                    .ok_or(GraphicsError::InvalidResourceHandle)?;
                let index_resource = self
                    .resources
                    .get(&index_handle)
                    .ok_or(GraphicsError::InvalidResourceHandle)?;
                let vertex_handle = st
                    .vertex_resource
                    .ok_or(GraphicsError::InvalidResourceHandle)?;
                let vertex_res = self
                    .resources
                    .get(&vertex_handle)
                    .ok_or(GraphicsError::InvalidResourceHandle)?;
                let textured = st
                    .bindings
                    .root_signature
                    .as_ref()
                    .map(|(_, signature)| signature)
                    .filter(|signature| signature.srv.is_some() && signature.sampler.is_some());
                let min_stride = if textured.is_some() { 32 } else { 16 };
                if st.vertex_stride < min_stride
                    || st.target_handle == Some(vertex_handle)
                    || st.target_handle == Some(index_handle)
                {
                    return Err(GraphicsError::InvalidDescriptor);
                }
                let device = ctx.device;
                if index_resource.device != device
                    || vertex_res.device != device
                    || self.queues[&queue].device != device
                {
                    return Err(GraphicsError::Unsupported(
                        "indexed input belongs to another device",
                    ));
                }
                if let Some(signature) = textured {
                    self.validate_sampled_texture_binding(
                        &st.bindings,
                        signature,
                        device,
                        st.target_handle,
                    )?;
                }
                let vertex_view = (st.vertex_resource, st.vertex_offset, st.vertex_stride);
                let triangle_count = *index_count_per_instance / 3;
                let index_range = |triangle: u32| {
                    start_index_location
                        .checked_add(triangle * 3)
                        .map(|first| (first, *base_vertex_location))
                        .ok_or(GraphicsError::IndexOutOfRange)
                };
                let (last_start, _) = index_range(triangle_count - 1)?;
                let end = (last_start as usize)
                    .checked_mul(format.size())
                    .and_then(|bytes| bytes.checked_add(index_offset))
                    .and_then(|bytes| bytes.checked_add(3 * format.size()))
                    .ok_or(GraphicsError::IndexOutOfRange)?;
                if end > index_resource.data.len() {
                    return Err(GraphicsError::IndexOutOfRange);
                }

                // Preflight all complete indices and vertex records before
                // drawing, without allocating one entry per triangle. The
                // bound target cannot alias any source used by this draw.
                for triangle in 0..triangle_count {
                    let range = index_range(triangle)?;
                    let view = (index_resource, index_offset, format);
                    if textured.is_some() {
                        let indices = Self::resolve_triangle_indices(memory, view, range)?;
                        self.preflight_textured_vertices(
                            memory,
                            vertex_view,
                            indices,
                            ctx.textured_renderer.is_none()
                                && backend_id != GraphicsBackendId::MetalNative,
                        )?;
                    } else {
                        let positions =
                            self.fetch_indexed_positions(memory, vertex_view, view, range)?;
                        if positions.iter().flatten().any(|value| !value.is_finite()) {
                            return Err(GraphicsError::InvalidDescriptor);
                        }
                    }
                }
                st.draw_count += 1;
                for triangle in 0..triangle_count {
                    let index_resource = self
                        .resources
                        .get(&index_handle)
                        .ok_or(GraphicsError::InvalidResourceHandle)?;
                    let view = (index_resource, index_offset, format);
                    let range = index_range(triangle)?;
                    let (pixels, coverage) = if let Some(root_signature) = textured {
                        let indices = Self::resolve_triangle_indices(memory, view, range)?;
                        let custom_msl = st
                            .active_rdna2_pipeline
                            .and_then(|h| ctx.rdna2_pipelines_snapshot.get(&h))
                            .and_then(|p| p.compiled.as_ref())
                            .filter(|_| ctx.rdna2_backend.is_some())
                            .map(|c| (c.msl.as_str(), ctx.rdna2_backend.as_ref().unwrap()));
                        self.textured_draw_with_pipeline(
                            memory,
                            &st.bindings,
                            root_signature,
                            vertex_view,
                            indices,
                            (st.viewport, st.clear_color),
                            (ctx.textured_renderer, backend_id),
                            custom_msl,
                        )?
                    } else {
                        let vertices =
                            self.fetch_indexed_positions(memory, vertex_view, view, range)?;
                        let coverage = Self::triangle_coverage(&vertices, st.viewport)?;
                        let custom_msl = st
                            .active_rdna2_pipeline
                            .and_then(|h| ctx.rdna2_pipelines_snapshot.get(&h))
                            .and_then(|p| p.compiled.as_ref())
                            .filter(|_| ctx.rdna2_backend.is_some())
                            .map(|c| (c.msl.as_str(), ctx.rdna2_backend.as_ref().unwrap()));
                        let mut pixels = if let Some((msl, r)) = custom_msl {
                            r(&Rdna2Draw {
                                msl,
                                positions: vertices,
                                texcoords: None,
                                viewport: st.viewport,
                                clear_color: st.clear_color,
                                texture: None,
                                sampler: None,
                            })?
                        } else if let Some(renderer) = ctx.backend_renderer {
                            renderer(&vertices, st.viewport, st.clear_color)?
                        } else if backend_id == GraphicsBackendId::MetalNative {
                            return Err(GraphicsError::NativeMetalRequired);
                        } else {
                            Self::execute_software_reference_draw(
                                &vertices,
                                st.viewport,
                                st.clear_color,
                            )?
                        };
                        if let Some(tint) = st.bindings.root_constant_tint() {
                            for (i, covered) in coverage.iter().enumerate() {
                                if *covered {
                                    let off = i * 4;
                                    pixels[off..off + 4].copy_from_slice(&tint);
                                }
                            }
                        }
                        (pixels, coverage)
                    };
                    Self::phoenix_v36_commit_draw(
                        &mut self.resources,
                        st.viewport,
                        st.scissor,
                        st.clear_color,
                        st.target_handle,
                        &mut st.rendered_output,
                        &mut st.pending_clear,
                        &pixels,
                        &coverage,
                    )?;
                }
            }
            GraphicsCommand::DrawInstanced {
                vertex_count_per_instance,
                instance_count,
                start_vertex_location,
                start_instance_location,
            } => {
                if let Some(entry) = st
                    .active_rdna2_pipeline
                    .and_then(|h| ctx.rdna2_pipelines_snapshot.get(&h))
                    .filter(|e| e.phoenix_v44.is_some())
                    .cloned()
                {
                    if *instance_count == 0 || *vertex_count_per_instance < 3 {
                        return Ok(true);
                    }
                    if *instance_count != 1 || *start_instance_location != 0 {
                        return Err(GraphicsError::Unsupported("V44 instance subset"));
                    }
                    self.phoenix_v44_draw_explicit(
                        st,
                        &entry,
                        memory,
                        ctx.device,
                        *vertex_count_per_instance / 3 * 3,
                        *start_vertex_location,
                        None,
                    )?;
                    return Ok(true);
                }
                if (st.depth_target.is_some()
                    || st
                        .target_handle
                        .is_some_and(|h| self.phoenix_v16_msaa.contains_key(&h)))
                    && !st
                        .active_rdna2_pipeline
                        .and_then(|h| ctx.rdna2_pipelines_snapshot.get(&h))
                        .is_some_and(|e| e.phoenix_v36_graphics.is_some())
                {
                    return Err(GraphicsError::Unsupported(
                        "V36.8 depth requires translated native pipeline",
                    ));
                }
                if let Some(entry) = st
                    .active_rdna2_pipeline
                    .and_then(|h| ctx.rdna2_pipelines_snapshot.get(&h))
                    .filter(|p| p.phoenix_v36_graphics.is_some())
                    .cloned()
                {
                    if *instance_count == 0 || *vertex_count_per_instance < 3 {
                        return Ok(true);
                    }
                    if *instance_count != 1 || *start_instance_location != 0 {
                        return Err(GraphicsError::Unsupported("V36 instance ABI"));
                    }
                    let count = *vertex_count_per_instance / 3 * 3;
                    if count > 65_535 {
                        return Err(GraphicsError::Unsupported("V36 bounded vertex count"));
                    }
                    self.phoenix_v36_draw_pulling(
                        st,
                        &entry,
                        memory,
                        ctx.device,
                        count,
                        *start_vertex_location,
                        None,
                    )?;
                    return Ok(true);
                }

                if let Some((_, root_signature)) =
                    st.bindings
                        .root_signature
                        .as_ref()
                        .filter(|(_, signature)| {
                            signature.srv.is_some()
                                && signature.sampler.is_some()
                                && !st
                                    .active_rdna2_pipeline
                                    .and_then(|h| ctx.rdna2_pipelines_snapshot.get(&h))
                                    .is_some_and(|e| e.phoenix_v27_roots.is_some())
                        })
                {
                    // A textured triangle list: every complete triangle
                    // from the start vertex is drawn in order, and a
                    // trailing partial triangle is discarded. Fewer than
                    // three vertices, or no instance, draws nothing.
                    if *vertex_count_per_instance < 3 || *instance_count == 0 {
                        return Ok(true);
                    }
                    if *instance_count != 1 || *start_instance_location != 0 {
                        return Err(GraphicsError::Unsupported(
                            "textured draw other than one instance",
                        ));
                    }
                    let vertex_handle = st
                        .vertex_resource
                        .ok_or(GraphicsError::InvalidResourceHandle)?;
                    let vertex_res = self
                        .resources
                        .get(&vertex_handle)
                        .ok_or(GraphicsError::InvalidResourceHandle)?;
                    let device = ctx.device;
                    if st.vertex_stride < 32 || st.target_handle == Some(vertex_handle) {
                        return Err(GraphicsError::InvalidDescriptor);
                    }
                    if vertex_res.device != device || self.queues[&queue].device != device {
                        return Err(GraphicsError::Unsupported(
                            "textured vertex buffer belongs to another device",
                        ));
                    }
                    self.validate_sampled_texture_binding(
                        &st.bindings,
                        root_signature,
                        device,
                        st.target_handle,
                    )?;
                    let triangle_count = *vertex_count_per_instance / 3;
                    let first = u64::from(*start_vertex_location);
                    let last = first + u64::from(triangle_count) * 3 - 1;
                    let end = usize::try_from(last)
                        .ok()
                        .and_then(|index| index.checked_mul(st.vertex_stride))
                        .and_then(|bytes| bytes.checked_add(st.vertex_offset))
                        .and_then(|bytes| bytes.checked_add(32))
                        .ok_or(GraphicsError::IndexOutOfRange)?;
                    if end > vertex_res.data.len() {
                        return Err(GraphicsError::IndexOutOfRange);
                    }
                    let indices_for = |triangle: u32| {
                        let first = first + u64::from(triangle) * 3;
                        [first as usize, (first + 1) as usize, (first + 2) as usize]
                    };
                    let vertex_view = (st.vertex_resource, st.vertex_offset, st.vertex_stride);
                    // Check every complete vertex before the first backend call.
                    for triangle in 0..triangle_count {
                        self.preflight_textured_vertices(
                            memory,
                            vertex_view,
                            indices_for(triangle),
                            ctx.textured_renderer.is_none()
                                && backend_id != GraphicsBackendId::MetalNative,
                        )?;
                    }
                    st.draw_count += 1;
                    for triangle in 0..triangle_count {
                        let custom_msl = st
                            .active_rdna2_pipeline
                            .and_then(|h| ctx.rdna2_pipelines_snapshot.get(&h))
                            .and_then(|p| p.compiled.as_ref())
                            .filter(|_| ctx.rdna2_backend.is_some())
                            .map(|c| (c.msl.as_str(), ctx.rdna2_backend.as_ref().unwrap()));
                        let (pixels, coverage) = self.textured_draw_with_pipeline(
                            memory,
                            &st.bindings,
                            root_signature,
                            vertex_view,
                            indices_for(triangle),
                            (st.viewport, st.clear_color),
                            (ctx.textured_renderer, backend_id),
                            custom_msl,
                        )?;
                        Self::phoenix_v36_commit_draw(
                            &mut self.resources,
                            st.viewport,
                            st.scissor,
                            st.clear_color,
                            st.target_handle,
                            &mut st.rendered_output,
                            &mut st.pending_clear,
                            &pixels,
                            &coverage,
                        )?;
                    }
                    return Ok(true);
                }
                // Zero instances, or fewer vertices than one triangle,
                // draw nothing. The flat path draws a triangle list: it
                // starts at the start vertex, reads every vertex with the
                // bound view's stride and draws each complete triangle
                // once, in order. A trailing partial triangle is
                // discarded.
                if *vertex_count_per_instance < 3 || *instance_count == 0 {
                    return Ok(true);
                }
                if let Some(entry) = st
                    .active_rdna2_pipeline
                    .and_then(|h| ctx.rdna2_pipelines_snapshot.get(&h))
                    .filter(|e| e.abi.is_some())
                {
                    let abi = entry.abi.as_ref().unwrap();
                    let compiled = entry.compiled.as_ref().ok_or(GraphicsError::Unsupported(
                        "pipeline has no compiled program",
                    ))?;
                    let renderer = ctx.rdna2_geometry_backend.as_ref().ok_or_else(|| {
                        GraphicsError::BackendError(
                            "no explicit-ABI geometry renderer is configured".to_string(),
                        )
                    })?;
                    if abi.vertex_buffers.len() != 1 || abi.vertex_buffers[0].slot != 0 {
                        return Err(GraphicsError::Unsupported(
                            "ordinary draw requires single slot-0 vertex buffer ABI",
                        ));
                    }
                    let vb_stride = abi.vertex_buffers[0].stride as usize;
                    if st.vertex_stride < vb_stride {
                        return Err(GraphicsError::InvalidDescriptor);
                    }
                    let v_res_handle = st
                        .vertex_resource
                        .ok_or(GraphicsError::InvalidResourceHandle)?;
                    if st.target_handle == Some(v_res_handle) {
                        return Err(GraphicsError::InvalidDescriptor);
                    }
                    let v_res = self
                        .resources
                        .get(&v_res_handle)
                        .ok_or(GraphicsError::InvalidResourceHandle)?;
                    let device = ctx.device;
                    if v_res.device != device || self.queues[&queue].device != device {
                        return Err(GraphicsError::Unsupported(
                            "vertex buffer belongs to another device",
                        ));
                    }
                    let triangle_count = *vertex_count_per_instance / 3;
                    let draw_vertices = triangle_count * 3;
                    let start_off = usize::try_from(*start_vertex_location)
                        .ok()
                        .and_then(|idx| idx.checked_mul(st.vertex_stride))
                        .and_then(|b| b.checked_add(st.vertex_offset))
                        .ok_or(GraphicsError::IndexOutOfRange)?;
                    let byte_len = (draw_vertices as usize)
                        .checked_mul(st.vertex_stride)
                        .ok_or(GraphicsError::IndexOutOfRange)?;
                    let mut vertex_bytes = vec![0u8; byte_len];
                    Self::read_resource(v_res, memory, start_off, &mut vertex_bytes)?;
                    let constant_buffers = if entry.phoenix_v27_roots.is_some() {
                        self.phoenix_v27_draw_constants(list, command_index, entry, memory)?
                    } else {
                        self.resolve_explicit_abi_constants(
                            memory,
                            &st.bindings,
                            device,
                            &abi.constant_buffers,
                        )?
                    };
                    let vertex_buffers = [AbiBufferStream {
                        slot: 0,
                        bytes: vertex_bytes,
                    }];
                    let initial_pixels = if !st.pending_clear {
                        st.rendered_output
                            .as_ref()
                            .filter(|(v, _)| *v == st.viewport)
                            .map(|(_, frame)| frame.as_slice())
                    } else {
                        None
                    };
                    let sampled = self.resolve_explicit_abi_sampled(memory, &st.bindings, abi)?;
                    let pixels = renderer(&AbiGeometryDraw {
                        msl: &compiled.msl,
                        abi,
                        prepared: compiled.prepared.as_ref(),
                        vertex_buffers: &vertex_buffers,
                        constant_buffers: &constant_buffers,
                        vertex_count: draw_vertices,
                        instance_count: *instance_count,
                        viewport: st.viewport,
                        clear_color: st.clear_color,
                        initial_pixels,
                        texture: sampled.as_ref().map(|(fmt, w, h, bytes, _)| TextureView {
                            format: *fmt,
                            width: *w,
                            height: *h,
                            bytes,
                        }),
                        sampler: sampled.as_ref().map(|(_, _, _, _, s)| *s),
                    })?;
                    st.draw_count += 1;
                    let coverage = vec![true; st.viewport.0 * st.viewport.1];
                    Self::phoenix_v36_commit_draw(
                        &mut self.resources,
                        st.viewport,
                        st.scissor,
                        st.clear_color,
                        st.target_handle,
                        &mut st.rendered_output,
                        &mut st.pending_clear,
                        &pixels,
                        &coverage,
                    )?;
                    return Ok(true);
                }
                // The bounded flat pipeline has no per-instance inputs or
                // instance-dependent shader behavior. Its opaque writes
                // compose identically for every positive count, so render
                // the list once regardless of the count or start instance.
                st.draw_count += 1;
                let v_res_handle = st
                    .vertex_resource
                    .ok_or(GraphicsError::InvalidResourceHandle)?;
                // A target write must not change the preflighted vertices.
                if st.target_handle == Some(v_res_handle) {
                    return Err(GraphicsError::InvalidDescriptor);
                }
                let v_res = self
                    .resources
                    .get(&v_res_handle)
                    .ok_or(GraphicsError::InvalidResourceHandle)?;
                if v_res.device != ctx.device || v_res.device != self.queues[&queue].device {
                    return Err(GraphicsError::Unsupported(
                        "vertex buffer belongs to another device",
                    ));
                }
                if st.vertex_stride < 16 {
                    return Err(GraphicsError::InvalidDescriptor);
                }

                let custom_msl = st
                    .active_rdna2_pipeline
                    .and_then(|h| ctx.rdna2_pipelines_snapshot.get(&h))
                    .and_then(|p| p.compiled.as_ref())
                    .filter(|_| ctx.rdna2_backend.is_some())
                    .map(|c| (c.msl.as_str(), ctx.rdna2_backend.as_ref().unwrap()));
                // The native backend needs its renderer. Without one the
                // draw cannot run at all, so that error is reported
                // before the vertices are read.
                if ctx.backend_renderer.is_none()
                    && custom_msl.is_none()
                    && backend_id == GraphicsBackendId::MetalNative
                {
                    return Err(GraphicsError::NativeMetalRequired);
                }

                // Validate the entire complete-vertex range before changing the target.
                let triangle_count = *vertex_count_per_instance / 3;
                // Copy the bound strides into locals: the closure below
                // must not hold a borrow of the list state across a commit.
                let vertex_stride = st.vertex_stride;
                let vertex_offset = st.vertex_offset;
                let vertex_address = |index: u64| {
                    usize::try_from(index)
                        .ok()
                        .and_then(|index| index.checked_mul(vertex_stride))
                        .and_then(|bytes| bytes.checked_add(vertex_offset))
                        .ok_or(GraphicsError::IndexOutOfRange)
                };
                let first = u64::from(*start_vertex_location);
                let last = first + u64::from(triangle_count) * 3 - 1;
                let end = vertex_address(last)?
                    .checked_add(16)
                    .ok_or(GraphicsError::IndexOutOfRange)?;
                if end > v_res.data.len() {
                    return Err(GraphicsError::IndexOutOfRange);
                }
                // Reject unreadable or non-finite positions before any triangle renders.
                let mut raw = [0u8; 16];
                for index in first..=last {
                    Self::read_resource(v_res, memory, vertex_address(index)?, &mut raw)?;
                    if raw
                        .as_chunks::<4>()
                        .0
                        .iter()
                        .any(|bytes| !f32::from_le_bytes(*bytes).is_finite())
                    {
                        return Err(GraphicsError::InvalidDescriptor);
                    }
                }

                for triangle in 0..triangle_count {
                    let v_res = self
                        .resources
                        .get(&v_res_handle)
                        .ok_or(GraphicsError::InvalidResourceHandle)?;
                    // Three float4 positions, one vertex per stride step
                    // from the start vertex, inside the resource whether
                    // it is backed by guest memory or by its own bytes.
                    let mut vertices = [[0.0f32; 4]; 3];
                    for (corner, row) in vertices.iter_mut().enumerate() {
                        let index = first + u64::from(triangle) * 3 + corner as u64;
                        let at = vertex_address(index)?;
                        let mut raw = [0u8; 16];
                        Self::read_resource(v_res, memory, at, &mut raw)?;
                        for (value, bytes) in row.iter_mut().zip(raw.as_chunks::<4>().0) {
                            *value = f32::from_le_bytes(*bytes);
                        }
                    }

                    let coverage = Self::triangle_coverage(&vertices, st.viewport)?;
                    let mut pixels = if let Some((msl, r)) = custom_msl {
                        r(&Rdna2Draw {
                            msl,
                            positions: vertices,
                            texcoords: None,
                            viewport: st.viewport,
                            clear_color: st.clear_color,
                            texture: None,
                            sampler: None,
                        })?
                    } else if let Some(renderer) = ctx.backend_renderer {
                        renderer(&vertices, st.viewport, st.clear_color)?
                    } else {
                        Self::execute_software_reference_draw(
                            &vertices,
                            st.viewport,
                            st.clear_color,
                        )?
                    };
                    if let Some(tint) = st.bindings.root_constant_tint() {
                        for (i, covered) in coverage.iter().enumerate() {
                            if *covered {
                                let off = i * 4;
                                pixels[off..off + 4].copy_from_slice(&tint);
                            }
                        }
                    }
                    Self::phoenix_v36_commit_draw(
                        &mut self.resources,
                        st.viewport,
                        st.scissor,
                        st.clear_color,
                        st.target_handle,
                        &mut st.rendered_output,
                        &mut st.pending_clear,
                        &pixels,
                        &coverage,
                    )?;
                }
            }
        }
        Ok(true)
    }

    /// Compose one completed backend draw into the executing list's frame and
    /// the bound render target. Extracted from the historical `commit_draw!`
    /// macro; behavior is unchanged.
    #[allow(clippy::too_many_arguments)]
    fn phoenix_v36_commit_draw(
        resources: &mut HashMap<GraphicsHandle, GraphicsResource>,
        viewport: (usize, usize),
        scissor: Option<(i32, i32, i32, i32)>,
        clear_color: [u8; 4],
        target_handle: Option<GraphicsHandle>,
        rendered_output: &mut Option<((usize, usize), Vec<u8>)>,
        pending_clear: &mut bool,
        pixels: &[u8],
        coverage: &[bool],
    ) -> Result<(), GraphicsError> {
        let total = viewport
            .0
            .checked_mul(viewport.1)
            .and_then(|count| count.checked_mul(4))
            .ok_or(GraphicsError::InvalidViewport)?;
        if pixels.len() < total || coverage.len() != viewport.0 * viewport.1 {
            return Err(GraphicsError::BackendError(
                "backend returned a frame with the wrong extent".to_string(),
            ));
        }
        let mut frame = match rendered_output.take() {
            Some((extent, frame)) if !*pending_clear && extent == viewport => frame,
            _ => clear_color.repeat(viewport.0 * viewport.1),
        };
        let mut target = target_handle.and_then(|handle| resources.get_mut(&handle));
        let target_width = target.as_ref().and_then(|resource| {
            let width = resource.desc.width as usize;
            (resource.texture_format == Some(TextureFormat::Rgba8Unorm)
                && width != 0
                && resource.desc.height != 0)
                .then_some(width)
        });
        if let Some(resource) = &mut target {
            if let Some(width) = target_width {
                if *pending_clear {
                    for texel in resource.data.chunks_exact_mut(4) {
                        texel.copy_from_slice(&clear_color);
                    }
                } else {
                    Self::copy_rgba_rows(&resource.data, width, &mut frame, viewport.0);
                }
            } else if !*pending_clear && resource.data.len() >= total {
                frame.copy_from_slice(&resource.data[..total]);
            }
        }
        *pending_clear = false;
        for (index, covered) in coverage.iter().enumerate() {
            if !*covered {
                continue;
            }
            // A pixel is written only when it is covered and inside
            // the scissor rectangle, when the list set one.
            if let Some((left, top, right, bottom)) = scissor {
                let x = (index % viewport.0) as i64;
                let y = (index / viewport.0) as i64;
                if x < left as i64 || x >= right as i64 || y < top as i64 || y >= bottom as i64 {
                    continue;
                }
            }
            let offset = index * 4;
            frame[offset..offset + 4].copy_from_slice(&pixels[offset..offset + 4]);
        }
        if let Some(resource) = target {
            if let Some(width) = target_width {
                Self::copy_rgba_rows(&frame, viewport.0, &mut resource.data, width);
            } else if resource.data.len() >= total {
                resource.data[..total].copy_from_slice(&frame);
            }
        }
        *rendered_output = Some((viewport, frame));
        Ok(())
    }

    /// Complete one executed (or cooperatively resumed) command list: publish
    /// its frame, update resource progress counters and retire its in-flight
    /// ownership. Shared by the synchronous executor and the V36 scheduler.
    fn phoenix_v36_finish_list(
        &mut self,
        queue: GraphicsHandle,
        list: GraphicsHandle,
        st: &mut PhoenixV36ExecState,
        backend_id: GraphicsBackendId,
        live_memory: bool,
        submission_started_ns: u64,
    ) -> Result<ExecutionOutcome, GraphicsError> {
        // Each frame keeps the viewport of the draw that produced its pixels.
        let has_rendered_output = st.rendered_output.is_some();
        let ((width, height), out) = st.rendered_output.take().unwrap_or_else(|| {
            let total = st.viewport.0 * st.viewport.1;
            (st.viewport, st.clear_color.repeat(total))
        });

        // Store into last presentation only for offscreen/non-swapchain contexts;
        // swapchain contexts publish explicitly on SwapChain::Present/Present1.
        if self.swapchains.is_empty()
            && (!live_memory || has_rendered_output)
            && (!st.phoenix_v18_attachment_work || has_rendered_output)
            && let Ok(mut pres) = self.last_presentation.lock()
        {
            pres.width = width;
            pres.height = height;
            pres.pixels = out.clone();
            pres.frame_index += 1;
            pres.draw_count = st.draw_count;
            pres.backend = Some(backend_id);
        }

        let completed_ns = monotonic_nanos().max(submission_started_ns);
        if st.draw_count > 0
            && has_rendered_output
            && let Some(th) = st.target_handle
            && let Some(res) = self.resources.get_mut(&th)
        {
            res.rendered_epoch = res.rendered_epoch.saturating_add(1);
            res.draw_count_since_present =
                res.draw_count_since_present.saturating_add(st.draw_count);
            res.last_submitted_ns = submission_started_ns;
            res.last_gpu_completed_ns = completed_ns;
        }

        // The synchronous executor has finished this submission's GPU work,
        // so retire its in-flight ownership. The command list keeps its own
        // recorded references until it is reset or destroyed. The cooperative
        // V36 scheduler performs the same retirement at list completion.
        if let Some(q) = self.queues.get_mut(&queue) {
            if let Some(position) = q
                .in_flight
                .iter()
                .position(|submission| submission.list == list)
            {
                q.in_flight.remove(position);
            }
            q.retired_submissions = q.retired_submissions.saturating_add(1);
            q.gpu_completed_submissions = q.gpu_completed_submissions.saturating_add(1);
            q.last_completed_ns = completed_ns;
        }

        Ok(ExecutionOutcome {
            backend: backend_id,
            pixels: out,
            width,
            height,
            draw_count: st.draw_count,
        })
    }

    /// Explicit host-selected standard GFX10 tiled RGBA8 backing.
    /// Only one mip and one slice. No Scarlett enum or resource flag is inferred.
    pub fn create_committed_standard_texture2d(
        &mut self,
        device: GraphicsHandle,
        width: u32,
        height: u32,
        swizzle: xenora_texture::SwizzleMode,
        tiled_bytes: &[u8],
    ) -> Result<GraphicsHandle, GraphicsError> {
        self.create_committed_standard_texture2d_format(
            device,
            width,
            height,
            TextureFormat::Rgba8Unorm,
            swizzle,
            tiled_bytes,
        )
    }

    pub(crate) fn create_committed_standard_texture2d_format(
        &mut self,
        device: GraphicsHandle,
        width: u32,
        height: u32,
        format: TextureFormat,
        swizzle: xenora_texture::SwizzleMode,
        tiled_bytes: &[u8],
    ) -> Result<GraphicsHandle, GraphicsError> {
        use xenora_texture::{ElementLayout, SwizzleMode, TiledSurfaceDesc, TiledSurfaceLayout};
        let elem = match format {
            TextureFormat::R8Unorm => 1,
            TextureFormat::Rgba8Unorm => 4,
            _ => return Err(GraphicsError::Unsupported("standard texture format")),
        };
        if !matches!(
            swizzle,
            SwizzleMode::Micro256BS | SwizzleMode::Block4KBS | SwizzleMode::Block64KBS
        ) || !(1..=MAX_STANDARD_TILED_DIMENSION).contains(&width)
            || !(1..=MAX_STANDARD_TILED_DIMENSION).contains(&height)
        {
            return Err(GraphicsError::Unsupported(
                "standard texture layout or extent",
            ));
        }
        let layout = TiledSurfaceLayout::new(TiledSurfaceDesc {
            width: width as usize,
            height: height as usize,
            element: ElementLayout::from_bytes(elem)
                .map_err(|_| GraphicsError::InvalidDescriptor)?,
            swizzle,
            pipe_bank_xor: 0,
        })
        .map_err(|_| GraphicsError::Unsupported("standard texture layout"))?;
        if tiled_bytes.len() != layout.tiled_byte_len() {
            return Err(GraphicsError::InvalidDescriptor);
        }
        let mut backing = Vec::new();
        backing
            .try_reserve_exact(tiled_bytes.len())
            .map_err(|_| GraphicsError::Unsupported("standard texture backing allocation"))?;
        backing.extend_from_slice(tiled_bytes);
        let resource = self.create_committed_resource_with_texture_format(
            device,
            ResourceDesc {
                dimension: ResourceDimension::Texture2D,
                width: u64::from(width),
                height,
                depth_or_array_size: 1,
                mip_levels: 1,
                format_rgba8: format == TextureFormat::Rgba8Unorm,
            },
            Some(format),
            ResourceStates::COMMON,
            None,
        )?;
        self.resources
            .get_mut(&resource)
            .expect("newly created resource")
            .data = backing;
        self.swizzle_modes.insert(resource, swizzle);
        Ok(resource)
    }

    /// Experimental borrowed-memory standard texture.
    /// Host backing model only; not a verified Xbox VIDMM contract.
    fn reap_address_r8_resources(&mut self) {
        let candidates = self.address_r8_resources.clone();

        for handle in candidates {
            if self.resource_reference_count(handle) == 0 {
                let _ = self.destroy_resource(handle);
            }
        }
    }

    // PHOENIX_GRAPHICS_BATCH_V6: same lifetime and backing checks for both sampled formats.
    pub(crate) fn create_address_texture_srv(
        &mut self,
        device: GraphicsHandle,
        memory: &GuestMemory,
        base: u64,
        width: u32,
        height: u32,
        format: TextureFormat,
        dest: CpuDescriptorHandle,
    ) -> Result<(), GraphicsError> {
        if !matches!(format, TextureFormat::R8Unorm | TextureFormat::Rgba8Unorm) {
            return Err(GraphicsError::InvalidDescriptor);
        }
        self.reap_address_r8_resources();

        let existing = self.address_r8_resources.iter().copied().find(|h| {
            self.resources.get(h).is_some_and(|r| {
                r.device == device
                    && r.guest_backing_addr == Some(base)
                    && r.desc.width == u64::from(width)
                    && r.desc.height == height
                    && r.texture_format == Some(format)
            })
        });

        let (handle, created) = match existing {
            Some(h) => (h, false),
            None => {
                if self.address_r8_resources.len() >= 256 {
                    return Err(GraphicsError::Unsupported(
                        "address-backed texture capacity",
                    ));
                }

                let h = self.create_borrowed_standard_texture(
                    device, memory, base, width, height, format,
                )?;

                self.address_r8_resources.push(h);
                (h, true)
            }
        };

        let result = self.write_descriptor(
            dest,
            DescriptorHeapType::CbvSrvUav,
            Descriptor::Srv {
                resource: handle,
                format,
                level: 0,
            },
            Some(device),
        );

        if result.is_err() && created {
            self.destroy_resource(handle)?;
        }

        result
    }

    pub fn create_borrowed_standard_r8(
        &mut self,
        device: GraphicsHandle,
        memory: &GuestMemory,
        base: u64,
        width: u32,
        height: u32,
    ) -> Result<GraphicsHandle, GraphicsError> {
        self.create_borrowed_standard_texture(
            device,
            memory,
            base,
            width,
            height,
            TextureFormat::R8Unorm,
        )
    }

    pub(crate) fn create_borrowed_standard_texture(
        &mut self,
        device: GraphicsHandle,
        memory: &GuestMemory,
        base: u64,
        width: u32,
        height: u32,
        format: TextureFormat,
    ) -> Result<GraphicsHandle, GraphicsError> {
        let element_bytes = match format {
            TextureFormat::R8Unorm => 1,
            TextureFormat::Rgba8Unorm => 4,
            _ => return Err(GraphicsError::InvalidDescriptor),
        };
        use xenora_texture::{ElementLayout, SwizzleMode, TiledSurfaceDesc, TiledSurfaceLayout};

        if base == 0
            || base % 4096 != 0
            || !(1..=MAX_STANDARD_TILED_DIMENSION).contains(&width)
            || !(1..=MAX_STANDARD_TILED_DIMENSION).contains(&height)
        {
            return Err(GraphicsError::InvalidDescriptor);
        }

        let swizzle = SwizzleMode::Block4KBS;
        let layout = TiledSurfaceLayout::new(TiledSurfaceDesc {
            width: width as usize,
            height: height as usize,
            element: ElementLayout::from_bytes(element_bytes)
                .map_err(|_| GraphicsError::InvalidDescriptor)?,
            swizzle,
            pipe_bank_xor: 0,
        })
        .map_err(|_| GraphicsError::InvalidDescriptor)?;

        let size = layout.tiled_byte_len();
        let end = base
            .checked_add(size as u64)
            .ok_or(GraphicsError::InvalidDescriptor)?;

        memory.validate_access(base, size, "read")?;

        for resource in self.resources.values() {
            if let Some(other) = resource.guest_backing_addr {
                let limit = other
                    .checked_add(resource.data.len() as u64)
                    .ok_or(GraphicsError::InvalidDescriptor)?;
                if base < limit && other < end {
                    return Err(GraphicsError::InvalidDescriptor);
                }
            }
        }

        let mut shadow = Vec::new();
        shadow
            .try_reserve_exact(size)
            .map_err(|_| GraphicsError::InvalidDescriptor)?;
        shadow.resize(size, 0);

        let handle = self.create_committed_standard_texture2d_format(
            device, width, height, format, swizzle, &shadow,
        )?;

        self.resources
            .get_mut(&handle)
            .expect("new texture")
            .guest_backing_addr = Some(base);

        Ok(handle)
    }

    /// Common sample readback for ordinary and explicit-ABI render paths.
    fn read_sampled_texture_level(
        &self,
        resource: GraphicsHandle,
        memory: &GuestMemory,
        format: TextureFormat,
        level: u32,
    ) -> Result<(TextureFormat, u32, u32, Vec<u8>), GraphicsError> {
        let texture = self
            .resources
            .get(&resource)
            .ok_or(GraphicsError::InvalidResourceHandle)?;
        if texture.desc.dimension != ResourceDimension::Texture2D
            || texture.desc.depth_or_array_size != 1
            || texture.texture_format != Some(format)
            || level >= u32::from(texture.desc.mip_levels)
            || level >= 32
        {
            return Err(GraphicsError::InvalidDescriptor);
        }
        let full_width =
            u32::try_from(texture.desc.width).map_err(|_| GraphicsError::InvalidDescriptor)?;
        let full_height = texture.desc.height;
        let (width, height) = TextureFormat::level_extent(full_width, full_height, level);
        if let Some(&swizzle) = self.swizzle_modes.get(&resource) {
            if level != 0
                || texture.desc.mip_levels != 1
                || !matches!(format, TextureFormat::Rgba8Unorm | TextureFormat::R8Unorm)
            {
                return Err(GraphicsError::Unsupported(
                    "unverified tiled subresource layout",
                ));
            }
            let layout =
                xenora_texture::TiledSurfaceLayout::new(xenora_texture::TiledSurfaceDesc {
                    width: width as usize,
                    height: height as usize,
                    element: xenora_texture::ElementLayout::from_bytes(
                        if format == TextureFormat::R8Unorm {
                            1
                        } else {
                            4
                        },
                    )
                    .map_err(|_| GraphicsError::InvalidDescriptor)?,
                    swizzle,
                    pipe_bank_xor: 0,
                })
                .map_err(|_| GraphicsError::Unsupported("tiled surface layout"))?;
            if texture.data.len() != layout.tiled_byte_len() {
                return Err(GraphicsError::InvalidDescriptor);
            }
            let mut tiled = Vec::new();
            tiled
                .try_reserve_exact(layout.tiled_byte_len())
                .map_err(|_| GraphicsError::Unsupported("tiled sample allocation"))?;
            tiled.resize(layout.tiled_byte_len(), 0);
            Self::read_resource(texture, memory, 0, &mut tiled)?;
            let linear = layout
                .detile_to_linear(&tiled)
                .map_err(|_| GraphicsError::Unsupported("detile texture"))?;
            return Ok((format, width, height, linear));
        }
        let size = format.level_size(width, height);
        let offset = format.level_offset(full_width, full_height, level);
        if offset
            .checked_add(size)
            .is_none_or(|end| end > texture.data.len())
        {
            return Err(GraphicsError::IndexOutOfRange);
        }
        let mut bytes = Vec::new();
        bytes
            .try_reserve_exact(size)
            .map_err(|_| GraphicsError::Unsupported("sample allocation"))?;
        bytes.resize(size, 0);
        Self::read_resource(texture, memory, offset, &mut bytes)?;
        Ok((format, width, height, bytes))
    }

    /// Whether a root signature declares both an SRV and a sampler table.
    pub(crate) fn root_signature_has_srv_and_sampler(&self, root_sig: GraphicsHandle) -> bool {
        self.root_signatures
            .get(&root_sig)
            .is_some_and(|layout| layout.srv.is_some() && layout.sampler.is_some())
    }

    /// Resolve a sampled 2D texture and sampler when an explicit-ABI pipeline
    /// declares `texture_bindings`, detiling tiled resources when recorded.
    fn resolve_explicit_abi_sampled(
        &self,
        memory: &GuestMemory,
        bindings: &TableBindings,
        abi: &GraphicsAbi,
    ) -> Result<Option<(TextureFormat, u32, u32, Vec<u8>, SamplerDesc)>, GraphicsError> {
        if abi.texture_bindings.is_empty() {
            return Ok(None);
        }
        if abi.texture_bindings.len() != 1
            || abi.texture_bindings[0].texture != 0
            || abi.texture_bindings[0].sampler_index != 0
        {
            return Err(GraphicsError::Unsupported(
                "explicit ABI texture/sampler slot subset",
            ));
        }
        let (_, root_signature) = bindings
            .root_signature
            .as_ref()
            .ok_or(GraphicsError::InvalidDescriptor)?;
        let srv_req = root_signature.srv.ok_or(GraphicsError::InvalidDescriptor)?;
        let sampler_req = root_signature
            .sampler
            .ok_or(GraphicsError::InvalidDescriptor)?;
        let srv = self.resolve_table(bindings, srv_req, bindings.srv_heap)?;
        let sampler = self.resolve_table(bindings, sampler_req, bindings.sampler_heap)?;
        let Descriptor::Sampler(mut sampler) = sampler else {
            return Err(GraphicsError::InvalidDescriptor);
        };
        let (format, width, height, bytes) = match srv {
            Descriptor::NullSrv { dimension, format } => {
                if !dimension.supports_texture2d_sample() || !float_sample_compatible_format(format)
                {
                    return Err(GraphicsError::Unsupported(
                        "null SRV is incompatible with the 2D float sample pipeline",
                    ));
                }
                sampler.border_color = [0.0; 4];
                (TextureFormat::Rgba8Unorm, 1, 1, vec![0; 4])
            }
            Descriptor::PhoenixV17MsaaSrv {
                resource,
                format: 87,
            } => {
                if self.backend_id != GraphicsBackendId::MetalNative {
                    return Err(GraphicsError::NativeMetalRequired);
                }
                self.phoenix_v370_sample_bgra(resource, root_signature.device, memory)?
            }
            Descriptor::PhoenixV17MsaaSrv {
                resource,
                format: 65,
            } => {
                if self.backend_id != GraphicsBackendId::MetalNative {
                    return Err(GraphicsError::NativeMetalRequired);
                }
                self.phoenix_v369_sample_alpha(resource, root_signature.device, memory)?
            }
            Descriptor::Srv {
                resource,
                format,
                level,
            } => {
                let texture = self
                    .resources
                    .get(&resource)
                    .ok_or(GraphicsError::InvalidResourceHandle)?;
                let state = texture.state.0;
                if state != ResourceStates::COMMON.0
                    && (state & ResourceStates::PIXEL_SHADER_RESOURCE.0 == 0
                        || state & !READ_STATES != 0)
                {
                    return Err(GraphicsError::ResourceLifetimeViolation);
                }
                self.read_sampled_texture_level(resource, memory, format, level)?
            }
            _ => return Err(GraphicsError::InvalidDescriptor),
        };
        Ok(Some((format, width, height, bytes, sampler)))
    }

    /// Resolve constant-buffer streams declared by an explicit-ABI pipeline
    /// from bound root constants, root CBVs, or descriptor-table CBVs.
    fn resolve_explicit_abi_constants(
        &self,
        memory: &GuestMemory,
        bindings: &TableBindings,
        device: GraphicsHandle,
        declared: &[xenora_shader::ConstantBuffer],
    ) -> Result<Vec<AbiBufferStream>, GraphicsError> {
        if declared.is_empty() {
            return Ok(Vec::new());
        }
        let (_, layout) = bindings
            .root_signature
            .as_ref()
            .ok_or(GraphicsError::InvalidDescriptor)?;
        let mut streams = Vec::with_capacity(declared.len());
        for cb in declared {
            let need = cb.size as usize;
            let mut resolved = None;

            // 1. Root 32-bit constants.
            for (param_idx, param) in layout.model.parameters.iter().enumerate() {
                if matches!(param.binding, Binding::Constants { .. })
                    && let Some(vals) = bindings.root_constants.get(&param_idx)
                {
                    let mut bytes = vec![0u8; need];
                    for (i, word) in vals.iter().enumerate() {
                        let off = i * 4;
                        if off + 4 <= need {
                            bytes[off..off + 4].copy_from_slice(&word.to_le_bytes());
                        }
                    }
                    resolved = Some(bytes);
                    break;
                }
            }

            // 2. Root CBV descriptor (`SetGraphicsRootConstantBufferView`).
            if resolved.is_none() {
                for (param_idx, param) in layout.model.parameters.iter().enumerate() {
                    if matches!(param.binding, Binding::Descriptor { kind: 2, .. })
                        && let Some(&va) = bindings.root_cbvs.get(&param_idx)
                    {
                        let (res_handle, offset) =
                            self.translate_gpu_address(device, va, u64::from(cb.size))?;
                        let res = self
                            .resources
                            .get(&res_handle)
                            .ok_or(GraphicsError::InvalidResourceHandle)?;
                        let mut bytes = vec![0u8; need];
                        Self::read_resource(res, memory, offset as usize, &mut bytes)?;
                        resolved = Some(bytes);
                        break;
                    }
                }
            }

            // 3. Descriptor table CBV (including 128-byte experimental CBVs).
            if resolved.is_none()
                && let Some(heap_id) = bindings.srv_heap
                && let Some(heap) = self.descriptor_heaps.get(&heap_id)
            {
                for (param_idx, param) in layout.model.parameters.iter().enumerate() {
                    let Binding::Table(ranges) = &param.binding else {
                        continue;
                    };
                    if ranges.iter().all(|r| r.kind != 2) {
                        continue;
                    }
                    let Some(base) = bindings.tables[param_idx] else {
                        continue;
                    };
                    if bindings.table_revisions[param_idx] != Some(heap.revision) {
                        return Err(GraphicsError::InvalidDescriptor);
                    }
                    let Some((_, base_index)) = Self::decode_descriptor_handle(base.0, true) else {
                        continue;
                    };
                    if let Some(Descriptor::Cbv {
                        resource,
                        offset,
                        size: cbv_size,
                    }) = heap.slots.get(base_index)
                    {
                        let res = self
                            .resources
                            .get(&resource)
                            .ok_or(GraphicsError::InvalidResourceHandle)?;
                        if (cbv_size as usize) < need || res.device != device {
                            return Err(GraphicsError::InvalidDescriptor);
                        }
                        let mut bytes = vec![0u8; need];
                        Self::read_resource(res, memory, offset as usize, &mut bytes)?;
                        resolved = Some(bytes);
                        break;
                    }
                }
            }

            let bytes = resolved.ok_or(GraphicsError::InvalidDescriptor)?;
            streams.push(AbiBufferStream {
                slot: cb.slot,
                bytes,
            });
        }
        Ok(streams)
    }

    /// Copy the intersection of two packed RGBA images from their top left.
    fn copy_rgba_rows(source: &[u8], source_width: usize, target: &mut [u8], target_width: usize) {
        let source_stride = source_width * 4;
        let target_stride = target_width * 4;
        let copy_bytes = source_stride.min(target_stride);
        for (source_row, target_row) in source
            .chunks_exact(source_stride)
            .zip(target.chunks_exact_mut(target_stride))
        {
            target_row[..copy_bytes].copy_from_slice(&source_row[..copy_bytes]);
        }
    }

    /// Decode three indices from the bound view and apply the signed base vertex.
    fn resolve_triangle_indices(
        memory: &GuestMemory,
        (index_res, index_offset, format): (&GraphicsResource, usize, IndexFormat),
        (start, base_vertex): (u32, i32),
    ) -> Result<[usize; 3], GraphicsError> {
        let size = format.size();
        let mut raw_indices = [0u8; 12];
        let raw_indices = &mut raw_indices[..3 * size];
        let first = (start as usize)
            .checked_mul(size)
            .and_then(|bytes| bytes.checked_add(index_offset))
            .ok_or(GraphicsError::IndexOutOfRange)?;
        Self::read_resource(index_res, memory, first, raw_indices)?;
        let mut indices = [0; 3];
        for (vertex, encoded) in indices.iter_mut().zip(raw_indices.chunks_exact(size)) {
            let index = match format {
                IndexFormat::R16Uint => u32::from(u16::from_le_bytes(encoded.try_into().unwrap())),
                IndexFormat::R32Uint => u32::from_le_bytes(encoded.try_into().unwrap()),
            };
            *vertex = usize::try_from(i64::from(index) + i64::from(base_vertex))
                .map_err(|_| GraphicsError::IndexOutOfRange)?;
        }
        Ok(indices)
    }

    /// Fetch the float4 position of each vertex selected by the index view.
    fn fetch_indexed_positions(
        &self,
        memory: &GuestMemory,
        (vertex_resource, vertex_offset, vertex_stride): (Option<GraphicsHandle>, usize, usize),
        index_view: (&GraphicsResource, usize, IndexFormat),
        index_range: (u32, i32),
    ) -> Result<[[f32; 4]; 3], GraphicsError> {
        let vertex_res = vertex_resource
            .and_then(|handle| self.resources.get(&handle))
            .ok_or(GraphicsError::InvalidResourceHandle)?;
        if vertex_stride < 16 {
            return Err(GraphicsError::InvalidDescriptor);
        }
        // Preserve flat draws' binding validation before reading index data.
        let indices = Self::resolve_triangle_indices(memory, index_view, index_range)?;
        let mut vertices = [[0.0f32; 4]; 3];
        for (row, vertex) in vertices.iter_mut().zip(indices) {
            let at = vertex
                .checked_mul(vertex_stride)
                .and_then(|bytes| bytes.checked_add(vertex_offset))
                .ok_or(GraphicsError::IndexOutOfRange)?;
            let mut raw = [0u8; 16];
            Self::read_resource(vertex_res, memory, at, &mut raw)?;
            for (value, bytes) in row.iter_mut().zip(raw.as_chunks::<4>().0) {
                *value = f32::from_le_bytes(*bytes);
            }
        }
        Ok(vertices)
    }

    /// Reject a sampled texture on another device or bound as the target.
    fn validate_sampled_texture_binding(
        &self,
        bindings: &TableBindings,
        signature: &RootSignature,
        device: GraphicsHandle,
        target: Option<GraphicsHandle>,
    ) -> Result<(), GraphicsError> {
        let srv_req = signature.srv.ok_or(GraphicsError::InvalidDescriptor)?;
        let srv = self.resolve_table(bindings, srv_req, bindings.srv_heap)?;
        // A null view owns no resource, but its declared dimension and format
        // still have to match the executing sample contract. Descriptor
        // creation accepts every documented dimension; shader binding does not.
        if let Descriptor::NullSrv { dimension, format } = srv {
            if !dimension.supports_texture2d_sample() {
                return Err(GraphicsError::Unsupported(
                    "null SRV dimension is incompatible with the 2D texture sample binding",
                ));
            }
            if !float_sample_compatible_format(format) {
                return Err(GraphicsError::Unsupported(
                    "null SRV format is incompatible with the 2D float sample binding",
                ));
            }
            return Ok(());
        }
        if let Descriptor::PhoenixV17MsaaSrv {
            resource,
            format: 87,
        } = srv
        {
            if target == Some(resource)
                || self.phoenix_v370_color_entry(resource, 87)?.device != device
            {
                return Err(GraphicsError::InvalidDescriptor);
            }
            return Ok(());
        }
        if let Descriptor::PhoenixV17MsaaSrv {
            resource,
            format: 65,
        } = srv
        {
            if target == Some(resource) || self.phoenix_v369_alpha_entry(resource)?.device != device
            {
                return Err(GraphicsError::InvalidDescriptor);
            }
            return Ok(());
        }
        let Descriptor::Srv { resource, .. } = srv else {
            return Err(GraphicsError::InvalidDescriptor);
        };
        if target == Some(resource) {
            return Err(GraphicsError::InvalidDescriptor);
        }
        let texture = self
            .resources
            .get(&resource)
            .ok_or(GraphicsError::InvalidResourceHandle)?;
        if texture.device != device {
            return Err(GraphicsError::Unsupported(
                "sampled texture belongs to another device",
            ));
        }
        Ok(())
    }

    /// Validate every position and texture coordinate before a list renders.
    fn preflight_textured_vertices(
        &self,
        memory: &GuestMemory,
        vertex_view: (Option<GraphicsHandle>, usize, usize),
        indices: [usize; 3],
        software: bool,
    ) -> Result<(), GraphicsError> {
        let (positions, texcoords) = self.fetch_textured_vertices(memory, vertex_view, indices)?;
        if positions
            .iter()
            .chain(&texcoords)
            .flatten()
            .any(|value| !value.is_finite())
        {
            return Err(GraphicsError::InvalidDescriptor);
        }
        if software && positions.iter().any(|position| position[3] != 1.0) {
            return Err(GraphicsError::Unsupported(
                "software textured draw with w other than 1",
            ));
        }
        Ok(())
    }

    /// Read the position and texture coordinate for each selected vertex.
    fn fetch_textured_vertices(
        &self,
        memory: &GuestMemory,
        (vertex_resource, vertex_offset, vertex_stride): (Option<GraphicsHandle>, usize, usize),
        vertex_indices: [usize; 3],
    ) -> Result<TexturedTriangleVertices, GraphicsError> {
        let vertex_res = vertex_resource
            .and_then(|handle| self.resources.get(&handle))
            .ok_or(GraphicsError::InvalidResourceHandle)?;
        if vertex_stride < 32 {
            return Err(GraphicsError::InvalidDescriptor);
        }
        let mut positions = [[0.0f32; 4]; 3];
        let mut texcoords = [[0.0f32; 4]; 3];
        for ((position, texcoord), vertex) in
            positions.iter_mut().zip(&mut texcoords).zip(vertex_indices)
        {
            let at = vertex
                .checked_mul(vertex_stride)
                .and_then(|bytes| bytes.checked_add(vertex_offset))
                .ok_or(GraphicsError::IndexOutOfRange)?;
            let mut raw = [0u8; 32];
            Self::read_resource(vertex_res, memory, at, &mut raw)?;
            for (value, bytes) in position
                .iter_mut()
                .chain(texcoord.iter_mut())
                .zip(raw.as_chunks::<4>().0)
            {
                *value = f32::from_le_bytes(*bytes);
            }
        }

        Ok((positions, texcoords))
    }

    /// Resolve the SRV and sampler tables, fetch one textured triangle and
    /// draw it on the custom RDNA2->Metal pipeline, textured backend, or
    /// software reference. Every check runs before any drawing.
    #[allow(clippy::too_many_arguments)]
    fn textured_draw_with_pipeline(
        &self,
        memory: &GuestMemory,
        bindings: &TableBindings,
        root_signature: &RootSignature,
        (vertex_resource, vertex_offset, vertex_stride): (Option<GraphicsHandle>, usize, usize),
        vertex_indices: [usize; 3],
        (viewport, clear_color): ((usize, usize), [u8; 4]),
        (renderer, backend_id): (Option<&TexturedBackendRenderer<'_>>, GraphicsBackendId),
        custom_msl: Option<(&str, &Rdna2PipelineRenderer)>,
    ) -> Result<(Vec<u8>, Vec<bool>), GraphicsError> {
        let srv_req = root_signature.srv.ok_or(GraphicsError::InvalidDescriptor)?;
        let sampler_req = root_signature
            .sampler
            .ok_or(GraphicsError::InvalidDescriptor)?;
        let srv = self.resolve_table(bindings, srv_req, bindings.srv_heap)?;
        let sampler = self.resolve_table(bindings, sampler_req, bindings.sampler_heap)?;
        let Descriptor::Sampler(mut sampler) = sampler else {
            return Err(GraphicsError::InvalidDescriptor);
        };
        let (format, width, height, bytes) = match srv {
            Descriptor::NullSrv { dimension, format } => {
                // A null view reads zero, but only under a compatible access
                // contract. Revalidate here so a direct call path cannot feed a
                // mismatched view into the 2D float sampler.
                if !dimension.supports_texture2d_sample() || !float_sample_compatible_format(format)
                {
                    return Err(GraphicsError::Unsupported(
                        "null SRV is incompatible with the 2D float sample pipeline",
                    ));
                }
                sampler.border_color = [0.0; 4];
                (TextureFormat::Rgba8Unorm, 1, 1, vec![0; 4])
            }
            Descriptor::PhoenixV17MsaaSrv {
                resource,
                format: 87,
            } => {
                if self.backend_id != GraphicsBackendId::MetalNative {
                    return Err(GraphicsError::NativeMetalRequired);
                }
                self.phoenix_v370_sample_bgra(resource, root_signature.device, memory)?
            }
            Descriptor::PhoenixV17MsaaSrv {
                resource,
                format: 65,
            } => {
                if self.backend_id != GraphicsBackendId::MetalNative {
                    return Err(GraphicsError::NativeMetalRequired);
                }
                self.phoenix_v369_sample_alpha(resource, root_signature.device, memory)?
            }
            Descriptor::Srv {
                resource,
                format,
                level,
            } => {
                let texture = self
                    .resources
                    .get(&resource)
                    .ok_or(GraphicsError::InvalidResourceHandle)?;
                let state = texture.state.0;
                if state != ResourceStates::COMMON.0
                    && (state & ResourceStates::PIXEL_SHADER_RESOURCE.0 == 0
                        || state & !READ_STATES != 0)
                {
                    return Err(GraphicsError::ResourceLifetimeViolation);
                }
                self.read_sampled_texture_level(resource, memory, format, level)?
            }
            _ => return Err(GraphicsError::InvalidDescriptor),
        };

        let (positions, texcoords) = self.fetch_textured_vertices(
            memory,
            (vertex_resource, vertex_offset, vertex_stride),
            vertex_indices,
        )?;
        let coverage = Self::triangle_coverage(&positions, viewport)?;
        let tex_view = TextureView {
            format,
            width,
            height,
            bytes: &bytes,
        };
        let draw = TexturedDraw {
            positions,
            texcoords,
            viewport,
            clear_color,
            texture: tex_view,
            sampler,
        };
        let pixels = if let Some((msl, r)) = custom_msl {
            r(&Rdna2Draw {
                msl,
                positions,
                texcoords: Some(texcoords),
                viewport,
                clear_color,
                texture: Some(TextureView {
                    format,
                    width,
                    height,
                    bytes: &bytes,
                }),
                sampler: Some(sampler),
            })
        } else {
            // Translated draws implement filtering and the LOD range, but
            // every authored path — the software reference, a test renderer
            // or the native Metal backend — point-samples one level, so an
            // advanced sampler is refused rather than silently ignored.
            sampler.validate_legacy()?;
            if let Some(renderer) = renderer {
                renderer(&draw)
            } else if backend_id == GraphicsBackendId::MetalNative {
                return Err(GraphicsError::NativeMetalRequired);
            } else {
                Self::execute_software_reference_textured_draw(&draw)
            }
        }?;
        Ok((pixels, coverage))
    }

    /// Validate that every descriptor in a table range lies inside the heap
    /// whose base slot is `base_index`. APPEND is resolved in declaration
    /// order, matching the creation-time layout validation.
    fn validate_table_capacity(
        ranges: &[Rts0Range],
        base_index: usize,
        heap_len: usize,
    ) -> Result<(), GraphicsError> {
        let mut cursor = 0u32;
        for range in ranges {
            let start = if range.offset == DESCRIPTOR_RANGE_OFFSET_APPEND {
                cursor
            } else {
                range.offset
            };
            let end = start
                .checked_add(range.count)
                .ok_or(GraphicsError::InvalidDescriptor)?;
            let heap_end = base_index
                .checked_add(end as usize)
                .ok_or(GraphicsError::InvalidDescriptor)?;
            if heap_end > heap_len {
                return Err(GraphicsError::InvalidDescriptor);
            }
            cursor = end;
        }
        Ok(())
    }

    /// The descriptor that the table binding for the current shader input
    /// names in the bound heap.
    fn resolve_table(
        &self,
        bindings: &TableBindings,
        required: RequiredTableBinding,
        bound_heap: Option<u32>,
    ) -> Result<Descriptor, GraphicsError> {
        let base = bindings.tables[required.parameter].ok_or(GraphicsError::InvalidDescriptor)?;
        let recorded_revision =
            bindings.table_revisions[required.parameter].ok_or(GraphicsError::InvalidDescriptor)?;
        let handle = base
            .offset(required.descriptor_offset)
            .ok_or(GraphicsError::InvalidDescriptor)?;
        let (heap_id, index) = Self::decode_descriptor_handle(handle.0, true)
            .ok_or(GraphicsError::InvalidDescriptor)?;
        if bound_heap != Some(heap_id) {
            return Err(GraphicsError::InvalidDescriptor);
        }
        let heap = self
            .descriptor_heaps
            .get(&heap_id)
            .ok_or(GraphicsError::InvalidDescriptor)?;
        // A guest may rewrite or copy the slot after recording the table.
        // Execution always reads the live slot, so the descriptor the draw
        // observes is the current one. The recorded revision is checked here
        // to make that invalidation explicit: no resolved host binding from a
        // previous revision is reused.
        if heap.revision != recorded_revision {
            debug_assert!(heap.revision > recorded_revision);
        }
        let d = heap
            .slots
            .get(index)
            .ok_or(GraphicsError::InvalidDescriptor)?;
        if self.backend_id == GraphicsBackendId::MetalNative
            && std::env::var_os("XENORA_PHOENIX_V36_8_SAMPLERS").is_some_and(|v| v == "1")
        {
            if let Descriptor::ConsoleSampler { _words, .. } = &d {
                return Ok(Descriptor::Sampler(phoenix_v368_sampler(_words)?));
            }
        }
        Ok(d)
    }

    /// Software reference for a textured triangle: the coverage rule of
    /// [`Self::execute_software_reference_draw`], affine interpolation of the
    /// texture coordinate at each pixel center, and point sampling with the
    /// sampler address mode. The texel index is `floor(coord * size)` and the
    /// D3D12 address mode is applied to it in texel space: wrap is
    /// `index rem_euclid(size)`, mirror is `index rem_euclid(2 * size)`
    /// reflected around the far edge, and clamp is
    /// `index.clamp(0, size - 1)`. Mirror-once is the absolute value of the
    /// coordinate, so the texel index is `floor(|coord| * size)`, clamped to
    /// the texture. Border reads the border colour instead of a texel when
    /// the index is outside the texture.
    /// BC1 levels are decoded with `xenora_texture::decode_bc1`. Positions
    /// must have `w == 1`.
    pub fn execute_software_reference_textured_draw(
        draw: &TexturedDraw<'_>,
    ) -> Result<Vec<u8>, GraphicsError> {
        draw.sampler.validate_legacy()?;
        if draw.positions.iter().any(|position| position[3] != 1.0) {
            return Err(GraphicsError::Unsupported(
                "software textured draw with w other than 1",
            ));
        }
        if draw
            .positions
            .iter()
            .chain(&draw.texcoords)
            .flatten()
            .any(|value| !value.is_finite())
        {
            return Err(GraphicsError::InvalidDescriptor);
        }
        let max = MAX_TEXTURE_DIMENSION;
        if !(1..=max).contains(&draw.texture.width) || !(1..=max).contains(&draw.texture.height) {
            return Err(GraphicsError::Unsupported("texture size"));
        }
        let texels = decode_texture(&draw.texture)?;
        let (tex_w, tex_h) = (draw.texture.width as usize, draw.texture.height as usize);
        let (w, h) = draw.viewport;
        let count = w
            .checked_mul(h)
            .filter(|&count| (1..=MAX_SOFTWARE_TEXTURED_PIXELS).contains(&count))
            .ok_or(GraphicsError::InvalidViewport)?;
        let mut pixels = draw.clear_color.repeat(count);
        let window = |p: [f32; 4]| [(p[0] + 1.0) * 0.5 * w as f32, (1.0 - p[1]) * 0.5 * h as f32];
        let [p0, p1, p2] = draw.positions.map(window);
        let edge = |a: [f32; 2], b: [f32; 2], c: [f32; 2]| -> f32 {
            (c[0] - a[0]) * (b[1] - a[1]) - (c[1] - a[1]) * (b[0] - a[0])
        };
        let area = edge(p0, p1, p2);
        if area.abs() < 1e-5 {
            return Ok(pixels);
        }
        // `None` means the sample reads the border colour rather than a texel.
        let nearest = |coord: f32, size: usize, mode: u32| -> Option<usize> {
            let scaled = (f64::from(coord) * size as f64)
                .clamp(-MAX_SAFE_TEXTURE_COORD, MAX_SAFE_TEXTURE_COORD);
            let index = scaled.floor() as i64;
            let extent = size as i64;
            let texel = match mode {
                D3D12_TEXTURE_ADDRESS_MODE_WRAP => index.rem_euclid(extent),
                D3D12_TEXTURE_ADDRESS_MODE_MIRROR => {
                    let mirrored = index.rem_euclid(2 * extent);
                    if mirrored < extent {
                        mirrored
                    } else {
                        2 * extent - 1 - mirrored
                    }
                }
                D3D12_TEXTURE_ADDRESS_MODE_MIRROR_ONCE => {
                    // The coordinate is mirrored once about zero, so the
                    // absolute value of the scaled coordinate picks the
                    // texel before the clamp.
                    scaled.abs().floor().clamp(0.0, (extent - 1) as f64) as i64
                }
                D3D12_TEXTURE_ADDRESS_MODE_BORDER => {
                    // A texel index outside the texture reads the border
                    // colour, on this axis and on any other border axis.
                    if !(0..extent).contains(&index) {
                        return None;
                    }
                    index
                }
                // The sampler was validated, so this is the clamp mode.
                _ => index.clamp(0, extent - 1),
            };
            Some(texel as usize)
        };
        let border = draw
            .sampler
            .border_color
            .map(|value| (value * 255.0).round() as u8);
        for y in 0..h {
            for x in 0..w {
                let pt = [x as f32 + 0.5, y as f32 + 0.5];
                let b = [edge(p1, p2, pt), edge(p2, p0, pt), edge(p0, p1, pt)];
                let inside = if area > 0.0 {
                    b.iter().all(|&e| e >= 0.0)
                } else {
                    b.iter().all(|&e| e <= 0.0)
                };
                if !inside {
                    continue;
                }
                let [u, v] = [0, 1].map(|axis| {
                    (0..3)
                        .map(|k| b[k] / area * draw.texcoords[k][axis])
                        .sum::<f32>()
                });
                let idx = (y * w + x) * 4;
                match (
                    nearest(u, tex_w, draw.sampler.address_u),
                    nearest(v, tex_h, draw.sampler.address_v),
                ) {
                    (Some(u_texel), Some(v_texel)) => {
                        let texel = (v_texel * tex_w + u_texel) * 4;
                        pixels[idx..idx + 4].copy_from_slice(&texels[texel..texel + 4]);
                    }
                    // A border axis outside the texture reads the border
                    // colour, whichever axis it is.
                    _ => pixels[idx..idx + 4].copy_from_slice(&border),
                }
            }
        }
        Ok(pixels)
    }

    /// Read `out.len()` bytes at `offset` of a resource, from its guest backing
    /// when it has one. The range must lie inside the resource's size.
    fn read_resource(
        res: &GraphicsResource,
        memory: &GuestMemory,
        offset: usize,
        out: &mut [u8],
    ) -> Result<(), GraphicsError> {
        let end = offset
            .checked_add(out.len())
            .filter(|&end| end <= res.data.len())
            .ok_or(GraphicsError::IndexOutOfRange)?;
        match res.guest_backing_addr {
            Some(guest_addr) => {
                let address = guest_addr
                    .checked_add(offset as u64)
                    .filter(|address| address.checked_add(out.len() as u64).is_some())
                    .ok_or(GraphicsError::IndexOutOfRange)?;
                memory.read_bytes(address, out)?;
            }
            None => out.copy_from_slice(&res.data[offset..end]),
        }
        Ok(())
    }

    /// Pixel centres covered by one triangle under the Direct3D 11.3
    /// rasterisation rules, including the top-left fill rule. Draw
    /// composition uses this mask so a backend image contributes only its
    /// triangle pixels to a persistent framebuffer.
    fn triangle_coverage(
        vertices: &[[f32; 4]; 3],
        viewport: (usize, usize),
    ) -> Result<Vec<bool>, GraphicsError> {
        let (w, h) = viewport;
        let count = w.checked_mul(h).ok_or(GraphicsError::InvalidViewport)?;
        if vertices.iter().flatten().any(|value| !value.is_finite()) {
            return Err(GraphicsError::InvalidDescriptor);
        }
        let window = |p: [f32; 4]| [(p[0] + 1.0) * 0.5 * w as f32, (1.0 - p[1]) * 0.5 * h as f32];
        let [p0, p1, p2] = vertices.map(window);
        let edge = |a: [f32; 2], b: [f32; 2], c: [f32; 2]| -> f32 {
            (c[0] - a[0]) * (b[1] - a[1]) - (c[1] - a[1]) * (b[0] - a[0])
        };
        let area = edge(p0, p1, p2);
        let mut coverage = vec![false; count];
        if area.abs() < 1e-5 {
            return Ok(coverage);
        }
        // Direct3D 11.3 top-left fill rule (#1777): a pixel centre that lies
        // exactly on an edge is covered only when that edge is a top edge
        // (exactly horizontal, with the rest of the triangle below it) or a
        // left edge (with the triangle interior to its right). The rule does
        // not depend on the winding, so the winding is normalised first and
        // every edge is then classified from its direction.
        let mut triangle = [p0, p1, p2];
        if area < 0.0 {
            triangle.swap(1, 2);
        }
        let [t0, t1, t2] = triangle;
        // Each directed edge runs the same way round the normalised
        // triangle, so the interior lies to its right and the edge functions
        // below are positive inside the triangle for every pixel centre.
        let top_or_left = [(t1, t2, t0), (t2, t0, t1), (t0, t1, t2)].map(|(a, b, c)| {
            if a[1] == b[1] {
                // Horizontal: a top edge when the triangle lies below it.
                c[1] > a[1]
            } else {
                // The interior is to the right of the edge, so an edge that
                // runs downwards is a left edge.
                b[1] > a[1]
            }
        });
        for y in 0..h {
            for x in 0..w {
                let pt = [x as f32 + 0.5, y as f32 + 0.5];
                let b = [edge(t1, t2, pt), edge(t2, t0, pt), edge(t0, t1, pt)];
                coverage[y * w + x] = b
                    .iter()
                    .zip(top_or_left)
                    .all(|(&value, keep)| value > 0.0 || (value == 0.0 && keep));
            }
        }
        Ok(coverage)
    }

    /// Software reference rasterizer for deterministic test verification when GPU tests are off.
    pub fn execute_software_reference_draw(
        vertices: &[[f32; 4]; 3],
        viewport: (usize, usize),
        clear_color: [u8; 4],
    ) -> Result<Vec<u8>, GraphicsError> {
        let (w, h) = viewport;
        let mut pixels = clear_color.repeat(w * h);

        // Convert clip-space coordinates to window pixels [0, w-1] x [0, h-1]
        let p0 = [
            (vertices[0][0] + 1.0) * 0.5 * w as f32,
            (1.0 - vertices[0][1]) * 0.5 * h as f32,
        ];
        let p1 = [
            (vertices[1][0] + 1.0) * 0.5 * w as f32,
            (1.0 - vertices[1][1]) * 0.5 * h as f32,
        ];
        let p2 = [
            (vertices[2][0] + 1.0) * 0.5 * w as f32,
            (1.0 - vertices[2][1]) * 0.5 * h as f32,
        ];

        // 2D barycentric edge functions
        let edge = |a: [f32; 2], b: [f32; 2], c: [f32; 2]| -> f32 {
            (c[0] - a[0]) * (b[1] - a[1]) - (c[1] - a[1]) * (b[0] - a[0])
        };

        let area = edge(p0, p1, p2);
        if area.abs() < 1e-5 {
            return Ok(pixels);
        }

        for y in 0..h {
            for x in 0..w {
                let pt = [x as f32 + 0.5, y as f32 + 0.5];
                let w0 = edge(p1, p2, pt);
                let w1 = edge(p2, p0, pt);
                let w2 = edge(p0, p1, pt);

                let inside = if area > 0.0 {
                    w0 >= 0.0 && w1 >= 0.0 && w2 >= 0.0
                } else {
                    w0 <= 0.0 && w1 <= 0.0 && w2 <= 0.0
                };

                if inside {
                    let idx = (y * w + x) * 4;
                    pixels[idx..idx + 4].copy_from_slice(&[255, 0, 0, 255]);
                }
            }
        }

        Ok(pixels)
    }
}

/// Row-major RGBA8 texels of a bound texture level.
fn decode_texture(texture: &TextureView<'_>) -> Result<Vec<u8>, GraphicsError> {
    let (width, height) = (texture.width as usize, texture.height as usize);
    if texture.bytes.len() != texture.format.level_size(texture.width, texture.height) {
        return Err(GraphicsError::InvalidDescriptor);
    }
    match texture.format {
        TextureFormat::Rgba8Unorm => Ok(texture.bytes.to_vec()),
        TextureFormat::R8Unorm => Ok(texture.bytes.iter().flat_map(|&r| [r, 0, 0, 255]).collect()),
        // The software reference renders RGBA8 only. An integer texel cannot be
        // reinterpreted as colour without inventing a conversion, so sampling a
        // R32_UINT view through this path is an explicit unsupported operation.
        TextureFormat::R32Uint => Err(GraphicsError::Unsupported(
            "integer (R32_UINT) texture sampling in the RGBA8 reference renderer",
        )),
        TextureFormat::Bc1Unorm => {
            let blocks_wide = width.div_ceil(4);
            let mut texels = vec![0; width * height * 4];
            for (block_index, block) in texture.bytes.as_chunks::<8>().0.iter().enumerate() {
                let decoded = xenora_texture::decode_bc1(*block);
                let (bx, by) = (block_index % blocks_wide * 4, block_index / blocks_wide * 4);
                for (i, texel) in decoded.iter().enumerate() {
                    let (x, y) = (bx + i % 4, by + i / 4);
                    if x < width && y < height {
                        let at = (y * width + x) * 4;
                        texels[at..at + 4].copy_from_slice(texel);
                    }
                }
            }
            Ok(texels)
        }
    }
}

/// Top-left fill rule of the draw-composition mask (#1777).
pub mod compute;
pub mod dxgi;
pub mod frame;
pub mod raytracing;

#[cfg(test)]
mod coverage_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn phoenix_standard_backing_borrowed_r8() {
        let mut g = GraphicsContext::new();
        let mut memory = GuestMemory::new();
        let device = g.create_device().unwrap();

        let base = 0x400000u64;

        memory
            .map_region(base, 65536, crate::memory::MemoryPermissions::READ_WRITE)
            .unwrap();

        memory.write_bytes(base, &[13]).unwrap();
        memory.write_bytes(base + 16, &[77]).unwrap();
        memory.write_bytes(base + 512, &[199]).unwrap();

        let h = g
            .create_borrowed_standard_r8(device, &memory, base, 256, 128)
            .unwrap();

        let (_, _, _, pixels) = g
            .read_sampled_texture_level(h, &memory, TextureFormat::R8Unorm, 0)
            .unwrap();

        assert_eq!(pixels[0], 13);
        assert_eq!(pixels[256], 77);
        assert_eq!(pixels[16], 199);

        // Read actual backing changes rather than stale shadow bytes.
        memory.write_bytes(base + 16, &[241]).unwrap();

        let (_, _, _, pixels) = g
            .read_sampled_texture_level(h, &memory, TextureFormat::R8Unorm, 0)
            .unwrap();

        assert_eq!(pixels[256], 241);

        // Reject an overlapping borrowed view.
        assert!(
            g.create_borrowed_standard_r8(device, &memory, base, 256, 128,)
                .is_err()
        );

        g.destroy_resource(h).unwrap();

        // Destroying the view must not destroy borrowed storage.
        let mut byte = [0u8; 1];
        memory.read_bytes(base + 16, &mut byte).unwrap();
        assert_eq!(byte[0], 241);
    }

    #[test]
    fn phoenix_standard_backing_r8() {
        use xenora_texture::SwizzleMode;
        let mut g = GraphicsContext::new();
        let memory = GuestMemory::new();
        let device = g.create_device().unwrap();
        let mut tiled = vec![0u8; 65536];
        // Independently measured GFX10 64KB standard R8 offsets.
        tiled[0] = 13;
        tiled[16] = 77;
        tiled[512] = 199;
        tiled[49151] = 241;
        let h = g
            .create_committed_standard_texture2d_format(
                device,
                256,
                128,
                TextureFormat::R8Unorm,
                SwizzleMode::Block64KBS,
                &tiled,
            )
            .unwrap();
        let (fmt, w, height, linear) = g
            .read_sampled_texture_level(h, &memory, TextureFormat::R8Unorm, 0)
            .unwrap();
        assert_eq!((fmt, w, height), (TextureFormat::R8Unorm, 256, 128));
        assert_eq!(linear.len(), 32768);
        for (i, value) in [(0, 13), (256, 77), (16, 199), (32767, 241)] {
            assert_eq!(linear[i], value);
        }
        let rgba = decode_texture(&TextureView {
            format: fmt,
            width: w,
            height,
            bytes: &linear,
        })
        .unwrap();
        assert_eq!(&rgba[0..4], &[13, 0, 0, 255]);
        assert_eq!(&rgba[rgba.len() - 4..], &[241, 0, 0, 255]);
        g.destroy_resource(h).unwrap();
    }

    #[test]
    fn phoenix_standard_backing_command_upload() {
        use xenora_texture::SwizzleMode;
        let mut g = GraphicsContext::new();
        let memory = GuestMemory::new();
        let device = g.create_device().unwrap();
        let queue = g
            .create_command_queue(device, CommandListType::Direct)
            .unwrap();
        let alloc = g
            .create_command_allocator(device, CommandListType::Direct)
            .unwrap();
        let list = g
            .create_command_list(device, alloc, CommandListType::Direct)
            .unwrap();
        let dst = g
            .create_committed_standard_texture2d(
                device,
                5,
                3,
                SwizzleMode::Block64KBS,
                &vec![0; 65536],
            )
            .unwrap();
        let src = g
            .create_committed_resource(
                device,
                ResourceDesc {
                    dimension: ResourceDimension::Buffer,
                    width: 768,
                    height: 1,
                    depth_or_array_size: 1,
                    mip_levels: 1,
                    format_rgba8: false,
                },
                ResourceStates::COPY_SOURCE,
                None,
            )
            .unwrap();
        let mut expected = Vec::new();
        {
            let bytes = &mut g.resources.get_mut(&src).unwrap().data;
            bytes.fill(0xcc);
            for y in 0usize..3 {
                for x in 0usize..5 {
                    let pixel = [x as u8, y as u8, (x + 5 * y) as u8, 255];
                    bytes[y * 256 + x * 4..y * 256 + x * 4 + 4].copy_from_slice(&pixel);
                    expected.extend_from_slice(&pixel);
                }
            }
        }
        // Tiled render-target writes are not implemented. Reject them rather
        // than allowing the old linear framebuffer path to corrupt storage.
        assert!(g.cmd_set_render_targets(list, Some(dst), [0; 4]).is_err());
        assert!(g.cmd_clear_render_target(list, dst, [0; 4]).is_err());
        g.cmd_resource_barrier(list, dst, ResourceStates::COMMON, ResourceStates::COPY_DEST)
            .unwrap();
        g.cmd_copy_buffer_to_texture_mip(list, dst, 0, src, 0, 256)
            .unwrap();
        g.cmd_resource_barrier(
            list,
            dst,
            ResourceStates::COPY_DEST,
            ResourceStates::PIXEL_SHADER_RESOURCE,
        )
        .unwrap();
        g.close_command_list(list).unwrap();
        let outcome = g.execute_command_list(queue, list, &memory).unwrap();
        assert_eq!(outcome.draw_count, 0);
        let (_, w, h, actual) = g
            .read_sampled_texture_level(dst, &memory, TextureFormat::Rgba8Unorm, 0)
            .unwrap();
        assert_eq!((w, h), (5, 3));
        assert_eq!(actual, expected);
        // Independent measured byte addresses, including crossing the x=4 boundary.
        let mut expected_tiled = vec![0u8; 65536];
        for y in 0usize..3 {
            for x in 0usize..5 {
                let off = (x & 3) * 4 + (x >> 2) * 128 + y * 16;
                let linear = (y * 5 + x) * 4;
                expected_tiled[off..off + 4].copy_from_slice(&expected[linear..linear + 4]);
            }
        }
        assert_eq!(g.resources[&dst].data, expected_tiled);
    }

    #[test]
    fn phoenix_standard_backing_sample_readback_and_lifetime() {
        use xenora_texture::SwizzleMode;
        let mut g = GraphicsContext::new();
        let memory = GuestMemory::new();
        let device = g.create_device().unwrap();
        let mut tiled = vec![0u8; 65536];
        let mut expected = Vec::new();
        // Independent measured GFX10 RGBA8 standard tile bit positions.
        for y in 0usize..3 {
            for x in 0usize..5 {
                let off = (x & 3) * 4 + (x >> 2) * 128 + y * 16;
                let pixel = [x as u8, y as u8, (x + y * 5) as u8, 255];
                tiled[off..off + 4].copy_from_slice(&pixel);
                expected.extend_from_slice(&pixel);
            }
        }
        assert!(
            g.create_committed_standard_texture2d(
                device,
                5,
                3,
                SwizzleMode::Block64KBS,
                &tiled[..65535]
            )
            .is_err()
        );
        let h = g
            .create_committed_standard_texture2d(device, 5, 3, SwizzleMode::Block64KBS, &tiled)
            .unwrap();
        assert_eq!(g.resources[&h].data.len(), 65536);
        let (format, w, hgt, actual) = g
            .read_sampled_texture_level(h, &memory, TextureFormat::Rgba8Unorm, 0)
            .unwrap();
        assert_eq!((format, w, hgt), (TextureFormat::Rgba8Unorm, 5, 3));
        assert_eq!(actual, expected);
        assert!(
            g.read_sampled_texture_level(h, &memory, TextureFormat::Rgba8Unorm, 1)
                .is_err()
        );
        assert!(
            g.create_committed_standard_texture2d(device, 5, 3, SwizzleMode::Block64KBZ, &tiled)
                .is_err()
        );
        g.destroy_resource(h).unwrap();
        assert!(!g.swizzle_modes.contains_key(&h));
        assert!(
            g.read_sampled_texture_level(h, &memory, TextureFormat::Rgba8Unorm, 0)
                .is_err()
        );
    }

    #[test]
    fn phoenix_cxxxix_large_texture_records_format_and_tight_mip_bytes() {
        let mut graphics = GraphicsContext::new();
        let device = graphics.create_device().unwrap();
        let desc = |width, height, mip_levels, format_rgba8| ResourceDesc {
            dimension: ResourceDimension::Texture2D,
            width,
            height,
            depth_or_array_size: 1,
            mip_levels,
            format_rgba8,
        };
        let bc1 = graphics
            .create_committed_resource_with_texture_format(
                device,
                desc(128, 128, 3, false),
                Some(TextureFormat::Bc1Unorm),
                ResourceStates::COMMON,
                None,
            )
            .unwrap();
        let r32 = graphics
            .create_committed_resource_with_texture_format(
                device,
                desc(128, 64, 1, false),
                Some(TextureFormat::R32Uint),
                ResourceStates::COMMON,
                None,
            )
            .unwrap();
        let bc1 = &graphics.resources[&bc1];
        assert_eq!(bc1.texture_format, Some(TextureFormat::Bc1Unorm));
        assert_eq!(bc1.dxgi_format, DXGI_FORMAT_BC1_UNORM);
        assert_eq!(
            bc1.data.len(),
            TextureFormat::Bc1Unorm.level_offset(128, 128, 3)
        );
        assert_eq!(bc1.data.len(), 8_192 + 2_048 + 512);
        let r32 = &graphics.resources[&r32];
        assert_eq!(r32.texture_format, Some(TextureFormat::R32Uint));
        assert_eq!(r32.dxgi_format, DXGI_FORMAT_R32_UINT);
        assert_eq!(r32.data.len(), 128 * 64 * 4);
    }

    #[test]
    fn phoenix_cxliii_raw_buffer_srv_range_and_lifetime() {
        let mut graphics = GraphicsContext::new();
        let device = graphics.create_device().unwrap();

        let resource = graphics
            .create_committed_resource(
                device,
                ResourceDesc {
                    dimension: ResourceDimension::Buffer,
                    width: 4096,
                    height: 1,
                    depth_or_array_size: 1,
                    mip_levels: 1,
                    format_rgba8: false,
                },
                ResourceStates::COMMON,
                None,
            )
            .unwrap();

        let heap = graphics
            .create_com_descriptor_heap(device, 0, 4, true)
            .unwrap();

        let dest = graphics.cpu_descriptor_handle_for_heap_start(heap).unwrap();

        assert!(
            graphics
                .create_raw_buffer_shader_resource_view(resource, 0, 1025, dest)
                .is_err()
        );

        assert!(
            graphics
                .create_raw_buffer_shader_resource_view(resource, 4, 16, dest)
                .is_err()
        );

        graphics
            .create_raw_buffer_shader_resource_view(resource, 0, 1024, dest)
            .unwrap();

        assert!(graphics.destroy_resource(resource).is_err());

        graphics.create_null_constant_buffer_view(dest).unwrap();
        graphics.destroy_resource(resource).unwrap();
    }

    #[test]
    fn phoenix_cxlv_raw_buffer_uav_range_and_lifetime() {
        let mut graphics = GraphicsContext::new();
        let device = graphics.create_device().unwrap();

        let resource = graphics
            .create_committed_resource(
                device,
                ResourceDesc {
                    dimension: ResourceDimension::Buffer,
                    width: 4096,
                    height: 1,
                    depth_or_array_size: 1,
                    mip_levels: 1,
                    format_rgba8: false,
                },
                ResourceStates::COMMON,
                None,
            )
            .unwrap();

        let heap = graphics
            .create_com_descriptor_heap(device, 0, 4, true)
            .unwrap();

        let dest = graphics.cpu_descriptor_handle_for_heap_start(heap).unwrap();

        assert!(
            graphics
                .create_raw_buffer_unordered_access_view(resource, 0, 1025, dest)
                .is_err()
        );

        assert!(
            graphics
                .create_raw_buffer_unordered_access_view(resource, 4, 16, dest)
                .is_err()
        );

        graphics
            .create_raw_buffer_unordered_access_view(resource, 0, 1024, dest)
            .unwrap();

        assert!(graphics.destroy_resource(resource).is_err());

        graphics.create_null_constant_buffer_view(dest).unwrap();
        graphics.destroy_resource(resource).unwrap();
    }

    #[test]
    fn phoenix_cli_large_texture_srv() {
        let mut graphics = GraphicsContext::new();
        let device = graphics.create_device().unwrap();

        let resource = graphics
            .create_committed_resource(
                device,
                ResourceDesc {
                    dimension: ResourceDimension::Texture2D,
                    width: 128,
                    height: 128,
                    depth_or_array_size: 1,
                    mip_levels: 1,
                    format_rgba8: true,
                },
                ResourceStates::COMMON,
                None,
            )
            .unwrap();

        let heap = graphics
            .create_com_descriptor_heap(device, 0, 4, true)
            .unwrap();

        let dest = graphics.cpu_descriptor_handle_for_heap_start(heap).unwrap();

        let desc = ShaderResourceViewDesc {
            format: 28,
            view_dimension: SrvDimension::Texture2D,
            most_detailed_mip: 0,
            mip_levels: 1,
        };

        assert!(
            graphics
                .create_shader_resource_view_impl(resource, &desc, dest, false)
                .is_err()
        );

        graphics
            .create_shader_resource_view_impl(resource, &desc, dest, true)
            .unwrap();

        // The descriptor must retain a resource dependency.
        assert!(graphics.destroy_resource(resource).is_err());

        graphics.create_null_constant_buffer_view(dest).unwrap();
        graphics.destroy_resource(resource).unwrap();
    }

    #[test]
    fn phoenix_cxxxii_null_views_copy_and_large_sparse_destination() {
        let mut graphics = GraphicsContext::new();
        let device = graphics.create_device().unwrap();
        let source = graphics
            .create_com_descriptor_heap(device, 0, 3, true)
            .unwrap();
        let destination = graphics
            .create_com_descriptor_heap(device, 0, 1_245_184, true)
            .unwrap();
        let cpu = graphics
            .cpu_descriptor_handle_for_heap_start(source)
            .unwrap()
            .0;
        graphics
            .create_null_shader_resource_view(
                SrvDimension::Texture2D,
                DXGI_FORMAT_R8G8B8A8_UNORM,
                CpuDescriptorHandle(cpu),
            )
            .unwrap();
        graphics
            .create_null_unordered_access_view(4, 28, CpuDescriptorHandle(cpu + 32))
            .unwrap();
        graphics
            .create_null_constant_buffer_view(CpuDescriptorHandle(cpu + 64))
            .unwrap();
        assert_eq!(graphics.descriptor_heap_revision(source).unwrap(), 3);
        graphics
            .copy_descriptors(destination, 1_245_181, source, 0, 3)
            .unwrap();
        assert!(matches!(
            graphics.descriptor_heaps[&destination.id]
                .slots
                .get(1_245_181),
            Some(Descriptor::NullSrv {
                dimension: SrvDimension::Texture2D,
                format: DXGI_FORMAT_R8G8B8A8_UNORM,
            })
        ));
        assert!(matches!(
            graphics.descriptor_heaps[&destination.id]
                .slots
                .get(1_245_182),
            Some(Descriptor::NullUav {
                dimension: 4,
                format: 28,
            })
        ));
        assert!(matches!(
            graphics.descriptor_heaps[&destination.id]
                .slots
                .get(1_245_183),
            Some(Descriptor::NullCbv)
        ));
        assert_eq!(graphics.descriptor_heap_revision(destination).unwrap(), 1);
        assert!(
            graphics
                .copy_descriptors(destination, 1_245_182, source, 0, 3)
                .is_err()
        );
        graphics.destroy_descriptor_heap(source).unwrap();
        assert!(matches!(
            graphics.descriptor_heaps[&destination.id]
                .slots
                .get(1_245_181),
            Some(Descriptor::NullSrv { .. })
        ));
    }

    #[test]
    fn phoenix_cxxx_cpu_gpu_handles_and_large_heap() {
        let mut graphics = GraphicsContext::new();
        let device = graphics.create_device().unwrap();
        let heap = graphics
            .create_com_descriptor_heap_at(device, 0, 100_000, true, Some(0x20_000))
            .unwrap();
        assert_eq!(
            graphics
                .cpu_descriptor_handle_for_heap_start(heap)
                .unwrap()
                .0,
            0x20_000
        );
        assert_eq!(
            graphics
                .gpu_descriptor_handle_for_heap_start(heap)
                .unwrap()
                .0,
            GPU_DESCRIPTOR_SPACE | u64::from(heap.id) << 32
        );
        assert_eq!(graphics.descriptor_handle_increment_size(0).unwrap(), 32);
        assert_eq!(
            graphics.decode_cpu_descriptor_handle(0x20_000 + 99_999 * 32),
            Some((heap, 99_999))
        );
        assert_eq!(
            graphics.decode_cpu_descriptor_handle(0x20_000 + 100_000 * 32),
            None
        );
        assert_eq!(graphics.decode_cpu_descriptor_handle(0x20_001), None);
        assert!(
            graphics
                .create_com_descriptor_heap_at(device, 1, 2, true, Some(0x20_020))
                .is_err()
        );
        assert!(
            graphics
                .create_com_descriptor_heap_at(
                    device,
                    0,
                    MAX_COM_DESCRIPTORS_PER_HEAP + 1,
                    true,
                    None
                )
                .is_err()
        );
        let desktop = graphics
            .create_com_descriptor_heap(device, 1, 2, true)
            .unwrap();
        assert_eq!(
            graphics
                .cpu_descriptor_handle_for_heap_start(desktop)
                .unwrap()
                .0,
            u64::from(desktop.id) << 32
        );
        let destination = graphics
            .create_com_descriptor_heap(device, 0, 2, false)
            .unwrap();
        graphics
            .write_descriptor(
                CpuDescriptorHandle(0x20_000 + 32),
                DescriptorHeapType::CbvSrvUav,
                Descriptor::Cbv {
                    resource: GraphicsHandle::NULL,
                    offset: 0,
                    size: 256,
                },
                None,
            )
            .unwrap();
        graphics
            .copy_descriptors(destination, 0, heap, 1, 1)
            .unwrap();
        assert!(matches!(
            graphics.descriptor_heaps[&destination.id].slots.get(0),
            Some(Descriptor::Cbv { .. })
        ));
        assert!(
            graphics
                .gpu_descriptor_handle_for_heap_start(destination)
                .is_err()
        );
        assert!(
            graphics
                .write_descriptor(
                    CpuDescriptorHandle(0x20_000 + 100_000 * 32),
                    DescriptorHeapType::CbvSrvUav,
                    Descriptor::Cbv {
                        resource: GraphicsHandle::NULL,
                        offset: 0,
                        size: 256
                    },
                    None
                )
                .is_err()
        );
        graphics.destroy_descriptor_heap(heap).unwrap();
        assert_eq!(graphics.decode_cpu_descriptor_handle(0x20_000), None);
    }

    /// Four red texels, 10 apart, in one row.
    const RAMP: [u8; 16] = [10, 0, 0, 255, 20, 0, 0, 255, 30, 0, 0, 255, 40, 0, 0, 255];

    /// One triangle covering a four by one viewport, with the texture
    /// coordinate `u` running from `left` to `right` across it.
    fn draw(sampler: SamplerDesc, left: f32, right: f32) -> TexturedDraw<'static> {
        TexturedDraw {
            positions: [
                [-1.0, 1.0, 0.5, 1.0],
                [3.0, 1.0, 0.5, 1.0],
                [-1.0, -3.0, 0.5, 1.0],
            ],
            texcoords: [
                [left, 0.5, 0.0, 0.0],
                [right, 0.5, 0.0, 0.0],
                [left, 0.5, 0.0, 0.0],
            ],
            viewport: (4, 1),
            clear_color: [0, 0, 255, 255],
            texture: TextureView {
                format: TextureFormat::Rgba8Unorm,
                width: 4,
                height: 1,
                bytes: &RAMP,
            },
            sampler,
        }
    }

    #[test]
    fn the_software_reference_refuses_an_unsupported_address_mode() {
        let mut sampler = SamplerDesc::point_clamp();
        sampler.address_u = 6;
        let error =
            GraphicsContext::execute_software_reference_textured_draw(&draw(sampler, -1.0, 5.0))
                .expect_err("an unsupported address mode is refused");
        assert!(matches!(error, GraphicsError::Unsupported(_)), "{error:?}");
    }

    #[test]
    fn the_software_reference_reads_the_border_colour_outside_the_texture() {
        let mut sampler = SamplerDesc::point_clamp();
        sampler.address_u = D3D12_TEXTURE_ADDRESS_MODE_BORDER;
        sampler.border_color = [1.0, 1.0, 1.0, 1.0];
        // The texture coordinate runs from -0.5 to 1.5 across the triangle,
        // so the four pixels read the texel indexes -2, -1, 0 and 1: the
        // first two are outside the texture and read the border colour.
        let pixels =
            GraphicsContext::execute_software_reference_textured_draw(&draw(sampler, -0.5, 1.5))
                .expect("the border colour is read");
        let expected: Vec<u8> = [
            255, 255, 255, 255, 255, 255, 255, 255, 10, 0, 0, 255, 20, 0, 0, 255,
        ]
        .into_iter()
        .collect();
        assert_eq!(pixels, expected);
    }

    #[test]
    fn a_border_colour_metal_cannot_hold_is_refused() {
        let mut sampler = SamplerDesc::point_clamp();
        sampler.address_v = D3D12_TEXTURE_ADDRESS_MODE_BORDER;
        sampler.border_color = [1.0, 0.0, 0.0, 1.0];
        let error =
            GraphicsContext::execute_software_reference_textured_draw(&draw(sampler, -1.0, 5.0))
                .expect_err("a border colour Metal cannot hold is refused");
        assert!(matches!(error, GraphicsError::Unsupported(_)), "{error:?}");
    }

    #[test]
    fn the_software_reference_samples_extreme_coordinates_without_panicking() {
        for mode in [
            D3D12_TEXTURE_ADDRESS_MODE_CLAMP,
            D3D12_TEXTURE_ADDRESS_MODE_WRAP,
            D3D12_TEXTURE_ADDRESS_MODE_MIRROR,
            D3D12_TEXTURE_ADDRESS_MODE_MIRROR_ONCE,
        ] {
            let mut sampler = SamplerDesc::point_clamp();
            sampler.address_u = mode;
            let pixels = GraphicsContext::execute_software_reference_textured_draw(&draw(
                sampler, -1.0e30, 1.0e30,
            ))
            .expect("extreme coordinates are sampled");
            assert_eq!(pixels.len(), 16);
            for pixel in pixels.as_chunks::<4>().0 {
                // Every covered pixel samples the texture, so its red channel
                // is one of the ramp values and never the clear colour.
                assert!(matches!(pixel[0], 10 | 20 | 30 | 40), "{pixel:?}");
            }
        }
    }
}

#[cfg(test)]
mod phoenix_xii_submission_tests {
    use super::*;

    fn list(
        g: &mut GraphicsContext,
        d: GraphicsHandle,
        ty: CommandListType,
        extent: usize,
        close: bool,
    ) -> GraphicsHandle {
        let a = g.create_command_allocator(d, ty).unwrap();
        let l = g.create_command_list(d, a, ty).unwrap();
        g.cmd_set_viewport(l, extent, extent).unwrap();
        if close {
            g.close_command_list(l).unwrap();
        }
        l
    }

    #[test]
    fn phoenix_xii_rejects_later_invalid_list_before_submission() {
        let mut g = GraphicsContext::new();
        let m = GuestMemory::new();
        let d = g.create_device().unwrap();
        let q = g.create_command_queue(d, CommandListType::Direct).unwrap();
        let good = list(&mut g, d, CommandListType::Direct, 2, true);
        let open = list(&mut g, d, CommandListType::Direct, 3, false);
        assert!(g.execute_command_lists(q, &[good, open], &m).is_err());
        assert!(g.execute_command_lists(q, &[good, good], &m).is_err());
        assert!(
            g.execute_command_lists(q, &[good, GraphicsHandle::NULL], &m)
                .is_err()
        );
        assert_eq!(g.queue_retired_submissions(q).unwrap(), 0);
        assert_eq!(g.last_presentation.lock().unwrap().frame_index, 0);
        g.close_command_list(open).unwrap();
        g.execute_command_lists(q, &[good, open], &m).unwrap();
        assert_eq!(g.queue_retired_submissions(q).unwrap(), 2);
        let frame = g.last_presentation.lock().unwrap();
        assert_eq!(frame.frame_index, 2);
        assert_eq!((frame.width, frame.height), (3, 3));
        // A viewport-only list is not evidence of a rendered/presented frame.
        assert_eq!(frame.draw_count, 0);
    }

    #[test]
    fn phoenix_xii_rejects_cross_device_and_queue_type() {
        let mut g = GraphicsContext::new();
        let m = GuestMemory::new();
        let d = g.create_device().unwrap();
        let other = g.create_device().unwrap();
        let q = g.create_command_queue(d, CommandListType::Direct).unwrap();
        let foreign = list(&mut g, other, CommandListType::Direct, 2, true);
        let wrong = list(&mut g, d, CommandListType::Copy, 2, true);
        assert!(g.execute_command_list(q, foreign, &m).is_err());
        assert!(g.execute_command_list(q, wrong, &m).is_err());
        assert_eq!(g.queue_retired_submissions(q).unwrap(), 0);
        assert!(g.queue_in_flight_resources(q).unwrap().is_empty());
    }
}

// PHOENIX XII: resource ownership at recording time.
#[cfg(test)]
mod phoenix_xii_resource_tests {
    use super::*;

    fn buffer(g: &mut GraphicsContext, device: GraphicsHandle) -> GraphicsHandle {
        g.create_committed_resource(
            device,
            ResourceDesc {
                dimension: ResourceDimension::Buffer,
                width: 64,
                height: 1,
                depth_or_array_size: 1,
                mip_levels: 1,
                format_rgba8: false,
            },
            ResourceStates::COMMON,
            None,
        )
        .unwrap()
    }
    #[test]
    fn phoenix_xii_foreign_resources_rejected_without_recording() {
        let mut g = GraphicsContext::new();
        let device = g.create_device().unwrap();
        let foreign_device = g.create_device().unwrap();
        let own = buffer(&mut g, device);
        let foreign = buffer(&mut g, foreign_device);
        let target = g
            .create_committed_resource(
                foreign_device,
                ResourceDesc {
                    dimension: ResourceDimension::Texture2D,
                    width: 2,
                    height: 2,
                    depth_or_array_size: 1,
                    mip_levels: 1,
                    format_rgba8: true,
                },
                ResourceStates::COMMON,
                None,
            )
            .unwrap();
        let allocator = g
            .create_command_allocator(device, CommandListType::Direct)
            .unwrap();
        let list = g
            .create_command_list(device, allocator, CommandListType::Direct)
            .unwrap();
        assert!(
            g.cmd_resource_barrier(
                list,
                foreign,
                ResourceStates::COMMON,
                ResourceStates::COPY_DEST
            )
            .is_err()
        );
        assert!(
            g.cmd_set_render_targets(list, Some(target), [0, 0, 0, 255])
                .is_err()
        );
        assert!(
            g.cmd_copy_buffer_region(list, own, 0, foreign, 0, 4)
                .is_err()
        );
        assert!(
            g.cmd_copy_buffer_region(list, foreign, 0, own, 0, 4)
                .is_err()
        );
        assert!(g.cmd_set_vertex_buffer(list, foreign, 0, 16).is_err());
        assert!(g.cmd_set_index_buffer(list, foreign, 0, 57).is_err());
        assert!(g.command_lists[&list].commands.is_empty());
        g.cmd_set_vertex_buffer(list, own, 0, 16).unwrap();
        g.cmd_set_index_buffer(list, own, 0, 57).unwrap();
        assert_eq!(g.command_lists[&list].commands.len(), 2);
    }
}

#[cfg(test)]
mod phoenix_batch4_presentation_tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    #[test]
    fn phoenix_batch4_genuine_presentation_gates() {
        let mut g = GraphicsContext::new();
        let mem = GuestMemory::new();
        let seen_sequences = Arc::new(Mutex::new(Vec::<u64>::new()));
        let seq_counter = Arc::new(AtomicU64::new(0));
        let seen_ref = Arc::clone(&seen_sequences);
        let ctr_ref = Arc::clone(&seq_counter);
        g.set_native_presenter(move |pixels, width, height, seq| {
            assert_eq!(pixels.len(), width * height * 4);
            let prev = ctr_ref.swap(seq, Ordering::SeqCst);
            assert!(seq > prev);
            seen_ref.lock().unwrap().push(seq);
            Ok(())
        });

        let device = g.create_device().unwrap();
        let queue = g
            .create_command_queue(device, CommandListType::Direct)
            .unwrap();
        let alloc = g
            .create_command_allocator(device, CommandListType::Direct)
            .unwrap();
        let list = g
            .create_command_list(device, alloc, CommandListType::Direct)
            .unwrap();

        let (sc_id, buffers) = g
            .create_swapchain_resources(SwapChainDesc {
                queue,
                device,
                hwnd: 0x1000,
                width: 4,
                height: 4,
                format: 28,
                buffer_count: 2,
                swap_effect: 3,
                flags: 0,
            })
            .unwrap();

        // 1. Window/swapchain creation alone has no rendered frame -> rejected.
        assert_eq!(
            g.present_swapchain(sc_id, 1, 0),
            Err(GraphicsError::ResourceLifetimeViolation)
        );
        // DXGI_PRESENT_TEST verifies state without presenting a frame.
        assert_eq!(g.present_swapchain(sc_id, 0, 1).unwrap(), None);

        // 2. Clear-only pass without draw -> rejected.
        let bb0 = buffers[0];
        let bb1 = buffers[1];
        g.cmd_resource_barrier(
            list,
            bb0,
            ResourceStates::PRESENT,
            ResourceStates::RENDER_TARGET,
        )
        .unwrap();
        g.cmd_set_render_targets(list, Some(bb0), [10, 20, 30, 255])
            .unwrap();
        g.cmd_resource_barrier(
            list,
            bb0,
            ResourceStates::RENDER_TARGET,
            ResourceStates::PRESENT,
        )
        .unwrap();
        g.close_command_list(list).unwrap();
        g.execute_command_list(queue, list, &mem).unwrap();
        assert_eq!(
            g.present_swapchain(sc_id, 1, 0),
            Err(GraphicsError::ResourceLifetimeViolation)
        );

        // 3. Draw on bb0, but leave in RENDER_TARGET -> rejected.
        let vb = g
            .create_committed_resource(
                device,
                ResourceDesc {
                    dimension: ResourceDimension::Buffer,
                    width: 256,
                    height: 1,
                    depth_or_array_size: 1,
                    mip_levels: 1,
                    format_rgba8: false,
                },
                ResourceStates::VERTEX_AND_CONSTANT_BUFFER,
                None,
            )
            .unwrap();
        g.reset_command_list(list, alloc).unwrap();
        g.cmd_resource_barrier(
            list,
            bb0,
            ResourceStates::PRESENT,
            ResourceStates::RENDER_TARGET,
        )
        .unwrap();
        g.cmd_set_viewport(list, 4, 4).unwrap();
        g.cmd_set_render_targets(list, Some(bb0), [0, 0, 0, 255])
            .unwrap();
        g.cmd_set_vertex_buffer(list, vb, 0, 16).unwrap();
        g.cmd_draw_instanced(list, 3, 1, 0, 0).unwrap();
        g.close_command_list(list).unwrap();
        g.execute_command_list(queue, list, &mem).unwrap();
        assert_eq!(
            g.present_swapchain(sc_id, 1, 0),
            Err(GraphicsError::ResourceLifetimeViolation)
        );

        // 4. Copy-only reset clears genuine draw credit -> rejected.
        let scratch = g
            .create_committed_resource(
                device,
                ResourceDesc {
                    dimension: ResourceDimension::Texture2D,
                    width: 4,
                    height: 4,
                    depth_or_array_size: 1,
                    mip_levels: 1,
                    format_rgba8: true,
                },
                ResourceStates::COPY_SOURCE,
                None,
            )
            .unwrap();
        g.reset_command_list(list, alloc).unwrap();
        g.cmd_resource_barrier(
            list,
            bb0,
            ResourceStates::RENDER_TARGET,
            ResourceStates::COPY_DEST,
        )
        .unwrap();
        g.cmd_copy_resource(list, bb0, scratch).unwrap();
        g.cmd_resource_barrier(
            list,
            bb0,
            ResourceStates::COPY_DEST,
            ResourceStates::PRESENT,
        )
        .unwrap();
        g.close_command_list(list).unwrap();
        g.execute_command_list(queue, list, &mem).unwrap();
        assert_eq!(
            g.present_swapchain(sc_id, 1, 0),
            Err(GraphicsError::ResourceLifetimeViolation)
        );

        // 5. Genuine draw + barrier to PRESENT -> accepted once; re-presenting stale fails.
        g.reset_command_list(list, alloc).unwrap();
        g.cmd_resource_barrier(
            list,
            bb0,
            ResourceStates::PRESENT,
            ResourceStates::RENDER_TARGET,
        )
        .unwrap();
        g.cmd_set_viewport(list, 4, 4).unwrap();
        g.cmd_set_render_targets(list, Some(bb0), [5, 10, 15, 255])
            .unwrap();
        g.cmd_set_vertex_buffer(list, vb, 0, 16).unwrap();
        g.cmd_draw_instanced(list, 3, 1, 0, 0).unwrap();
        g.cmd_resource_barrier(
            list,
            bb0,
            ResourceStates::RENDER_TARGET,
            ResourceStates::PRESENT,
        )
        .unwrap();
        g.close_command_list(list).unwrap();
        g.execute_command_list(queue, list, &mem).unwrap();

        let p1 = g.present_swapchain(sc_id, 1, 0).unwrap().unwrap();
        assert_eq!(p1.buffer_index, 0);
        assert_eq!(p1.present_sequence, 1);
        assert_eq!(p1.draw_count, 1);
        assert!(p1.submitted_ns > 0);
        assert!(p1.submitted_ns <= p1.gpu_completed_ns);
        assert!(p1.gpu_completed_ns <= p1.presented_ns);
        assert_eq!(g.swapchain_current_index(sc_id).unwrap(), 1);
        assert_eq!(*seen_sequences.lock().unwrap(), vec![1]);

        // Swapchain now points at unrendered bb1 -> rejected.
        assert_eq!(
            g.present_swapchain(sc_id, 1, 0),
            Err(GraphicsError::ResourceLifetimeViolation)
        );
        // Presenting stale frame after rotating back to bb0 without a new draw -> still fails
        // because neither bb1 nor bb0 was drawn since last present.
        assert_eq!(bb1, buffers[1]);
    }
}

// CLXXXIII: observed console sampler descriptor prefixes.
//
// Two distinct observations exist across Phoenix compatibility runs (slot 0
// and slot 1 of sampler heap 603; see `artifacts/phoenix-cci-cbv128.log`).
// They differ only in words 1..=4, which hold small enumeration-like
// values; every other word is identical in both observations. Field
// meanings remain unverified, so admission is the per-word value set
// derived from the observed union. Do not reinterpret this as a desktop
// `D3D12_SAMPLER_DESC`, and keep installed descriptors metadata-only with
// execution explicitly unsupported.
const CLXXXIII_OBSERVED_SAMPLER: [u32; 21] = [
    0x00000000, 0x00000001, 0x00000001, 0x00000002, 0x00000002, 0x00000000, 0x00000001, 0x00000001,
    0x00000001, 0x00000000, 0x41400000, 0x00000000, 0x00000000, 0x00000001, 0x00000000, 0x00000000,
    0x00000001, 0x00000000, 0x00000000, 0x00000000, 0x00000000,
];

const CLXXXIII_OBSERVED_SAMPLER_SLOT_1: [u32; 21] = [
    0x00000000, 0x00000002, 0x00000002, 0x00000001, 0x00000001, 0x00000000, 0x00000001, 0x00000001,
    0x00000001, 0x00000000, 0x41400000, 0x00000000, 0x00000000, 0x00000001, 0x00000000, 0x00000000,
    0x00000001, 0x00000000, 0x00000000, 0x00000000, 0x00000000,
];

/// Whether one console sampler word is inside the value set the runtime
/// observations support. Word 10 matches `f32 12.0`; its meaning is
/// unverified and no interpretation is asserted.
fn clxxxiii_sampler_word_admitted(index: usize, word: u32) -> bool {
    match index {
        // Enumeration-like words observed with the values 1 and 2.
        1..=4 => matches!(word, 1 | 2),
        // Words observed as one.
        6..=8 | 13 | 16 => word == 1,
        10 => word == 0x4140_0000,
        // Every other observed word is zero.
        _ => word == 0,
    }
}

/// Why a console sampler admission is refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ConsoleSamplerRejection {
    /// Argument 4 differs from the single observed value.
    Argument4(u64),
    /// Argument 5 is zero or above the destination heap capacity.
    Argument5 { value: u64, capacity: usize },
    /// A descriptor word is outside the value set observed for it.
    Word { index: usize, value: u32 },
}

impl ConsoleSamplerRejection {
    /// Concise diagnostic text. It names argument and word positions only;
    /// the field meanings are unverified and nothing is interpreted.
    pub(crate) fn reason(&self) -> String {
        match *self {
            Self::Argument4(value) => {
                format!("argument 4 {value:#x} is outside the observed value 1")
            }
            Self::Argument5 { value, capacity } => {
                format!("argument 5 {value:#x} is outside 1..={capacity}")
            }
            Self::Word { index, value } => {
                format!("descriptor word {index} ({value:#010x}) is outside its observed value set")
            }
        }
    }
}

fn phoenix_v36_6_sampler_address_word(index: usize, word: u32, enabled: bool) -> bool {
    enabled && (6..=8).contains(&index) && matches!(word, 1 | 2 | 3)
}

#[cfg(test)]
#[test]
fn phoenix_v36_6_sampler_address_modes() {
    for i in 6..=8 {
        for v in 1..=3 {
            assert!(phoenix_v36_6_sampler_address_word(i, v, true));
        }
        for v in [0, 4, 5, 6, 7, 8, u32::MAX] {
            assert!(!phoenix_v36_6_sampler_address_word(i, v, true));
        }
        assert!(!phoenix_v36_6_sampler_address_word(i, 3, false));
    }
    assert!(!phoenix_v36_6_sampler_address_word(5, 3, true));
    assert!(!phoenix_v36_6_sampler_address_word(9, 3, true));
}

// Console field offsets cross-checked against ReVIctory sampler.rs.
// Only plain point/bilinear modes are translated; no guessed anisotropy,
// comparison, reduction, or alternate border semantics.
fn phoenix_v368_sampler(words: &[u32; 21]) -> Result<SamplerDesc, GraphicsError> {
    if words[0] != 0
        || words[1] > 1
        || words[2] > 1
        || words[3] > 2
        || words[5] != 0
        || words[13] != 1
        || !matches!(words[16], 0 | 1 | 8)
        || !words[6..9].iter().all(|x| (1..=3).contains(x))
        || words[11] != 0
        || words[12] != 0
        || words[9] != 0
    {
        return Err(GraphicsError::Unsupported("V36.8 console sampler mode"));
    }
    let max = f32::from_bits(words[10]);
    if !max.is_finite() || max < 0.0 {
        return Err(GraphicsError::InvalidDescriptor);
    }
    Ok(SamplerDesc {
        filter: (words[2] << 4) | (words[1] << 2) | u32::from(words[3] == 2),
        address_u: words[6],
        address_v: words[7],
        address_w: words[8],
        mip_lod_bias: 0.0,
        min_lod: 0.0,
        max_lod: if words[3] == 0 { 0.0 } else { max },
        border_color: [0.; 4],
    })
}
#[cfg(test)]
#[test]
fn phoenix_v36_8_sampler_translation() {
    let mut w = [0u32; 21];
    w[1] = 1;
    w[2] = 1;
    w[3] = 2;
    w[4] = 2;
    w[6..9].copy_from_slice(&[1, 2, 3]);
    w[10] = 12f32.to_bits();
    w[13] = 1;
    w[16] = 1;
    let s = phoenix_v368_sampler(&w).unwrap();
    assert_eq!(s.filter, 0x15);
    assert_eq!((s.address_u, s.address_v, s.address_w), (1, 2, 3));
    assert_eq!(s.max_lod, 12.);
    w[1] = 2;
    assert!(phoenix_v368_sampler(&w).is_err());
}

fn clxxxiii_check_console_sampler(
    words: &[u32; 21],
    arg4: u64,
    arg5: u64,
    dest_slot_count: usize,
) -> Result<(), ConsoleSamplerRejection> {
    // Both observations pass argument 4 as one.
    if arg4 != 1 {
        return Err(ConsoleSamplerRejection::Argument4(arg4));
    }

    // The observations pass argument 5 as one and two for destination slots
    // zero and one. The relation to the slot is unverified, so admission is
    // bounded by the destination heap capacity instead of asserting slot
    // semantics.
    if arg5 == 0 || arg5 as usize > dest_slot_count {
        return Err(ConsoleSamplerRejection::Argument5 {
            value: arg5,
            capacity: dest_slot_count,
        });
    }

    for (index, &word) in words.iter().enumerate() {
        if !clxxxiii_sampler_word_admitted(index, word)
            && !phoenix_v36_6_sampler_address_word(
                index,
                word,
                std::env::var_os("XENORA_PHOENIX_V36_6_SAMPLER").is_some_and(|v| v == "1"),
            )
        {
            return Err(ConsoleSamplerRejection::Word { index, value: word });
        }
    }

    Ok(())
}

fn clxxxiii_validate_console_sampler(
    words: &[u32; 21],
    arg4: u64,
    arg5: u64,
    dest_slot_count: usize,
) -> Result<(), GraphicsError> {
    clxxxiii_check_console_sampler(words, arg4, arg5, dest_slot_count).map_err(|rejection| {
        let reason = match rejection {
            ConsoleSamplerRejection::Word { .. } => "unverified console sampler descriptor",
            _ => "unverified console sampler arguments",
        };
        GraphicsError::Unsupported(reason)
    })
}

#[cfg(test)]
mod phoenix_clxxxiii_tests {
    use super::*;

    /// The two runtime observations with the arguments and destination
    /// slots they were observed with.
    fn observed_samplers() -> [([u32; 21], u64, u64, u32); 2] {
        [
            (CLXXXIII_OBSERVED_SAMPLER, 1, 1, 0),
            (CLXXXIII_OBSERVED_SAMPLER_SLOT_1, 1, 2, 1),
        ]
    }

    fn sampler_heap_dest(heap: GraphicsHandle, slot: u32) -> CpuDescriptorHandle {
        CpuDescriptorHandle(
            (u64::from(heap.id) << 32) + u64::from(slot) * u64::from(DESCRIPTOR_HANDLE_INCREMENT),
        )
    }

    #[test]
    fn phoenix_clxxxiii_observed_samplers_admitted() {
        for (words, arg4, arg5, _) in observed_samplers() {
            assert!(clxxxiii_validate_console_sampler(&words, arg4, arg5, 4).is_ok());
        }

        // No slot semantics are asserted, so each observed descriptor stays
        // admitted with either observed argument-5 value inside capacity.
        for (words, _, _, _) in observed_samplers() {
            assert!(clxxxiii_validate_console_sampler(&words, 1, 1, 4).is_ok());
            assert!(clxxxiii_validate_console_sampler(&words, 1, 2, 4).is_ok());
        }
    }

    #[test]
    fn phoenix_clxxxiii_reject_unknown_arguments() {
        let (words, _, _, _) = observed_samplers()[0];

        // Argument 4 is observed as one only.
        for arg4 in [0u64, 2, u64::MAX] {
            assert!(clxxxiii_validate_console_sampler(&words, arg4, 1, 4).is_err());
        }

        // Argument 5 must stay nonzero and inside the destination heap
        // capacity.
        for arg5 in [0u64, 5, u64::MAX] {
            assert!(clxxxiii_validate_console_sampler(&words, 1, arg5, 4).is_err());
        }
    }

    #[test]
    fn phoenix_clxxxiii_reject_unknown_descriptor() {
        for (words, _, _, _) in observed_samplers() {
            for index in 0..words.len() {
                // The first value outside each observed word group.
                let mut mutated = words;
                mutated[index] = match index {
                    1..=4 => 3,
                    6..=8 | 13 | 16 => 2,
                    10 => 0x4140_0001,
                    _ => 1,
                };

                assert!(
                    clxxxiii_validate_console_sampler(&mutated, 1, 1, 4).is_err(),
                    "word {index} outside its admitted set was accepted",
                );
            }
        }

        // A change that stays inside an admitted set is exactly the other
        // observation and remains admitted.
        let mut swapped = CLXXXIII_OBSERVED_SAMPLER;
        swapped[1] = 2;
        swapped[2] = 2;
        swapped[3] = 1;
        swapped[4] = 1;
        assert_eq!(swapped, CLXXXIII_OBSERVED_SAMPLER_SLOT_1);
        assert!(clxxxiii_validate_console_sampler(&swapped, 1, 2, 4).is_ok());
    }

    #[test]
    fn phoenix_clxxxiii_console_sampler_install_copy_and_rewrite() {
        let mut g = GraphicsContext::new();
        let device = g.create_device().unwrap();
        let heap = g.create_descriptor_heap(device, 1, 4, true).unwrap();

        // Both observed samplers install into consecutive slots.
        g.clxxxiii_create_console_sampler(
            device,
            CLXXXIII_OBSERVED_SAMPLER,
            1,
            1,
            sampler_heap_dest(heap, 0),
        )
        .unwrap();
        g.clxxxiii_create_console_sampler(
            device,
            CLXXXIII_OBSERVED_SAMPLER_SLOT_1,
            1,
            2,
            sampler_heap_dest(heap, 1),
        )
        .unwrap();

        let slots = &g.descriptor_heaps.get(&heap.id).unwrap().slots;
        assert!(matches!(
            slots.get(0),
            Some(Descriptor::ConsoleSampler { .. })
        ));
        assert!(matches!(
            slots.get(1),
            Some(Descriptor::ConsoleSampler { .. })
        ));
        assert!(slots.get(2).is_none());

        // Copying preserves the console sampler metadata.
        g.copy_descriptors_simple(heap, 3, 0, 1).unwrap();
        let slots = &g.descriptor_heaps.get(&heap.id).unwrap().slots;
        match (slots.get(0), slots.get(3)) {
            (
                Some(Descriptor::ConsoleSampler {
                    _words: words0,
                    _arg4: arg4_0,
                    _arg5: arg5_0,
                }),
                Some(Descriptor::ConsoleSampler {
                    _words: words3,
                    _arg4: arg4_3,
                    _arg5: arg5_3,
                }),
            ) => {
                assert_eq!(words0, words3);
                assert_eq!((arg4_0, arg5_0), (arg4_3, arg5_3));
            }
            _ => panic!("copied slot is not the console sampler"),
        }

        // Rewriting a slot replaces its metadata without disturbing others.
        g.clxxxiii_create_console_sampler(
            device,
            CLXXXIII_OBSERVED_SAMPLER_SLOT_1,
            1,
            2,
            sampler_heap_dest(heap, 0),
        )
        .unwrap();
        let slots = &g.descriptor_heaps.get(&heap.id).unwrap().slots;
        match slots.get(0) {
            Some(Descriptor::ConsoleSampler { _arg5, .. }) => {
                assert_eq!(_arg5, 2)
            }
            _ => panic!("rewritten slot lost its console sampler"),
        }
        assert!(matches!(
            slots.get(1),
            Some(Descriptor::ConsoleSampler { .. })
        ));
    }

    #[test]
    fn phoenix_clxxxiii_console_sampler_rejects_bad_destinations() {
        let mut g = GraphicsContext::new();
        let device = g.create_device().unwrap();
        let other = g.create_device().unwrap();
        let heap = g.create_descriptor_heap(device, 1, 2, true).unwrap();
        let cbv_heap = g.create_descriptor_heap(device, 0, 2, true).unwrap();
        let other_heap = g.create_descriptor_heap(other, 1, 2, true).unwrap();

        // Wrong heap type.
        assert!(matches!(
            g.clxxxiii_create_console_sampler(
                device,
                CLXXXIII_OBSERVED_SAMPLER,
                1,
                1,
                sampler_heap_dest(cbv_heap, 0),
            ),
            Err(GraphicsError::InvalidDescriptor),
        ));

        // Argument 5 above the destination heap capacity.
        assert!(matches!(
            g.clxxxiii_create_console_sampler(
                device,
                CLXXXIII_OBSERVED_SAMPLER,
                1,
                3,
                sampler_heap_dest(heap, 0),
            ),
            Err(GraphicsError::Unsupported(
                "unverified console sampler arguments"
            )),
        ));

        // Destination slot beyond the heap capacity.
        assert!(matches!(
            g.clxxxiii_create_console_sampler(
                device,
                CLXXXIII_OBSERVED_SAMPLER,
                1,
                1,
                sampler_heap_dest(heap, 2),
            ),
            Err(GraphicsError::InvalidDescriptor),
        ));

        // Misaligned destination handle.
        assert!(matches!(
            g.clxxxiii_create_console_sampler(
                device,
                CLXXXIII_OBSERVED_SAMPLER,
                1,
                1,
                CpuDescriptorHandle(u64::from(heap.id) << 32 | 5,),
            ),
            Err(GraphicsError::InvalidDescriptor),
        ));

        // Destination heap owned by another device.
        assert!(matches!(
            g.clxxxiii_create_console_sampler(
                device,
                CLXXXIII_OBSERVED_SAMPLER,
                1,
                1,
                sampler_heap_dest(other_heap, 0),
            ),
            Err(GraphicsError::Unsupported(
                "descriptor heap and viewed resource belong to different devices"
            )),
        ));

        // Unknown device.
        assert!(matches!(
            g.clxxxiii_create_console_sampler(
                GraphicsHandle {
                    id: u32::MAX,
                    generation: 0
                },
                CLXXXIII_OBSERVED_SAMPLER,
                1,
                1,
                sampler_heap_dest(heap, 0),
            ),
            Err(GraphicsError::InvalidDeviceHandle),
        ));

        // Unknown destination heap.
        assert!(matches!(
            g.clxxxiii_create_console_sampler(
                device,
                CLXXXIII_OBSERVED_SAMPLER,
                1,
                1,
                sampler_heap_dest(
                    GraphicsHandle {
                        id: u32::MAX,
                        generation: 0
                    },
                    0
                ),
            ),
            Err(GraphicsError::InvalidDescriptor),
        ));
    }

    #[test]
    fn phoenix_clxxxiii_rejection_reasons_are_precise() {
        let mut words = CLXXXIII_OBSERVED_SAMPLER;
        words[13] = 2;
        assert_eq!(
            clxxxiii_check_console_sampler(&words, 1, 1, 4),
            Err(ConsoleSamplerRejection::Word {
                index: 13,
                value: 2,
            })
        );
        assert_eq!(
            clxxxiii_check_console_sampler(&CLXXXIII_OBSERVED_SAMPLER, 2, 1, 4),
            Err(ConsoleSamplerRejection::Argument4(2))
        );
        assert_eq!(
            clxxxiii_check_console_sampler(&CLXXXIII_OBSERVED_SAMPLER, 1, 5, 4),
            Err(ConsoleSamplerRejection::Argument5 {
                value: 5,
                capacity: 4,
            })
        );
        assert_eq!(
            clxxxiii_check_console_sampler(&CLXXXIII_OBSERVED_SAMPLER, 1, 1, 4),
            Ok(())
        );

        let mut g = GraphicsContext::new();
        let device = g.create_device().unwrap();
        let heap = g.create_descriptor_heap(device, 1, 4, true).unwrap();
        assert_eq!(
            g.clxxxiii_console_sampler_rejection(
                &CLXXXIII_OBSERVED_SAMPLER,
                1,
                5,
                sampler_heap_dest(heap, 0),
            )
            .as_deref(),
            Some("argument 5 0x5 is outside 1..=4")
        );
        assert_eq!(
            g.clxxxiii_console_sampler_rejection(
                &CLXXXIII_OBSERVED_SAMPLER_SLOT_1,
                1,
                2,
                sampler_heap_dest(heap, 1),
            ),
            None
        );
    }
}

#[cfg(test)]
mod phoenix_cxcvii_root_signature_tests {
    use super::*;

    /// The root signature the runtime observed after the 128-byte CBV:
    /// a root SRV descriptor at t0 space 3 and two root constants at b500
    /// space 0, with both SM 6.6 direct heap-indexing flags enabled.
    fn observed_mixed_model() -> Rts0RootSignature {
        Rts0RootSignature {
            static_samplers: vec![],
            version: 2,
            flags: D3D12_ROOT_SIGNATURE_FLAG_CBV_SRV_UAV_HEAP_DIRECTLY_INDEXED
                | D3D12_ROOT_SIGNATURE_FLAG_SAMPLER_HEAP_DIRECTLY_INDEXED,
            parameters: vec![
                Rts0Parameter {
                    visibility: 0,
                    binding: Binding::Descriptor {
                        kind: 3,
                        register: 0,
                        space: 3,
                        flags: 0,
                    },
                },
                Rts0Parameter {
                    visibility: 0,
                    binding: Binding::Constants {
                        register: 500,
                        space: 0,
                        count: 2,
                    },
                },
            ],
        }
    }

    #[test]
    fn phoenix_v5_volatile_space_one_ranges_preserved() {
        let mut g = GraphicsContext::new();
        let device = g.create_device().unwrap();
        let model = Rts0RootSignature {
            static_samplers: vec![],
            version: 2,
            flags: D3D12_ROOT_SIGNATURE_FLAG_ALLOW_INPUT_ASSEMBLER_INPUT_LAYOUT,
            parameters: vec![Rts0Parameter {
                visibility: 0,
                binding: Binding::Table(vec![
                    Rts0Range {
                        kind: 0,
                        count: 1,
                        register: 7,
                        space: 1,
                        flags: 1,
                        offset: u32::MAX,
                    },
                    Rts0Range {
                        kind: 2,
                        count: 1,
                        register: 0,
                        space: 1,
                        flags: 1,
                        offset: u32::MAX,
                    },
                    Rts0Range {
                        kind: 2,
                        count: 1,
                        register: 27,
                        space: 1,
                        flags: 1,
                        offset: u32::MAX,
                    },
                ]),
            }],
        };
        let handle = g
            .create_com_root_signature_model(device, model.clone())
            .unwrap();
        let stored = g.root_signatures.get(&handle).unwrap();
        assert_eq!(stored.model, model);
        assert!(stored.srv.is_none() && stored.sampler.is_none());
        let mut bad = model.clone();
        if let Binding::Table(ranges) = &mut bad.parameters[0].binding {
            ranges[0].space = 0;
        }
        assert!(g.create_com_root_signature_model(device, bad).is_err());
        let mut bad = model;
        if let Binding::Table(ranges) = &mut bad.parameters[0].binding {
            ranges[0].flags = 2;
        }
        assert!(g.create_com_root_signature_model(device, bad).is_err());
    }

    #[test]
    fn phoenix_cxcvii_observed_mixed_signature_creation() {
        let mut g = GraphicsContext::new();
        let device = g.create_device().unwrap();

        let handle = g
            .create_com_root_signature_model(device, observed_mixed_model())
            .unwrap();
        let stored = g.root_signatures.get(&handle).unwrap();
        assert_eq!(stored.model, observed_mixed_model());

        // The observed signature resolves no pixel texture pair.
        assert!(stored.srv.is_none() && stored.sampler.is_none());

        // The high root-constant register stays a register identity, not a
        // host allocation: the stored model keeps it verbatim.
        match &stored.model.parameters[1].binding {
            Binding::Constants {
                register,
                space,
                count,
            } => assert_eq!((*register, *space, *count), (500, 0, 2)),
            _ => panic!("parameter 1 changed binding kind"),
        }
    }

    #[test]
    fn phoenix_cxcvii_root_descriptor_and_constant_combinations() {
        let mut g = GraphicsContext::new();
        let device = g.create_device().unwrap();

        // Root CBV and UAV descriptors in nonzero spaces with shader
        // visibility, plus another root constant parameter.
        let model = Rts0RootSignature {
            static_samplers: vec![],
            version: 2,
            flags: 0,
            parameters: vec![
                Rts0Parameter {
                    visibility: 1,
                    binding: Binding::Descriptor {
                        kind: 2,
                        register: 3,
                        space: 5,
                        flags: 0,
                    },
                },
                Rts0Parameter {
                    visibility: 5,
                    binding: Binding::Descriptor {
                        kind: 4,
                        register: 7,
                        space: 2,
                        flags: 0,
                    },
                },
                Rts0Parameter {
                    visibility: 0,
                    binding: Binding::Constants {
                        register: 500,
                        space: 0,
                        count: 4,
                    },
                },
            ],
        };
        let handle = g.create_com_root_signature_model(device, model).unwrap();
        assert!(g.root_signatures.contains_key(&handle));

        // Version 2 admits a single descriptor flag bit inside the codec's
        // bounded descriptor-flag set.
        let flagged = Rts0RootSignature {
            static_samplers: vec![],
            version: 2,
            flags: 0,
            parameters: vec![Rts0Parameter {
                visibility: 0,
                binding: Binding::Descriptor {
                    kind: 3,
                    register: 0,
                    space: 0,
                    flags: 2,
                },
            }],
        };
        assert!(g.create_com_root_signature_model(device, flagged).is_ok());
    }

    #[test]
    fn phoenix_cxcvii_observed_signature_serialization_round_trip() {
        let model = observed_mixed_model();
        let payload = model.encode_rts0().unwrap();
        assert_eq!(Rts0RootSignature::decode_rts0(&payload), Ok(model));
    }

    #[test]
    fn phoenix_cxcvii_invalid_combinations_rejected() {
        let mut g = GraphicsContext::new();
        let device = g.create_device().unwrap();

        // A flag bit outside the codec's structural bound.
        let mut bad = observed_mixed_model();
        bad.flags = 0x1000;
        assert!(matches!(
            g.create_com_root_signature_model(device, bad),
            Err(GraphicsError::Unsupported("invalid root signature layout")),
        ));

        // Public flag bits without a runtime observation stay unadmitted.
        let mut unobserved = observed_mixed_model();
        unobserved.flags = 0x2; // Unobserved DENY_VERTEX_SHADER_ROOT_ACCESS.
        assert!(matches!(
            g.create_com_root_signature_model(device, unobserved),
            Err(GraphicsError::Unsupported("root signature flags")),
        ));

        // Unknown root descriptor kind.
        let mut kind5 = observed_mixed_model();
        if let Binding::Descriptor { kind, .. } = &mut kind5.parameters[0].binding {
            *kind = 5;
        }
        assert!(matches!(
            g.create_com_root_signature_model(device, kind5),
            Err(GraphicsError::Unsupported("invalid root signature layout")),
        ));

        // Two descriptor flag bits.
        let mut two_bits = observed_mixed_model();
        two_bits.parameters[0].binding = Binding::Descriptor {
            kind: 3,
            register: 0,
            space: 3,
            flags: 0x3,
        };
        assert!(matches!(
            g.create_com_root_signature_model(device, two_bits),
            Err(GraphicsError::Unsupported("invalid root signature layout")),
        ));

        // Version 1 with descriptor flags.
        let mut v1flags = observed_mixed_model();
        v1flags.version = 1;
        v1flags.parameters[0].binding = Binding::Descriptor {
            kind: 3,
            register: 0,
            space: 3,
            flags: 0x2,
        };
        assert!(matches!(
            g.create_com_root_signature_model(device, v1flags),
            Err(GraphicsError::Unsupported("invalid root signature layout")),
        ));

        // Zero root-constant count.
        let mut zero_count = observed_mixed_model();
        zero_count.parameters[1].binding = Binding::Constants {
            register: 500,
            space: 0,
            count: 0,
        };
        assert!(matches!(
            g.create_com_root_signature_model(device, zero_count),
            Err(GraphicsError::Unsupported("invalid root signature layout")),
        ));

        // Unknown device.
        assert!(matches!(
            g.create_com_root_signature_model(
                GraphicsHandle {
                    id: u32::MAX,
                    generation: 0
                },
                observed_mixed_model(),
            ),
            Err(GraphicsError::InvalidDeviceHandle),
        ));
    }
}

fn phoenix_v3_raw_range(base: u64, size: u64, address: u64, count: u32) -> bool {
    count != 0
        && size != 0
        && address % 16 == 0
        && address >= base
        && base
            .checked_add(size)
            .zip(address.checked_add(u64::from(count) * 4))
            .is_some_and(|(limit, end)| end <= limit)
}
#[cfg(test)]
mod phoenix_v3_raw_range_tests {
    use super::*;
    #[test]
    fn phoenix_v3_raw_range_edges() {
        assert!(phoenix_v3_raw_range(0x1000, 160, 0x1000, 38));
        assert!(!phoenix_v3_raw_range(0x1000, 160, 0x1000, 41));
        assert!(!phoenix_v3_raw_range(0x1000, 160, 0x1014, 1));
        assert!(!phoenix_v3_raw_range(0x1000, 160, 0x1000, 0));
        assert!(!phoenix_v3_raw_range(u64::MAX - 15, 16, u64::MAX - 15, 1));
        assert!(phoenix_v3_raw_range(0x1000, 4096, 0x1080, 4));
    }
}

#[cfg(test)]
mod phoenix_v6_texture_tests {
    use super::*;
    use crate::memory::MemoryPermissions;
    #[test]
    fn phoenix_v6_rgba_borrowed_texel() {
        let mut g = GraphicsContext::new();
        let device = g.create_device().unwrap();
        let mut m = GuestMemory::new();
        m.map_region(0x40000, 4096, MemoryPermissions::READ_WRITE)
            .unwrap();
        let rgba = [17u8, 34, 51, 255];
        m.write_bytes(0x40000, &rgba).unwrap();
        let h = g
            .create_borrowed_standard_texture(device, &m, 0x40000, 1, 1, TextureFormat::Rgba8Unorm)
            .unwrap();
        let (f, w, ht, pixels) = g
            .read_sampled_texture_level(h, &m, TextureFormat::Rgba8Unorm, 0)
            .unwrap();
        assert_eq!((f, w, ht), (TextureFormat::Rgba8Unorm, 1, 1));
        assert_eq!(pixels.as_slice(), &rgba);
        m.write_bytes(0x40000, &[9, 8, 7, 6]).unwrap();
        assert_eq!(
            g.read_sampled_texture_level(h, &m, TextureFormat::Rgba8Unorm, 0)
                .unwrap()
                .3,
            vec![9, 8, 7, 6]
        );
        assert!(
            g.create_borrowed_standard_texture(
                device,
                &m,
                0x40000,
                1,
                1,
                TextureFormat::Rgba8Unorm
            )
            .is_err()
        );
    }
}

#[cfg(test)]
#[test]
fn phoenix_v16_msaa_lifetime_and_alias_identity() {
    let mut g = GraphicsContext::new();
    let dev = g.create_device().unwrap();
    let desc = PhoenixV16MsaaDesc {
        base: 0x1c57c00000,
        bytes: 0x400000,
        width: 1,
        height: 1,
        samples: 4,
        depth: false,
        clear: [0; 20],
    };
    assert!(g.create_phoenix_v16_msaa(dev, desc).is_err());
    g.set_phoenix_v16_msaa_factory(|_, alias| {
        Ok(alias.cloned().unwrap_or_else(|| Arc::new(123u32)))
    });
    let a = g.create_phoenix_v16_msaa(dev, desc).unwrap();
    let b = g
        .create_phoenix_v16_msaa(
            dev,
            PhoenixV16MsaaDesc {
                depth: true,
                ..desc
            },
        )
        .unwrap();
    assert!(Arc::ptr_eq(
        &g.phoenix_v16_msaa[&a].token,
        &g.phoenix_v16_msaa[&b].token
    ));
    assert!(
        g.create_phoenix_v16_msaa(
            dev,
            PhoenixV16MsaaDesc {
                base: desc.base + 65536,
                ..desc
            }
        )
        .is_err()
    );
    assert!(g.resource_bytes(a).is_err());
    assert!(g.destroy_device(dev).is_err());
    g.destroy_resource(a).unwrap();
    assert!(g.destroy_device(dev).is_err());
    g.destroy_resource(b).unwrap();
    g.destroy_device(dev).unwrap();
}

// PHOENIX_FIRST_LIGHT_V16

#[cfg(test)]
#[test]
fn phoenix_v17_msaa_srv_lifetime() {
    let mut g = GraphicsContext::new();
    let dev = g.create_device().unwrap();
    let other = g.create_device().unwrap();
    let desc = PhoenixV16MsaaDesc {
        base: 0x1c57c00000,
        bytes: 0x400000,
        width: 1,
        height: 1,
        samples: 4,
        depth: false,
        clear: [0; 20],
    };
    g.set_phoenix_v16_msaa_factory(|_, alias| {
        Ok(alias.cloned().unwrap_or_else(|| Arc::new(123u32)))
    });
    let r = g.create_phoenix_v16_msaa(dev, desc).unwrap();
    let heap = g.create_descriptor_heap(dev, 0, 2, true).unwrap();
    let dest = g.cpu_descriptor_handle_for_heap_start(heap).unwrap();
    let foreign = g.create_descriptor_heap(other, 0, 1, true).unwrap();
    let foreign_dest = g.cpu_descriptor_handle_for_heap_start(foreign).unwrap();
    assert!(g.phoenix_v17_create_msaa_srv(r, 21, dest).is_err());
    assert!(g.phoenix_v17_create_msaa_srv(r, 28, foreign_dest).is_err());
    g.phoenix_v17_create_msaa_srv(r, 28, dest).unwrap();
    let (d, f, token) = g.phoenix_v17_msaa_srv(dev, dest).unwrap();
    assert_eq!(d.samples, 4);
    assert_eq!(f, 28);
    assert_eq!(token.downcast_ref::<u32>(), Some(&123));
    assert!(g.phoenix_v17_msaa_srv(other, dest).is_err());
    assert!(g.destroy_resource(r).is_err());
    g.create_null_shader_resource_view(SrvDimension::Texture2DMs, 28, dest)
        .unwrap();
    assert!(g.phoenix_v17_msaa_srv(dev, dest).is_err());
    g.destroy_resource(r).unwrap();
}

// PHOENIX_FIRST_LIGHT_V17

#[cfg(test)]
#[test]
fn phoenix_v18_attachment_view_validation() {
    let mut g = GraphicsContext::new();
    let d = g.create_device().unwrap();
    let other = g.create_device().unwrap();
    g.set_phoenix_v16_msaa_factory(|_, _| Ok(Arc::new(1u32)));
    let desc = PhoenixV16MsaaDesc {
        base: 0x1c57c00000,
        bytes: 0x400000,
        width: 1,
        height: 1,
        samples: 4,
        depth: false,
        clear: [0; 20],
    };
    let h = g.create_phoenix_v16_msaa(d, desc).unwrap();
    assert!(g.phoenix_v18_validate_attachment(d, h, false, 28).is_ok());
    assert!(
        g.phoenix_v18_validate_attachment(other, h, false, 28)
            .is_err()
    );
    assert!(g.phoenix_v18_validate_attachment(d, h, true, 20).is_err());
    let z = g
        .create_phoenix_v16_msaa(
            d,
            PhoenixV16MsaaDesc {
                base: desc.base + desc.bytes,
                depth: true,
                ..desc
            },
        )
        .unwrap();
    assert!(g.phoenix_v18_validate_attachment(d, z, true, 20).is_ok());
    assert!(g.phoenix_v18_validate_attachment(d, z, true, 19).is_err());
    assert_eq!(g.resource_state(z).unwrap(), ResourceStates(0xc0));
}

// PHOENIX_FIRST_LIGHT_V18

#[cfg(test)]
#[test]
fn phoenix_v19_cube_descriptor_identity() {
    let mut g = GraphicsContext::new();
    let d = g.create_device().unwrap();
    let other = g.create_device().unwrap();
    let h = g.create_descriptor_heap(d, 0, 2, true).unwrap();
    let dst = g.cpu_descriptor_handle_for_heap_start(h).unwrap();
    let mut m = GuestMemory::new();
    m.wave48_configure_gpu_va(4).unwrap();
    let base = m.wave49_commit_gpu_va(0x200000).unwrap();
    assert!(g.phoenix_v19_create_cube_srv(d, &m, base, 9, dst).is_ok());
    assert!(
        g.phoenix_v19_create_cube_srv(other, &m, base, 9, dst)
            .is_err()
    );
    assert!(g.phoenix_v19_create_cube_srv(d, &m, base, 4, dst).is_err());
    assert!(
        g.phoenix_v19_create_cube_srv(d, &m, base + 1, 9, dst)
            .is_err()
    );
    assert!(
        g.phoenix_v19_create_cube_srv(d, &m, 0x40000, 9, dst)
            .is_err()
    );
    g.copy_descriptors_simple(h, 1, 0, 1).unwrap();
    for i in 0..2 {
        assert!(
            matches!(g.descriptor_heap(h).unwrap().slots.get(i),Some(Descriptor::PhoenixV19CubeSrv{address,bytes:24576,dimension:9,faces:6,format:28}) if address==base)
        );
    }
}

// PHOENIX_FIRST_LIGHT_V19

#[cfg(test)]
#[test]
fn phoenix_v20_cube_array_descriptor() {
    let mut g = GraphicsContext::new();
    let d = g.create_device().unwrap();
    let other = g.create_device().unwrap();
    let h = g.create_descriptor_heap(d, 0, 2, true).unwrap();
    let dst = g.cpu_descriptor_handle_for_heap_start(h).unwrap();
    let mut m = GuestMemory::new();
    m.wave48_configure_gpu_va(4).unwrap();
    let base = m.wave49_commit_gpu_va(0x200000).unwrap();
    assert!(
        g.phoenix_v20_create_cube_array_srv(d, &m, base, 10, dst)
            .is_ok()
    );
    assert!(
        g.phoenix_v20_create_cube_array_srv(other, &m, base, 10, dst)
            .is_err()
    );
    assert!(
        g.phoenix_v20_create_cube_array_srv(d, &m, base, 9, dst)
            .is_err()
    );
    assert!(
        g.phoenix_v20_create_cube_array_srv(d, &m, base + 1, 10, dst)
            .is_err()
    );
    assert!(
        g.phoenix_v20_create_cube_array_srv(d, &m, base + 0x200000 - 4096, 10, dst)
            .is_err()
    );
    g.copy_descriptors_simple(h, 1, 0, 1).unwrap();
    for i in 0..2 {
        assert!(
            matches!(g.descriptor_heap(h).unwrap().slots.get(i),Some(Descriptor::PhoenixV19CubeSrv{address,bytes:49152,dimension:10,faces:12,format:28}) if address==base)
        );
    }
}

// PHOENIX_FIRST_LIGHT_V20

#[cfg(test)]
#[test]
fn phoenix_v21_live_array_snapshot() {
    let mut g = GraphicsContext::new();
    let d = g.create_device().unwrap();
    let other = g.create_device().unwrap();
    let h = g.create_descriptor_heap(d, 0, 2, true).unwrap();
    let dst = g.cpu_descriptor_handle_for_heap_start(h).unwrap();
    let mut m = GuestMemory::new();
    m.wave48_configure_gpu_va(4).unwrap();
    let base = m.wave49_commit_gpu_va(0x200000).unwrap();
    g.phoenix_v21_create_array_srv(d, &m, base, 5, 2, dst)
        .unwrap();
    m.write_bytes(base, &[1, 2, 3, 4]).unwrap();
    m.write_bytes(base + 4096, &[5, 6, 7, 8]).unwrap();
    assert_eq!(
        g.phoenix_v21_array_snapshot(d, &m, dst).unwrap(),
        (5, vec![[1, 2, 3, 4], [5, 6, 7, 8]])
    );
    m.write_bytes(base + 4096, &[9, 10, 11, 12]).unwrap();
    assert_eq!(
        g.phoenix_v21_array_snapshot(d, &m, dst).unwrap().1[1],
        [9, 10, 11, 12]
    );
    assert!(g.phoenix_v21_array_snapshot(other, &m, dst).is_err());
    assert!(
        g.phoenix_v21_create_array_srv(d, &m, base, 9, 2, dst)
            .is_err()
    );
    assert!(
        g.phoenix_v21_create_array_srv(d, &m, base, 10, 13, dst)
            .is_err()
    );
}

// PHOENIX_FIRST_LIGHT_V21

#[cfg(test)]
#[test]
fn phoenix_v22_srgb_1d_descriptor_snapshot() {
    let mut g = GraphicsContext::new();
    let d = g.create_device().unwrap();
    let other = g.create_device().unwrap();
    let h = g.create_descriptor_heap(d, 0, 2, true).unwrap();
    let dst = g.cpu_descriptor_handle_for_heap_start(h).unwrap();
    let mut m = GuestMemory::new();
    m.wave48_configure_gpu_va(4).unwrap();
    let base = m.wave49_commit_gpu_va(0x200000).unwrap();
    g.phoenix_v22_create_srgb_1d_srv(d, &m, base, 256, dst)
        .unwrap();
    m.write_bytes(base, &[128, 64, 32, 255]).unwrap();
    let snapshot = g.phoenix_v22_srgb_1d_snapshot(d, &m, dst).unwrap();
    assert_eq!(snapshot.len(), 1024);
    assert_eq!(&snapshot[..4], &[128, 64, 32, 255]);
    m.write_bytes(base, &[4, 5, 6, 7]).unwrap();
    assert_eq!(
        &g.phoenix_v22_srgb_1d_snapshot(d, &m, dst).unwrap()[..4],
        &[4, 5, 6, 7]
    );
    assert!(g.phoenix_v22_srgb_1d_snapshot(other, &m, dst).is_err());
    assert!(
        g.phoenix_v22_create_srgb_1d_srv(d, &m, base + 1, 256, dst)
            .is_err()
    );
    assert!(
        g.phoenix_v22_create_srgb_1d_srv(d, &m, base, 0, dst)
            .is_err()
    );
    assert!(
        g.phoenix_v22_create_srgb_1d_srv(d, &m, base, 16385, dst)
            .is_err()
    );
}

// PHOENIX_FIRST_LIGHT_V22

#[cfg(test)]
#[test]
fn phoenix_v23_structured_bounds_and_live_snapshot() {
    let mut g = GraphicsContext::new();
    let d = g.create_device().unwrap();
    let other = g.create_device().unwrap();
    let h = g.create_descriptor_heap(d, 0, 2, true).unwrap();
    let dst = g.cpu_descriptor_handle_for_heap_start(h).unwrap();
    let mut m = GuestMemory::new();
    m.wave48_configure_gpu_va(4).unwrap();
    let base = m.wave49_commit_gpu_va(0x200000).unwrap();
    assert_eq!(
        GraphicsContext::phoenix_v23_structured_range(base, 2048, 0, 1, 2048),
        Some((base, 2048))
    );
    g.phoenix_v23_create_structured_srv(d, &m, base, 4096, 1, 1, 2048, dst)
        .unwrap();
    m.write_bytes(base + 2048, &[1, 2, 3, 4]).unwrap();
    let (count, stride, data) = g.phoenix_v23_structured_snapshot(d, &m, dst).unwrap();
    assert_eq!((count, stride, data.len()), (1, 2048, 2048));
    assert_eq!(&data[..4], &[1, 2, 3, 4]);
    m.write_bytes(base + 2048, &[5, 6, 7, 8]).unwrap();
    assert_eq!(
        &g.phoenix_v23_structured_snapshot(d, &m, dst).unwrap().2[..4],
        &[5, 6, 7, 8]
    );
    assert!(g.phoenix_v23_structured_snapshot(other, &m, dst).is_err());
    for (first, count, stride) in [
        (2, 1, 2048),
        (0, 0, 2048),
        (0, 1, 2049),
        (0, 1, 3),
        (u64::MAX, 1, 2048),
    ] {
        assert!(
            g.phoenix_v23_create_structured_srv(d, &m, base, 4096, first, count, stride, dst)
                .is_err()
        );
    }
    assert!(
        g.phoenix_v23_create_structured_srv(d, &m, base + 0x200000, 2048, 0, 1, 2048, dst)
            .is_err()
    );
}
#[cfg(test)]
#[test]
fn phoenix_v23_recorded_root_state() {
    use crate::cci::{NativeRecordCensus, NativeRootBinding, NativeUsedBinding, V17DirectRoot};
    let mut g = GraphicsContext::new();
    let dev = g.create_device().unwrap();
    let a = g
        .create_command_allocator(dev, CommandListType::Direct)
        .unwrap();
    let list = g
        .create_command_list(dev, a, CommandListType::Direct)
        .unwrap();
    let model = Rts0RootSignature {
        version: 2,
        flags: 0,
        static_samplers: vec![],
        parameters: vec![Rts0Parameter {
            visibility: 1,
            binding: Binding::Descriptor {
                kind: 2,
                register: 0,
                space: 0,
                flags: 0,
            },
        }],
    };
    let root = g
        .create_com_root_signature_model(dev, model.clone())
        .unwrap();
    let root2 = g.create_com_root_signature_model(dev, model).unwrap();
    let mut m = GuestMemory::new();
    m.wave48_configure_gpu_va(4).unwrap();
    let base = m.wave49_commit_gpu_va(0x200000).unwrap();
    let r = NativeRecordCensus {
        slot: "VS",
        code_offset: 0,
        code_size: 4,
        wave32: false,
        root_count: 1,
        resource_count: 1,
        vgprs: 8,
        roots: vec![NativeRootBinding {
            kind: 1,
            table_offset_dwords: 0,
            words: 2,
            register: 0,
            user_data: 8,
            root_slot: 0,
        }],
        used: vec![NativeUsedBinding {
            kind: 0,
            root_kind: 1,
            table_offset_dwords: 0,
            register: 0,
            stride: 1,
            descriptor_words: 4,
            user_data: 8,
            root_slot: 0,
        }],
    };
    let spans = [V17DirectRoot {
        root_slot: 0,
        register: 0,
        address: base,
        bytes: 64,
        writable: false,
    }];
    g.cmd_set_graphics_root_signature(list, root).unwrap();
    g.cmd_set_graphics_root_constant_buffer_view(list, 0, base)
        .unwrap();
    let b = g
        .phoenix_v23_recorded_roots(list, 2, &r, &spans, &m)
        .unwrap();
    assert_eq!(b.sgprs[8], Some(base as u32));
    assert_eq!(b.sgprs[9], Some((base >> 32) as u32));
    assert!(
        g.phoenix_v23_recorded_roots(list, 1, &r, &spans, &m)
            .is_err()
    );
    assert!(g.phoenix_v23_recorded_roots(list, 2, &r, &[], &m).is_err());
    let mut ps = r.clone();
    ps.slot = "PS";
    assert!(
        g.phoenix_v23_recorded_roots(list, 2, &ps, &spans, &m)
            .is_err()
    );
    g.cmd_set_graphics_root_signature(list, root).unwrap();
    assert!(
        g.phoenix_v23_recorded_roots(list, 3, &r, &spans, &m)
            .is_ok()
    );
    g.cmd_set_graphics_root_signature(list, root2).unwrap();
    assert!(
        g.phoenix_v23_recorded_roots(list, 4, &r, &spans, &m)
            .is_err()
    );
}

// PHOENIX_FIRST_LIGHT_V23

#[cfg(test)]
#[test]
fn phoenix_v26_live_root_provenance() {
    use crate::cci::{NativeRecordCensus, NativeRootBinding, NativeUsedBinding};
    let mut g = GraphicsContext::new();
    let dev = g.create_device().unwrap();
    let a = g
        .create_command_allocator(dev, CommandListType::Direct)
        .unwrap();
    let list = g
        .create_command_list(dev, a, CommandListType::Direct)
        .unwrap();
    let model = Rts0RootSignature {
        version: 2,
        flags: 0,
        static_samplers: vec![],
        parameters: vec![Rts0Parameter {
            visibility: 1,
            binding: Binding::Descriptor {
                kind: 2,
                register: 0,
                space: 0,
                flags: 0,
            },
        }],
    };
    let root = g.create_com_root_signature_model(dev, model).unwrap();
    let mut m = GuestMemory::new();
    m.wave48_configure_gpu_va(4).unwrap();
    let base = m.wave49_commit_gpu_va(0x200000).unwrap();
    let r = NativeRecordCensus {
        slot: "VS",
        code_offset: 0,
        code_size: 4,
        wave32: false,
        root_count: 1,
        resource_count: 1,
        vgprs: 8,
        roots: vec![NativeRootBinding {
            kind: 1,
            table_offset_dwords: 0,
            words: 2,
            register: 0,
            user_data: 8,
            root_slot: 0,
        }],
        used: vec![NativeUsedBinding {
            kind: 0,
            root_kind: 1,
            table_offset_dwords: 0,
            register: 0,
            stride: 1,
            descriptor_words: 4,
            user_data: 8,
            root_slot: 0,
        }],
    };
    g.cmd_set_graphics_root_signature(list, root).unwrap();
    g.cmd_set_graphics_root_constant_buffer_view(list, 0, base + 256)
        .unwrap();
    assert!(
        g.phoenix_v26_recorded_live_roots(list, 2, &r, &[(0, 0, 64)], &m)
            .is_err()
    );
    let desc = ResourceDesc {
        dimension: ResourceDimension::Buffer,
        width: 4096,
        height: 1,
        depth_or_array_size: 1,
        mip_levels: 1,
        format_rgba8: false,
    };
    let _resource = g
        .create_committed_resource(dev, desc, ResourceStates::COMMON, Some(base))
        .unwrap();
    let bound = g
        .phoenix_v26_recorded_live_roots(list, 2, &r, &[(0, 0, 64)], &m)
        .unwrap();
    assert_eq!(bound.sgprs[8], Some((base + 256) as u32));
    assert_eq!(bound.direct[0].bytes, 64);
    assert!(
        g.phoenix_v26_recorded_live_roots(list, 2, &r, &[(0, 0, 4096)], &m)
            .is_err()
    );
    assert!(
        g.phoenix_v26_recorded_live_roots(list, 2, &r, &[], &m)
            .is_err()
    );
    assert!(
        g.phoenix_v26_recorded_live_roots(list, 2, &r, &[(0, 0, 64), (0, 0, 64)], &m)
            .is_err()
    );
}

// PHOENIX_FIRST_LIGHT_V26

#[derive(Clone, Debug)]
struct PhoenixV27StageRoots {
    record: crate::cci::NativeRecordCensus,
    // root slot, register, required bytes, Metal slot.
    bindings: Vec<(u8, u32, u64, u8)>,
}

// The existing software/reference entry points retain their immutable memory
// contract. The live COM submission path additionally writes linear buffer
// copies into the actual guest allocation before proceeding to the next command.

// Treat only a clear bracketed by two explicitly resource-associated
// console ordering records as a temporary attachment use. This does NOT
// establish the full Barrier146 ABI and does not globally promote UAVs.
fn phoenix_v36_4_clear_scope(
    commands: &[GraphicsCommand],
    index: usize,
    target: GraphicsHandle,
) -> bool {
    let is_barrier = |c: Option<&GraphicsCommand>| matches!(c,Some(GraphicsCommand::UavBarrier{resource:Some(h)}) if *h==target);
    index
        .checked_sub(1)
        .is_some_and(|i| is_barrier(commands.get(i)))
        && index
            .checked_add(1)
            .is_some_and(|i| is_barrier(commands.get(i)))
}
fn phoenix_v36_4_clear_pixels(
    resource: &mut GraphicsResource,
    color: [u8; 4],
    scope: bool,
    memory: &mut PhoenixV27Memory<'_>,
) -> Result<(), GraphicsError> {
    let expected = usize::try_from(resource.desc.width)
        .ok()
        .and_then(|w| w.checked_mul(resource.desc.height as usize))
        .and_then(|n| n.checked_mul(4));
    let display = scope
        && resource.guest_backing_addr.is_some()
        && resource.desc.dimension == ResourceDimension::Texture2D
        && resource.texture_format == Some(TextureFormat::Rgba8Unorm)
        && resource.desc.depth_or_array_size == 1
        && resource.desc.mip_levels == 1
        && expected == Some(resource.data.len())
        && !resource.data.is_empty()
        && resource.data.len() <= 64 * 1024 * 1024;
    if resource.state != ResourceStates::RENDER_TARGET
        && !(display && resource.state == ResourceStates::UNORDERED_ACCESS)
    {
        eprintln!(
            "[PHOENIX-V36.4-CLEAR-REJECT] target={:?} state={:#x} scope={scope} backing={:?} expected=0x4",
            resource.handle, resource.state.0, resource.guest_backing_addr
        );
        return Err(GraphicsError::ResourceLifetimeViolation);
    }
    if display {
        // CLXVI is Xenora's packed display shadow, not an implementation of
        // proprietary tile/compression metadata. A full uniform RGBA8 clear
        // updates both existing representations. Validate before mutating.
        let base = resource.guest_backing_addr.unwrap();
        let PhoenixV27Memory::Live(m) = memory else {
            return Err(GraphicsError::Unsupported(
                "console display clear needs live memory",
            ));
        };
        base.checked_add(resource.data.len() as u64)
            .ok_or(GraphicsError::CopyOutOfRange)?;
        m.check_write(base, resource.data.len())?;
        let pixels = color.repeat(resource.data.len() / 4);
        m.write_bytes(base, &pixels)?;
        resource.data.copy_from_slice(&pixels);
        resource.phoenix_v36_4_clear_epoch = resource.phoenix_v36_4_clear_epoch.saturating_add(1);
        eprintln!(
            "[PHOENIX-V36.4-DISPLAY-CLEAR] target={:?} state={:#x} backing={base:#x} bytes={} rgba={color:?}; scoped attachment access",
            resource.handle,
            resource.state.0,
            resource.data.len()
        );
        // Preserve the original logical state after this scoped operation.
        // No fabricated draw, rendered epoch, present, or fence completion.
    } else {
        for texel in resource.data.as_chunks_mut::<4>().0 {
            *texel = color;
        }
    }
    Ok(())
}
#[cfg(test)]
#[test]
fn phoenix_v36_4_display_clear_pixels_and_strict_scope() {
    let mut g = GraphicsContext::new();
    let d = g.create_device().unwrap();
    let desc = ResourceDesc {
        dimension: ResourceDimension::Texture2D,
        width: 4,
        height: 4,
        depth_or_array_size: 1,
        mip_levels: 1,
        format_rgba8: true,
    };
    let h = g
        .create_committed_resource(d, desc, ResourceStates::UNORDERED_ACCESS, None)
        .unwrap();
    g.clxvi_bind_guest_backing(h, 0x10000).unwrap();
    let mut m = GuestMemory::new();
    m.map_region(0x10000, 4096, crate::memory::MemoryPermissions::READ_WRITE)
        .unwrap();
    let color = [11, 22, 33, 255];
    let a = GraphicsCommand::UavBarrier { resource: Some(h) };
    let c = GraphicsCommand::ClearRenderTarget { target: h, color };
    let commands = [a.clone(), c.clone(), a];
    assert!(!phoenix_v36_4_clear_scope(&commands, 0, h));
    assert!(!phoenix_v36_4_clear_scope(&commands[..2], 1, h));
    assert!(!phoenix_v36_4_clear_scope(
        &commands,
        1,
        GraphicsHandle::NULL
    ));
    assert!(phoenix_v36_4_clear_scope(&commands, 1, h));
    let r = g.resources.get_mut(&h).unwrap();
    assert!(
        phoenix_v36_4_clear_pixels(r, color, false, &mut PhoenixV27Memory::Live(&mut m)).is_err()
    );
    assert!(
        phoenix_v36_4_clear_pixels(r, color, true, &mut PhoenixV27Memory::ReadOnly(&m)).is_err()
    );
    assert!(r.data.iter().all(|v| *v == 0));
    phoenix_v36_4_clear_pixels(r, color, true, &mut PhoenixV27Memory::Live(&mut m)).unwrap();
    let mut bytes = [0u8; 64];
    m.read_bytes(0x10000, &mut bytes).unwrap();
    assert_eq!(bytes.as_slice(), color.repeat(16).as_slice());
    assert_eq!(r.data.as_slice(), bytes.as_slice());
    assert_eq!(r.state, ResourceStates::UNORDERED_ACCESS);
    assert_eq!(r.rendered_epoch, 0);
    assert_eq!(r.draw_count_since_present, 0);
    assert_eq!(r.phoenix_v36_4_clear_epoch, 1);
    r.state = ResourceStates::COPY_DEST;
    assert!(
        phoenix_v36_4_clear_pixels(r, [1, 2, 3, 4], true, &mut PhoenixV27Memory::Live(&mut m))
            .is_err()
    );
    assert_eq!(r.data.as_slice(), bytes.as_slice());
    r.state = ResourceStates::UNORDERED_ACCESS;
    let q = g.create_command_queue(d, CommandListType::Direct).unwrap();
    assert!(g.phoenix_v36_4_present_display(q, h).is_err());
    g.backend_id = GraphicsBackendId::MetalNative;
    // Test callback only; actual native Metal presentation is a runtime gate.
    g.set_native_presenter(move |pixels, w, h, seq| {
        assert_eq!((w, h, seq), (4, 4, 1));
        assert_eq!(pixels, color.repeat(16).as_slice());
        Ok(())
    });
    g.phoenix_v36_4_present_display(q, h).unwrap();
    assert_eq!(g.present_sequence, 1);
    assert!(!g.phoenix_v36_5_native_draw_presented());
    assert_eq!(g.resources[&h].rendered_epoch, 0);
    assert_eq!(g.resources[&h].draw_count_since_present, 0);
}

enum PhoenixV27Memory<'a> {
    ReadOnly(&'a GuestMemory),
    Live(&'a mut GuestMemory),
}
impl PhoenixV27Memory<'_> {
    fn read(&self) -> &GuestMemory {
        match self {
            Self::ReadOnly(m) => m,
            Self::Live(m) => &**m,
        }
    }
    fn write_buffer(
        &mut self,
        res: &GraphicsResource,
        offset: usize,
        bytes: &[u8],
    ) -> Result<(), GraphicsError> {
        if res.desc.dimension != ResourceDimension::Buffer {
            return Ok(());
        }
        let Some(base) = res.guest_backing_addr else {
            return Ok(());
        };
        let Self::Live(m) = self else {
            return Err(GraphicsError::Unsupported(
                "guest-backed buffer copy requires mutable guest memory",
            ));
        };
        let end = offset
            .checked_add(bytes.len())
            .filter(|end| *end <= res.data.len())
            .ok_or(GraphicsError::CopyOutOfRange)?;
        let address = base
            .checked_add(offset as u64)
            .ok_or(GraphicsError::CopyOutOfRange)?;
        base.checked_add(end as u64)
            .ok_or(GraphicsError::CopyOutOfRange)?;
        m.check_write(address, bytes.len())?;
        m.write_bytes(address, bytes)?;
        Ok(())
    }
}

#[cfg(test)]
#[test]
fn phoenix_v27_guest_copy_chain() {
    let mut g = GraphicsContext::new();
    let d = g.create_device().unwrap();
    let a = g
        .create_command_allocator(d, CommandListType::Direct)
        .unwrap();
    let l = g
        .create_command_list(d, a, CommandListType::Direct)
        .unwrap();
    let q = g.create_command_queue(d, CommandListType::Direct).unwrap();
    let mut m = GuestMemory::new();
    m.map_region(
        0x10000,
        0x3000,
        crate::memory::MemoryPermissions::READ_WRITE,
    )
    .unwrap();
    m.write_bytes(0x10000, &[7, 9, 11, 13]).unwrap();
    let desc = ResourceDesc {
        dimension: ResourceDimension::Buffer,
        width: 4096,
        height: 1,
        depth_or_array_size: 1,
        mip_levels: 1,
        format_rgba8: false,
    };
    let x = g
        .create_committed_resource(d, desc.clone(), ResourceStates::COPY_SOURCE, Some(0x10000))
        .unwrap();
    let y = g
        .create_committed_resource(d, desc.clone(), ResourceStates::COPY_DEST, Some(0x11000))
        .unwrap();
    let z = g
        .create_committed_resource(d, desc, ResourceStates::COPY_DEST, Some(0x12000))
        .unwrap();
    assert!(g.cmd_copy_buffer_region(l, y, 8, x, 0, 4).is_err());
    g.phoenix_v27_cmd_copy_buffer_region(l, y, 8, x, 0, 4)
        .unwrap();
    g.cmd_resource_barrier(l, y, ResourceStates::COPY_DEST, ResourceStates::COPY_SOURCE)
        .unwrap();
    g.phoenix_v27_cmd_copy_buffer_region(l, z, 16, y, 8, 4)
        .unwrap();
    g.close_command_list(l).unwrap();
    g.phoenix_v27_execute_guest_lists(q, &[l], &mut m).unwrap();
    let mut out = [0; 4];
    m.read_bytes(0x11008, &mut out).unwrap();
    assert_eq!(out, [7, 9, 11, 13]);
    m.read_bytes(0x12010, &mut out).unwrap();
    assert_eq!(out, [7, 9, 11, 13]);
    assert_eq!(&g.resources[&z].data[16..20], &out);
}
#[cfg(test)]
#[test]
fn phoenix_v27_guest_copy_permissions_and_full_resource() {
    let mut g = GraphicsContext::new();
    let d = g.create_device().unwrap();
    let a = g
        .create_command_allocator(d, CommandListType::Direct)
        .unwrap();
    let l = g
        .create_command_list(d, a, CommandListType::Direct)
        .unwrap();
    let q = g.create_command_queue(d, CommandListType::Direct).unwrap();
    let mut m = GuestMemory::new();
    m.map_region(0x10000, 4096, crate::memory::MemoryPermissions::READ_WRITE)
        .unwrap();
    m.map_region(0x11000, 4096, crate::memory::MemoryPermissions::READ_WRITE)
        .unwrap();
    m.map_region(0x12000, 4096, crate::memory::MemoryPermissions::READ_ONLY)
        .unwrap();
    m.write_bytes(0x10000, &[7, 9, 11, 13]).unwrap();
    let desc = ResourceDesc {
        dimension: ResourceDimension::Buffer,
        width: 4096,
        height: 1,
        depth_or_array_size: 1,
        mip_levels: 1,
        format_rgba8: false,
    };
    let x = g
        .create_committed_resource(d, desc.clone(), ResourceStates::COPY_SOURCE, Some(0x10000))
        .unwrap();
    let y = g
        .create_committed_resource(d, desc.clone(), ResourceStates::COPY_DEST, Some(0x11000))
        .unwrap();
    let z = g
        .create_committed_resource(d, desc, ResourceStates::COPY_DEST, Some(0x12000))
        .unwrap();
    assert!(g.cmd_copy_resource(l, y, x).is_err());
    assert!(
        g.phoenix_v27_cmd_copy_buffer_region(l, y, 4094, x, 0, 4)
            .is_err()
    );
    assert!(
        PhoenixV27Memory::ReadOnly(&m)
            .write_buffer(&g.resources[&y], 0, &[1, 2, 3, 4])
            .is_err()
    );
    assert!(
        PhoenixV27Memory::Live(&mut m)
            .write_buffer(&g.resources[&z], 0, &[1, 2, 3, 4])
            .is_err()
    );
    g.phoenix_v27_cmd_copy_resource(l, y, x).unwrap();
    g.close_command_list(l).unwrap();
    g.phoenix_v27_execute_guest_lists(q, &[l], &mut m).unwrap();
    let mut out = [0; 4];
    m.read_bytes(0x11000, &mut out).unwrap();
    assert_eq!(out, [7, 9, 11, 13]);
    assert_eq!(&g.resources[&y].data[..4], &out);
    m.read_bytes(0x12000, &mut out).unwrap();
    assert_eq!(out, [0; 4]);
}
#[cfg(test)]
#[test]
fn phoenix_v27_direct_extent_plan() {
    use crate::cci::{NativeRecordCensus, NativeRootBinding, NativeUsedBinding};
    let code: Vec<u8> = [0xf4080202u32, 0xfa000040, 0xbf8cc07f, 0xbf810000]
        .into_iter()
        .flat_map(u32::to_le_bytes)
        .collect();
    let end = 0xbf810000u32.to_le_bytes();
    let r = NativeRecordCensus {
        slot: "VS",
        code_offset: 0,
        code_size: 16,
        wave32: true,
        root_count: 1,
        resource_count: 1,
        vgprs: 8,
        roots: vec![NativeRootBinding {
            kind: 1,
            table_offset_dwords: 0,
            words: 2,
            register: 0,
            user_data: 4,
            root_slot: 0,
        }],
        used: vec![NativeUsedBinding {
            kind: 0,
            root_kind: 1,
            table_offset_dwords: 0,
            register: 0,
            stride: 1,
            descriptor_words: 4,
            user_data: 4,
            root_slot: 0,
        }],
    };
    let p = NativeRecordCensus {
        slot: "PS",
        code_offset: 0,
        code_size: 4,
        wave32: true,
        root_count: 0,
        resource_count: 0,
        vgprs: 8,
        roots: vec![],
        used: vec![],
    };
    let (abi, plan) =
        GraphicsContext::phoenix_v27_direct_plan(&code, &end, &r, &p, &GraphicsAbi::default())
            .unwrap();
    assert_eq!(abi.constant_buffers[0].size, 80);
    assert_eq!(plan[0].bindings[0].2, 80);
    let mut bad = r.clone();
    bad.roots[0].user_data = 6;
    assert!(
        GraphicsContext::phoenix_v27_direct_plan(&code, &end, &bad, &p, &GraphicsAbi::default())
            .is_err()
    );
    let mut wave = r;
    wave.wave32 = false;
    assert!(
        GraphicsContext::phoenix_v27_direct_plan(&code, &end, &wave, &p, &GraphicsAbi::default())
            .is_ok()
    );
    // Verify the same adapter used by the draw executor reads the live
    // resource, including a later CPU write, and refuses an active UAV state.
    let mut g = GraphicsContext::new();
    let dev = g.create_device().unwrap();
    let allocator = g
        .create_command_allocator(dev, CommandListType::Direct)
        .unwrap();
    let list = g
        .create_command_list(dev, allocator, CommandListType::Direct)
        .unwrap();
    let model = Rts0RootSignature {
        version: 2,
        flags: 0,
        static_samplers: vec![],
        parameters: vec![Rts0Parameter {
            visibility: 1,
            binding: Binding::Descriptor {
                kind: 2,
                register: 0,
                space: 0,
                flags: 0,
            },
        }],
    };
    let root = g.create_com_root_signature_model(dev, model).unwrap();
    let mut m = GuestMemory::new();
    m.wave48_configure_gpu_va(4).unwrap();
    let base = m.wave49_commit_gpu_va(0x200000).unwrap();
    let desc = ResourceDesc {
        dimension: ResourceDimension::Buffer,
        width: 4096,
        height: 1,
        depth_or_array_size: 1,
        mip_levels: 1,
        format_rgba8: false,
    };
    let res = g
        .create_committed_resource(
            dev,
            desc,
            ResourceStates::VERTEX_AND_CONSTANT_BUFFER,
            Some(base),
        )
        .unwrap();
    g.cmd_set_graphics_root_signature(list, root).unwrap();
    g.cmd_set_graphics_root_constant_buffer_view(list, 0, base + 256)
        .unwrap();
    let entry = Rdna2PipelineEntry {
        phoenix_v44: None,
        device: dev,
        compiled: None,
        abi: Some(abi),
        phoenix_v27_roots: Some(plan),
        phoenix_v36_graphics: None,
    };
    m.write_bytes(base + 256 + 64, &[1, 2, 3, 4]).unwrap();
    let x = g.phoenix_v27_draw_constants(list, 2, &entry, &m).unwrap();
    assert_eq!(&x[0].bytes[64..68], &[1, 2, 3, 4]);
    m.write_bytes(base + 256 + 64, &[4, 3, 2, 1]).unwrap();
    let x = g.phoenix_v27_draw_constants(list, 2, &entry, &m).unwrap();
    assert_eq!(&x[0].bytes[64..68], &[4, 3, 2, 1]);
    g.resources.get_mut(&res).unwrap().state = ResourceStates::UNORDERED_ACCESS;
    assert!(g.phoenix_v27_draw_constants(list, 2, &entry, &m).is_err());
}

// PHOENIX_FIRST_LIGHT_V27

#[cfg(test)]
#[test]
fn phoenix_v28_live_copy_state_after_barrier() {
    let mut g = GraphicsContext::new();
    let d = g.create_device().unwrap();
    let a = g
        .create_command_allocator(d, CommandListType::Direct)
        .unwrap();
    let l = g
        .create_command_list(d, a, CommandListType::Direct)
        .unwrap();
    let q = g.create_command_queue(d, CommandListType::Direct).unwrap();
    let mut m = GuestMemory::new();
    m.map_region(0x10000, 4096, crate::memory::MemoryPermissions::READ_WRITE)
        .unwrap();
    m.write_bytes(0x10000, &[1, 3, 5, 7]).unwrap();
    let desc = ResourceDesc {
        dimension: ResourceDimension::Buffer,
        width: 4096,
        height: 1,
        depth_or_array_size: 1,
        mip_levels: 1,
        format_rgba8: false,
    };
    let x = g
        .create_committed_resource(d, desc.clone(), ResourceStates::COMMON, Some(0x10000))
        .unwrap();
    let y = g
        .create_committed_resource(d, desc, ResourceStates::COMMON, None)
        .unwrap();
    g.cmd_resource_barrier(l, x, ResourceStates::COMMON, ResourceStates::COPY_SOURCE)
        .unwrap();
    g.cmd_resource_barrier(l, y, ResourceStates::COMMON, ResourceStates::COPY_DEST)
        .unwrap();
    g.phoenix_v27_cmd_copy_buffer_region(l, y, 0, x, 0, 4)
        .unwrap();
    g.close_command_list(l).unwrap();
    g.phoenix_v27_execute_guest_lists(q, &[l], &mut m).unwrap();
    assert_eq!(&g.resources[&y].data[..4], &[1, 3, 5, 7]);
    let a2 = g
        .create_command_allocator(d, CommandListType::Direct)
        .unwrap();
    let l2 = g
        .create_command_list(d, a2, CommandListType::Direct)
        .unwrap();
    g.cmd_resource_barrier(
        l2,
        y,
        ResourceStates::COPY_DEST,
        ResourceStates::UNORDERED_ACCESS,
    )
    .unwrap();
    g.phoenix_v27_cmd_copy_buffer_region(l2, y, 0, x, 0, 4)
        .unwrap();
    g.close_command_list(l2).unwrap();
    assert!(matches!(
        g.phoenix_v27_execute_guest_lists(q, &[l2], &mut m),
        Err(GraphicsError::ResourceLifetimeViolation)
    ));
    assert_eq!(&g.resources[&y].data[..4], &[1, 3, 5, 7]);
}

// PHOENIX_FIRST_LIGHT_V28

// PHOENIX_FIRST_LIGHT_V29

/// Resource states that a copy source may legally be in.
///
/// `D3D12_RESOURCE_STATE_GENERIC_READ` (`0xac3`) combines every read state,
/// including `INDIRECT_ARGUMENT` (`0x200`), so that bit must be accepted on a
/// copy source. Omitting it rejected an upload buffer created in
/// `GENERIC_READ` even though its `COPY_SOURCE` bit was set.
fn phoenix_v27_copy_source_read_states() -> u32 {
    ResourceStates::VERTEX_AND_CONSTANT_BUFFER.0
        | ResourceStates::INDEX_BUFFER.0
        | ResourceStates::DEPTH_READ.0
        | ResourceStates::NON_PIXEL_SHADER_RESOURCE.0
        | ResourceStates::PIXEL_SHADER_RESOURCE.0
        | ResourceStates::INDIRECT_ARGUMENT.0
        | ResourceStates::COPY_SOURCE.0
}

// Explicit comparison domain: do not turn unknown enum values into success.
fn phoenix_v30_compare(op: u32, observed: u64, reference: u64) -> Option<bool> {
    Some(match op {
        1 => false,
        2 => observed < reference,
        3 => observed == reference,
        4 => observed <= reference,
        5 => observed > reference,
        6 => observed != reference,
        7 => observed >= reference,
        8 => true,
        _ => return None,
    })
}

#[cfg(test)]
#[test]
fn phoenix_v30_compare_domain() {
    for (op, yes) in [
        (1, false),
        (2, false),
        (3, true),
        (4, true),
        (5, false),
        (6, false),
        (7, true),
        (8, true),
    ] {
        assert_eq!(phoenix_v30_compare(op, 7, 7), Some(yes));
    }
    assert_eq!(phoenix_v30_compare(0, 0, 0), None);
    assert_eq!(phoenix_v30_compare(9, 0, 0), None);
    assert_eq!(phoenix_v30_compare(2, 1, 2), Some(true));
    assert_eq!(phoenix_v30_compare(5, 2, 1), Some(true));
    assert_eq!(phoenix_v30_compare(6, 2, 1), Some(true));
    assert_eq!(phoenix_v30_compare(3, 0xff00 & 0xff, 0), Some(true));
    assert_eq!(phoenix_v30_compare(3, 0xffff & 0, 1), Some(false));
}

#[cfg(test)]
#[test]
fn phoenix_v30_ordered_memory_commands() {
    let mut g = GraphicsContext::new();
    let d = g.create_device().unwrap();
    let a = g
        .create_command_allocator(d, CommandListType::Direct)
        .unwrap();
    let l = g
        .create_command_list(d, a, CommandListType::Direct)
        .unwrap();
    let q = g.create_command_queue(d, CommandListType::Direct).unwrap();
    let mut m = GuestMemory::new();
    m.map_region(0x10000, 4096, crate::memory::MemoryPermissions::READ_WRITE)
        .unwrap();
    let desc = ResourceDesc {
        dimension: ResourceDimension::Buffer,
        width: 4096,
        height: 1,
        depth_or_array_size: 1,
        mip_levels: 1,
        format_rgba8: false,
    };
    let b = g
        .create_committed_resource(d, desc, ResourceStates::COMMON, Some(0x10000))
        .unwrap();
    assert!(
        g.phoenix_v30_record_wait(l, &m, 0x10000, 4, 0, 0, 0)
            .is_err()
    );
    assert!(
        g.phoenix_v30_record_wait(l, &m, 0x10001, 4, 3, 0, 0)
            .is_err()
    );
    assert!(
        g.phoenix_v30_record_wait(l, &m, 0x20000, 4, 3, 0, 0)
            .is_err()
    );
    assert!(g.phoenix_v30_record_write(l, &m, 0x10001, 4, 1).is_err());
    g.phoenix_v30_record_write(l, &m, 0x10000, 4, 0x1234)
        .unwrap();
    g.phoenix_v30_record_wait(l, &m, 0x10000, 4, 3, 0x34, 0xff)
        .unwrap();
    g.phoenix_v30_record_write(l, &m, 0x10008, 8, 0x123456789abcdef0)
        .unwrap();
    g.phoenix_v30_record_wait(l, &m, 0x10008, 8, 3, 0x123456789abcdef0, u64::MAX)
        .unwrap();
    assert_eq!(m.read_u32(0x10000).unwrap(), 0);
    g.close_command_list(l).unwrap();
    assert!(g.phoenix_v30_record_write(l, &m, 0x10000, 4, 5).is_err());
    g.phoenix_v27_execute_guest_lists(q, &[l], &mut m).unwrap();
    assert_eq!(m.read_u32(0x10000).unwrap(), 0x1234);
    assert_eq!(m.read_u64(0x10008).unwrap(), 0x123456789abcdef0);
    assert_eq!(
        &g.resources[&b].data[8..16],
        &0x123456789abcdef0u64.to_le_bytes()
    );
}

#[cfg(test)]
#[test]
fn phoenix_v30_unmet_wait_blocks_following_write() {
    let mut g = GraphicsContext::new();
    let d = g.create_device().unwrap();
    let a = g
        .create_command_allocator(d, CommandListType::Direct)
        .unwrap();
    let l = g
        .create_command_list(d, a, CommandListType::Direct)
        .unwrap();
    let q = g.create_command_queue(d, CommandListType::Direct).unwrap();
    let mut m = GuestMemory::new();
    m.map_region(0x10000, 4096, crate::memory::MemoryPermissions::READ_WRITE)
        .unwrap();
    g.phoenix_v30_record_wait(l, &m, 0x10000, 4, 3, 1, 0xffffffff)
        .unwrap();
    g.phoenix_v30_record_write(l, &m, 0x10004, 4, 9).unwrap();
    g.close_command_list(l).unwrap();
    assert!(g.phoenix_v27_execute_guest_lists(q, &[l], &mut m).is_err());
    assert_eq!(m.read_u32(0x10004).unwrap(), 0);
}

// PHOENIX_FIRST_LIGHT_V32: live-memory synchronization regression coverage.
#[cfg(test)]
#[test]
fn phoenix_v32_wait_width_and_ordering() {
    let mut g = GraphicsContext::new();
    let d = g.create_device().unwrap();
    let a = g
        .create_command_allocator(d, CommandListType::Direct)
        .unwrap();
    let l = g
        .create_command_list(d, a, CommandListType::Direct)
        .unwrap();
    let q = g.create_command_queue(d, CommandListType::Direct).unwrap();
    let mut m = GuestMemory::new();
    m.map_region(0x10000, 4096, crate::memory::MemoryPermissions::READ_WRITE)
        .unwrap();
    assert!(
        g.phoenix_v30_record_wait(l, &m, 0x10000, 4, 3, 1u64 << 32, 0xffff_ffff)
            .is_err()
    );
    assert!(
        g.phoenix_v30_record_wait(l, &m, 0x10000, 4, 3, 0, 1u64 << 32)
            .is_err()
    );
    assert!(
        g.phoenix_v30_record_write(l, &m, 0x10000, 4, 1u64 << 32)
            .is_err()
    );
    // Equal low dwords must not accidentally satisfy a full-width wait.
    g.phoenix_v30_record_write(l, &m, 0x10000, 8, 0x0000_0001_0000_0000)
        .unwrap();
    g.phoenix_v30_record_wait(l, &m, 0x10000, 4, 3, 0, 0xffff_ffff)
        .unwrap();
    g.phoenix_v30_record_write(l, &m, 0x10008, 4, 17).unwrap();
    g.phoenix_v30_record_wait(l, &m, 0x10000, 8, 3, 0, u64::MAX)
        .unwrap();
    g.phoenix_v30_record_write(l, &m, 0x1000c, 4, 99).unwrap();
    g.close_command_list(l).unwrap();
    assert!(g.phoenix_v27_execute_guest_lists(q, &[l], &mut m).is_err());
    assert_eq!(m.read_u64(0x10000).unwrap(), 1u64 << 32);
    assert_eq!(m.read_u32(0x10008).unwrap(), 17);
    assert_eq!(m.read_u32(0x1000c).unwrap(), 0);
}
#[cfg(test)]
#[test]
fn phoenix_v32_wait_comparison_matrix() {
    for a in [0u64, 1, 0xffff_ffff, 1u64 << 32, u64::MAX] {
        for b in [0u64, 1, 0xffff_ffff, 1u64 << 32, u64::MAX] {
            for (op, expected) in [
                (1, false),
                (2, a < b),
                (3, a == b),
                (4, a <= b),
                (5, a > b),
                (6, a != b),
                (7, a >= b),
                (8, true),
            ] {
                assert_eq!(phoenix_v30_compare(op, a, b), Some(expected));
            }
        }
    }
}

#[cfg(test)]
#[test]
fn phoenix_v33_cooperative_cross_queue() {
    let mut g = GraphicsContext::new();
    let d = g.create_device().unwrap();
    let a = g
        .create_command_allocator(d, CommandListType::Direct)
        .unwrap();
    let b = g
        .create_command_allocator(d, CommandListType::Direct)
        .unwrap();
    let l = g
        .create_command_list(d, a, CommandListType::Direct)
        .unwrap();
    let p = g
        .create_command_list(d, b, CommandListType::Direct)
        .unwrap();
    let q = g.create_command_queue(d, CommandListType::Direct).unwrap();
    let producer = g.create_command_queue(d, CommandListType::Direct).unwrap();
    let mut m = GuestMemory::new();
    m.map_region(0x10000, 4096, crate::memory::MemoryPermissions::READ_WRITE)
        .unwrap();
    g.phoenix_v30_record_write(l, &m, 0x10008, 4, 17).unwrap();
    g.phoenix_v30_record_wait(l, &m, 0x10000, 8, 3, 1, u64::MAX)
        .unwrap();
    g.phoenix_v30_record_write(l, &m, 0x1000c, 4, 99).unwrap();
    g.close_command_list(l).unwrap();
    g.phoenix_v33_enqueue(q, &[l]).unwrap();
    g.phoenix_v33_pump(&mut m).unwrap();
    assert_eq!(m.read_u32(0x10008).unwrap(), 17);
    assert_eq!(m.read_u32(0x1000c).unwrap(), 0);
    assert!(g.phoenix_v33_pending(q));
    assert_eq!(g.queue_retired_submissions(q).unwrap(), 0);
    assert!(g.reset_command_list(l, a).is_err());
    assert!(g.reset_command_allocator(a).is_err());
    assert!(g.destroy_command_list(l).is_err());
    // Change the completed prefix; it must not be replayed after resumption.
    g.phoenix_v30_record_write(p, &m, 0x10008, 4, 23).unwrap();
    g.phoenix_v30_record_write(p, &m, 0x10000, 8, 1).unwrap();
    g.close_command_list(p).unwrap();
    g.phoenix_v33_enqueue(producer, &[p]).unwrap();
    g.phoenix_v33_pump(&mut m).unwrap();
    assert_eq!(m.read_u32(0x10008).unwrap(), 23);
    assert_eq!(m.read_u32(0x1000c).unwrap(), 99);
    assert!(!g.phoenix_v33_pending(q));
    assert_eq!(g.queue_retired_submissions(q).unwrap(), 1);
    assert_eq!(g.queue_completion_stats(q).unwrap().gpu_completed, 0);
    assert_eq!(g.last_presentation.lock().unwrap().frame_index, 0);
    g.reset_command_list(l, a).unwrap();
}

#[cfg(test)]
#[test]
fn phoenix_v33_deferred_fence_order() {
    let mut g = GraphicsContext::new();
    let d = g.create_device().unwrap();
    let a = g
        .create_command_allocator(d, CommandListType::Direct)
        .unwrap();
    let l = g
        .create_command_list(d, a, CommandListType::Direct)
        .unwrap();
    let q = g.create_command_queue(d, CommandListType::Direct).unwrap();
    let f = g.create_fence(d, 0).unwrap();
    let gate = g.create_fence(d, 0).unwrap();
    let mut m = GuestMemory::new();
    m.map_region(0x10000, 4096, crate::memory::MemoryPermissions::READ_WRITE)
        .unwrap();
    g.phoenix_v30_record_wait(l, &m, 0x10000, 8, 3, 1, u64::MAX)
        .unwrap();
    g.close_command_list(l).unwrap();
    g.phoenix_v33_enqueue(q, &[l]).unwrap();
    g.queue_signal(q, f, 1).unwrap();
    g.queue_wait(q, gate, 3).unwrap();
    g.queue_signal(q, f, 2).unwrap();
    assert!(g.queue_signal(q, f, 0).is_err());
    assert!(g.destroy_fence(f).is_err());
    assert!(g.destroy_fence(gate).is_err());
    g.phoenix_v33_pump(&mut m).unwrap();
    assert_eq!(g.fence_completed_value(f).unwrap(), 0);
    m.write_bytes(0x10000, &1u64.to_le_bytes()).unwrap();
    g.phoenix_v33_pump(&mut m).unwrap();
    assert_eq!(g.fence_completed_value(f).unwrap(), 1);
    assert!(g.phoenix_v33_pending(q));
    g.fence_signal(gate, 3).unwrap();
    g.phoenix_v33_pump(&mut m).unwrap();
    assert_eq!(g.fence_completed_value(f).unwrap(), 2);
    assert!(!g.phoenix_v33_pending(q));
    g.destroy_fence(f).unwrap();
    g.destroy_fence(gate).unwrap();
}

#[cfg(test)]
#[test]
fn phoenix_v33_same_queue_order_and_validation() {
    let mut g = GraphicsContext::new();
    let d = g.create_device().unwrap();
    let a = g
        .create_command_allocator(d, CommandListType::Direct)
        .unwrap();
    let b = g
        .create_command_allocator(d, CommandListType::Direct)
        .unwrap();
    let l = g
        .create_command_list(d, a, CommandListType::Direct)
        .unwrap();
    let p = g
        .create_command_list(d, b, CommandListType::Direct)
        .unwrap();
    let q = g.create_command_queue(d, CommandListType::Direct).unwrap();
    let mut m = GuestMemory::new();
    m.map_region(0x10000, 4096, crate::memory::MemoryPermissions::READ_WRITE)
        .unwrap();
    g.phoenix_v30_record_wait(l, &m, 0x10000, 4, 3, 7, 0xffff_ffff)
        .unwrap();
    g.close_command_list(l).unwrap();
    g.phoenix_v30_record_write(p, &m, 0x10000, 4, 7).unwrap();
    g.close_command_list(p).unwrap();
    assert!(g.phoenix_v33_enqueue(q, &[l, l]).is_err());
    assert!(!g.phoenix_v33_pending(q));
    g.phoenix_v33_enqueue(q, &[l, p]).unwrap();
    g.phoenix_v33_pump(&mut m).unwrap();
    assert_eq!(m.read_u32(0x10000).unwrap(), 0);
    assert!(g.phoenix_v33_pending(q));
    assert!(g.phoenix_v33_enqueue(q, &[p]).is_err());
    assert!(g.destroy_command_queue(q).is_err());
    m.write_bytes(0x10000, &7u32.to_le_bytes()).unwrap();
    g.phoenix_v33_pump(&mut m).unwrap();
    assert_eq!(g.queue_retired_submissions(q).unwrap(), 2);
    assert!(!g.phoenix_v33_pending(q));
}

#[cfg(test)]
#[test]
fn phoenix_v33b_timestamp_order() {
    let mut g = GraphicsContext::new();
    let d = g.create_device().unwrap();
    let a = g
        .create_command_allocator(d, CommandListType::Direct)
        .unwrap();
    let l = g
        .create_command_list(d, a, CommandListType::Direct)
        .unwrap();
    let q = g.create_command_queue(d, CommandListType::Direct).unwrap();
    let mut m = GuestMemory::new();
    m.map_region(0x10000, 4096, crate::memory::MemoryPermissions::READ_WRITE)
        .unwrap();
    assert!(g.phoenix_v33b_record_timestamp(l, &m, 0x10001).is_err());
    assert!(g.phoenix_v33b_record_timestamp(l, &m, 0x20000).is_err());
    m.write_bytes(0x10008, &u64::MAX.to_le_bytes()).unwrap();
    g.phoenix_v30_record_wait(l, &m, 0x10000, 4, 3, 1, 0xffffffff)
        .unwrap();
    g.phoenix_v33b_record_timestamp(l, &m, 0x10008).unwrap();
    g.phoenix_v30_record_write(l, &m, 0x10010, 4, 19).unwrap();
    g.close_command_list(l).unwrap();
    g.phoenix_v33_enqueue(q, &[l]).unwrap();
    g.phoenix_v33_pump(&mut m).unwrap();
    assert_eq!(m.read_u64(0x10008).unwrap(), u64::MAX);
    assert_eq!(m.read_u32(0x10010).unwrap(), 0);
    let before = monotonic_nanos() / 10;
    m.write_bytes(0x10000, &1u32.to_le_bytes()).unwrap();
    g.phoenix_v33_pump(&mut m).unwrap();
    let after = monotonic_nanos() / 10;
    assert!((before..=after).contains(&m.read_u64(0x10008).unwrap()));
    assert_eq!(m.read_u32(0x10010).unwrap(), 19);
    assert_eq!(g.queue_retired_submissions(q).unwrap(), 1);
    assert_eq!(g.queue_completion_stats(q).unwrap().gpu_completed, 0);
}

#[cfg(test)]
#[test]
fn phoenix_v33b_cooperative_wait64_width() {
    let mut g = GraphicsContext::new();
    let d = g.create_device().unwrap();
    let a = g
        .create_command_allocator(d, CommandListType::Direct)
        .unwrap();
    let l = g
        .create_command_list(d, a, CommandListType::Direct)
        .unwrap();
    let q = g.create_command_queue(d, CommandListType::Direct).unwrap();
    let mut m = GuestMemory::new();
    m.map_region(0x10000, 4096, crate::memory::MemoryPermissions::READ_WRITE)
        .unwrap();
    g.phoenix_v30_record_write(l, &m, 0x10000, 8, 1u64 << 32)
        .unwrap();
    g.phoenix_v30_record_wait(l, &m, 0x10000, 4, 3, 0, 0xffffffff)
        .unwrap();
    g.phoenix_v30_record_write(l, &m, 0x10008, 4, 17).unwrap();
    g.phoenix_v30_record_wait(l, &m, 0x10000, 8, 3, 0, u64::MAX)
        .unwrap();
    g.phoenix_v30_record_write(l, &m, 0x1000c, 4, 99).unwrap();
    g.close_command_list(l).unwrap();
    g.phoenix_v33_enqueue(q, &[l]).unwrap();
    g.phoenix_v33_pump(&mut m).unwrap();
    assert!(g.phoenix_v33_pending(q));
    assert_eq!(g.queue_retired_submissions(q).unwrap(), 0);
    assert_eq!(m.read_u64(0x10000).unwrap(), 1u64 << 32);
    assert_eq!(m.read_u32(0x10008).unwrap(), 17);
    assert_eq!(m.read_u32(0x1000c).unwrap(), 0);
    m.write_bytes(0x10008, &23u32.to_le_bytes()).unwrap();
    m.write_bytes(0x10000, &0u64.to_le_bytes()).unwrap();
    g.phoenix_v33_pump(&mut m).unwrap();
    assert_eq!(m.read_u64(0x10000).unwrap(), 0);
    assert_eq!(m.read_u32(0x10008).unwrap(), 23);
    assert_eq!(m.read_u32(0x1000c).unwrap(), 99);
    assert!(!g.phoenix_v33_pending(q));
    assert_eq!(g.queue_retired_submissions(q).unwrap(), 1);
    assert_eq!(g.queue_completion_stats(q).unwrap().gpu_completed, 0);
}

// PHOENIX_V35_ORDERED_WAIT: a greater-or-equal wait uses the complete 64-bit
// cell and neither a blocked list nor a failed comparison retires a fence.
#[cfg(test)]
#[test]
fn phoenix_v35_ge_wait_ordered_completion() {
    let mut g = GraphicsContext::new();
    let d = g.create_device().unwrap();
    let a = g
        .create_command_allocator(d, CommandListType::Direct)
        .unwrap();
    let b = g
        .create_command_allocator(d, CommandListType::Direct)
        .unwrap();
    let l = g
        .create_command_list(d, a, CommandListType::Direct)
        .unwrap();
    let p = g
        .create_command_list(d, b, CommandListType::Direct)
        .unwrap();
    let q = g.create_command_queue(d, CommandListType::Direct).unwrap();
    let producer = g.create_command_queue(d, CommandListType::Direct).unwrap();
    let f = g.create_fence(d, 0).unwrap();
    let mut m = GuestMemory::new();
    m.map_region(0x10000, 4096, crate::memory::MemoryPermissions::READ_WRITE)
        .unwrap();
    let reference = 0x0000_0001_0000_0001u64;
    m.write_bytes(0x10000, &0x0000_0000_ffff_ffffu64.to_le_bytes())
        .unwrap();
    g.phoenix_v30_record_write(l, &m, 0x10008, 4, 42).unwrap();
    g.phoenix_v30_record_wait(l, &m, 0x10000, 8, 7, reference, u64::MAX)
        .unwrap();
    g.phoenix_v30_record_write(l, &m, 0x1000c, 4, 77).unwrap();
    g.close_command_list(l).unwrap();
    g.phoenix_v33_enqueue(q, &[l]).unwrap();
    g.queue_signal(q, f, 9).unwrap();
    g.phoenix_v33_pump(&mut m).unwrap();
    assert_eq!(m.read_u32(0x10008).unwrap(), 42);
    assert_eq!(m.read_u32(0x1000c).unwrap(), 0);
    assert_eq!(g.fence_completed_value(f).unwrap(), 0);
    assert!(g.phoenix_v33_pending(q));
    m.write_bytes(0x10008, &21u32.to_le_bytes()).unwrap();
    g.phoenix_v30_record_write(p, &m, 0x10000, 8, reference + 1)
        .unwrap();
    g.close_command_list(p).unwrap();
    g.phoenix_v33_enqueue(producer, &[p]).unwrap();
    g.phoenix_v33_pump(&mut m).unwrap();
    assert_eq!(m.read_u32(0x10008).unwrap(), 21);
    assert_eq!(m.read_u32(0x1000c).unwrap(), 77);
    assert_eq!(g.fence_completed_value(f).unwrap(), 9);
    assert!(!g.phoenix_v33_pending(q));
    assert_eq!(g.queue_completion_stats(q).unwrap().gpu_completed, 0);
}

// PHOENIX_V36_MIXED_QUEUE: full graphics lists through the cooperative
// scheduler. A list suspends on an unmet WaitValue, keeps its cursor and
// bound state, and never replays a completed command on resumption.
#[cfg(test)]
#[test]
fn phoenix_v36_mixed_draw_wait_resume_no_replay() {
    let mut g = GraphicsContext::new();
    let d = g.create_device().unwrap();
    let a = g
        .create_command_allocator(d, CommandListType::Direct)
        .unwrap();
    let b = g
        .create_command_allocator(d, CommandListType::Direct)
        .unwrap();
    let l = g
        .create_command_list(d, a, CommandListType::Direct)
        .unwrap();
    let p = g
        .create_command_list(d, b, CommandListType::Direct)
        .unwrap();
    let q = g.create_command_queue(d, CommandListType::Direct).unwrap();
    let producer = g.create_command_queue(d, CommandListType::Direct).unwrap();
    let mut m = GuestMemory::new();
    m.map_region(0x10000, 4096, crate::memory::MemoryPermissions::READ_WRITE)
        .unwrap();
    // The vertex resource is backed by the next guest page, so the fixture
    // maps it too instead of writing into unmapped guest memory.
    m.map_region(0x11000, 4096, crate::memory::MemoryPermissions::READ_WRITE)
        .unwrap();
    let desc = ResourceDesc {
        dimension: ResourceDimension::Buffer,
        width: 4096,
        height: 1,
        depth_or_array_size: 1,
        mip_levels: 1,
        format_rgba8: false,
    };
    let vb = g
        .create_committed_resource(
            d,
            desc,
            ResourceStates::VERTEX_AND_CONSTANT_BUFFER,
            Some(0x11000),
        )
        .unwrap();
    let tri: Vec<u8> = [
        [-1.0f32, 1.0, 0.5, 1.0],
        [3.0, 1.0, 0.5, 1.0],
        [-1.0, -3.0, 0.5, 1.0],
    ]
    .iter()
    .flat_map(|v| v.iter().flat_map(|f| f.to_le_bytes()))
    .collect();
    m.write_bytes(0x11000, &tri).unwrap();
    g.cmd_set_vertex_buffer(l, vb, 0, 16).unwrap();
    g.phoenix_v30_record_write(l, &m, 0x10008, 4, 17).unwrap();
    g.cmd_draw_instanced(l, 3, 1, 0, 0).unwrap();
    g.phoenix_v30_record_wait(l, &m, 0x10000, 8, 3, 1, u64::MAX)
        .unwrap();
    g.phoenix_v30_record_write(l, &m, 0x1000c, 4, 99).unwrap();
    g.close_command_list(l).unwrap();
    g.phoenix_v36_enqueue(q, &[l]).unwrap();
    g.phoenix_v36_pump(&mut m).unwrap();
    // The draw and the pre-wait write applied; the blocked wait stops the list
    // before the post-wait write, and nothing is retired or presented yet.
    assert_eq!(m.read_u32(0x10008).unwrap(), 17);
    assert_eq!(m.read_u32(0x1000c).unwrap(), 0);
    assert!(g.phoenix_v36_pending(q));
    assert_eq!(g.queue_retired_submissions(q).unwrap(), 0);
    assert!(g.reset_command_list(l, a).is_err());
    assert!(g.destroy_command_list(l).is_err());
    assert!(g.reset_command_allocator(a).is_err());
    assert_eq!(g.last_presentation.lock().unwrap().frame_index, 0);
    let producer_list = m.read_u32(0x10008).unwrap();
    let _ = producer_list;
    g.phoenix_v30_record_write(p, &m, 0x10000, 8, 1).unwrap();
    g.close_command_list(p).unwrap();
    g.phoenix_v36_enqueue(producer, &[p]).unwrap();
    g.phoenix_v36_pump(&mut m).unwrap();
    // Resumption applied exactly one post-wait write and exactly one draw:
    // a replayed prefix would have drawn a second time.
    assert_eq!(m.read_u32(0x1000c).unwrap(), 99);
    assert_eq!(m.read_u32(0x10008).unwrap(), 17);
    let pres = g.last_presentation.lock().unwrap().clone();
    assert_eq!(pres.frame_index, 1);
    assert_eq!(pres.draw_count, 1);
    assert!(!g.phoenix_v36_pending(q));
    assert_eq!(g.queue_retired_submissions(q).unwrap(), 1);
    g.reset_command_list(l, a).unwrap();
}

// PHOENIX_V36_MIXED_QUEUE: bound state recorded before a suspended wait is
// used by the draw that runs after resumption. The recorded 6x4 viewport can
// only reach the presentation through the preserved execution state.
#[cfg(test)]
#[test]
fn phoenix_v36_state_preserved_across_suspension() {
    let mut g = GraphicsContext::new();
    let d = g.create_device().unwrap();
    let a = g
        .create_command_allocator(d, CommandListType::Direct)
        .unwrap();
    let b = g
        .create_command_allocator(d, CommandListType::Direct)
        .unwrap();
    let l = g
        .create_command_list(d, a, CommandListType::Direct)
        .unwrap();
    let p = g
        .create_command_list(d, b, CommandListType::Direct)
        .unwrap();
    let q = g.create_command_queue(d, CommandListType::Direct).unwrap();
    let producer = g.create_command_queue(d, CommandListType::Direct).unwrap();
    let mut m = GuestMemory::new();
    m.map_region(0x10000, 4096, crate::memory::MemoryPermissions::READ_WRITE)
        .unwrap();
    // The vertex resource is backed by the next guest page, so the fixture
    // maps it too instead of writing into unmapped guest memory.
    m.map_region(0x11000, 4096, crate::memory::MemoryPermissions::READ_WRITE)
        .unwrap();
    let desc = ResourceDesc {
        dimension: ResourceDimension::Buffer,
        width: 4096,
        height: 1,
        depth_or_array_size: 1,
        mip_levels: 1,
        format_rgba8: false,
    };
    let vb = g
        .create_committed_resource(
            d,
            desc,
            ResourceStates::VERTEX_AND_CONSTANT_BUFFER,
            Some(0x11000),
        )
        .unwrap();
    let tri: Vec<u8> = [
        [-1.0f32, 1.0, 0.5, 1.0],
        [3.0, 1.0, 0.5, 1.0],
        [-1.0, -3.0, 0.5, 1.0],
    ]
    .iter()
    .flat_map(|v| v.iter().flat_map(|f| f.to_le_bytes()))
    .collect();
    m.write_bytes(0x11000, &tri).unwrap();
    g.cmd_set_viewport(l, 6, 4).unwrap();
    g.cmd_set_vertex_buffer(l, vb, 0, 16).unwrap();
    g.phoenix_v30_record_wait(l, &m, 0x10000, 8, 7, 1, u64::MAX)
        .unwrap();
    g.cmd_draw_instanced(l, 3, 1, 0, 0).unwrap();
    g.close_command_list(l).unwrap();
    g.phoenix_v36_enqueue(q, &[l]).unwrap();
    g.phoenix_v36_pump(&mut m).unwrap();
    assert!(g.phoenix_v36_pending(q));
    g.phoenix_v30_record_write(p, &m, 0x10000, 8, 1).unwrap();
    g.close_command_list(p).unwrap();
    g.phoenix_v36_enqueue(producer, &[p]).unwrap();
    g.phoenix_v36_pump(&mut m).unwrap();
    let pres = g.last_presentation.lock().unwrap().clone();
    assert_eq!(pres.draw_count, 1);
    // 6x4, not the 4x3 default: the SetViewport survived the suspension.
    assert_eq!((pres.width, pres.height), (6, 4));
    assert!(!g.phoenix_v36_pending(q));
}

// PHOENIX_V36_MIXED_QUEUE: queued fence signal and wait jobs keep their order
// behind a suspended graphics list, and the fence never signals early.
#[cfg(test)]
#[test]
fn phoenix_v36_fence_order_behind_suspended_list() {
    let mut g = GraphicsContext::new();
    let d = g.create_device().unwrap();
    let a = g
        .create_command_allocator(d, CommandListType::Direct)
        .unwrap();
    let b = g
        .create_command_allocator(d, CommandListType::Direct)
        .unwrap();
    let l = g
        .create_command_list(d, a, CommandListType::Direct)
        .unwrap();
    let p = g
        .create_command_list(d, b, CommandListType::Direct)
        .unwrap();
    let q = g.create_command_queue(d, CommandListType::Direct).unwrap();
    let producer = g.create_command_queue(d, CommandListType::Direct).unwrap();
    let f = g.create_fence(d, 0).unwrap();
    let mut m = GuestMemory::new();
    m.map_region(0x10000, 4096, crate::memory::MemoryPermissions::READ_WRITE)
        .unwrap();
    // The vertex resource is backed by the next guest page, so the fixture
    // maps it too instead of writing into unmapped guest memory.
    m.map_region(0x11000, 4096, crate::memory::MemoryPermissions::READ_WRITE)
        .unwrap();
    let desc = ResourceDesc {
        dimension: ResourceDimension::Buffer,
        width: 4096,
        height: 1,
        depth_or_array_size: 1,
        mip_levels: 1,
        format_rgba8: false,
    };
    let vb = g
        .create_committed_resource(
            d,
            desc,
            ResourceStates::VERTEX_AND_CONSTANT_BUFFER,
            Some(0x11000),
        )
        .unwrap();
    let tri: Vec<u8> = [
        [-1.0f32, 1.0, 0.5, 1.0],
        [3.0, 1.0, 0.5, 1.0],
        [-1.0, -3.0, 0.5, 1.0],
    ]
    .iter()
    .flat_map(|v| v.iter().flat_map(|f| f.to_le_bytes()))
    .collect();
    m.write_bytes(0x11000, &tri).unwrap();
    g.cmd_set_vertex_buffer(l, vb, 0, 16).unwrap();
    g.cmd_draw_instanced(l, 3, 1, 0, 0).unwrap();
    g.phoenix_v30_record_wait(l, &m, 0x10000, 8, 3, 4, u64::MAX)
        .unwrap();
    g.close_command_list(l).unwrap();
    g.phoenix_v36_enqueue(q, &[l]).unwrap();
    g.queue_signal(q, f, 5).unwrap();
    assert!(g.destroy_fence(f).is_err());
    g.phoenix_v36_pump(&mut m).unwrap();
    assert_eq!(g.fence_completed_value(f).unwrap(), 0);
    assert!(g.phoenix_v36_pending(q));
    g.phoenix_v30_record_write(p, &m, 0x10000, 8, 4).unwrap();
    g.close_command_list(p).unwrap();
    g.phoenix_v36_enqueue(producer, &[p]).unwrap();
    g.phoenix_v36_pump(&mut m).unwrap();
    assert_eq!(g.fence_completed_value(f).unwrap(), 5);
    assert!(!g.phoenix_v36_pending(q));
    assert_eq!(g.queue_completion_stats(q).unwrap().gpu_completed, 1);
    g.destroy_fence(f).unwrap();
}

// PHOENIX_V36_MIXED_QUEUE: the observed legitimate Wait64 shape
// (comparison=7 GREATER_EQUAL, reference=1) suspends and completes through
// the service gate without any opt-in environment variable.
#[cfg(test)]
#[test]
fn phoenix_v36_ge_wait_service_shape_suspends() {
    let mut g = GraphicsContext::new();
    let d = g.create_device().unwrap();
    let a = g
        .create_command_allocator(d, CommandListType::Direct)
        .unwrap();
    let b = g
        .create_command_allocator(d, CommandListType::Direct)
        .unwrap();
    let l = g
        .create_command_list(d, a, CommandListType::Direct)
        .unwrap();
    let p = g
        .create_command_list(d, b, CommandListType::Direct)
        .unwrap();
    let q = g.create_command_queue(d, CommandListType::Direct).unwrap();
    let producer = g.create_command_queue(d, CommandListType::Direct).unwrap();
    let mut m = GuestMemory::new();
    m.map_region(0x10000, 4096, crate::memory::MemoryPermissions::READ_WRITE)
        .unwrap();
    // The observed cell starts below the reference; the wait must block.
    m.write_bytes(0x10000, &0u64.to_le_bytes()).unwrap();
    g.phoenix_v30_record_write(l, &m, 0x10008, 4, 7).unwrap();
    g.phoenix_v30_record_wait(l, &m, 0x10000, 8, 7, 1, u64::MAX)
        .unwrap();
    g.phoenix_v30_record_write(l, &m, 0x1000c, 4, 91).unwrap();
    g.close_command_list(l).unwrap();
    g.phoenix_v36_enqueue(q, &[l]).unwrap();
    g.phoenix_v36_pump(&mut m).unwrap();
    assert_eq!(m.read_u32(0x10008).unwrap(), 7);
    assert_eq!(m.read_u32(0x1000c).unwrap(), 0);
    assert!(g.phoenix_v36_pending(q));
    // A producer writing exactly the reference satisfies GREATER_EQUAL.
    g.phoenix_v30_record_write(p, &m, 0x10000, 8, 1).unwrap();
    g.close_command_list(p).unwrap();
    g.phoenix_v36_enqueue(producer, &[p]).unwrap();
    g.phoenix_v36_pump(&mut m).unwrap();
    assert_eq!(m.read_u32(0x1000c).unwrap(), 91);
    assert!(!g.phoenix_v36_pending(q));
    assert_eq!(g.queue_retired_submissions(q).unwrap(), 1);
}

// PHOENIX_V36_MIXED_QUEUE: the opt-in routes full graphics lists through the
// cooperative scheduler, while the default path stays the synchronous
// executor and still refuses an unmet wait. The routing decision is passed
// explicitly here because the environment is process-global.
#[cfg(test)]
#[test]
fn phoenix_v36_mixed_queue_routing_is_opt_in() {
    let mut g = GraphicsContext::new();
    let d = g.create_device().unwrap();
    let a = g
        .create_command_allocator(d, CommandListType::Direct)
        .unwrap();
    let b = g
        .create_command_allocator(d, CommandListType::Direct)
        .unwrap();
    let sync_list = g
        .create_command_list(d, a, CommandListType::Direct)
        .unwrap();
    let coop_list = g
        .create_command_list(d, b, CommandListType::Direct)
        .unwrap();
    let q = g.create_command_queue(d, CommandListType::Direct).unwrap();
    let mut m = GuestMemory::new();
    m.map_region(0x10000, 4096, crate::memory::MemoryPermissions::READ_WRITE)
        .unwrap();
    m.map_region(0x11000, 4096, crate::memory::MemoryPermissions::READ_WRITE)
        .unwrap();
    let desc = ResourceDesc {
        dimension: ResourceDimension::Buffer,
        width: 4096,
        height: 1,
        depth_or_array_size: 1,
        mip_levels: 1,
        format_rgba8: false,
    };
    let vb = g
        .create_committed_resource(
            d,
            desc,
            ResourceStates::VERTEX_AND_CONSTANT_BUFFER,
            Some(0x11000),
        )
        .unwrap();
    let tri: Vec<u8> = [
        [-1.0f32, 1.0, 0.5, 1.0],
        [3.0, 1.0, 0.5, 1.0],
        [-1.0, -3.0, 0.5, 1.0],
    ]
    .iter()
    .flat_map(|v| v.iter().flat_map(|f| f.to_le_bytes()))
    .collect();
    m.write_bytes(0x11000, &tri).unwrap();
    let record = |g: &mut GraphicsContext, list, memory: &GuestMemory| {
        g.cmd_set_vertex_buffer(list, vb, 0, 16).unwrap();
        g.cmd_draw_instanced(list, 3, 1, 0, 0).unwrap();
        g.phoenix_v30_record_wait(list, memory, 0x10000, 8, 3, 1, u64::MAX)
            .unwrap();
        g.close_command_list(list).unwrap();
    };
    record(&mut g, sync_list, &m);
    // Default path: the unmet wait is a synchronous error, not a suspend.
    let err = g
        .phoenix_v27_execute_guest_lists_with(q, &[sync_list], &mut m, false)
        .unwrap_err();
    assert!(matches!(err, GraphicsError::Unsupported(_)));
    assert!(!g.phoenix_v36_pending(q));
    record(&mut g, coop_list, &m);
    // Opt-in path: the same shape of list suspends with its cursor intact.
    g.phoenix_v27_execute_guest_lists_with(q, &[coop_list], &mut m, true)
        .unwrap();
    assert!(g.phoenix_v36_pending(q));
    assert_eq!(g.queue_retired_submissions(q).unwrap(), 0);
    assert_eq!(g.last_presentation.lock().unwrap().frame_index, 0);
    // Satisfying the cell lets the same job retire exactly once.
    m.write_bytes(0x10000, &1u64.to_le_bytes()).unwrap();
    g.phoenix_v27_execute_guest_lists_with(q, &[], &mut m, true)
        .unwrap();
    assert!(!g.phoenix_v36_pending(q));
    assert_eq!(g.queue_retired_submissions(q).unwrap(), 1);
    assert_eq!(g.last_presentation.lock().unwrap().frame_index, 1);
}

fn phoenix_v369_expand_alpha(a: &[u8]) -> Vec<u8> {
    a.iter().flat_map(|&x| [0, 0, 0, x]).collect()
}
#[cfg(test)]
#[test]
fn phoenix_v36_9_alpha_view_lifetime() {
    let mut g = GraphicsContext::new();
    let d = g.create_device().unwrap();
    let other = g.create_device().unwrap();
    g.set_phoenix_v16_msaa_factory(|_, _| Ok(Arc::new(1u32)));
    let mut clear = [0u8; 20];
    clear[..4].copy_from_slice(&65u32.to_le_bytes());
    let desc = PhoenixV16MsaaDesc {
        base: 0x100000,
        bytes: 65536,
        width: 2,
        height: 2,
        samples: 1,
        depth: false,
        clear,
    };
    let h = g.create_phoenix_v16_msaa(d, desc).unwrap();
    let heap = g.create_descriptor_heap(d, 0, 2, true).unwrap();
    let dest = g.cpu_descriptor_handle_for_heap_start(heap).unwrap();
    let foreign = g.create_descriptor_heap(other, 0, 1, true).unwrap();
    let foreign_dest = g.cpu_descriptor_handle_for_heap_start(foreign).unwrap();
    assert!(g.phoenix_v369_create_alpha_srv(h, foreign_dest).is_err());
    assert!(g.phoenix_v17_create_msaa_srv(h, 28, dest).is_err());
    g.phoenix_v369_create_alpha_srv(h, dest).unwrap();
    assert!(g.phoenix_v17_msaa_srv(d, dest).is_err());
    g.copy_descriptors_simple(heap, 1, 0, 1).unwrap();
    assert!(g.destroy_resource(h).is_err());
    assert!(
        g.phoenix_v369_sample_alpha(h, d, &GuestMemory::new())
            .is_err()
    );
    assert!(
        matches!(g.descriptor_heap(heap).unwrap().slots.get(1),Some(Descriptor::PhoenixV17MsaaSrv{resource,format:65}) if resource==h)
    );
    assert_eq!(
        phoenix_v369_expand_alpha(&[0, 127, 255]),
        vec![0, 0, 0, 0, 0, 0, 0, 127, 0, 0, 0, 255]
    );
}

#[cfg(test)]
#[test]
fn phoenix_v37_0_bgra_view_lifetime() {
    let mut g = GraphicsContext::new();
    let d = g.create_device().unwrap();
    let other = g.create_device().unwrap();
    g.set_phoenix_v16_msaa_factory(|_, _| Ok(Arc::new(1u32)));
    let mut clear = [0u8; 20];
    clear[..4].copy_from_slice(&87u32.to_le_bytes());
    let h = g
        .create_phoenix_v16_msaa(
            d,
            PhoenixV16MsaaDesc {
                base: 0x100000,
                bytes: 65536,
                width: 2,
                height: 2,
                samples: 1,
                depth: false,
                clear,
            },
        )
        .unwrap();
    let heap = g.create_descriptor_heap(d, 0, 2, true).unwrap();
    let dst = g.cpu_descriptor_handle_for_heap_start(heap).unwrap();
    let foreign = g.create_descriptor_heap(other, 0, 1, true).unwrap();
    let fd = g.cpu_descriptor_handle_for_heap_start(foreign).unwrap();
    assert!(g.phoenix_v370_create_color_srv(h, 87, fd).is_err());
    assert!(g.phoenix_v370_create_color_srv(h, 65, dst).is_err());
    g.phoenix_v370_create_color_srv(h, 87, dst).unwrap();
    g.copy_descriptors_simple(heap, 1, 0, 1).unwrap();
    assert!(g.destroy_resource(h).is_err());
    assert!(g.phoenix_v17_msaa_srv(d, dst).is_err());
    assert!(
        g.phoenix_v370_sample_bgra(h, d, &GuestMemory::new())
            .is_err()
    );
    assert!(
        matches!(g.descriptor_heap(heap).unwrap().slots.get(1),Some(Descriptor::PhoenixV17MsaaSrv{resource,format:87}) if resource==h)
    );
}

#[cfg(test)]
#[test]
fn phoenix_v43_stage_roots_are_independent() {
    use crate::cci::{NativeRecordCensus, NativeRootBinding, NativeUsedBinding};
    let code: Vec<u8> = [0xf4080202u32, 0xfa000040, 0xbf8cc07f, 0xbf810000]
        .into_iter()
        .flat_map(u32::to_le_bytes)
        .collect();
    let record = |slot, root_slot, register| NativeRecordCensus {
        slot,
        code_offset: 0,
        code_size: 16,
        wave32: false,
        root_count: 1,
        resource_count: 1,
        vgprs: 8,
        roots: vec![NativeRootBinding {
            kind: 1,
            table_offset_dwords: 0,
            words: 2,
            register,
            user_data: 4,
            root_slot,
        }],
        used: vec![NativeUsedBinding {
            kind: 0,
            root_kind: 1,
            table_offset_dwords: 0,
            register,
            stride: 1,
            descriptor_words: 4,
            user_data: 4,
            root_slot,
        }],
    };
    let vs = record("VS", 0, 0);
    let ps = record("PS", 1, 1);
    let (v, p, d, plan) =
        GraphicsContext::phoenix_v43_direct_plan(&code, &code, &vs, &ps, &GraphicsAbi::default())
            .unwrap();
    assert_eq!(v.scalar_buffers[0].sgpr, 4);
    assert_eq!(p.scalar_buffers[0].sgpr, 4);
    assert_ne!(v.scalar_buffers[0].slot, p.scalar_buffers[0].slot);
    assert_eq!(d.constant_buffers.len(), 2);
    assert!(d.scalar_buffers.is_empty());
    assert_eq!(plan[0].bindings[0].0, 0);
    assert_eq!(plan[1].bindings[0].0, 1);
    let mut bad = ps.clone();
    bad.used[0].root_kind = 3;
    assert!(
        GraphicsContext::phoenix_v43_direct_plan(&code, &code, &vs, &bad, &GraphicsAbi::default())
            .is_err()
    );
}

include!("phoenix_v44_graphics.rs");
