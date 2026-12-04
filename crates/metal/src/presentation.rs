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
    MTLCommandEncoder, MTLCommandQueue, MTLDevice, MTLDrawable, MTLLoadAction, MTLOrigin,
    MTLPixelFormat, MTLPrimitiveType, MTLRegion, MTLRenderCommandEncoder, MTLRenderPassDescriptor,
    MTLRenderPipelineDescriptor, MTLRenderPipelineState, MTLResource, MTLResourceOptions,
    MTLScissorRect, MTLSharedEvent, MTLSize, MTLStorageMode, MTLStoreAction, MTLTexture,
    MTLTextureDescriptor, MTLTextureType, MTLTextureUsage, MTLViewport,
};
use objc2_quartz_core::{CAMetalDrawable, CAMetalLayer};
use xenora_texture::{FilterMode, SamplerDesc};

use crate::compute::{
    MetalError, NativeCompute, check_command_status, compile_options, find_function,
};
use crate::sampler::MetalSampler;

/// Maximum width or height accepted by the bounded presentation contract.
pub const MAX_PRESENT_DIMENSION: usize = 4096;
/// Default native Metal presentation width (1080p Full HD, 16:9).
pub const DEFAULT_PRESENT_WIDTH: usize = 1920;
/// Default native Metal presentation height (1080p Full HD, 16:9).
pub const DEFAULT_PRESENT_HEIGHT: usize = 1080;
/// High-quality native Metal presentation width (1440p QHD, 16:9).
pub const HIGH_QUALITY_PRESENT_WIDTH: usize = 2560;
/// High-quality native Metal presentation height (1440p QHD, 16:9).
pub const HIGH_QUALITY_PRESENT_HEIGHT: usize = 1440;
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
    /// 1920 x 1080 (16:9), default.
    P1080,
    /// 2560 x 1440 (16:9), high-quality mode.
    P1440,
}

impl PresentationPreset {
    pub const fn extent(self) -> (usize, usize) {
        match self {
            Self::P1080 => (DEFAULT_PRESENT_WIDTH, DEFAULT_PRESENT_HEIGHT),
            Self::P1440 => (HIGH_QUALITY_PRESENT_WIDTH, HIGH_QUALITY_PRESENT_HEIGHT),
        }
    }

    pub fn parse(name: &str) -> Option<Self> {
        match name {
            "1080p" => Some(Self::P1080),
            "1440p" => Some(Self::P1440),
            _ => None,
        }
    }

    pub const fn name(self) -> &'static str {
        match self {
            Self::P1080 => "1080p",
            Self::P1440 => "1440p",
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

/// Sampling filter applied when scaling an independent guest render target to
/// the native presentation surface.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UpscaleFilter {
    Bilinear,
    Nearest,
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
}

/// Extension trait for optional native post-processing / future MetalFX
/// temporal upscaling or frame interpolation stages.
pub trait PresentationPostProcessor: Send + Sync {
    fn name(&self) -> &'static str;
    fn prepare(&mut self, stage: &PresentationStageDesc) -> Result<(), MetalError>;
}

/// Bounded resource-reuse and frame-timing metrics collected by [`MetalPresenter`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PresentationStats {
    pub frames_submitted: u64,
    pub frames_completed: u64,
    pub frames_gpu_timed: u64,
    pub frames_displayed: u64,
    pub resizes: u64,
    pub source_texture_allocations: u64,
    pub source_texture_reuses: u64,
    pub staging_buffer_allocations: u64,
    pub total_encode_ns: u64,
    pub max_encode_ns: u64,
    pub total_cpu_submit_ns: u64,
    pub max_cpu_submit_ns: u64,
    pub last_cpu_submit_ns: u64,
    pub total_gpu_ns: u64,
    pub max_gpu_ns: u64,
    pub last_gpu_ns: u64,
    pub drawable_acquisitions: u64,
    pub total_drawable_acquire_ns: u64,
    pub max_drawable_acquire_ns: u64,
    pub last_drawable_acquire_ns: u64,
    pub submit_intervals: u64,
    pub total_submit_interval_ns: u64,
    pub max_submit_interval_ns: u64,
    pub last_submit_interval_ns: u64,
    pub first_submit_instant: Option<Instant>,
    pub last_submit_instant: Option<Instant>,
    pub first_completion_observed_instant: Option<Instant>,
    pub last_completion_observed_instant: Option<Instant>,
    pub first_display_time_ns: u64,
    pub last_display_time_ns: u64,
    pub last_source_extent: (usize, usize),
    pub last_target_extent: (usize, usize),
}

