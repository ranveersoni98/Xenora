// SPDX-License-Identifier: GPL-3.0-or-later

//! User-facing MetalFX scaling mode for the presentation path.
//!
//! The Swift app and this CLI expose the same option values (`off`,
//! `temporal`, `interpolation`). `off` is the default and leaves the
//! present path byte-identical to conventional bilinear scaling.
//! `interpolation` is parsed but refused in this slice: generated frames
//! would change what HUD frame counters mean, so it needs its own design
//! decision before it can ever be enabled silently.
//!
//! ## Binding status (blocker for actual encoding)
//!
//! `objc2-metal` 0.3.2, the crate this package depends on, contains no
//! MetalFX types at all: its generated module list and feature table have
//! no `MTLFX*` entries (verified in the vendored registry source). The
//! temporal scaler bindings exist in the sibling crate `objc2-metal-fx`
//! 0.3.2 (not currently vendored or in `Cargo.lock`), feature
//! `MTLFXTemporalScaler`, with these signatures:
//!
//! - `MTLFXTemporalScalerDescriptor::new()`, setters `setInputWidth:`,
//!   `setInputHeight:`, `setOutputWidth:`, `setOutputHeight:`,
//!   `setColorTextureFormat:`, `setDepthTextureFormat:`,
//!   `setMotionTextureFormat:`, `setOutputTextureFormat:`,
//!   `setAutoExposureEnabled:`; factory
//!   `newTemporalScalerWithDevice:` returning
//!   `Option<Retained<ProtocolObject<dyn MTLFXTemporalScaler>>>`;
//!   class query `supportsDevice:` (macOS 13+).
//! - `MTLFXTemporalScaler` (protocol, extends `MTLFXTemporalScalerBase`):
//!   `setColorTexture:`, `setDepthTexture:`, `setMotionTexture:`,
//!   `setOutputTexture:`, `setInputContentWidth/Height:`,
//!   `setJitterOffsetX/Y:`, `setMotionVectorScaleX/Y:`, `setReset:`,
//!   and `encodeToCommandBuffer:`.
//!
//! Apple documents this flow at
//! <https://developer.apple.com/documentation/metalfx/mtlfxtemporalscaler>
//! and
//! <https://developer.apple.com/documentation/metalfx/mtlfxtemporalscalerdescriptor>:
//! configure a descriptor, create the scaler once per size, then per frame
//! set the input/output textures and encode into the command buffer.
//! MetalFX is Metal-only (`MTLFX` protocols over `MTLDevice` /
//! `MTLCommandBuffer`); no MPS involvement is required. Note the temporal
//! descriptor has no `colorSpace` property (that belongs to the spatial
//! scaler's color processing mode); colour is described by pixel formats.
//!
//! Until that dependency is approved and added, requesting `temporal`
//! logs a one-time refusal and falls back to conventional scaling. The
//! remaining encode integration belongs in `presentation.rs` (owned
//! elsewhere): after the source texture upload in the scaled present
//! path, encode the scaler into the frame's command buffer with the
//! source texture as colour and the target texture as output, skipping
//! the quad render pass for that frame. The present stream currently
//! carries colour only (no depth, motion vectors or jitter), which the
//! Swift guest window also treats as insufficient for temporal scaling
//! (see `docs/app/metalfx-presentation.md`).

use objc2_foundation::{NSOperatingSystemVersion, NSProcessInfo};

use crate::compute::MetalError;
use crate::presentation::{
    MAX_PRESENT_DIMENSION, PresentationPostProcessor, PresentationStageDesc,
};

/// Environment variable selecting the MetalFX mode (`off|temporal|interpolation`).
pub const METALFX_ENV_VAR: &str = "XENORA_METALFX";

/// Oldest macOS major version carrying `MTLFXTemporalScalerDescriptor` (macOS 13).
pub const METALFX_TEMPORAL_MIN_MACOS_MAJOR: isize = 13;

/// MetalFX present-path scaling mode. Default is [`MetalFxMode::Off`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum MetalFxMode {
    /// Conventional scaling; byte-identical to the pre-MetalFX present path.
    #[default]
    Off,
    /// Apple's temporal upscaler (`MTLFXTemporalScaler`), when available.
    Temporal,
    /// Frame interpolation. Parsed so the option keeps parity with the app,
    /// but refused with a logged reason in this slice; never silently on.
    Interpolation,
}

