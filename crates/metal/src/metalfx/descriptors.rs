// SPDX-License-Identifier: GPL-3.0-or-later

//! Configuration keys, validation and scaler construction for the
//! spatial and Lanczos stages.

use objc2::rc::Retained;
use objc2::runtime::ProtocolObject;
use objc2_metal::{MTLDevice, MTLPixelFormat, MTLStorageMode, MTLTexture, MTLTextureUsage};
use objc2_metal_fx::{
    MTLFXSpatialScaler, MTLFXSpatialScalerColorProcessingMode, MTLFXSpatialScalerDescriptor,
};

use crate::compute::MetalError;
use crate::presentation::{MAX_PRESENT_DIMENSION, PresentationStageDesc};

pub(super) fn validate_stage_extents(stage: &PresentationStageDesc) -> Result<(), MetalError> {
    for (label, (width, height)) in [
        ("source", stage.source_extent),
        ("target", stage.target_extent),
    ] {
        if width == 0 || height == 0 {
            return Err(MetalError::new(
                "metalfx prepare",
                format!("{label} extent must be nonzero, got {width}x{height}"),
            ));
        }
        if width > MAX_PRESENT_DIMENSION || height > MAX_PRESENT_DIMENSION {
            return Err(MetalError::new(
                "metalfx prepare",
                format!("{label} extent {width}x{height} exceeds maximum {MAX_PRESENT_DIMENSION}"),
            ));
        }
    }
    // The viewport rectangle `(x, y, width, height)` is where the quad
    // (and the scaler output) lands inside the target; a zero-size or
    // out-of-target rectangle is a malformed stage the post-processor
    // exists to refuse before any encode is attempted.
    let (vx, vy, vw, vh) = stage.viewport;
    let (tw, th) = stage.target_extent;
    let inside = vw > 0
        && vh > 0
        && vx.checked_add(vw).is_some_and(|end| end <= tw)
        && vy.checked_add(vh).is_some_and(|end| end <= th);
    if !inside {
        return Err(MetalError::new(
            "metalfx prepare",
            format!("viewport {vx},{vy} {vw}x{vh} must be nonzero and lie inside target {tw}x{th}"),
        ));
    }
    Ok(())
}

/// Configuration key for one spatial scaler instance: input and output
/// extents plus the (fixed, for this present path) RGBA8 formats. The
/// output extent is the destination rectangle the quad pass draws into —
/// the full target texture, or the letterboxed viewport when aspect-fit
/// is active — exactly as the Swift guest surface configures its stage.
///
/// `input_width`/`input_height` are the descriptor extent: the size of
/// the presented texture the scaler is created for. The
/// `input_content_*` pair is the picture region within that texture
/// (the SDK's `inputContentWidth/Height`); it defaults to the whole
/// texture via [`MetalFxSpatialConfig::new`] and is set explicitly via
/// [`MetalFxSpatialConfig::new_with_input_content`] when the picture
/// occupies only part of the presented buffer (the larp-amd #622
/// geometry; see module docs).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MetalFxSpatialConfig {
    pub input_width: usize,
    pub input_height: usize,
    pub input_content_width: usize,
    pub input_content_height: usize,
    pub output_width: usize,
    pub output_height: usize,
    pub input_format: MTLPixelFormat,
    pub output_format: MTLPixelFormat,
}

impl MetalFxSpatialConfig {
    /// RGBA8-in/RGBA8-out configuration for one present (source, destination).
    /// The input content is the whole source texture.
    #[must_use]
    pub const fn new(input: (usize, usize), output: (usize, usize)) -> Self {
        Self {
            input_width: input.0,
            input_height: input.1,
            input_content_width: input.0,
            input_content_height: input.1,
            output_width: output.0,
            output_height: output.1,
            input_format: MTLPixelFormat::RGBA8Unorm,
            output_format: MTLPixelFormat::RGBA8Unorm,
        }
    }

