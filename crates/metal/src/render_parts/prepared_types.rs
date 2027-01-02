// Color contract, rule 1 (canonical statement in presentation.rs on
// `PRESENT_PIXEL_FORMAT`): DXGI-tagged formats keep DXGI semantics.
// DXGI 28/87 (`*_UNORM`) map to the non-sRGB Metal formats — sampled
// values are the stored bytes scaled by 1/255, written values are
// stored unchanged. DXGI 29/91 (`*_UNORM_SRGB`) map to the `_sRGB`
// Metal formats — sampling decodes sRGB to linear in hardware and
// rendering encodes linear back to sRGB bytes. Alpha is never
// converted. These mappings are sampler-visible and must not be
// "simplified" into aliases of each other: through a passthrough
// shader, byte 128 sampled from a 29 texture and written to a 28
// target becomes byte 55, which is exactly DXGI behavior. The final
// present chain is a separate, byte-exact passthrough contract (see
// presentation.rs); a 29/91 texture must not be fed to it as if it
// were already-encoded bytes.
/// Supported render-target pixel formats for prepared native Metal pipelines.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum PreparedRenderTargetFormat {
    /// DXGI 28: linear values, no decode on sample, no encode on write.
    Rgba8Unorm,
    /// DXGI 87: linear values, BGRA channel order.
    Bgra8Unorm,
    Rgba16Float,
    Rg16Float,
    Rg8Unorm,
    R16Float,
    R8Unorm,
    /// `DXGI_FORMAT_A8_UNORM`: one channel, and D3D12 render-target writes
    /// land in **alpha**. Metal's `A8Unorm` has the identical layout, so the
    /// guest's alpha-only masks/coverage targets keep their meaning.
    A8Unorm,
    /// DXGI 29: sRGB-encoded; hardware decodes on sample and encodes
    /// on render-target write (alpha unaffected).
    Rgba8Srgb,
    /// DXGI 91: sRGB-encoded, BGRA channel order.
    Bgra8Srgb,
    Rgb10A2Unorm,
    Rg11B10Float,
}

impl PreparedRenderTargetFormat {
    pub const fn phoenix_v366_bpp(self) -> usize {
        match self {
            Self::Rgba16Float => 8,
            Self::Rg8Unorm | Self::R16Float => 2,
            Self::R8Unorm | Self::A8Unorm => 1,
            _ => 4,
        }
    }
    /// Map a documented `DXGI_FORMAT` code to a Metal render-target format.
    ///
    /// An unlisted code is counted as a host default (see
    /// [`host_default_counts`]) before `None` is returned.
    #[must_use]
    pub fn from_dxgi(format: u32) -> Option<Self> {
        match format {
            28 => Some(Self::Rgba8Unorm),
            87 => Some(Self::Bgra8Unorm),
            10 => Some(Self::Rgba16Float),
            34 => Some(Self::Rg16Float),
            49 => Some(Self::Rg8Unorm),
            54 => Some(Self::R16Float),
            61 => Some(Self::R8Unorm),
            65 => Some(Self::A8Unorm),
            29 => Some(Self::Rgba8Srgb),
            91 => Some(Self::Bgra8Srgb),
            24 => Some(Self::Rgb10A2Unorm),
            26 => Some(Self::Rg11B10Float),
            _ => {
                record_host_default(
                    &HOST_DEFAULT_UNKNOWN_COLOR_FORMAT,
                    "unknown DXGI color format",
                );
                None
            }
        }
    }

    const fn metal(self) -> MTLPixelFormat {
        match self {
            Self::Rgba8Unorm => MTLPixelFormat::RGBA8Unorm,
            Self::Bgra8Unorm => MTLPixelFormat::BGRA8Unorm,
            Self::Rgba16Float => MTLPixelFormat::RGBA16Float,
            Self::Rg16Float => MTLPixelFormat::RG16Float,
            Self::Rg8Unorm => MTLPixelFormat::RG8Unorm,
            Self::R16Float => MTLPixelFormat::R16Float,
            Self::R8Unorm => MTLPixelFormat::R8Unorm,
            Self::A8Unorm => MTLPixelFormat::A8Unorm,
            Self::Rgba8Srgb => MTLPixelFormat::RGBA8Unorm_sRGB,
            Self::Bgra8Srgb => MTLPixelFormat::BGRA8Unorm_sRGB,
            Self::Rgb10A2Unorm => MTLPixelFormat::RGB10A2Unorm,
            Self::Rg11B10Float => MTLPixelFormat::RG11B10Float,
        }
    }

