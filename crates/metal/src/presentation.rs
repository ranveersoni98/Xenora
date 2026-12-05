// SPDX-License-Identifier: GPL-3.0-or-later

use std::collections::VecDeque;
use std::ffi::c_void;
use std::ptr::NonNull;
use std::thread::sleep;
use std::time::{Duration, Instant};

use objc2::Message;
use objc2::rc::{Retained, autoreleasepool};
use objc2::runtime::ProtocolObject;
use objc2_core_foundation::CGSize;
use objc2_foundation::NSString;
use objc2_metal::{
    MTLBlitCommandEncoder, MTLClearColor, MTLCommandBuffer, MTLCommandBufferStatus,
    MTLCommandEncoder, MTLCommandQueue, MTLDevice, MTLLoadAction, MTLOrigin, MTLPixelFormat,
    MTLPrimitiveType, MTLRegion, MTLRenderCommandEncoder, MTLRenderPassDescriptor,
    MTLRenderPipelineDescriptor, MTLRenderPipelineState, MTLResource, MTLResourceOptions,
    MTLSamplerState, MTLScissorRect, MTLSharedEvent, MTLSize, MTLStorageMode, MTLStoreAction,
    MTLTexture, MTLTextureDescriptor, MTLTextureType, MTLTextureUsage, MTLViewport,
};
use objc2_quartz_core::{CAMetalDrawable, CAMetalLayer};
use xenora_texture::{FilterMode, SamplerDesc};

use crate::compute::{
    MetalError, NativeCompute, check_command_status, compile_options, find_function,
};
use crate::sampler::MetalSampler;

/// Maximum width or height accepted by the bounded presentation contract.
pub const MAX_PRESENT_DIMENSION: usize = 4096;
/// Standard native Metal presentation width (720p HD, 16:9).
pub const HD_PRESENT_WIDTH: usize = 1280;
/// Standard native Metal presentation height (720p HD, 16:9).
pub const HD_PRESENT_HEIGHT: usize = 720;
/// Default native Metal presentation width (1080p Full HD, 16:9).
pub const DEFAULT_PRESENT_WIDTH: usize = 1920;
/// Default native Metal presentation height (1080p Full HD, 16:9).
pub const DEFAULT_PRESENT_HEIGHT: usize = 1080;
/// High-quality native Metal presentation width (1440p QHD, 16:9).
pub const HIGH_QUALITY_PRESENT_WIDTH: usize = 2560;
/// High-quality native Metal presentation height (1440p QHD, 16:9).
pub const HIGH_QUALITY_PRESENT_HEIGHT: usize = 1440;
/// Very-high-quality native Metal presentation width (1800p, 16:9).
pub const QHD_PLUS_PRESENT_WIDTH: usize = 3200;
/// Very-high-quality native Metal presentation height (1800p, 16:9).
pub const QHD_PLUS_PRESENT_HEIGHT: usize = 1800;
/// Ultra-high-definition native Metal presentation width (2160p/4K UHD, 16:9).
pub const UHD_PRESENT_WIDTH: usize = 3840;
/// Ultra-high-definition native Metal presentation height (2160p/4K UHD, 16:9).
pub const UHD_PRESENT_HEIGHT: usize = 2160;
/// Maximum number of submitted frames that may be incomplete at once.
pub const MAX_PRESENT_FRAMES_IN_FLIGHT: usize = 3;
/// The pixel format used by the headless texture ring.
pub const PRESENT_PIXEL_FORMAT: MTLPixelFormat = MTLPixelFormat::RGBA8Unorm;
/// CAMetalLayer supports BGRA8Unorm for ordinary 8-bit native display.
const LAYER_PIXEL_FORMAT: MTLPixelFormat = MTLPixelFormat::BGRA8Unorm;
const PRESENT_WAIT_TIMEOUT: Duration = Duration::from_secs(1);

const PRESENT_SHADER_SOURCE: &str = r"
#include <metal_stdlib>
using namespace metal;

struct PresentVarying {
    float4 position [[position]];
    float2 uv;
};

vertex PresentVarying xenora_present_vertex(uint vertex_id [[vertex_id]]) {
    float2 pos = float2(
        (vertex_id == 1) ? 3.0f : -1.0f,
        (vertex_id == 2) ? -3.0f : 1.0f
    );
    float2 uv = float2(
        (vertex_id == 1) ? 2.0f : 0.0f,
        (vertex_id == 2) ? 2.0f : 0.0f
    );
    PresentVarying out;
    out.position = float4(pos, 0.0f, 1.0f);
    out.uv = uv;
    return out;
}

fragment float4 xenora_present_fragment(
    PresentVarying in [[stage_in]],
    texture2d<float> source [[texture(0)]],
    sampler samp [[sampler(0)]])
{
    return source.sample(samp, in.uv);
}
";

/// Standard 16:9 native Metal presentation presets.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PresentationPreset {
    /// 1280 x 720 (16:9), bandwidth-conscious mode.
    P720,
    /// 1920 x 1080 (16:9), default.
    P1080,
    /// 2560 x 1440 (16:9), high-quality mode.
    P1440,
    /// 3200 x 1800 (16:9), very-high-quality mode.
    P1800,
    /// 3840 x 2160 (16:9), 4K UHD mode. `4k` is accepted as an input alias,
    /// but `2160p` is the canonical serialized name.
    P2160,
}

impl PresentationPreset {
    pub const ALL: [Self; 5] = [
        Self::P720,
        Self::P1080,
        Self::P1440,
        Self::P1800,
        Self::P2160,
    ];

    pub const fn extent(self) -> (usize, usize) {
        match self {
            Self::P720 => (HD_PRESENT_WIDTH, HD_PRESENT_HEIGHT),
            Self::P1080 => (DEFAULT_PRESENT_WIDTH, DEFAULT_PRESENT_HEIGHT),
            Self::P1440 => (HIGH_QUALITY_PRESENT_WIDTH, HIGH_QUALITY_PRESENT_HEIGHT),
            Self::P1800 => (QHD_PLUS_PRESENT_WIDTH, QHD_PLUS_PRESENT_HEIGHT),
            Self::P2160 => (UHD_PRESENT_WIDTH, UHD_PRESENT_HEIGHT),
        }
    }

    pub fn parse(name: &str) -> Option<Self> {
        match name {
            "720p" => Some(Self::P720),
            "1080p" => Some(Self::P1080),
            "1440p" => Some(Self::P1440),
            "1800p" => Some(Self::P1800),
            "2160p" | "4k" => Some(Self::P2160),
            _ => None,
        }
    }

    pub const fn name(self) -> &'static str {
        match self {
            Self::P720 => "720p",
            Self::P1080 => "1080p",
            Self::P1440 => "1440p",
            Self::P1800 => "1800p",
            Self::P2160 => "2160p",
        }
    }
}

/// Target native Metal output resolution.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PresentationResolution {
    Preset(PresentationPreset),
    Custom { width: usize, height: usize },
}

impl Default for PresentationResolution {
    fn default() -> Self {
        Self::Preset(PresentationPreset::P1080)
    }
}

impl PresentationResolution {
    pub const fn extent(self) -> (usize, usize) {
        match self {
            Self::Preset(preset) => preset.extent(),
            Self::Custom { width, height } => (width, height),
        }
    }

    pub fn validate(self) -> Result<(), MetalError> {
        let (width, height) = self.extent();
        validate_present_extent(width, height)
    }

    /// Presets maintain a 16:9 aspect ratio; custom extents preserve 16:9 if
    /// their requested dimensions already match 16:9, otherwise filling the
    /// explicit custom bounds.
    pub const fn aspect_ratio(self) -> Option<(usize, usize)> {
        let (width, height) = self.extent();
        match self {
            Self::Preset(_) => Some((16, 9)),
            Self::Custom { .. } if is_16_by_9(width, height) => Some((16, 9)),
            Self::Custom { .. } => None,
        }
    }