    /// Configuration whose picture (`picture`) sits inside a larger
    /// presented buffer (`texture`): the descriptor input extent is
    /// the buffer, the input-content extent is the picture. Clamping
    /// and range validation happen in
    /// [`metalfx_spatial_config_rejection`] /
    /// [`metalfx_spatial_input_content`], not here.
    #[must_use]
    pub const fn new_with_input_content(
        texture: (usize, usize),
        picture: (usize, usize),
        output: (usize, usize),
    ) -> Self {
        Self {
            input_width: texture.0,
            input_height: texture.1,
            input_content_width: picture.0,
            input_content_height: picture.1,
            output_width: output.0,
            output_height: output.1,
            input_format: MTLPixelFormat::RGBA8Unorm,
            output_format: MTLPixelFormat::RGBA8Unorm,
        }
    }
}

/// Why a spatial configuration cannot be used, as a stable short reason
/// string for one-time fallback logging. `None` means usable.
#[must_use]
pub fn metalfx_spatial_config_rejection(config: &MetalFxSpatialConfig) -> Option<&'static str> {
    for (width, height) in [
        (config.input_width, config.input_height),
        (config.output_width, config.output_height),
    ] {
        if width == 0
            || height == 0
            || width > MAX_PRESENT_DIMENSION
            || height > MAX_PRESENT_DIMENSION
        {
            return Some("invalid-extent");
        }
    }
    // The input-content (picture) rectangle must be a nonzero region
    // inside the descriptor input (presented buffer) extent. A
    // picture larger than its buffer, or an empty one, can never
    // encode correctly — fall back (see module docs, larp-amd #622).
    if config.input_content_width == 0
        || config.input_content_height == 0
        || config.input_content_width > config.input_width
        || config.input_content_height > config.input_height
    {
        return Some("input-content-out-of-range");
    }
    // The SDK header documents the spatial scaler as upscaling to a
    // *larger* output texture, and the Swift stage refuses anything
    // that is not a strict enlargement (`output != input` with both
    // axes at least the input). Here the enlargement that matters is
    // picture-content -> output: a 2560x1440 picture inside a
    // 3840x2160 buffer upscaled to a 3840x2160 destination is a real
    // upscale even though output equals the buffer extent. Equal
    // content/output extents refuse too: a same-size scaler pass is
    // pure overhead next to the conventional quad, so the
    // default-preset same-size case takes the quad. Downscales
    // route to the Lanczos stage instead (see `metalfx_route`).
    if config.output_width < config.input_content_width
        || config.output_height < config.input_content_height
        || (config.output_width == config.input_content_width
            && config.output_height == config.input_content_height)
    {
        return Some("not-an-upscale");
    }
    None
}

/// The validated input-content rectangle to encode for `config` when
/// the presented texture is `texture_extent`, or `None` when the
/// picture does not lie inside that texture. The texture extent must
/// equal the descriptor input extent the scaler was created for
/// (`MTLFXSpatialScaler.h`: assigned textures must match the
/// descriptor dimensions); the content rectangle must be nonzero
/// and fit inside it. `None` means the caller falls back to the
/// conventional quad for this frame (logged once there) rather than
/// encoding a stale-geometry scaler — the black-frame failure mode
/// of larp-amd #622/#664 when picture and buffer sizes diverge.
#[must_use]
pub const fn metalfx_spatial_input_content(
    config: &MetalFxSpatialConfig,
    texture_extent: (usize, usize),
) -> Option<(usize, usize)> {
    if texture_extent.0 != config.input_width || texture_extent.1 != config.input_height {
        return None;
    }
    if config.input_content_width == 0
        || config.input_content_height == 0
        || config.input_content_width > texture_extent.0
        || config.input_content_height > texture_extent.1
    {
        return None;
    }
    Some((config.input_content_width, config.input_content_height))
}