impl MetalFxMode {
    /// Stable lowercase option value.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Temporal => "temporal",
            Self::Interpolation => "interpolation",
        }
    }

    /// Parses an option value. Empty or whitespace-only text means `off`.
    pub fn parse(value: &str) -> Result<Self, String> {
        match value.trim() {
            "" | "off" => Ok(Self::Off),
            "temporal" => Ok(Self::Temporal),
            "interpolation" => Ok(Self::Interpolation),
            other => Err(format!(
                "invalid metalfx mode {other:?}; expected off, temporal or interpolation"
            )),
        }
    }

    /// Mode from the `XENORA_METALFX` environment variable; unset means `off`.
    pub fn from_env() -> Result<Self, String> {
        mode_from_env_value(std::env::var(METALFX_ENV_VAR).ok().as_deref())
    }

    /// Whether the user asked for any MetalFX behaviour.
    #[must_use]
    pub const fn requested(self) -> bool {
        !matches!(self, Self::Off)
    }

    /// Whether this mode requests temporal upscaling specifically.
    #[must_use]
    pub const fn is_temporal(self) -> bool {
        matches!(self, Self::Temporal)
    }
}

/// Parses a value in the shape [`MetalFxMode::from_env`] receives.
pub fn mode_from_env_value(value: Option<&str>) -> Result<MetalFxMode, String> {
    value.map_or(Ok(MetalFxMode::Off), MetalFxMode::parse)
}

/// Running macOS major version, via `NSProcessInfo`.
#[must_use]
pub fn macos_major_version() -> isize {
    NSProcessInfo::processInfo()
        .operatingSystemVersion()
        .majorVersion
}

/// Whether a macOS major version carries the temporal scaler API.
#[must_use]
pub const fn os_supports_metalfx_temporal(major_version: isize) -> bool {
    major_version >= METALFX_TEMPORAL_MIN_MACOS_MAJOR
}

/// Whether this process runs on a macOS version with the temporal scaler API.
#[must_use]
pub fn temporal_scaler_os_supported() -> bool {
    NSProcessInfo::processInfo().isOperatingSystemAtLeastVersion(NSOperatingSystemVersion {
        majorVersion: METALFX_TEMPORAL_MIN_MACOS_MAJOR,
        minorVersion: 0,
        patchVersion: 0,
    })
}

fn validate_stage_extents(stage: &PresentationStageDesc) -> Result<(), MetalError> {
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
    Ok(())
}

/// Refusal-and-validation post-processor attached when temporal scaling is
/// requested on a supported OS. It validates stage extents and logs the
/// bindings blocker once, then leaves the conventional scaling path
/// untouched. It does not encode any MetalFX work.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MetalFxPostProcessor {
    mode: MetalFxMode,
    frames_seen: u64,
    refusal_logged: bool,
    last_source_extent: (usize, usize),
    last_target_extent: (usize, usize),
}

impl MetalFxPostProcessor {
    #[must_use]
    pub const fn new(mode: MetalFxMode) -> Self {
        Self {
            mode,
            frames_seen: 0,
            refusal_logged: false,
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
            MetalFxMode::Temporal => "metalfx-temporal",
            MetalFxMode::Interpolation => "metalfx-interpolation-refused",
            MetalFxMode::Off => "metalfx-off",
        }
    }

    fn prepare(&mut self, stage: &PresentationStageDesc) -> Result<(), MetalError> {
        validate_stage_extents(stage)?;
        self.frames_seen += 1;
        self.last_source_extent = stage.source_extent;
        self.last_target_extent = stage.target_extent;
        if !self.refusal_logged {
            self.refusal_logged = true;
            eprintln!(
                "[metalfx] temporal upscaling requested ({}x{} -> {}x{}) but the \
                 objc2-metal-fx bindings are not part of this build; falling back \
                 to conventional scaling",
                self.last_source_extent.0,
                self.last_source_extent.1,
                self.last_target_extent.0,
                self.last_target_extent.1,
            );
        }
        Ok(())
    }
}

