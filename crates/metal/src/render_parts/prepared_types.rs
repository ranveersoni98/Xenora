/// Supported render-target pixel formats for prepared native Metal pipelines.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum PreparedRenderTargetFormat {
    Rgba8Unorm,
    Bgra8Unorm,
    Rgba16Float,
    R8Unorm,
    /// `DXGI_FORMAT_A8_UNORM`: one channel, and D3D12 render-target writes
    /// land in **alpha**. Metal's `A8Unorm` has the identical layout, so the
    /// guest's alpha-only masks/coverage targets keep their meaning.
    A8Unorm,
    Rgba8Srgb,
    Bgra8Srgb,
    Rgb10A2Unorm,
    Rg11B10Float,
}

impl PreparedRenderTargetFormat {
    pub const fn phoenix_v366_bpp(self) -> usize {
        match self {
            Self::Rgba16Float => 8,
            Self::R8Unorm | Self::A8Unorm => 1,
            _ => 4,
        }
    }
    /// Map a documented `DXGI_FORMAT` code to a Metal render-target format.
    #[must_use]
    pub const fn from_dxgi(format: u32) -> Option<Self> {
        match format {
            28 => Some(Self::Rgba8Unorm),
            87 => Some(Self::Bgra8Unorm),
            10 => Some(Self::Rgba16Float),
            61 => Some(Self::R8Unorm),
            65 => Some(Self::A8Unorm),
            29 => Some(Self::Rgba8Srgb),
            91 => Some(Self::Bgra8Srgb),
            24 => Some(Self::Rgb10A2Unorm),
            26 => Some(Self::Rg11B10Float),
            _ => None,
        }
    }

    const fn metal(self) -> MTLPixelFormat {
        match self {
            Self::Rgba8Unorm => MTLPixelFormat::RGBA8Unorm,
            Self::Bgra8Unorm => MTLPixelFormat::BGRA8Unorm,
            Self::Rgba16Float => MTLPixelFormat::RGBA16Float,
            Self::R8Unorm => MTLPixelFormat::R8Unorm,
            Self::A8Unorm => MTLPixelFormat::A8Unorm,
            Self::Rgba8Srgb => MTLPixelFormat::RGBA8Unorm_sRGB,
            Self::Bgra8Srgb => MTLPixelFormat::BGRA8Unorm_sRGB,
            Self::Rgb10A2Unorm => MTLPixelFormat::RGB10A2Unorm,
            Self::Rg11B10Float => MTLPixelFormat::RG11B10Float,
        }
    }
}

/// Supported depth/stencil attachment formats for prepared native Metal pipelines.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum PreparedDepthFormat {
    None,
    Depth32Float,
    Depth24UnormStencil8,
    Depth32FloatStencil8,
}

impl PreparedDepthFormat {
    /// Map a documented `DXGI_FORMAT` code to a Metal depth/stencil format.
    #[must_use]
    pub const fn from_dxgi(format: u32) -> Option<Self> {
        match format {
            0 => Some(Self::None),
            40 => Some(Self::Depth32Float),
            45 => Some(Self::Depth24UnormStencil8),
            20 => Some(Self::Depth32FloatStencil8),
            _ => None,
        }
    }

    const fn metal(self) -> MTLPixelFormat {
        match self {
            Self::None => MTLPixelFormat::Invalid,
            Self::Depth32Float => MTLPixelFormat::Depth32Float,
            Self::Depth24UnormStencil8 => MTLPixelFormat::Depth24Unorm_Stencil8,
            Self::Depth32FloatStencil8 => MTLPixelFormat::Depth32Float_Stencil8,
        }
    }
}

/// Per-attachment blend and write-mask state for a prepared Metal pipeline.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct PreparedBlendAttachment {
    pub blend: Option<BlendState>,
    pub write_mask: ColorWriteMask,
}

impl Default for PreparedBlendAttachment {
    fn default() -> Self {
        Self {
            blend: None,
            write_mask: ColorWriteMask::ALL,
        }
    }
}

/// One color attachment for a prepared-pipeline draw.
///
/// A draw supplies one of these per `prepared.color_formats` entry, in the
/// same order: attachment `i` is written by the pixel shader's
/// `[[color(i)]]` output. Each attachment is either a fresh texture (cleared
/// or seeded with `initial` bytes and read back afterwards) or a retained
/// target texture that is loaded, stored in place, and not read back.
pub struct PreparedColorAttachment<'a> {
    /// Clear color used when `initial` is absent and no retained target is bound.
    pub clear: [u8; 4],
    /// Prior contents, in the attachment's native pixel format.
    pub initial: Option<&'a [u8]>,
    /// In-place target texture; must match the pipeline's format and the draw extent.
    pub retained: Option<&'a Retained<ProtocolObject<dyn MTLTexture>>>,
}