impl PresentationStats {
    pub const fn average_encode_ns(&self) -> u64 {
        match self.total_encode_ns.checked_div(self.frames_submitted) {
            Some(value) => value,
            None => 0,
        }
    }

    pub const fn average_cpu_submit_ns(&self) -> u64 {
        match self.total_cpu_submit_ns.checked_div(self.frames_submitted) {
            Some(value) => value,
            None => 0,
        }
    }

    pub const fn average_gpu_ns(&self) -> u64 {
        match self.total_gpu_ns.checked_div(self.frames_gpu_timed) {
            Some(value) => value,
            None => 0,
        }
    }

    pub const fn average_drawable_acquire_ns(&self) -> u64 {
        match self
            .total_drawable_acquire_ns
            .checked_div(self.drawable_acquisitions)
        {
            Some(value) => value,
            None => 0,
        }
    }

    /// Return independently measured submission, observed-completion and
    /// displayed-frame rates. Completion is observed when Xenora retires the
    /// command buffer, so it is an upper-bound host observation rather than an
    /// exact GPU completion timestamp. Display rate uses `presentedTime` samples
    /// only when CoreAnimation reports them; headless presentation reports none.
    pub fn rate_snapshot(&self) -> PresentationRateSnapshot {
        fn instant_rate(count: u64, first: Option<Instant>, last: Option<Instant>) -> Option<f64> {
            if count < 2 {
                return None;
            }
            let elapsed = last?.checked_duration_since(first?)?.as_secs_f64();
            (elapsed > 0.0).then(|| (count - 1) as f64 / elapsed)
        }
        let displayed_elapsed = self
            .last_display_time_ns
            .checked_sub(self.first_display_time_ns)
            .map(|ns| ns as f64 / 1_000_000_000.0)
            .filter(|elapsed| *elapsed > 0.0);
        PresentationRateSnapshot {
            submitted_fps: instant_rate(
                self.frames_submitted,
                self.first_submit_instant,
                self.last_submit_instant,
            ),
            completed_fps: instant_rate(
                self.frames_completed,
                self.first_completion_observed_instant,
                self.last_completion_observed_instant,
            ),
            displayed_fps: if self.frames_displayed >= 2 {
                displayed_elapsed.map(|elapsed| (self.frames_displayed - 1) as f64 / elapsed)
            } else {
                None
            },
        }
    }
}

/// Independently measured presentation rates. These are not guest rendering
/// rates: repeated presentation of one guest frame still increments submission,
/// completion and display counters.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct PresentationRateSnapshot {
    pub submitted_fps: Option<f64>,
    pub completed_fps: Option<f64>,
    pub displayed_fps: Option<f64>,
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
    source_ring: [Option<CachedSourceTexture>; MAX_PRESENT_FRAMES_IN_FLIGHT],
    pipelines: Option<PresentPipelines>,
    post_processor: Option<Box<dyn PresentationPostProcessor>>,
    last_frame_instant: Option<Instant>,
    last_submit_instant: Option<Instant>,
    stats: PresentationStats,
}

