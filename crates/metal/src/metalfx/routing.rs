// SPDX-License-Identifier: GPL-3.0-or-later

//! Stage routing and the validation post-processor attached to the
//! present path.

use crate::compute::MetalError;
use crate::presentation::{
    MAX_PRESENT_DIMENSION, PresentationPostProcessor, PresentationStageDesc,
};

use super::descriptors::validate_stage_extents;
use super::*;

/// Which encode stage a present frame routes to. Pure decision —
/// see [`metalfx_route`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MetalFxRoute {
    /// Conventional quad scaling (also: `off`, `temporal` and
    /// `interpolation` requests on this spatial route, equal extents,
    /// invalid extents, live resize).
    Conventional,
    /// `MTLFXSpatialScaler` upscale into the private intermediate.
    Spatial,
    /// `MPSImageLanczosScale` pass into the private intermediate:
    /// downscales spatial cannot do, and upscales when spatial is
    /// unavailable.
    Lanczos,
}

/// Route decision for one present frame, mirroring the Swift plan:
/// only `Spatial` engages a MetalFX stage here (`Off` never does;
/// `Temporal` has its own stage and `Interpolation` is explicit-only),
/// extents must be valid
/// and not equal, a live window resize always takes the conventional
/// quad (the caller keeps the old scaler/intermediate untouched until
/// the size settles), a destination smaller than the source on either
/// axis takes Lanczos, and a strict upscale takes spatial when it is
/// supported and Lanczos when it is not.
#[must_use]
pub fn metalfx_route(
    mode: MetalFxMode,
    input: (usize, usize),
    output: (usize, usize),
    spatial_supported: bool,
    live_resize: bool,
) -> MetalFxRoute {
    // The common presenter shape: the picture is the whole presented
    // texture, so buffer and content extents coincide.
    metalfx_route_with_content(mode, input, input, output, spatial_supported, live_resize)
}

/// Route decision for one present frame whose picture (`content` —
/// the region [`metalfx_spatial_input_content`] validates) may occupy
/// only part of the presented buffer (`buffer`). The enlargement
/// judged here is picture -> output, the same comparison
/// [`metalfx_spatial_config_rejection`] makes: a 2560x1440 picture in
/// a 3840x2160 buffer upscaled to a 3840x2160 destination is a real
/// upscale even though output equals the buffer extent (which
/// [`metalfx_route`], lacking the picture extent, would call
/// conventional). A picture outside its buffer is malformed geometry
/// and stays conventional, never a scaler encode.
#[must_use]
pub fn metalfx_route_with_content(
    mode: MetalFxMode,
    buffer: (usize, usize),
    content: (usize, usize),
    output: (usize, usize),
    spatial_supported: bool,
    live_resize: bool,
) -> MetalFxRoute {
    if mode != MetalFxMode::Spatial || live_resize {
        return MetalFxRoute::Conventional;
    }
    for (width, height) in [buffer, content, output] {
        if width == 0
            || height == 0
            || width > MAX_PRESENT_DIMENSION
            || height > MAX_PRESENT_DIMENSION
        {
            return MetalFxRoute::Conventional;
        }
    }
    if content.0 > buffer.0 || content.1 > buffer.1 {
        return MetalFxRoute::Conventional;
    }
    if content == output {
        return MetalFxRoute::Conventional;
    }
    if output.0 < content.0 || output.1 < content.1 {
        return MetalFxRoute::Lanczos;
    }
    if spatial_supported {
        MetalFxRoute::Spatial
    } else {
        MetalFxRoute::Lanczos
    }
}

/// Validation post-processor attached when spatial or temporal scaling is
/// requested on a supported OS. It validates stage extents and counts
/// frames. `Temporal` keeps the conventional path untouched when the stream
/// carries no depth/motion/jitter; the presenter logs that fallback and
/// drives its own temporal stage. For `Spatial` it encodes nothing itself — the presenter
/// reads [`MetalFxMode`] back through the trait and drives
/// [`MetalFxSpatialStage`] in its encode path, which the
/// `PresentationPostProcessor` hook cannot do.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MetalFxPostProcessor {
    mode: MetalFxMode,
    frames_seen: u64,
    last_source_extent: (usize, usize),
    last_target_extent: (usize, usize),
}

impl MetalFxPostProcessor {
    #[must_use]
    pub const fn new(mode: MetalFxMode) -> Self {
        Self {
            mode,
            frames_seen: 0,
            last_source_extent: (0, 0),
            last_target_extent: (0, 0),
        }
    }

    /// Frames whose stage descriptors passed validation.
    #[must_use]
    pub const fn frames_seen(&self) -> u64 {
        self.frames_seen
    }
}

impl PresentationPostProcessor for MetalFxPostProcessor {
    fn name(&self) -> &'static str {
        match self.mode {
            MetalFxMode::Spatial => "metalfx-spatial",
            MetalFxMode::Temporal => "metalfx-temporal",
            MetalFxMode::Interpolation => "metalfx-interpolation-refused",
            MetalFxMode::Off => "metalfx-off",
        }
    }

    fn metalfx_mode(&self) -> MetalFxMode {
        self.mode
    }

    fn prepare(&mut self, stage: &PresentationStageDesc) -> Result<(), MetalError> {
        validate_stage_extents(stage)?;
        self.frames_seen += 1;
        self.last_source_extent = stage.source_extent;
        self.last_target_extent = stage.target_extent;
        Ok(())
    }
}

/// The single integration point for presenters: builds the post-processor
/// for a requested mode, logging (and declining) unsupported requests.
///
/// - `Off` → `None`; the present path is unchanged.
/// - `Interpolation` → logs the refusal reason and returns `None`
///   (conventional scaling; generated frames need the explicit
///   intermediate-frame API, never this automatic route).
/// - `Temporal` on macOS < 13 → logs the version refusal, returns `None`.
/// - `Temporal` on macOS 13+ → a validating post-processor; the presenter
///   drives the native temporal stage and falls back when the packet is
///   colour-only.
/// - `Spatial` on macOS < 13 → logs the version refusal, returns `None`.
/// - `Spatial` on macOS 13+ → a validating post-processor whose mode the
///   presenter reads back to enable its spatial encode stage.
pub fn post_processor_for_mode(mode: MetalFxMode) -> Option<Box<dyn PresentationPostProcessor>> {
    match mode {
        MetalFxMode::Off => None,
        MetalFxMode::Interpolation => {
            eprintln!(
                "[metalfx] colour-only presentation cannot interpolate: \
                 missing motion, depth and camera inputs; falling \
                 back to conventional scaling"
            );
            None
        }
        MetalFxMode::Spatial => {
            if !spatial_scaler_os_supported() {
                eprintln!(
                    "[metalfx] spatial scaling requires macOS {METALFX_SPATIAL_MIN_MACOS_MAJOR} \
                     or later (this Mac runs macOS {}); falling back to conventional scaling",
                    macos_major_version()
                );
                None
            } else {
                Some(Box::new(MetalFxPostProcessor::new(mode)))
            }
        }
        MetalFxMode::Temporal => {
            if !temporal_scaler_os_supported() {
                eprintln!(
                    "[metalfx] temporal upscaling requires macOS {METALFX_TEMPORAL_MIN_MACOS_MAJOR} \
                     or later (this Mac runs macOS {}); falling back to conventional scaling",
                    macos_major_version()
                );
                None
            } else {
                Some(Box::new(MetalFxPostProcessor::new(mode)))
            }
        }
    }
}