    /// Whether this format carries the hardware sRGB decode-on-sample /
    /// encode-on-write behavior (DXGI 29/91 only). The present chain's
    /// byte-exact passthrough contract excludes these formats; see the
    /// contract comment on [`PreparedRenderTargetFormat`].
    #[must_use]
    pub const fn is_srgb(self) -> bool {
        matches!(self, Self::Rgba8Srgb | Self::Bgra8Srgb)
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
    ///
    /// An unlisted code is counted as a host default (see
    /// [`host_default_counts`]) before `None` is returned.
    #[must_use]
    pub fn from_dxgi(format: u32) -> Option<Self> {
        match format {
            0 => Some(Self::None),
            40 => Some(Self::Depth32Float),
            45 => Some(Self::Depth24UnormStencil8),
            20 => Some(Self::Depth32FloatStencil8),
            _ => {
                record_host_default(
                    &HOST_DEFAULT_UNKNOWN_DEPTH_FORMAT,
                    "unknown DXGI depth format",
                );
                None
            }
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
    pub msl: std::sync::Arc<str>,
    /// Expected fragment slots from translation. Validated by the guest
    /// draw backend, independent of the native pipeline cache identity.
    pub expected_fragment_slots: Option<(Vec<u8>, Vec<u8>)>,
    pub entries: [String; 2],
    pub color_formats: Vec<PreparedRenderTargetFormat>,
    pub depth_format: PreparedDepthFormat,
    pub sample_count: u32,
    pub attachments: Vec<PreparedBlendAttachment>,
}

impl PreparedPipelineDesc {
    /// Construct a default single-RGBA8Unorm pipeline description for compiled MSL.
    #[must_use]
    pub fn single_rgba8(
        msl: impl Into<std::sync::Arc<str>>,
        vertex_entry: &str,
        fragment_entry: &str,
    ) -> Self {
        Self {
            msl: msl.into(),
            expected_fragment_slots: None,
            entries: [vertex_entry.to_string(), fragment_entry.to_string()],
            color_formats: vec![PreparedRenderTargetFormat::Rgba8Unorm],
            depth_format: PreparedDepthFormat::None,
            sample_count: 1,
            attachments: vec![PreparedBlendAttachment::default()],
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct PreparedPipelineKey {
    msl: std::sync::Arc<str>,
    /// SHA-256 of `msl` (see `archive::msl_content_id_cached`). Hashing the
    /// key uses this 32-byte id instead of the whole source text; `msl`
    /// still participates in equality, so a hash collision is only a miss.
    content: [u8; 32],
    entries: [String; 2],
    color_formats: Vec<PreparedRenderTargetFormat>,
    depth_format: PreparedDepthFormat,
    sample_count: u32,
    attachments: Vec<PreparedBlendAttachment>,
}

impl std::hash::Hash for PreparedPipelineKey {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.content.hash(state);
        self.entries.hash(state);
        self.color_formats.hash(state);
        self.depth_format.hash(state);
        self.sample_count.hash(state);
        self.attachments.hash(state);
    }
}

/// Stable FNV-1a hash of a prepared-pipeline key's identity inputs: the
/// MSL content id, both entry names, the debug forms of the color formats,
/// depth format and attachments, and the sample count as little-endian
/// bytes, separator-joined by the archive module's `fnv1a_64`. Used both to
/// select a binary-archive shard and as the key stored on the prepared
/// pipeline for drawn-pipeline bookkeeping; it is not a cryptographic hash.
pub(crate) fn prepared_key_hash(key: &PreparedPipelineKey) -> u64 {
    let color_formats_debug = format!("{:?}", key.color_formats);
    let depth_format_debug = format!("{:?}", key.depth_format);
    let sample_count_bytes = key.sample_count.to_le_bytes();
    let attachments_debug = format!("{:?}", key.attachments);
    crate::archive::fnv1a_64(&[
        &key.content,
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
    /// Recency stamp of the last cache hit, re-check hit or insertion (see
    /// `prepared_prepare.rs`). It lives with the cached value so refreshing it
    /// on a hit is one relaxed atomic store rather than a second locked
    /// hash-map update; eviction scans the live cache for the smallest stamp.
    last_used: std::sync::atomic::AtomicU64,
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

    /// Recency stamp of the last hit or insertion; 0 while never cached.
    pub(crate) fn last_used_stamp(&self) -> u64 {
        self.last_used
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Records a cache hit, re-check hit or insertion at clock value `stamp`.
    pub(crate) fn touch_last_used(&self, stamp: u64) {
        self.last_used
            .store(stamp, std::sync::atomic::Ordering::Relaxed);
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

#[cfg(test)]
mod color_contract_tests {
    use super::*;

    #[test]
    fn dxgi_unorm_and_srgb_variants_map_to_distinct_metal_formats() {
        // DXGI 28 (R8G8B8A8_UNORM): linear, identity sampling.
        assert_eq!(
            PreparedRenderTargetFormat::from_dxgi(28),
            Some(PreparedRenderTargetFormat::Rgba8Unorm)
        );
        assert_eq!(
            PreparedRenderTargetFormat::Rgba8Unorm.metal(),
            MTLPixelFormat::RGBA8Unorm
        );
        assert!(!PreparedRenderTargetFormat::Rgba8Unorm.is_srgb());
        // DXGI 29 (R8G8B8A8_UNORM_SRGB): hardware decode/encode. This
        // must never collapse onto the 28 mapping: sampled values
        // change (byte 128 decodes to ~0.216 linear, not 128/255).
        assert_eq!(
            PreparedRenderTargetFormat::from_dxgi(29),
            Some(PreparedRenderTargetFormat::Rgba8Srgb)
        );
        assert_eq!(
            PreparedRenderTargetFormat::Rgba8Srgb.metal(),
            MTLPixelFormat::RGBA8Unorm_sRGB
        );
        assert!(PreparedRenderTargetFormat::Rgba8Srgb.is_srgb());
        // BGRA pair: DXGI 87 linear vs DXGI 91 sRGB.
        assert_eq!(
            PreparedRenderTargetFormat::from_dxgi(87),
            Some(PreparedRenderTargetFormat::Bgra8Unorm)
        );
        assert_eq!(
            PreparedRenderTargetFormat::Bgra8Unorm.metal(),
            MTLPixelFormat::BGRA8Unorm
        );
        assert!(!PreparedRenderTargetFormat::Bgra8Unorm.is_srgb());
        assert_eq!(
            PreparedRenderTargetFormat::from_dxgi(91),
            Some(PreparedRenderTargetFormat::Bgra8Srgb)
        );
        assert_eq!(
            PreparedRenderTargetFormat::Bgra8Srgb.metal(),
            MTLPixelFormat::BGRA8Unorm_sRGB
        );
        assert!(PreparedRenderTargetFormat::Bgra8Srgb.is_srgb());
        // Non-color formats are unaffected by the sRGB distinction.
        assert_eq!(
            PreparedRenderTargetFormat::from_dxgi(10),
            Some(PreparedRenderTargetFormat::Rgba16Float)
        );
        assert!(!PreparedRenderTargetFormat::Rgba16Float.is_srgb());
        // Unknown DXGI codes are covered by the host-default counter tests.
    }
}

use std::sync::atomic::{AtomicU64, Ordering};

/// Process-wide tally of the places where this layer substitutes a default
/// for requested state instead of carrying the request through: an unlisted
/// DXGI color or depth format, and a reflected binding index too large for
/// the recorded `u8` slot ABI (which is silently dropped).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct HostDefaultCounts {
    /// DXGI color format codes with no Metal mapping.
    pub unknown_color_format: u64,
    /// DXGI depth/stencil format codes with no Metal mapping.
    pub unknown_depth_format: u64,
    /// Reflected binding indices above `u8::MAX`, left out of the slot list.
    pub dropped_binding_slot: u64,
}

static HOST_DEFAULT_UNKNOWN_COLOR_FORMAT: AtomicU64 = AtomicU64::new(0);
static HOST_DEFAULT_UNKNOWN_DEPTH_FORMAT: AtomicU64 = AtomicU64::new(0);
static HOST_DEFAULT_DROPPED_BINDING_SLOT: AtomicU64 = AtomicU64::new(0);

/// Snapshot of the process-wide host-default tallies.
#[must_use]
pub fn host_default_counts() -> HostDefaultCounts {
    HostDefaultCounts {
        unknown_color_format: HOST_DEFAULT_UNKNOWN_COLOR_FORMAT.load(Ordering::Relaxed),
        unknown_depth_format: HOST_DEFAULT_UNKNOWN_DEPTH_FORMAT.load(Ordering::Relaxed),
        dropped_binding_slot: HOST_DEFAULT_DROPPED_BINDING_SLOT.load(Ordering::Relaxed),
    }
}

/// Whether a `XENORA_METAL_HOST_DEFAULTS` value asks for the per-event
/// diagnostic line. Unset or `0` keeps it quiet; any other value enables it.
fn host_default_diagnostics_requested(value: Option<&std::ffi::OsStr>) -> bool {
    value.is_some_and(|value| value != "0")
}

/// Count one host default and, when `XENORA_METAL_HOST_DEFAULTS` is set to a
/// value other than `0`, print the `[metal-host-defaults]` diagnostic line.
fn record_host_default(counter: &AtomicU64, label: &str) {
    counter.fetch_add(1, Ordering::Relaxed);
    if host_default_diagnostics_requested(std::env::var_os("XENORA_METAL_HOST_DEFAULTS").as_deref())
    {
        let counts = host_default_counts();
        eprintln!(
            "[metal-host-defaults] {label}: unknown_color_format={} unknown_depth_format={} dropped_binding_slot={}",
            counts.unknown_color_format, counts.unknown_depth_format, counts.dropped_binding_slot,
        );
    }
}

/// Narrow a reflected binding index into the `u8` slot space. An index above
/// `u8::MAX` cannot be addressed by the recorded ABI; it is counted and left
/// out rather than truncated onto a different slot.
fn binding_slot(index: usize) -> Option<u8> {
    match u8::try_from(index) {
        Ok(slot) => Some(slot),
        Err(_) => {
            record_host_default(&HOST_DEFAULT_DROPPED_BINDING_SLOT, "binding index above u8");
            None
        }
    }
}

fn collect_binding_slots(
    bindings: &objc2_foundation::NSArray<ProtocolObject<dyn MTLBinding>>,
    kind: MTLBindingType,
) -> Vec<u8> {
    let mut slots = Vec::new();
    for binding in bindings {
        if binding.r#type() == kind && binding.isUsed() {
            if let Some(slot) = binding_slot(binding.index()) {
                slots.push(slot);
            }
        }
    }
    slots.sort_unstable();
    slots.dedup();
    slots
}

#[cfg(test)]
mod host_default_counter_tests {
    use super::*;

    #[test]
    fn unknown_color_format_is_counted() {
        let before = host_default_counts().unknown_color_format;
        assert_eq!(PreparedRenderTargetFormat::from_dxgi(999), None);
        assert_eq!(host_default_counts().unknown_color_format, before + 1);
    }

    #[test]
    fn unknown_depth_format_is_counted() {
        let before = host_default_counts().unknown_depth_format;
        assert_eq!(PreparedDepthFormat::from_dxgi(999), None);
        assert_eq!(host_default_counts().unknown_depth_format, before + 1);
    }

    #[test]
    fn binding_index_above_u8_is_counted_and_dropped() {
        let before = host_default_counts().dropped_binding_slot;
        assert_eq!(binding_slot(3), Some(3));
        assert_eq!(binding_slot(usize::from(u8::MAX)), Some(u8::MAX));
        assert_eq!(host_default_counts().dropped_binding_slot, before);
        assert_eq!(binding_slot(usize::from(u8::MAX) + 1), None);
        assert_eq!(host_default_counts().dropped_binding_slot, before + 1);
    }

    #[test]
    fn host_default_diagnostics_switch_reads_the_environment_value() {
        use std::ffi::OsStr;
        assert!(!host_default_diagnostics_requested(None));
        assert!(!host_default_diagnostics_requested(Some(OsStr::new("0"))));
        assert!(host_default_diagnostics_requested(Some(OsStr::new("1"))));
        assert!(host_default_diagnostics_requested(Some(OsStr::new(
            "metal"
        ))));
    }
}