    pub fn label(self) -> String {
        match self {
            Self::Preset(preset) => preset.name().to_owned(),
            Self::Custom { width, height } => format!("{width}x{height}"),
        }
    }
}

/// True when `width:height` equals 16:9 exactly.
pub const fn is_16_by_9(width: usize, height: usize) -> bool {
    width > 0 && height > 0 && width * 9 == height * 16
}

/// Compute a centered letterboxed/pillarboxed rectangle `(x, y, width, height)`
/// maintaining `aspect_num:aspect_den` inside `dst_width x dst_height`.
pub fn fit_aspect_rect(
    dst_width: usize,
    dst_height: usize,
    aspect_num: usize,
    aspect_den: usize,
) -> (usize, usize, usize, usize) {
    if dst_width == 0 || dst_height == 0 || aspect_num == 0 || aspect_den == 0 {
        return (0, 0, dst_width, dst_height);
    }
    let lhs = dst_width.saturating_mul(aspect_den);
    let rhs = dst_height.saturating_mul(aspect_num);
    if lhs == rhs {
        (0, 0, dst_width, dst_height)
    } else if lhs > rhs {
        let fitted_w = (dst_height.saturating_mul(aspect_num) / aspect_den).max(1);
        let x = (dst_width - fitted_w) / 2;
        (x, 0, fitted_w, dst_height)
    } else {
        let fitted_h = (dst_width.saturating_mul(aspect_den) / aspect_num).max(1);
        let y = (dst_height - fitted_h) / 2;
        (0, y, dst_width, fitted_h)
    }
}

/// Convert Cocoa logical view points and `backingScaleFactor` to bounded Metal
/// drawable pixels, preserving aspect ratio if scaled down to fit
/// [`MAX_PRESENT_DIMENSION`].
pub fn retina_drawable_extent(
    logical_width: f64,
    logical_height: f64,
    backing_scale: f64,
) -> (usize, usize) {
    if !logical_width.is_finite()
        || !logical_height.is_finite()
        || logical_width <= 0.0
        || logical_height <= 0.0
    {
        return (0, 0);
    }
    let scale = if backing_scale.is_finite() && backing_scale > 0.0 {
        backing_scale
    } else {
        1.0
    };
    let mut px_w = (logical_width * scale).round().max(1.0);
    let mut px_h = (logical_height * scale).round().max(1.0);
    let max_dim = MAX_PRESENT_DIMENSION as f64;
    if px_w > max_dim || px_h > max_dim {
        let shrink = (max_dim / px_w).min(max_dim / px_h);
        px_w = (px_w * shrink).floor().max(1.0);
        px_h = (px_h * shrink).floor().max(1.0);
    }
    (px_w as usize, px_h as usize)
}

/// Estimate tightly packed RGBA8 bytes for a texture extent before allocation.
///
/// This is arithmetic only, not a driver allocation-size query: Metal may align
/// or otherwise increase the real backing allocation. The checked multiplication
/// rejects impossible extents before any resource is requested.
pub fn estimate_rgba8_texture_bytes(width: usize, height: usize) -> Result<usize, MetalError> {
    width
        .checked_mul(height)
        .and_then(|pixels| pixels.checked_mul(4))
        .ok_or_else(|| {
            MetalError::new(
                "presentation memory",
                format!("RGBA8 texture size overflow for {width}x{height}"),
            )
        })
}

/// Sampling filter applied when scaling an independent guest render target to
/// the native presentation surface.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum UpscaleFilter {
    #[default]
    Bilinear,
    Nearest,
}

impl UpscaleFilter {
    pub fn parse(name: &str) -> Option<Self> {
        match name {
            "bilinear" => Some(Self::Bilinear),
            "nearest" => Some(Self::Nearest),
            _ => None,
        }
    }

    pub const fn name(self) -> &'static str {
        match self {
            Self::Bilinear => "bilinear",
            Self::Nearest => "nearest",
        }
    }
}

/// Whether a frame is scaled directly into its presentation target or first
/// reconstructed into a bounded independent output texture.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PresentationScalingPath {
    /// Source pixels are scaled straight into the headless texture or drawable.
    Direct,
    /// Source pixels are first scaled into the configured output texture and
    /// then composited into the physical presentation target.
    OffscreenOutput,
}

/// The distinct extents involved in one presentation operation.
///
/// Xenora's current guest graphics contract supplies already rendered pixels,
/// so the guest render-target extent and the internal rendering extent are the
/// same. They remain separate fields: a future renderer-owned internal-resolution
/// contract must not conflate them with either the upscaler output or the
/// physical drawable. `window_logical_extent` is measured in AppKit logical
/// points when a window exists and is `None` for headless presentation.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PresentationExtentChain {
    pub guest_render_extent: (usize, usize),
    pub internal_render_extent: (usize, usize),
    pub upscaler_output_extent: (usize, usize),
    pub drawable_extent: (usize, usize),
    pub window_logical_extent: Option<(f64, f64)>,
}

impl PresentationExtentChain {
    /// Build the chain for the current guest-controlled rendering contract.
    /// The guest pixels are both the guest render target and Xenora's internal
    /// rendering input; presentation scaling never changes the guest's own
    /// resource dimensions.
    pub fn for_guest_controlled(
        guest_render_extent: (usize, usize),
        upscaler_output_extent: (usize, usize),
        drawable_extent: (usize, usize),
        window_logical_extent: Option<(f64, f64)>,
    ) -> Result<Self, MetalError> {
        validate_present_extent(guest_render_extent.0, guest_render_extent.1)?;
        validate_present_extent(upscaler_output_extent.0, upscaler_output_extent.1)?;
        validate_present_extent(drawable_extent.0, drawable_extent.1)?;
        if let Some((width, height)) = window_logical_extent
            && (!width.is_finite() || !height.is_finite() || width <= 0.0 || height <= 0.0)
        {
            return Err(MetalError::new(
                "presentation bounds",
                format!("invalid logical window extent {width}x{height}"),
            ));
        }
        Ok(Self {
            guest_render_extent,
            internal_render_extent: guest_render_extent,
            upscaler_output_extent,
            drawable_extent,
            window_logical_extent,
        })
    }

    pub fn uses_offscreen_output(&self) -> bool {
        self.upscaler_output_extent != self.drawable_extent
    }
}

/// Options controlling one scaled presentation encode.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PresentationEncodeOptions {
    /// Filter used by Xenora's built-in spatial scaler.
    pub filter: UpscaleFilter,
    /// Content aspect constraint for the first scaling pass. When an offscreen
    /// output texture is used, the output texture's own aspect ratio is then
    /// preserved in the final composite instead of stretching it to the drawable.
    pub aspect_fit: Option<(usize, usize)>,
    /// Fixed output extent of the first upscaling stage. `None` means the
    /// output stage is the physical presentation target itself.
    pub output_extent: Option<(usize, usize)>,
    /// Window size in logical points, for reporting and downstream post-processors.
    pub window_logical_extent: Option<(f64, f64)>,
}

impl Default for PresentationEncodeOptions {
    fn default() -> Self {
        Self {
            filter: UpscaleFilter::Bilinear,
            aspect_fit: None,
            output_extent: None,
            window_logical_extent: None,
        }
    }
}

/// Descriptor for a single presentation upscale/composite pass.
///
/// Captures source extent, destination extent, viewport rectangle, filter mode,
/// frame sequence, temporal jitter, and frame delta time so future MetalFX
/// temporal upscaling (`MTLFXTemporalScaler`) and frame interpolation stages
/// can consume it without changing guest or CLI callers.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PresentationStageDesc {
    pub source_extent: (usize, usize),
    pub target_extent: (usize, usize),
    pub viewport: (usize, usize, usize, usize),
    pub filter: UpscaleFilter,
    pub sequence: u64,
    pub temporal_jitter: [f32; 2],
    pub delta_time_ns: u64,
    pub extent_chain: PresentationExtentChain,
    pub scaling_path: PresentationScalingPath,
}