struct CachedSourceTexture {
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
    drawable: Option<Retained<ProtocolObject<dyn CAMetalDrawable>>>,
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
            pipelines: None,
            post_processor: None,
            last_frame_instant: None,
            last_submit_instant: None,
            stats: PresentationStats::default(),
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
        self.source_ring[slot] = Some(CachedSourceTexture {
            width,
            height,
            texture: texture.clone(),
        });
        Ok(texture)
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
        autoreleasepool(|_| {
            match &mut self.target {
                PresentTarget::Headless { ring } => {
                    *ring = new_present_textures(&self.device, width, height)?;
                }
                PresentTarget::Layer { layer } => {
                    layer.setDrawableSize(CGSize::new(width as f64, height as f64));
                }
            }
            self.width = width;
            self.height = height;
            self.stats.resizes += 1;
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
            let mut drawable_acquire_ns = None;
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
                    let drawable_started = Instant::now();
                    let drawable = layer.nextDrawable().ok_or_else(|| {
                        MetalError::new(
                            "nextDrawable",
                            "CAMetalLayer returned no drawable before its timeout",
                        )
                    })?;
                    drawable_acquire_ns = Some(drawable_started.elapsed());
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
            if let Some(elapsed) = drawable_acquire_ns {
                let ns = u64::try_from(elapsed.as_nanos()).unwrap_or(u64::MAX);
                self.stats.drawable_acquisitions += 1;
                self.stats.total_drawable_acquire_ns =
                    self.stats.total_drawable_acquire_ns.saturating_add(ns);
                self.stats.max_drawable_acquire_ns = self.stats.max_drawable_acquire_ns.max(ns);
                self.stats.last_drawable_acquire_ns = ns;
            }

            Ok(PresentFrame {
                presenter: self,
                sequence,
                texture,
                drawable,
                command,
            })
        })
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
            self.stats.frames_completed += 1;
            let completion_observed = Instant::now();
            self.stats.first_completion_observed_instant = self
                .stats
                .first_completion_observed_instant
                .or(Some(completion_observed));
            self.stats.last_completion_observed_instant = Some(completion_observed);
            let gpu_seconds = frame.command.GPUEndTime() - frame.command.GPUStartTime();
            if frame.command.GPUStartTime() > 0.0 && gpu_seconds.is_finite() && gpu_seconds > 0.0 {
                let gpu_ns =
                    u64::try_from((gpu_seconds * 1_000_000_000.0) as u128).unwrap_or(u64::MAX);
                self.stats.frames_gpu_timed += 1;
                self.stats.total_gpu_ns = self.stats.total_gpu_ns.saturating_add(gpu_ns);
                self.stats.max_gpu_ns = self.stats.max_gpu_ns.max(gpu_ns);
                self.stats.last_gpu_ns = gpu_ns;
            }
            if let Some(drawable) = &frame.drawable {
                let presented = drawable.presentedTime();
                if presented.is_finite() && presented > 0.0 {
                    let display_ns =
                        u64::try_from((presented * 1_000_000_000.0) as u128).unwrap_or(u64::MAX);
                    self.stats.frames_displayed += 1;
                    if self.stats.first_display_time_ns == 0 {
                        self.stats.first_display_time_ns = display_ns;
                    }
                    self.stats.last_display_time_ns = display_ns;
                }
            }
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
        let dst_width = self.texture.width();
        let dst_height = self.texture.height();
        let viewport_rect = match aspect_fit {
            Some((num, den)) => fit_aspect_rect(dst_width, dst_height, num, den),
            None => (0, 0, dst_width, dst_height),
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
            filter,
            sequence,
            temporal_jitter: [0.0, 0.0],
            delta_time_ns,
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

        let target_format = self.texture.pixelFormat();
        self.presenter.ensure_pipelines()?;
        let pipelines = self.presenter.pipelines.as_ref().expect("ensured above");
        let pso = match target_format {
            LAYER_PIXEL_FORMAT => &pipelines.pipeline_bgra8,
            _ => &pipelines.pipeline_rgba8,
        };
        let sampler = match filter {
            UpscaleFilter::Bilinear => pipelines.sampler_bilinear.raw(),
            UpscaleFilter::Nearest => pipelines.sampler_nearest.raw(),
        };

        autoreleasepool(|_| {
            let pass = MTLRenderPassDescriptor::renderPassDescriptor();
            // SAFETY: slot 0 is the target attachment.
            let attachment = unsafe { pass.colorAttachments().objectAtIndexedSubscript(0) };
            attachment.setTexture(Some(&self.texture));
            attachment.setLoadAction(MTLLoadAction::Clear);
            attachment.setStoreAction(MTLStoreAction::Store);
            attachment.setClearColor(MTLClearColor {
                red: 0.0,
                green: 0.0,
                blue: 0.0,
                alpha: 1.0,
            });
            let encoder = self
                .command
                .renderCommandEncoderWithDescriptor(&pass)
                .ok_or_else(|| {
                    MetalError::new(
                        "renderCommandEncoderWithDescriptor",
                        "presentation scale pass creation failed",
                    )
                })?;
            encoder.setRenderPipelineState(pso);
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
                encoder.setFragmentTexture_atIndex(Some(&src_texture), 0);
                encoder.setFragmentSamplerState_atIndex(Some(sampler), 0);
                encoder.drawPrimitives_vertexStart_vertexCount(MTLPrimitiveType::Triangle, 0, 3);
            }
            encoder.endEncoding();
            Ok::<_, MetalError>(())
        })?;