/// The single integration point for presenters: builds the post-processor
/// for a requested mode, logging (and declining) unsupported requests.
///
/// - `Off` → `None`; the present path is unchanged.
/// - `Interpolation` → logs the refusal reason and returns `None`
///   (conventional scaling; never silently on).
/// - `Temporal` on macOS < 13 → logs the version refusal, returns `None`.
/// - `Temporal` on macOS 13+ → a validating post-processor that logs the
///   bindings blocker once (see module docs) and falls back.
pub fn post_processor_for_mode(mode: MetalFxMode) -> Option<Box<dyn PresentationPostProcessor>> {
    match mode {
        MetalFxMode::Off => None,
        MetalFxMode::Interpolation => {
            eprintln!(
                "[metalfx] frame interpolation requested but refused in this slice: \
                 generated presents need their own HUD accounting design; falling \
                 back to conventional scaling"
            );
            None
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

#[cfg(test)]
mod tests {
    use super::*;

    fn stage(source: (usize, usize), target: (usize, usize)) -> PresentationStageDesc {
        PresentationStageDesc {
            source_extent: source,
            target_extent: target,
            viewport: (0, 0, target.0, target.1),
            filter: crate::presentation::UpscaleFilter::Bilinear,
            sequence: 1,
            temporal_jitter: [0.0, 0.0],
            delta_time_ns: 0,
        }
    }

    #[test]
    fn metalfx_mode_parse_values() {
        assert_eq!(MetalFxMode::parse("off").unwrap(), MetalFxMode::Off);
        assert_eq!(MetalFxMode::parse("").unwrap(), MetalFxMode::Off);
        assert_eq!(MetalFxMode::parse("  ").unwrap(), MetalFxMode::Off);
        assert_eq!(
            MetalFxMode::parse("temporal").unwrap(),
            MetalFxMode::Temporal
        );
        assert_eq!(
            MetalFxMode::parse("interpolation").unwrap(),
            MetalFxMode::Interpolation
        );
        assert!(MetalFxMode::parse("spatial").is_err());
        assert!(MetalFxMode::parse("on").is_err());
        assert_eq!(MetalFxMode::Temporal.name(), "temporal");
        assert_eq!(MetalFxMode::Interpolation.name(), "interpolation");
        assert_eq!(MetalFxMode::default(), MetalFxMode::Off);
    }

    #[test]
    fn metalfx_mode_from_env_value() {
        assert_eq!(mode_from_env_value(None).unwrap(), MetalFxMode::Off);
        assert_eq!(
            mode_from_env_value(Some("temporal")).unwrap(),
            MetalFxMode::Temporal
        );
        assert!(mode_from_env_value(Some("banana")).is_err());
    }

    #[test]
    fn metalfx_os_gate_is_macos_13() {
        assert!(!os_supports_metalfx_temporal(12));
        assert!(os_supports_metalfx_temporal(13));
        assert!(os_supports_metalfx_temporal(26));
        // The runtime query must agree with itself on this host.
        assert_eq!(
            temporal_scaler_os_supported(),
            os_supports_metalfx_temporal(macos_major_version())
        );
    }

    #[test]
    fn metalfx_post_processor_validates_and_counts() {
        let mut processor = MetalFxPostProcessor::new(MetalFxMode::Temporal);
        assert_eq!(processor.name(), "metalfx-temporal");
        processor
            .prepare(&stage((1280, 720), (1920, 1080)))
            .unwrap();
        processor
            .prepare(&stage((1280, 720), (1920, 1080)))
            .unwrap();
        assert_eq!(processor.frames_seen(), 2);
        assert!(processor.prepare(&stage((0, 720), (1920, 1080))).is_err());
        assert!(
            processor
                .prepare(&stage((1280, 720), (MAX_PRESENT_DIMENSION + 1, 1080)))
                .is_err()
        );
        assert_eq!(processor.frames_seen(), 2);
    }

    #[test]
    fn metalfx_post_processor_for_mode_off_and_interpolation() {
        assert!(post_processor_for_mode(MetalFxMode::Off).is_none());
        assert!(post_processor_for_mode(MetalFxMode::Interpolation).is_none());
    }
}