/// Extension trait for optional native post-processing / future MetalFX
/// temporal upscaling or frame interpolation stages.
pub trait PresentationPostProcessor: Send + Sync {
    fn name(&self) -> &'static str;
    fn prepare(&mut self, stage: &PresentationStageDesc) -> Result<(), MetalError>;
}

/// Bounded resource-reuse, memory and frame-timing metrics collected by
/// [`MetalPresenter`]. Byte counts are Xenora's tightly packed RGBA8 estimates,
/// not driver-reported allocation sizes.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PresentationStats {
    pub frames_submitted: u64,
    pub resizes: u64,
    pub source_texture_allocations: u64,
    pub source_texture_reuses: u64,
    pub output_texture_allocations: u64,
    pub output_texture_reuses: u64,
    pub output_ring_reconfigures: u64,
    pub staging_buffer_allocations: u64,
    pub direct_present_passes: u64,
    pub offscreen_output_passes: u64,
    pub owned_texture_bytes: u64,
    pub peak_owned_texture_bytes: u64,
    pub total_encode_ns: u64,
    pub max_encode_ns: u64,
    pub last_source_extent: (usize, usize),
    pub last_target_extent: (usize, usize),
    pub last_output_extent: (usize, usize),
}

impl PresentationStats {
    pub const fn average_encode_ns(&self) -> u64 {
        match self.total_encode_ns.checked_div(self.frames_submitted) {
            Some(value) => value,
            None => 0,
        }
    }
}

/// A bounded presentation surface backed either by a `CAMetalLayer` or by a
/// deterministic headless texture ring.
///
/// Frames are numbered from one. Before frame `n` is acquired, the presenter
/// waits for frame `n - MAX_PRESENT_FRAMES_IN_FLIGHT` to complete on the GPU. Every
/// successful finish encodes the frame number into one `MTLSharedEvent`, so
/// the same ordering rule applies to layer-backed and headless frames.
pub struct MetalPresenter {
    device: Retained<ProtocolObject<dyn MTLDevice>>,
    queue: Retained<ProtocolObject<dyn MTLCommandQueue>>,
    event: Retained<ProtocolObject<dyn MTLSharedEvent>>,
    target: PresentTarget,
    width: usize,
    height: usize,
    next_sequence: u64,
    retired_sequence: u64,
    submitted: VecDeque<SubmittedFrame>,
    source_ring: [Option<CachedTexture>; MAX_PRESENT_FRAMES_IN_FLIGHT],
    output_ring_extent: Option<(usize, usize)>,
    output_ring: [Option<CachedTexture>; MAX_PRESENT_FRAMES_IN_FLIGHT],
    pipelines: Option<PresentPipelines>,
    post_processor: Option<Box<dyn PresentationPostProcessor>>,
    last_frame_instant: Option<Instant>,
    stats: PresentationStats,
}

struct CachedTexture {
    width: usize,
    height: usize,
    texture: Retained<ProtocolObject<dyn MTLTexture>>,
}

struct PresentPipelines {
    pipeline_rgba8: Retained<ProtocolObject<dyn MTLRenderPipelineState>>,
    pipeline_bgra8: Retained<ProtocolObject<dyn MTLRenderPipelineState>>,
    sampler_nearest: MetalSampler,
    sampler_bilinear: MetalSampler,
}

struct SubmittedFrame {
    sequence: u64,
    command: Retained<ProtocolObject<dyn MTLCommandBuffer>>,
}

enum PresentTarget {
    Headless {
        ring: Vec<Retained<ProtocolObject<dyn MTLTexture>>>,
    },
    Layer {
        layer: Retained<CAMetalLayer>,
    },
}

/// One acquired frame. Call [`Self::finish`] exactly once. Dropping an
/// acquired frame without finishing it cancels that unsubmitted frame; its
/// sequence number is reused by the next acquire.
#[must_use]
pub struct PresentFrame<'a> {
    presenter: &'a mut MetalPresenter,
    sequence: u64,
    texture: Retained<ProtocolObject<dyn MTLTexture>>,
    drawable: Option<Retained<ProtocolObject<dyn CAMetalDrawable>>>,
    command: Retained<ProtocolObject<dyn MTLCommandBuffer>>,
}

/// A committed presentation submission. `finish` returns before GPU
/// completion; `flush` or `finish_and_wait` establishes successful command
/// completion. A retained headless texture is reused after three frame
/// numbers, so read it before reuse. Layer mode returns the drawable texture.
pub struct PresentedFrame {
    pub sequence: u64,
    pub texture: Retained<ProtocolObject<dyn MTLTexture>>,
}

impl NativeCompute {
    /// Create a headless presenter with a bounded ring of shared RGBA8 textures.
    pub fn new_headless_presenter(
        &self,
        width: usize,
        height: usize,
    ) -> Result<MetalPresenter, MetalError> {
        validate_present_extent(width, height)?;
        autoreleasepool(|_| {
            let ring = new_present_textures(self.device(), width, height)?;
            self.new_presenter(PresentTarget::Headless { ring }, width, height)
        })
    }

    /// Create a presenter and its configured `CAMetalLayer`.
    ///
    /// The caller owns attaching the layer to an AppKit view on the main
    /// thread. The layer uses three BGRA8Unorm drawables, explicit drawable
    /// sizing and timeout-enabled acquisition. Xenora does not create or own
    /// the windowing object here.
    pub fn new_layer_presenter(
        &self,
        width: usize,
        height: usize,
    ) -> Result<MetalPresenter, MetalError> {
        validate_present_extent(width, height)?;
        autoreleasepool(|_| {
            let layer = CAMetalLayer::new();
            layer.setDevice(Some(self.device()));
            layer.setPixelFormat(LAYER_PIXEL_FORMAT);
            layer.setFramebufferOnly(false);
            layer.setMaximumDrawableCount(MAX_PRESENT_FRAMES_IN_FLIGHT);
            layer.setAllowsNextDrawableTimeout(true);
            layer.setPresentsWithTransaction(false);
            layer.setDrawableSize(CGSize::new(width as f64, height as f64));
            self.new_presenter(PresentTarget::Layer { layer }, width, height)
        })
    }

    fn new_presenter(
        &self,
        target: PresentTarget,
        width: usize,
        height: usize,
    ) -> Result<MetalPresenter, MetalError> {
        let event = self
            .device()
            .newSharedEvent()
            .ok_or_else(|| MetalError::new("newSharedEvent", "presentation event unavailable"))?;
        event.setSignaledValue(0);
        let initial_owned_texture_bytes = match &target {
            PresentTarget::Headless { ring } => ring
                .iter()
                .map(|texture| texture_rgba8_bytes(texture))
                .sum(),
            PresentTarget::Layer { .. } => 0,
        };
        Ok(MetalPresenter {
            device: Message::retain(self.device()),
            queue: Message::retain(self.queue()),
            event,
            target,
            width,
            height,
            next_sequence: 1,
            retired_sequence: 0,
            submitted: VecDeque::with_capacity(MAX_PRESENT_FRAMES_IN_FLIGHT),
            source_ring: [None, None, None],
            output_ring_extent: None,
            output_ring: [None, None, None],
            pipelines: None,
            post_processor: None,
            last_frame_instant: None,
            stats: PresentationStats {
                owned_texture_bytes: initial_owned_texture_bytes,
                peak_owned_texture_bytes: initial_owned_texture_bytes,
                ..PresentationStats::default()
            },
        })
    }
}

impl MetalPresenter {
    /// Return the configured layer for an AppKit integration, or `None` in
    /// headless mode. The layer must only be attached on the main thread.
    pub fn layer(&self) -> Option<Retained<CAMetalLayer>> {
        match &self.target {
            PresentTarget::Layer { layer } => Some(layer.clone()),
            PresentTarget::Headless { .. } => None,
        }
    }

    pub fn extent(&self) -> (usize, usize) {
        (self.width, self.height)
    }

    pub fn stats(&self) -> &PresentationStats {
        &self.stats
    }