        let elapsed_ns = u64::try_from(started.elapsed().as_nanos()).unwrap_or(u64::MAX);
        self.presenter.stats.total_encode_ns = self
            .presenter
            .stats
            .total_encode_ns
            .saturating_add(elapsed_ns);
        self.presenter.stats.max_encode_ns = self.presenter.stats.max_encode_ns.max(elapsed_ns);
        self.presenter.stats.last_source_extent = (src_width, src_height);
        self.presenter.stats.last_target_extent = (dst_width, dst_height);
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
        let submit_started = Instant::now();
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
                drawable: self.drawable.clone(),
            });
            self.command.commit();
            self.presenter.next_sequence = next_sequence;
            self.presenter.stats.frames_submitted += 1;
            let submit_now = Instant::now();
            let cpu_submit_ns =
                u64::try_from(submit_started.elapsed().as_nanos()).unwrap_or(u64::MAX);
            self.presenter.stats.total_cpu_submit_ns = self
                .presenter
                .stats
                .total_cpu_submit_ns
                .saturating_add(cpu_submit_ns);
            self.presenter.stats.max_cpu_submit_ns =
                self.presenter.stats.max_cpu_submit_ns.max(cpu_submit_ns);
            self.presenter.stats.last_cpu_submit_ns = cpu_submit_ns;
            if let Some(previous) = self.presenter.last_submit_instant
                && let Some(interval) = submit_now.checked_duration_since(previous)
            {
                let interval_ns = u64::try_from(interval.as_nanos()).unwrap_or(u64::MAX);
                self.presenter.stats.submit_intervals += 1;
                self.presenter.stats.total_submit_interval_ns = self
                    .presenter
                    .stats
                    .total_submit_interval_ns
                    .saturating_add(interval_ns);
                self.presenter.stats.max_submit_interval_ns =
                    self.presenter.stats.max_submit_interval_ns.max(interval_ns);
                self.presenter.stats.last_submit_interval_ns = interval_ns;
            }
            self.presenter.last_submit_instant = Some(submit_now);
            self.presenter.stats.first_submit_instant = self
                .presenter
                .stats
                .first_submit_instant
                .or(Some(submit_now));
            self.presenter.stats.last_submit_instant = Some(submit_now);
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
        assert_eq!(PresentationPreset::P1080.extent(), (1920, 1080));
        assert_eq!(PresentationPreset::P1440.extent(), (2560, 1440));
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