/// Whether an 8-bit source texture format can drive this present path's
/// spatial scaler (RGBA8 output, perceptual mode). Mirrors the Swift
/// stage's supported-format set, narrowed to the 8-bit formats the
/// present stream carries: RGBA8Unorm (bytes path, DXGI 28 textures) and
/// BGRA8Unorm (retained BGRA targets). sRGB-tagged and 16-bit-float
/// sources keep the conventional fallback instead of being tried.
#[must_use]
pub const fn spatial_supported_input_format(format: MTLPixelFormat) -> bool {
    matches!(
        format,
        MTLPixelFormat::RGBA8Unorm | MTLPixelFormat::BGRA8Unorm
    )
}

/// Whether `live` already describes the scaler `requested` asks for.
/// Extents (buffer and picture-in-buffer content), and output format
/// must match; the input format deliberately does not, because it is
/// only the initial guess from `MetalFxSpatialConfig::new` — `encode`
/// adapts the live scaler to the actual source texture format (see
/// module docs). The content rectangle must match: `encode` feeds the
/// *stored* config's content rect to the scaler, so a cache hit across
/// a picture-rect change on the same buffer/output would silently
/// scale the stale region (the larp-amd #622 stale-geometry class).
#[must_use]
pub(super) fn same_scaler_shape(
    live: MetalFxSpatialConfig,
    requested: MetalFxSpatialConfig,
) -> bool {
    live.input_width == requested.input_width
        && live.input_height == requested.input_height
        && live.input_content_width == requested.input_content_width
        && live.input_content_height == requested.input_content_height
        && live.output_width == requested.output_width
        && live.output_height == requested.output_height
        && live.output_format == requested.output_format
}

/// Texture usage for the spatial stage's private output intermediate:
/// everything the scaler itself requires (`outputTextureUsage`) plus
/// shader-read (the quad pass samples it) and shader-write (the scaler
/// writes it), so the intermediate is writable even on a system whose
/// scaler reports a narrower usage than its encode actually needs.
#[must_use]
pub fn spatial_output_texture_usage(scaler_usage: MTLTextureUsage) -> MTLTextureUsage {
    scaler_usage | MTLTextureUsage::ShaderRead | MTLTextureUsage::ShaderWrite
}

/// Whether a texture with these facts is exactly the private output
/// intermediate `config` describes (extent, format, private storage).
/// `encode` refuses to sample an intermediate that does not match —
/// sampling a stale-shape intermediate is how a present goes black or
/// stretched, so any mismatch falls back to the source texture.
#[must_use]
pub fn spatial_output_matches(
    config: &MetalFxSpatialConfig,
    width: usize,
    height: usize,
    format: MTLPixelFormat,
    storage_mode: MTLStorageMode,
) -> bool {
    width == config.output_width
        && height == config.output_height
        && format == config.output_format
        && storage_mode == MTLStorageMode::Private
}

/// A prepared spatial scaler ready to encode: the private RGBA8 output
/// texture the quad pass should sample, and the minimum usage the source
/// texture must carry for this scaler.
#[derive(Clone)]
pub struct MetalFxSpatialPrepared {
    pub required_color_usage: MTLTextureUsage,
    pub output_texture: Retained<ProtocolObject<dyn MTLTexture>>,
}

/// Build one `MTLFXSpatialScaler` for `config` (descriptor fully
/// configured, perceptual mode for the display-encoded 8-bit stream).
/// Returns `None` exactly when `newSpatialScalerWithDevice:` returns nil;
/// OS/device support checks are the caller's (`ensure` logs them with
/// distinct reasons).
pub(super) fn build_spatial_scaler(
    device: &ProtocolObject<dyn MTLDevice>,
    config: MetalFxSpatialConfig,
) -> Option<Retained<ProtocolObject<dyn MTLFXSpatialScaler>>> {
    // SAFETY: the descriptor is fully configured below before use; the
    // pixel formats come from the validated configuration.
    let descriptor = unsafe { MTLFXSpatialScalerDescriptor::new() };
    unsafe {
        descriptor.setInputWidth(config.input_width);
        descriptor.setInputHeight(config.input_height);
        descriptor.setOutputWidth(config.output_width);
        descriptor.setOutputHeight(config.output_height);
        descriptor.setColorTextureFormat(config.input_format);
        descriptor.setOutputTextureFormat(config.output_format);
        descriptor.setColorProcessingMode(MTLFXSpatialScalerColorProcessingMode::Perceptual);
    }
    // SAFETY: `device` is the presenter's (or source texture's) live device.
    unsafe { descriptor.newSpatialScalerWithDevice(device) }
}