    /// Attach an optional future spatial/temporal post-processor (such as a
    /// MetalFX scaler or frame-interpolation controller).
    pub fn set_post_processor(&mut self, processor: Option<Box<dyn PresentationPostProcessor>>) {
        self.post_processor = processor;
    }

    /// Ensure the reusable cached source texture in slot `(sequence - 1) % 3`
    /// matches `width x height` RGBA8Unorm in Apple unified shared memory.
    fn acquire_reusable_source_texture(
        &mut self,
        sequence: u64,
        width: usize,
        height: usize,
    ) -> Result<Retained<ProtocolObject<dyn MTLTexture>>, MetalError> {
        validate_present_extent(width, height)?;
        let slot = usize::try_from(sequence.saturating_sub(1))
            .map_err(|_| MetalError::new("presentation sequence", "sequence does not fit usize"))?
            % MAX_PRESENT_FRAMES_IN_FLIGHT;
        if let Some(cached) = &self.source_ring[slot]
            && cached.width == width
            && cached.height == height
        {
            self.stats.source_texture_reuses += 1;
            return Ok(cached.texture.clone());
        }
        // SAFETY: Dimensions were validated above and RGBA8Unorm is valid on all Apple GPUs.
        let descriptor = unsafe {
            MTLTextureDescriptor::texture2DDescriptorWithPixelFormat_width_height_mipmapped(
                PRESENT_PIXEL_FORMAT,
                width,
                height,
                false,
            )
        };
        descriptor.setStorageMode(MTLStorageMode::Shared);
        descriptor.setUsage(MTLTextureUsage::ShaderRead);
        let texture = self
            .device
            .newTextureWithDescriptor(&descriptor)
            .ok_or_else(|| {
                MetalError::new(
                    "newTextureWithDescriptor",
                    "reusable source presentation texture allocation failed",
                )
            })?;
        self.stats.source_texture_allocations += 1;
        let old_bytes = self.source_ring[slot]
            .as_ref()
            .map(|cached| texture_rgba8_bytes(&cached.texture))
            .unwrap_or(0);
        let new_bytes = texture_rgba8_bytes(&texture);
        // The allocation succeeds while the old slot texture is still live;
        // record that transient high-water point before exchanging the slot.
        self.stats.peak_owned_texture_bytes = self
            .stats
            .peak_owned_texture_bytes
            .max(self.stats.owned_texture_bytes.saturating_add(new_bytes));
        self.source_ring[slot] = Some(CachedTexture {
            width,
            height,
            texture: texture.clone(),
        });
        self.adjust_owned_texture_bytes(old_bytes, new_bytes);
        Ok(texture)
    }

    /// Reconfigure the bounded offscreen output ring. Every prior submission is
    /// retired first so no in-flight command can still read a texture released
    /// by the exchange. Reconfiguration is intentionally rare; ordinary frame
    /// presentation reuses the ring slots.
    fn prepare_output_ring(&mut self, width: usize, height: usize) -> Result<(), MetalError> {
        validate_present_extent(width, height)?;
        if self.output_ring_extent == Some((width, height)) {
            return Ok(());
        }
        self.retire_through(self.next_sequence.saturating_sub(1))?;
        let old_bytes = self
            .output_ring
            .iter()
            .flatten()
            .map(|cached| texture_rgba8_bytes(&cached.texture))
            .sum();
        self.output_ring = [None, None, None];
        self.output_ring_extent = Some((width, height));
        self.stats.output_ring_reconfigures += 1;
        self.adjust_owned_texture_bytes(old_bytes, 0);
        Ok(())
    }

    fn acquire_reusable_output_texture(
        &mut self,
        sequence: u64,
        width: usize,
        height: usize,
    ) -> Result<Retained<ProtocolObject<dyn MTLTexture>>, MetalError> {
        self.prepare_output_ring(width, height)?;
        let slot = usize::try_from(sequence.saturating_sub(1))
            .map_err(|_| MetalError::new("presentation sequence", "sequence does not fit usize"))?
            % MAX_PRESENT_FRAMES_IN_FLIGHT;
        if let Some(cached) = &self.output_ring[slot] {
            self.stats.output_texture_reuses += 1;
            return Ok(cached.texture.clone());
        }
        // SAFETY: Dimensions were validated above and RGBA8Unorm is renderable on Apple GPUs.
        let descriptor = unsafe {
            MTLTextureDescriptor::texture2DDescriptorWithPixelFormat_width_height_mipmapped(
                PRESENT_PIXEL_FORMAT,
                width,
                height,
                false,
            )
        };
        descriptor.setStorageMode(MTLStorageMode::Shared);
        descriptor.setUsage(MTLTextureUsage::RenderTarget | MTLTextureUsage::ShaderRead);
        let texture = self
            .device
            .newTextureWithDescriptor(&descriptor)
            .ok_or_else(|| {
                MetalError::new(
                    "newTextureWithDescriptor",
                    "offscreen output presentation texture allocation failed",
                )
            })?;
        self.stats.output_texture_allocations += 1;
        let new_bytes = texture_rgba8_bytes(&texture);
        self.output_ring[slot] = Some(CachedTexture {
            width,
            height,
            texture: texture.clone(),
        });
        self.adjust_owned_texture_bytes(0, new_bytes);
        Ok(texture)
    }

    fn adjust_owned_texture_bytes(&mut self, old_bytes: u64, new_bytes: u64) {
        self.stats.owned_texture_bytes = self
            .stats
            .owned_texture_bytes
            .saturating_sub(old_bytes)
            .saturating_add(new_bytes);
        self.stats.peak_owned_texture_bytes = self
            .stats
            .peak_owned_texture_bytes
            .max(self.stats.owned_texture_bytes);
    }

    fn ensure_pipelines(&mut self) -> Result<&PresentPipelines, MetalError> {
        if self.pipelines.is_none() {
            let options = compile_options()?;
            let source = NSString::from_str(PRESENT_SHADER_SOURCE);
            let library = self
                .device
                .newLibraryWithSource_options_error(&source, Some(&options))
                .map_err(|error| {
                    MetalError::new(
                        "newLibraryWithSource",
                        error.localizedDescription().to_string(),
                    )
                })?;
            let vertex = find_function(&library, "xenora_present_vertex")?;
            let fragment = find_function(&library, "xenora_present_fragment")?;
            let build_pso = |format: MTLPixelFormat| -> Result<
                Retained<ProtocolObject<dyn MTLRenderPipelineState>>,
                MetalError,
            > {
                let desc = MTLRenderPipelineDescriptor::new();
                desc.setVertexFunction(Some(&vertex));
                desc.setFragmentFunction(Some(&fragment));
                // SAFETY: slot 0 is the single color attachment.
                unsafe {
                    desc.colorAttachments()
                        .objectAtIndexedSubscript(0)
                        .setPixelFormat(format);
                }
                self.device
                    .newRenderPipelineStateWithDescriptor_error(&desc)
                    .map_err(|error| {
                        MetalError::new(
                            "newRenderPipelineState",
                            error.localizedDescription().to_string(),
                        )
                    })
            };
            let pipeline_rgba8 = build_pso(PRESENT_PIXEL_FORMAT)?;
            let pipeline_bgra8 = build_pso(LAYER_PIXEL_FORMAT)?;
            let sampler_nearest = MetalSampler::new(&self.device, SamplerDesc::nearest_clamp())?;
            let sampler_bilinear = MetalSampler::new(
                &self.device,
                SamplerDesc {
                    min_filter: FilterMode::Linear,
                    mag_filter: FilterMode::Linear,
                    ..SamplerDesc::nearest_clamp()
                },
            )?;
            self.pipelines = Some(PresentPipelines {
                pipeline_rgba8,
                pipeline_bgra8,
                sampler_nearest,
                sampler_bilinear,
            });
        }
        Ok(self.pipelines.as_ref().expect("initialized above"))
    }