impl PreparedColorAttachment<'_> {
    /// A freshly allocated attachment cleared to `clear` before the draw.
    #[must_use]
    pub const fn cleared(clear: [u8; 4]) -> Self {
        Self {
            clear,
            initial: None,
            retained: None,
        }
    }
}

/// Description used to compile, validate, and cache a native `MTLRenderPipelineState`.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct PreparedPipelineDesc {
    pub msl: String,
    pub entries: [String; 2],
    pub color_formats: Vec<PreparedRenderTargetFormat>,
    pub depth_format: PreparedDepthFormat,
    pub sample_count: u32,
    pub attachments: Vec<PreparedBlendAttachment>,
}

impl PreparedPipelineDesc {
    /// Construct a default single-RGBA8Unorm pipeline description for compiled MSL.
    #[must_use]
    pub fn single_rgba8(msl: String, vertex_entry: &str, fragment_entry: &str) -> Self {
        Self {
            msl,
            entries: [vertex_entry.to_string(), fragment_entry.to_string()],
            color_formats: vec![PreparedRenderTargetFormat::Rgba8Unorm],
            depth_format: PreparedDepthFormat::None,
            sample_count: 1,
            attachments: vec![PreparedBlendAttachment::default()],
        }
    }
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub(crate) struct PreparedPipelineKey {
    msl: String,
    entries: [String; 2],
    color_formats: Vec<PreparedRenderTargetFormat>,
    depth_format: PreparedDepthFormat,
    sample_count: u32,
    attachments: Vec<PreparedBlendAttachment>,
}

/// Stable FNV-1a hash of a prepared-pipeline key's identity inputs: the
/// MSL, both entry names, the debug forms of the color formats, depth
/// format and attachments, and the sample count as little-endian bytes,
/// separator-joined by the archive module's `fnv1a_64`. Used both to select
/// a binary-archive shard and as the key stored on the prepared pipeline
/// for drawn-pipeline bookkeeping; it is not a cryptographic hash.
pub(crate) fn prepared_key_hash(key: &PreparedPipelineKey) -> u64 {
    let color_formats_debug = format!("{:?}", key.color_formats);
    let depth_format_debug = format!("{:?}", key.depth_format);
    let sample_count_bytes = key.sample_count.to_le_bytes();
    let attachments_debug = format!("{:?}", key.attachments);
    crate::archive::fnv1a_64(&[
        key.msl.as_bytes(),
        key.entries[0].as_bytes(),
        key.entries[1].as_bytes(),
        color_formats_debug.as_bytes(),
        depth_format_debug.as_bytes(),
        &sample_count_bytes,
        attachments_debug.as_bytes(),
    ])
}

/// A compiled and validated native `MTLRenderPipelineState` with reflected binding slots.
pub struct PreparedRenderPipeline {
    pipeline: Retained<ProtocolObject<dyn MTLRenderPipelineState>>,
    pub(crate) key_hash: u64,
    pub color_formats: Vec<PreparedRenderTargetFormat>,
    pub depth_format: PreparedDepthFormat,
    pub sample_count: u32,
    pub vertex_buffer_slots: Vec<u8>,
    pub fragment_buffer_slots: Vec<u8>,
    pub vertex_texture_slots: Vec<u8>,
    pub vertex_sampler_slots: Vec<u8>,
    pub fragment_texture_slots: Vec<u8>,
    pub fragment_sampler_slots: Vec<u8>,
}

impl PreparedRenderPipeline {
    /// FNV-1a hash of the pipeline key this pipeline was built for (the
    /// `prepared_key_hash` computation); stable across runs for an
    /// identical key.
    #[must_use]
    pub const fn key_hash(&self) -> u64 {
        self.key_hash
    }
}

// SAFETY: Metal pipeline state objects are immutable once created and safe to share across threads.
unsafe impl Send for PreparedRenderPipeline {}
// SAFETY: Metal pipeline state objects are immutable once created and safe to share across threads.
unsafe impl Sync for PreparedRenderPipeline {}

impl std::fmt::Debug for PreparedRenderPipeline {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PreparedRenderPipeline")
            .field("color_formats", &self.color_formats)
            .field("depth_format", &self.depth_format)
            .field("sample_count", &self.sample_count)
            .field("vertex_buffer_slots", &self.vertex_buffer_slots)
            .field("fragment_buffer_slots", &self.fragment_buffer_slots)
            .field("fragment_texture_slots", &self.fragment_texture_slots)
            .field("fragment_sampler_slots", &self.fragment_sampler_slots)
            .finish()
    }
}

fn collect_binding_slots(
    bindings: &objc2_foundation::NSArray<ProtocolObject<dyn MTLBinding>>,
    kind: MTLBindingType,
) -> Vec<u8> {
    let mut slots = Vec::new();
    for binding in bindings {
        if binding.r#type() == kind && binding.isUsed() {
            if let Ok(slot) = u8::try_from(binding.index()) {
                slots.push(slot);
            }
        }
    }
    slots.sort_unstable();
    slots.dedup();
    slots
}