/// Configuration key for one Lanczos pass: source/destination extents
/// plus formats (RGBA8 output, as the spatial stage). Unlike the
/// spatial configuration every non-equal extent pair is usable —
/// Lanczos enlarges or reduces.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MetalFxLanczosConfig {
    pub input_width: usize,
    pub input_height: usize,
    pub output_width: usize,
    pub output_height: usize,
    pub input_format: MTLPixelFormat,
    pub output_format: MTLPixelFormat,
}

impl MetalFxLanczosConfig {
    /// RGBA8-in/RGBA8-out configuration for one present (source, destination).
    #[must_use]
    pub const fn new(input: (usize, usize), output: (usize, usize)) -> Self {
        Self {
            input_width: input.0,
            input_height: input.1,
            output_width: output.0,
            output_height: output.1,
            input_format: MTLPixelFormat::RGBA8Unorm,
            output_format: MTLPixelFormat::RGBA8Unorm,
        }
    }

    /// The matching spatial-configuration key for the same extents.
    #[must_use]
    pub const fn spatial_shape(self) -> MetalFxSpatialConfig {
        MetalFxSpatialConfig {
            input_width: self.input_width,
            input_height: self.input_height,
            input_content_width: self.input_width,
            input_content_height: self.input_height,
            output_width: self.output_width,
            output_height: self.output_height,
            input_format: self.input_format,
            output_format: self.output_format,
        }
    }
}

/// Why a Lanczos configuration cannot be used, as a stable short
/// reason string for one-time fallback logging. `None` means usable.
/// Downscales and upscales both pass; equal extents refuse as
/// `equal-extent` (a 1:1 resample is the conventional quad's job).
#[must_use]
pub fn metalfx_lanczos_config_rejection(config: &MetalFxLanczosConfig) -> Option<&'static str> {
    for (width, height) in [
        (config.input_width, config.input_height),
        (config.output_width, config.output_height),
    ] {
        if width == 0
            || height == 0
            || width > MAX_PRESENT_DIMENSION
            || height > MAX_PRESENT_DIMENSION
        {
            return Some("invalid-extent");
        }
    }
    if config.input_width == config.output_width && config.input_height == config.output_height {
        return Some("equal-extent");
    }
    None
}

/// Whether a texture with these facts may serve as the Lanczos
/// stage's private intermediate for the requested output: exact
/// extent/format match, private storage, and both shader-read (the
/// quad samples it) and shader-write (MPS writes it) usage. This is
/// what makes reusing the spatial stage's intermediate slot safe.
#[must_use]
pub fn lanczos_intermediate_reusable(
    width: usize,
    height: usize,
    format: MTLPixelFormat,
    storage_mode: MTLStorageMode,
    usage: MTLTextureUsage,
    output_width: usize,
    output_height: usize,
    output_format: MTLPixelFormat,
) -> bool {
    width == output_width
        && height == output_height
        && format == output_format
        && storage_mode == MTLStorageMode::Private
        && usage.contains(MTLTextureUsage::ShaderRead | MTLTextureUsage::ShaderWrite)
}

/// A prepared Lanczos pass ready to encode: the private intermediate
/// the quad pass should sample, and the minimum usage the source
/// texture must carry (MPS reads it through the shader path).
#[derive(Clone)]
pub struct MetalFxLanczosPrepared {
    pub required_usage: MTLTextureUsage,
    pub output_texture: Retained<ProtocolObject<dyn MTLTexture>>,
}