    /// Resize the surface after every submitted frame has completed. Headless
    /// textures are recreated as a bounded ring; a layer receives a new explicit
    /// drawable size. Waiting here preserves the three-frame bound across the
    /// exchange rather than adding a new ring beside the old in-flight ring.
    ///
    /// A layer may be resized to a zero width or height to represent a minimized
    /// or invisible native view. Acquisition then exercises the bounded drawable
    /// loss path instead of treating minimization as a fatal backend error.
    /// Headless rings do not have a meaningful zero-sized target and reject it.
    pub fn resize(&mut self, width: usize, height: usize) -> Result<(), MetalError> {
        validate_resize_extent(
            matches!(self.target, PresentTarget::Headless { .. }),
            width,
            height,
        )?;
        self.retire_through(self.next_sequence.saturating_sub(1))?;
        let mut replaced_bytes = None;
        autoreleasepool(|_| {
            match &mut self.target {
                PresentTarget::Headless { ring } => {
                    let old_bytes = ring
                        .iter()
                        .map(|texture| texture_rgba8_bytes(texture))
                        .sum();
                    let new_ring = new_present_textures(&self.device, width, height)?;
                    let new_bytes = new_ring
                        .iter()
                        .map(|texture| texture_rgba8_bytes(texture))
                        .sum();
                    *ring = new_ring;
                    replaced_bytes = Some((old_bytes, new_bytes));
                }
                PresentTarget::Layer { layer } => {
                    layer.setDrawableSize(CGSize::new(width as f64, height as f64));
                }
            }
            self.width = width;
            self.height = height;
            self.stats.resizes += 1;
            if let Some((old_bytes, new_bytes)) = replaced_bytes {
                // `new_present_textures` completes before the old ring is
                // exchanged, so allocation transiently owns both rings.
                self.stats.peak_owned_texture_bytes = self
                    .stats
                    .peak_owned_texture_bytes
                    .max(self.stats.owned_texture_bytes.saturating_add(new_bytes));
                self.adjust_owned_texture_bytes(old_bytes, new_bytes);
            }
            Ok(())
        })
    }

    /// Acquire the next frame after enforcing the bounded frames-in-flight
    /// timeline. A layer whose drawable is temporarily unavailable returns an
    /// explicit error instead of blocking forever.
    pub fn acquire_frame(&mut self) -> Result<PresentFrame<'_>, MetalError> {
        autoreleasepool(|_| {
            let sequence = self.next_sequence;
            if sequence > MAX_PRESENT_FRAMES_IN_FLIGHT as u64 {
                let required = sequence - MAX_PRESENT_FRAMES_IN_FLIGHT as u64;
                self.retire_through(required)?;
            }
            if self.width == 0 || self.height == 0 {
                return Err(MetalError::new(
                    "nextDrawable",
                    "zero-sized layer has no drawable",
                ));
            }

            let command = self.queue.commandBuffer().ok_or_else(|| {
                MetalError::new(
                    "commandBuffer",
                    "presentation command buffer creation failed",
                )
            })?;
            // Commands on a queue may overlap: each presentation depends on
            // the prior event signal so a later sequence cannot bypass it.
            if sequence > 1 {
                command.encodeWaitForEvent_value((*self.event).as_ref(), sequence - 1);
            }
            let (texture, drawable) = match &mut self.target {
                PresentTarget::Headless { ring } => {
                    let index = (usize::try_from(sequence - 1).map_err(|_| {
                        MetalError::new("presentation sequence", "sequence does not fit usize")
                    })?) % ring.len();
                    (ring[index].clone(), None)
                }
                PresentTarget::Layer { layer } => {
                    if !layer.allowsNextDrawableTimeout()
                        || layer.device().is_none_or(|device| {
                            !std::ptr::eq(Retained::as_ptr(&device), &*self.device)
                        })
                        || layer.pixelFormat() != LAYER_PIXEL_FORMAT
                    {
                        return Err(MetalError::new(
                            "nextDrawable",
                            "layer no longer has the configured device, format or timeout",
                        ));
                    }
                    let drawable = layer.nextDrawable().ok_or_else(|| {
                        MetalError::new(
                            "nextDrawable",
                            "CAMetalLayer returned no drawable before its timeout",
                        )
                    })?;
                    let texture = drawable.texture();
                    if !std::ptr::eq(Retained::as_ptr(&texture.device()), &*self.device)
                        || texture.pixelFormat() != LAYER_PIXEL_FORMAT
                        || texture.width() != self.width
                        || texture.height() != self.height
                    {
                        return Err(MetalError::new(
                            "nextDrawable",
                            "drawable does not match configured device, format or extent",
                        ));
                    }
                    (texture, Some(drawable))
                }
            };

            Ok(PresentFrame {
                presenter: self,
                sequence,
                texture,
                drawable,
                command,
            })
        })
    }

    /// Whether every acquired frame that reached submission has completed.
    /// Cancelled unsubmitted frames reuse their sequence number and therefore
    /// do not count as pending submissions.
    pub fn all_submissions_completed(&self) -> bool {
        self.completed_sequence() == self.next_sequence.saturating_sub(1)
    }

    /// Highest contiguous frame number with both a signaled event and a
    /// successful terminal command status. A later signal alone cannot advance
    /// this value past a failed or unfinished command.
    pub fn completed_sequence(&self) -> u64 {
        let signaled = self.event.signaledValue();
        let mut completed = self.retired_sequence;
        for frame in &self.submitted {
            if frame.sequence != completed + 1
                || frame.sequence > signaled
                || frame.command.status() != MTLCommandBufferStatus::Completed
            {
                break;
            }
            completed = frame.sequence;
        }
        completed
    }

    /// Wait until every submitted frame has completed successfully on the GPU.
    /// A frame dropped before submission does not leave a sequence hole. A
    /// timeout leaves the tracked commands intact for a later retry; a command
    /// error remains visible on later waits and prevents unsafe ring reuse.
    pub fn flush(&self) -> Result<(), MetalError> {
        let submitted = self.next_sequence.saturating_sub(1);
        self.wait_for_frame(submitted)
    }

    fn retire_through(&mut self, sequence: u64) -> Result<(), MetalError> {
        self.wait_for_frame(sequence)?;
        while self
            .submitted
            .front()
            .is_some_and(|frame| frame.sequence <= sequence)
        {
            let frame = self.submitted.pop_front().expect("front checked above");
            self.retired_sequence = frame.sequence;
        }
        Ok(())
    }

    fn wait_for_frame(&self, sequence: u64) -> Result<(), MetalError> {
        if sequence <= self.retired_sequence {
            return Ok(());
        }
        let started = Instant::now();
        loop {
            let signaled = self.event.signaledValue();
            let mut completed = self.retired_sequence;
            // Check every relevant command, even if a later shared-event value
            // already signaled. The signal can precede terminal command status.
            for frame in self
                .submitted
                .iter()
                .take_while(|frame| frame.sequence <= sequence)
            {
                let status = frame.command.status();
                if status == MTLCommandBufferStatus::Error {
                    check_command_status(&frame.command, status)?;
                }
                if frame.sequence == completed + 1
                    && frame.sequence <= signaled
                    && status == MTLCommandBufferStatus::Completed
                {
                    completed = frame.sequence;
                }
            }
            if completed == sequence {
                return Ok(());
            }
            let elapsed = started.elapsed();
            if elapsed >= PRESENT_WAIT_TIMEOUT {
                return Err(MetalError::new(
                    "presentation wait",
                    format!(
                        "frame {sequence} did not complete within {PRESENT_WAIT_TIMEOUT:?} (waited {elapsed:?})"
                    ),
                ));
            }
            let remaining = PRESENT_WAIT_TIMEOUT.saturating_sub(elapsed);
            // Poll actual command status even before the event is signaled;
            // this does not require a newer runtime's event-wait selector.
            sleep(remaining.min(Duration::from_millis(1)));
        }
    }

    /// Test support: read tightly packed RGBA8 bytes from a completed headless
    /// texture. A resized presenter does not reinterpret older rings.
    ///
    /// # Safety
    /// The caller must ensure that every GPU write to the texture has completed
    /// and that no CPU or GPU access can modify it during the readback. In
    /// particular, a later acquire may reuse a retained ring texture.
    #[doc(hidden)]
    pub unsafe fn read_texture_rgba8(
        texture: &ProtocolObject<dyn MTLTexture>,
        width: usize,
        height: usize,
    ) -> Result<Vec<u8>, MetalError> {
        validate_present_extent(width, height)?;
        if texture.width() != width
            || texture.height() != height
            || texture.pixelFormat() != PRESENT_PIXEL_FORMAT
            || texture.storageMode() != MTLStorageMode::Shared
            || texture.textureType() != MTLTextureType::Type2D
            || texture.sampleCount() != 1
            || texture.arrayLength() != 1
            || texture.depth() != 1
            || texture.mipmapLevelCount() != 1
            || texture.isFramebufferOnly()
        {
            return Err(MetalError::new(
                "presentation readback",
                "expected a shared, single-sample RGBA8 2D texture of the exact extent",
            ));
        }
        let mut output = vec![0; width * height * 4];
        let region = objc2_metal::MTLRegion {
            origin: objc2_metal::MTLOrigin { x: 0, y: 0, z: 0 },
            size: objc2_metal::MTLSize {
                width,
                height,
                depth: 1,
            },
        };
        // SAFETY: Shared-texture GPU writes must already be complete because the
        // frame was retired through the presentation event. The output allocation
        // is exactly width*height*4 bytes and rows are tightly packed.
        unsafe {
            texture.getBytes_bytesPerRow_fromRegion_mipmapLevel(
                NonNull::from(output.as_mut_slice()).cast(),
                width * 4,
                region,
                0,
            );
        }
        Ok(output)
    }
}

impl PresentFrame<'_> {
    pub fn sequence(&self) -> u64 {
        self.sequence
    }

    /// The render target for inspection. A retained texture may be reused
    /// by later acquisitions; the presenter supplies a validated clear.
    pub fn texture(&self) -> &ProtocolObject<dyn MTLTexture> {
        &self.texture
    }

    /// Encode a full-frame clear in the frame's command buffer. `color` is
    /// RGBA8 and is converted to normalized floating-point channels.
    pub fn encode_clear(&self, color: [u8; 4]) -> Result<(), MetalError> {
        autoreleasepool(|_| {
            let pass = MTLRenderPassDescriptor::renderPassDescriptor();
            // SAFETY: The pass has one color attachment at slot zero.
            let attachment = unsafe { pass.colorAttachments().objectAtIndexedSubscript(0) };
            attachment.setTexture(Some(&self.texture));
            attachment.setLoadAction(MTLLoadAction::Clear);
            attachment.setStoreAction(MTLStoreAction::Store);
            let [red, green, blue, alpha] = color.map(|component| f64::from(component) / 255.0);
            attachment.setClearColor(MTLClearColor {
                red,
                green,
                blue,
                alpha,
            });
            let encoder = self
                .command
                .renderCommandEncoderWithDescriptor(&pass)
                .ok_or_else(|| {
                    MetalError::new(
                        "renderCommandEncoderWithDescriptor",
                        "presentation clear encoder creation failed",
                    )
                })?;
            encoder.endEncoding();
            Ok(())
        })
    }

    /// Encode an upload of tightly packed RGBA8 texels into the frame's target
    /// texture over a Metal blit encoder, converting pixel channel order if the
    /// underlying layer drawable uses BGRA8Unorm.
    pub fn encode_upload_rgba8(&self, rgba8: &[u8]) -> Result<(), MetalError> {
        let width = self.texture.width();
        let height = self.texture.height();
        let expected = width
            .checked_mul(height)
            .and_then(|n| n.checked_mul(4))
            .ok_or_else(|| MetalError::new("encode_upload_rgba8", "extent overflow"))?;
        if rgba8.len() != expected || expected == 0 {
            return Err(MetalError::new(
                "encode_upload_rgba8",
                "pixel buffer byte length does not match frame extent",
            ));
        }
        let converted;
        let source_bytes = if self.texture.pixelFormat() == LAYER_PIXEL_FORMAT {
            let mut bgra = Vec::with_capacity(rgba8.len());
            for px in rgba8.as_chunks::<4>().0 {
                bgra.extend_from_slice(&[px[2], px[1], px[0], px[3]]);
            }
            converted = bgra;
            converted.as_slice()
        } else {
            rgba8
        };
        autoreleasepool(|_| {
            let ptr = NonNull::new(source_bytes.as_ptr().cast_mut().cast::<c_void>())
                .ok_or_else(|| MetalError::new("encode_upload_rgba8", "null source slice"))?;
            // SAFETY: `ptr` references `source_bytes.len()` initialized bytes and Metal
            // copies them during buffer creation.
            let staging = unsafe {
                self.presenter.device.newBufferWithBytes_length_options(
                    ptr,
                    source_bytes.len(),
                    MTLResourceOptions::StorageModeShared,
                )
            }
            .ok_or_else(|| {
                MetalError::new("newBufferWithBytes", "staging buffer creation failed")
            })?;
            let blit = self.command.blitCommandEncoder().ok_or_else(|| {
                MetalError::new(
                    "blitCommandEncoder",
                    "presentation blit encoder creation failed",
                )
            })?;
            let row_bytes = width * 4;
            // SAFETY: Staging buffer is `row_bytes * height` tightly packed bytes matching
            // the target texture's extent and slice 0 level 0.
            unsafe {
                blit.copyFromBuffer_sourceOffset_sourceBytesPerRow_sourceBytesPerImage_sourceSize_toTexture_destinationSlice_destinationLevel_destinationOrigin(
                    &staging,
                    0,
                    row_bytes,
                    row_bytes * height,
                    MTLSize {
                        width,
                        height,
                        depth: 1,
                    },
                    &self.texture,
                    0,
                    0,
                    MTLOrigin { x: 0, y: 0, z: 0 },
                );
            }
            blit.endEncoding();
            Ok(())
        })
    }

    /// Upload an independent guest RGBA8 frame of `src_width x src_height` into
    /// a triple-buffered unified-memory Metal texture and composite/scale it on
    /// the GPU into the presentation target (`BGRA8Unorm` drawable or `RGBA8Unorm`
    /// headless texture), avoiding CPU-side scaling, CPU RGBA->BGRA swizzles,
    /// and per-frame staging buffer allocations.
    pub fn encode_present_rgba8_scaled(
        &mut self,
        rgba8: &[u8],
        src_width: usize,
        src_height: usize,
        filter: UpscaleFilter,
        aspect_fit: Option<(usize, usize)>,
    ) -> Result<PresentationStageDesc, MetalError> {
        self.encode_present_rgba8_scaled_with_options(
            rgba8,
            src_width,
            src_height,
            PresentationEncodeOptions {
                filter,
                aspect_fit,
                ..PresentationEncodeOptions::default()
            },
        )
    }

    /// Encode presentation with an explicit output-resolution stage. When
    /// `options.output_extent` differs from the physical target, the GPU first
    /// scales the guest image into a bounded RGBA8 output-texture ring and then
    /// composites that texture into the drawable while preserving the output
    /// aspect ratio. When the extents match, no unnecessary intermediate
    /// texture or pass is used.
    pub fn encode_present_rgba8_scaled_with_options(
        &mut self,
        rgba8: &[u8],
        src_width: usize,
        src_height: usize,
        options: PresentationEncodeOptions,
    ) -> Result<PresentationStageDesc, MetalError> {
        let started = Instant::now();
        validate_present_extent(src_width, src_height)?;
        let expected = src_width
            .checked_mul(src_height)
            .and_then(|n| n.checked_mul(4))
            .ok_or_else(|| {
                MetalError::new("encode_present_rgba8_scaled", "source extent overflow")
            })?;
        if rgba8.len() != expected {
            return Err(MetalError::new(
                "encode_present_rgba8_scaled",
                "pixel buffer byte length does not match source extent",
            ));
        }
        estimate_rgba8_texture_bytes(src_width, src_height)?;

        let dst_width = self.texture.width();
        let dst_height = self.texture.height();
        let output_extent = options.output_extent.unwrap_or((dst_width, dst_height));
        validate_present_extent(output_extent.0, output_extent.1)?;
        estimate_rgba8_texture_bytes(output_extent.0, output_extent.1)?;
        let extent_chain = PresentationExtentChain::for_guest_controlled(
            (src_width, src_height),
            output_extent,
            (dst_width, dst_height),
            options.window_logical_extent,
        )?;
        let scaling_path = if extent_chain.uses_offscreen_output() {
            PresentationScalingPath::OffscreenOutput
        } else {
            PresentationScalingPath::Direct
        };
        if let Some((num, den)) = options.aspect_fit
            && (num == 0 || den == 0)
        {
            return Err(MetalError::new(
                "encode_present_rgba8_scaled",
                format!("invalid zero aspect ratio {num}:{den}"),
            ));
        }
        let viewport_rect = match options.aspect_fit {
            Some((num, den)) if scaling_path == PresentationScalingPath::Direct => {
                fit_aspect_rect(dst_width, dst_height, num, den)
            }
            Some((num, den)) => fit_aspect_rect(output_extent.0, output_extent.1, num, den),
            None if scaling_path == PresentationScalingPath::Direct => {
                (0, 0, dst_width, dst_height)
            }
            None => (0, 0, output_extent.0, output_extent.1),
        };
        let sequence = self.sequence;
        let now = Instant::now();
        let delta_time_ns = self
            .presenter
            .last_frame_instant
            .and_then(|prev| now.checked_duration_since(prev))
            .map(|d| u64::try_from(d.as_nanos()).unwrap_or(u64::MAX))
            .unwrap_or(0);
        self.presenter.last_frame_instant = Some(now);

        let stage = PresentationStageDesc {
            source_extent: (src_width, src_height),
            target_extent: (dst_width, dst_height),
            viewport: viewport_rect,
            filter: options.filter,
            sequence,
            temporal_jitter: [0.0, 0.0],
            delta_time_ns,
            extent_chain,
            scaling_path,
        };
        if let Some(processor) = self.presenter.post_processor.as_mut() {
            processor.prepare(&stage)?;
        }

        let src_texture = self
            .presenter
            .acquire_reusable_source_texture(sequence, src_width, src_height)?;
        let row_bytes = src_width * 4;
        let region = MTLRegion {
            origin: MTLOrigin { x: 0, y: 0, z: 0 },
            size: MTLSize {
                width: src_width,
                height: src_height,
                depth: 1,
            },
        };
        let ptr = NonNull::new(rgba8.as_ptr().cast_mut().cast::<c_void>())
            .ok_or_else(|| MetalError::new("encode_present_rgba8_scaled", "null source slice"))?;
        // SAFETY: `acquire_frame()` retired `sequence - MAX_PRESENT_FRAMES_IN_FLIGHT`,
        // so this ring slot texture is idle on the GPU, and `rgba8` is `row_bytes * src_height`.
        unsafe {
            src_texture.replaceRegion_mipmapLevel_withBytes_bytesPerRow(region, 0, ptr, row_bytes);
        }

        let output_texture = if scaling_path == PresentationScalingPath::OffscreenOutput {
            Some(self.presenter.acquire_reusable_output_texture(
                sequence,
                output_extent.0,
                output_extent.1,
            )?)
        } else {
            None
        };
        self.presenter.ensure_pipelines()?;
        let (pipeline_rgba8, pipeline_bgra8, sampler) = {
            let pipelines = self.presenter.pipelines.as_ref().expect("ensured above");
            (
                pipelines.pipeline_rgba8.clone(),
                pipelines.pipeline_bgra8.clone(),
                match options.filter {
                    UpscaleFilter::Bilinear => pipelines.sampler_bilinear.clone(),
                    UpscaleFilter::Nearest => pipelines.sampler_nearest.clone(),
                },
            )
        };
        let target_pipeline = |format: MTLPixelFormat| {
            if format == LAYER_PIXEL_FORMAT {
                pipeline_bgra8.clone()
            } else {
                pipeline_rgba8.clone()
            }
        };

        if let Some(output_texture) = output_texture {
            encode_scale_pass(
                &self.command,
                &src_texture,
                &output_texture,
                viewport_rect,
                &pipeline_rgba8,
                sampler.raw(),
            )?;
            let final_viewport =
                fit_aspect_rect(dst_width, dst_height, output_extent.0, output_extent.1);
            encode_scale_pass(
                &self.command,
                &output_texture,
                &self.texture,
                final_viewport,
                &target_pipeline(self.texture.pixelFormat()),
                sampler.raw(),
            )?;
            self.presenter.stats.offscreen_output_passes += 1;
        } else {
            encode_scale_pass(
                &self.command,
                &src_texture,
                &self.texture,
                viewport_rect,
                &target_pipeline(self.texture.pixelFormat()),
                sampler.raw(),
            )?;
            self.presenter.stats.direct_present_passes += 1;
        }

        let elapsed_ns = u64::try_from(started.elapsed().as_nanos()).unwrap_or(u64::MAX);
        self.presenter.stats.total_encode_ns = self
            .presenter
            .stats
            .total_encode_ns
            .saturating_add(elapsed_ns);
        self.presenter.stats.max_encode_ns = self.presenter.stats.max_encode_ns.max(elapsed_ns);
        self.presenter.stats.last_source_extent = (src_width, src_height);
        self.presenter.stats.last_target_extent = (dst_width, dst_height);
        self.presenter.stats.last_output_extent = output_extent;
        Ok(stage)
    }

    /// Finish the frame, present it when layer-backed, signal the frame
    /// sequence and commit the command buffer. This method does not wait for
    /// GPU completion; the next acquire enforces the three-frame bound.
    pub fn finish(self) -> Result<PresentedFrame, MetalError> {
        self.finish_inner(false)
    }

    /// Finish the frame and wait for its GPU completion, surfacing Metal
    /// command errors before exact readback.
    pub fn finish_and_wait(self) -> Result<PresentedFrame, MetalError> {
        self.finish_inner(true)
    }

    fn finish_inner(self, wait: bool) -> Result<PresentedFrame, MetalError> {
        autoreleasepool(|_| {
            if let Some(drawable) = &self.drawable {
                // CAMetalDrawable implements MTLDrawable. Presenting through the
                // command buffer orders presentation after the encoded render pass
                // on Metal's submission timeline.
                self.command.presentDrawable(drawable.as_ref());
            }
            self.command
                .encodeSignalEvent_value((*self.presenter.event).as_ref(), self.sequence);
            let next_sequence =
                self.presenter.next_sequence.checked_add(1).ok_or_else(|| {
                    MetalError::new("presentation sequence", "sequence overflowed")
                })?;
            debug_assert!(self.presenter.submitted.len() < MAX_PRESENT_FRAMES_IN_FLIGHT);
            self.presenter.submitted.push_back(SubmittedFrame {
                sequence: self.sequence,
                command: self.command.clone(),
            });
            self.command.commit();
            self.presenter.next_sequence = next_sequence;
            self.presenter.stats.frames_submitted += 1;
            if wait {
                self.presenter.retire_through(self.sequence)?;
            }
            Ok(PresentedFrame {
                sequence: self.sequence,
                texture: self.texture.clone(),
            })
        })
    }
}

fn encode_scale_pass(
    command: &ProtocolObject<dyn MTLCommandBuffer>,
    source: &ProtocolObject<dyn MTLTexture>,
    target: &ProtocolObject<dyn MTLTexture>,
    viewport_rect: (usize, usize, usize, usize),
    pipeline: &ProtocolObject<dyn MTLRenderPipelineState>,
    sampler: &ProtocolObject<dyn MTLSamplerState>,
) -> Result<(), MetalError> {
    autoreleasepool(|_| {
        let pass = MTLRenderPassDescriptor::renderPassDescriptor();
        // SAFETY: slot 0 is the target attachment.
        let attachment = unsafe { pass.colorAttachments().objectAtIndexedSubscript(0) };
        attachment.setTexture(Some(target));
        attachment.setLoadAction(MTLLoadAction::Clear);
        attachment.setStoreAction(MTLStoreAction::Store);
        attachment.setClearColor(MTLClearColor {
            red: 0.0,
            green: 0.0,
            blue: 0.0,
            alpha: 1.0,
        });
        let encoder = command
            .renderCommandEncoderWithDescriptor(&pass)
            .ok_or_else(|| {
                MetalError::new(
                    "renderCommandEncoderWithDescriptor",
                    "presentation scale pass creation failed",
                )
            })?;
        encoder.setRenderPipelineState(pipeline);
        let (vx, vy, vw, vh) = viewport_rect;
        encoder.setViewport(MTLViewport {
            originX: vx as f64,
            originY: vy as f64,
            width: vw as f64,
            height: vh as f64,
            znear: 0.0,
            zfar: 1.0,
        });
        encoder.setScissorRect(MTLScissorRect {
            x: vx,
            y: vy,
            width: vw,
            height: vh,
        });
        // SAFETY: fragment texture 0 and sampler 0 match `xenora_present_fragment`.
        unsafe {
            encoder.setFragmentTexture_atIndex(Some(source), 0);
            encoder.setFragmentSamplerState_atIndex(Some(sampler), 0);
            encoder.drawPrimitives_vertexStart_vertexCount(MTLPrimitiveType::Triangle, 0, 3);
        }
        encoder.endEncoding();
        Ok(())
    })
}

fn texture_rgba8_bytes(texture: &ProtocolObject<dyn MTLTexture>) -> u64 {
    (texture.width() as u64)
        .saturating_mul(texture.height() as u64)
        .saturating_mul(4)
}

fn validate_present_extent(width: usize, height: usize) -> Result<(), MetalError> {
    validate_extent(false, width, height)
}

fn validate_resize_extent(headless: bool, width: usize, height: usize) -> Result<(), MetalError> {
    validate_extent(!headless, width, height)
}

fn validate_extent(allow_zero: bool, width: usize, height: usize) -> Result<(), MetalError> {
    let zero_invalid = !allow_zero && (width == 0 || height == 0);
    if !zero_invalid && width <= MAX_PRESENT_DIMENSION && height <= MAX_PRESENT_DIMENSION {
        return Ok(());
    }
    Err(MetalError::new(
        "presentation bounds",
        format!(
            "expected dimensions in {}..={MAX_PRESENT_DIMENSION}, got {width}x{height}",
            if allow_zero { "0" } else { "1" }
        ),
    ))
}

fn new_present_textures(
    device: &ProtocolObject<dyn MTLDevice>,
    width: usize,
    height: usize,
) -> Result<Vec<Retained<ProtocolObject<dyn MTLTexture>>>, MetalError> {
    // SAFETY: Dimensions are validated and RGBA8Unorm is renderable on Apple
    // family devices. The descriptor is temporary and fully initialized.
    let descriptor = unsafe {
        MTLTextureDescriptor::texture2DDescriptorWithPixelFormat_width_height_mipmapped(
            PRESENT_PIXEL_FORMAT,
            width,
            height,
            false,
        )
    };
    descriptor.setStorageMode(MTLStorageMode::Shared);
    descriptor.setUsage(MTLTextureUsage::RenderTarget | MTLTextureUsage::ShaderRead);
    (0..MAX_PRESENT_FRAMES_IN_FLIGHT)
        .map(|_| {
            device.newTextureWithDescriptor(&descriptor).ok_or_else(|| {
                MetalError::new(
                    "newTextureWithDescriptor",
                    "presentation texture allocation failed",
                )
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolution_presets_maintain_16_by_9_and_default_to_1080p() {
        assert_eq!(PresentationResolution::default().extent(), (1920, 1080));
        assert_eq!(PresentationPreset::P720.extent(), (1280, 720));
        assert_eq!(PresentationPreset::P1080.extent(), (1920, 1080));
        assert_eq!(PresentationPreset::P1440.extent(), (2560, 1440));
        assert_eq!(PresentationPreset::P1800.extent(), (3200, 1800));
        assert_eq!(PresentationPreset::P2160.extent(), (3840, 2160));
        for preset in PresentationPreset::ALL {
            assert_eq!(PresentationPreset::parse(preset.name()), Some(preset));
            let (width, height) = preset.extent();
            assert!(is_16_by_9(width, height));
        }
        assert_eq!(
            PresentationPreset::parse("4k"),
            Some(PresentationPreset::P2160)
        );
        assert_eq!(PresentationPreset::P2160.name(), "2160p");
        assert_eq!(
            estimate_rgba8_texture_bytes(3840, 2160).unwrap(),
            33_177_600
        );
        assert!(estimate_rgba8_texture_bytes(usize::MAX, 2).is_err());
        assert!(is_16_by_9(1920, 1080));
        assert!(is_16_by_9(2560, 1440));
        assert!(!is_16_by_9(64, 64));
        assert_eq!(fit_aspect_rect(1920, 1080, 16, 9), (0, 0, 1920, 1080));
        assert_eq!(fit_aspect_rect(2560, 1440, 16, 9), (0, 0, 2560, 1440));
        // 16:10 display (2560x1600) letterboxes cleanly to 2560x1440 centered at y=80.
        assert_eq!(fit_aspect_rect(2560, 1600, 16, 9), (0, 80, 2560, 1440));
        // Ultrawide display (3440x1440) pillarboxes cleanly to 2560x1440 centered at x=440.
        assert_eq!(fit_aspect_rect(3440, 1440, 16, 9), (440, 0, 2560, 1440));
        assert_eq!(retina_drawable_extent(960.0, 540.0, 2.0), (1920, 1080));
        assert_eq!(retina_drawable_extent(1280.0, 720.0, 2.0), (2560, 1440));
        assert_eq!(retina_drawable_extent(2560.0, 1440.0, 2.0), (4096, 2304));
    }

    #[test]
    fn encode_upload_rgba8_rejects_mismatched_byte_count() {
        let Ok(gpu) = NativeCompute::new() else {
            return;
        };
        let mut presenter = gpu.new_headless_presenter(4, 4).unwrap();
        let frame = presenter.acquire_frame().unwrap();
        let err = frame.encode_upload_rgba8(&[0u8; 16]).unwrap_err();
        assert!(
            err.to_string()
                .contains("pixel buffer byte length does not match frame extent")
        );
    }

    #[test]
    #[ignore = "requires native Metal on Apple Silicon"]
    fn headless_presenter_uploads_and_reads_back_sequential_frames() {
        let gpu = NativeCompute::new().unwrap();
        let mut presenter = gpu.new_headless_presenter(2, 2).unwrap();
        let frame1_pixels = [
            255, 0, 0, 255, 0, 255, 0, 255, 0, 0, 255, 255, 255, 255, 0, 255,
        ];
        let frame1 = presenter.acquire_frame().unwrap();
        frame1.encode_upload_rgba8(&frame1_pixels).unwrap();
        let p1 = frame1.finish_and_wait().unwrap();
        assert_eq!(p1.sequence, 1);
        let read1 = unsafe { MetalPresenter::read_texture_rgba8(&p1.texture, 2, 2) }.unwrap();
        assert_eq!(read1, frame1_pixels);

        presenter.resize(4, 1).unwrap();
        let frame2_pixels = [
            12, 34, 56, 255, 78, 90, 123, 255, 200, 100, 50, 255, 1, 2, 3, 255,
        ];
        let frame2 = presenter.acquire_frame().unwrap();
        frame2.encode_upload_rgba8(&frame2_pixels).unwrap();
        let p2 = frame2.finish_and_wait().unwrap();
        assert_eq!(p2.sequence, 2);
        let read2 = unsafe { MetalPresenter::read_texture_rgba8(&p2.texture, 4, 1) }.unwrap();
        assert_eq!(read2, frame2_pixels);
    }
}
