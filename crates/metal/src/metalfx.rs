// SPDX-License-Identifier: GPL-3.0-or-later

//! User-facing MetalFX scaling mode for the presentation path.
//!
//! The Swift app and this CLI expose the same option values (`off`,
//! `spatial`, `temporal`, `interpolation`). `off` is the default and leaves
//! the present path byte-identical to conventional bilinear scaling.
//! `spatial` is the only scaler wired for encoding here: the present stream
//! carries colour only, which is all the spatial scaler needs.
//! `temporal` and `interpolation` are parsed but refused: temporal scaling
//! needs depth, motion vectors and jitter the stream does not carry, and
//! generated interpolation frames would change what HUD frame counters
//! mean. Both log a one-time refusal and fall back; neither is ever
//! silently on.
//!
//! ## Bindings
//!
//! `objc2-metal` 0.3.2 contains no MetalFX types; they live in the sibling
//! crate `objc2-metal-fx` 0.3.2, depended on here with only the
//! `MTLFXSpatialScaler` feature enabled. Verified signatures in that
//! crate's generated `MTLFXSpatialScaler` module:
//!
//! - `MTLFXSpatialScalerDescriptor::new()`, setters `setInputWidth:`,
//!   `setInputHeight:`, `setOutputWidth:`, `setOutputHeight:`,
//!   `setColorTextureFormat:`, `setOutputTextureFormat:`,
//!   `setColorProcessingMode:`; factory `newSpatialScalerWithDevice:`
//!   returning `Option<Retained<ProtocolObject<dyn MTLFXSpatialScaler>>>`;
//!   class query `supportsDevice:` (macOS 13+).
//! - `MTLFXSpatialScaler` (protocol, extends `MTLFXSpatialScalerBase`):
//!   usage getters `colorTextureUsage` / `outputTextureUsage`,
//!   `setColorTexture:`, `setOutputTexture:`,
//!   `setInputContentWidth/Height:`, and `encodeToCommandBuffer:`.
//!   All generated methods are `unsafe` in the binding, so call sites wrap
//!   them in `unsafe` blocks with the texture/format invariants stated.
//!
//! The old temporal-only bindings note is kept for reference; the temporal
//! scaler feature is deliberately not enabled:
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
//! Requesting `temporal` therefore still logs a one-time refusal and falls
//! back to conventional scaling: the present stream carries colour only
//! (no depth, motion vectors or jitter), which the Swift guest window also
//! treats as insufficient for temporal scaling (see
//! `docs/app/metalfx-presentation.md`).
//!
//! Research note (saltignefer/MetalX, inspected 2026-12-13): MetalX does
//! *not* take a zero-motion shortcut on the guest path. Its
//! `MetalFxUpscaler::process`
//! (`crates/victory-gpu/src/backend/metal_fx.rs`) engages temporal only
//! when both real depth and real motion textures are present, feeds the
//! title's depth-reversed flag, jitter and motion scale through
//! (`geometry`), and sets `reset = geometry.reset || changed ||
//! !history_valid` — history counts valid only after an encode onto a
//! real command buffer, and any encode error falls back to spatial. The
//! native bridge (`native/victorymetal/src/unix/metalfx_unix.m`) binds
//! colour/depth/motion/output plus jitter, motion-vector scale,
//! depth-reversed and reset per frame. No zero-depth/zero-motion or
//! reset-every-frame temporal path is documented there, so none is
//! fabricated here: `temporal` stays refused on this colour-only stream.
//! The implementable lessons taken from MetalX instead are its
//! user-interactive thread QoS (below) and its reset-on-change policy
//! shape, which the spatial stage already mirrors by recreating the
//! scaler on any configuration change. MetalX's reported 49% async
//! compute overlap is a property of its guest command-buffer graph, not
//! of a present-path scaler stage, so it is not reproduced here.
//!
//! ## Spatial encode integration
//!
//! `presentation.rs` owns the encode: after the source texture upload in
//! the scaled present path and before the quad render pass, with no
//! encoder open, [`MetalFxSpatialStage::encode`] encodes the scaler into
//! the frame's command buffer. The descriptor's output format is
//! `RGBA8Unorm` — the layer drawable is `BGRA8Unorm`, so the scaler writes
//! a private `RGBA8Unorm` intermediate and the existing quad pass samples
//! that intermediate into the drawable (or the headless ring texture).
//! Any failure logs once per reason and falls back to sampling the source
//! texture directly, leaving the conventional path byte-identical.
//!
//! Engagement notes (verified against `MTLFXSpatialScaler.h` in the macOS
//! SDK and by local GPU probes on an Apple M5, Class-A local evidence):
//!
//! - The header documents an *upscaling* scaler ("increases the size of
//!   your input texture to a larger output texture"). True downscaling
//!   (`output < input` on either axis) therefore stays refused here. The
//!   steady-30 lever is the documented shape: render at a lower internal
//!   resolution and let the scaler upscale to the present size (e.g.
//!   render 1080p, present at the 1440p preset).
//! - Equal input/output extents are refused (`not-an-upscale`), matching
//!   the Swift stage: an equal-size pass buys nothing over the
//!   conventional quad, so spatial requested with a same-size source
//!   (the default 1080p preset with a 1080p source) falls back to the
//!   quad instead of paying for a scaler encode. One axis enlarged
//!   still engages.
//! ## Lanczos downscale fallback
//!
//! True downscaling needs a different filter: when `spatial` is
//! requested and the destination is smaller than the source on either
//! axis, or the spatial scaler is unavailable (unsupported OS/device or
//! creation failure) for an upscale, [`MetalFxLanczosStage`] encodes one
//! `MPSImageLanczosScale` pass into a private RGBA8 intermediate the quad
//! then samples, exactly beside the spatial encode. The MPS kernel is
//! extent-independent (created once per device); only the intermediate
//! is recreated per output extent, and a same-extent private spatial
//! intermediate is reused where its usage allows. `off` never engages
//! it, `temporal`/`interpolation` stay refused, equal extents stay
//! conventional, and every failure logs once per reason and falls back
//! to the quad. Routing is the pure [`metalfx_route`] function.
//!
//! - The descriptor input format from `presentation.rs` is an initial
//!   guess (RGBA8Unorm). At encode time the stage adapts the scaler to the
//!   source texture's actual format when it is one of the supported 8-bit
//!   formats ([`spatial_supported_input_format`]: RGBA8Unorm, BGRA8Unorm),
//!   keeping the same private RGBA8 output texture; this is what lets
//!   BGRA8 texture-path sources engage instead of bypassing permanently.
//!   Other formats (sRGB-tagged, 16-bit float) keep the conventional
//!   fallback. Local probes confirmed BGRA8-in/RGBA8-out encodes with
//!   correct channel order on the probe machine.
//!
//! ## Picture-in-buffer geometry (larp-amd #622/#664 lesson)
//!
//! Research note (iceboerg00/larp-amd, inspected 2026-12-13): PR #622
//! (<https://github.com/iceboerg00/larp-amd/pull/622>) fixed black
//! flicker where a 3840x2160 swap-chain back buffer fed an FSR frame
//! generation context made for the 2560x1440 picture (also issue #664,
//! <https://github.com/iceboerg00/larp-amd/issues/664>): the runtime
//! expects the colour input to match its `displaySize` and the
//! generation rectangle to describe the scene within that input.
//! Sizing the context from the composited back buffer and the
//! rectangle from the scene viewport took one RX 9070 XT capture from
//! 714 of 1432 black frames to 0. The Xenora analogue for the spatial
//! scaler: the descriptor input extent is the presented texture's
//! extent (the buffer), while
//! [`MetalFxSpatialConfig::input_content_width`] /
//! `input_content_height` is the picture region within it (the SDK's
//! `inputContentWidth/Height`, `MTLFXSpatialScaler.h`: "the region
//! within the color texture the scaler uses as its input").
//! [`metalfx_spatial_input_content`] validates that rectangle against
//! the live texture before every encode; a mismatch falls back to
//! the conventional quad (logged once) instead of encoding a
//! stale-size scaler into a black or stretched frame. Frame
//! generation itself is not adopted: `interpolation` stays refused
//! above. No larp-amd measurement is claimed for Xenora.
//!
//! Research note (paveledits/ScarlettMac `d39973f`, inspected
//! 2026-12-13): ScarlettMac's December 12 report
//! (<https://github.com/paveledits/ScarlettMac/blob/d39973f/docs/measurements/2026-12-12-scarlettmac-prologue.md>)
//! averages 30.20 FPS (walks 5+6, frame generation off, M3 Max)
//! rendering at 853x480 upscaled to 1280x720 — an internal-resolution
//! ratio of 0.667 of the output, a 1.50x upscale. Its leanings here:
//! the one spatial-MetalFX walk (walk 3, 29.61 FPS) sits within noise
//! of the temporal walks (29.75/30.65), while the same-settings
//! warm-up walk-to-walk delta (27.24 cold-compiling to 29.13 warm)
//! is larger, so on this evidence temporal's premium over spatial at
//! equal internal resolution is small and Xenora's colour-only
//! refusal of `temporal` (no guest depth/motion/jitter in the
//! present stream) forfeits little measurable present-path time.
//! The transferable lever is therefore the internal resolution
//! itself, which Xenora already exposes as `XENORA_RENDER_SCALE`
//! (`[0.5, 1.0)`, default off, present-bound retained draws only in
//! `runner_graphics.rs`) paired with `spatial` here: scale 0.667 at a
//! 720p present reproduces ScarlettMac's 853x480 exactly. What does
//! not transfer: draw distance 0.7, crowd/traffic 0.5, dropping the
//! finest texture mip level, and skipping ray passes are guest-game
//! / the Wine reference launcher-renderer settings on a Wine+DirectMetal pinned renderer,
//! none of which a present-path scaler stage can enact; ScarlettMac's
//! macOS memory guard stopping native-sampling attempts is likewise
//! a guest-renderer memory outcome, while this stage's intermediates
//! are already single bounded private textures recreated only on
//! configuration change. No ScarlettMac measurement is claimed for
//! Xenora.

use std::cell::Cell;
use std::collections::HashSet;
use std::ffi::OsStr;
use std::sync::OnceLock;

use objc2::AnyThread;
use objc2::Message;
use objc2::rc::Retained;
use objc2::runtime::ProtocolObject;
use objc2_foundation::{NSOperatingSystemVersion, NSProcessInfo};
use objc2_metal::{
    MTLCommandBuffer, MTLDevice, MTLPixelFormat, MTLResource, MTLStorageMode, MTLTexture,
    MTLTextureDescriptor, MTLTextureUsage,
};
use objc2_metal_fx::{
    MTLFXSpatialScaler, MTLFXSpatialScalerBase, MTLFXSpatialScalerColorProcessingMode,
    MTLFXSpatialScalerDescriptor,
};
use objc2_metal_performance_shaders::MPSImageLanczosScale;

use crate::compute::MetalError;
use crate::presentation::{
    MAX_PRESENT_DIMENSION, PresentationPostProcessor, PresentationStageDesc,
};

/// Environment variable selecting the MetalFX mode
/// (`off|spatial|temporal|interpolation`); unset or empty means `off`.
pub const METALFX_ENV_VAR: &str = "XENORA_METALFX";

/// Oldest macOS major version carrying `MTLFXTemporalScalerDescriptor` (macOS 13).
pub const METALFX_TEMPORAL_MIN_MACOS_MAJOR: isize = 13;

/// Oldest macOS major version carrying `MTLFXSpatialScalerDescriptor` (macOS 13).
pub const METALFX_SPATIAL_MIN_MACOS_MAJOR: isize = 13;

/// MetalFX present-path scaling mode. Default is [`MetalFxMode::Off`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum MetalFxMode {
    /// Conventional scaling; byte-identical to the pre-MetalFX present path.
    #[default]
    Off,
    /// Apple's spatial scaler (`MTLFXSpatialScaler`): colour-only upscaling
    /// of each presented frame into a private intermediate the quad pass
    /// then samples. Default OFF unless requested.
    Spatial,
    /// Apple's temporal upscaler (`MTLFXTemporalScaler`), when available.
    /// Parsed but refused on the colour-only present stream (see module docs).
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
            Self::Spatial => "spatial",
            Self::Temporal => "temporal",
            Self::Interpolation => "interpolation",
        }
    }

    /// Parses an option value. Empty or whitespace-only text means `off`.
    pub fn parse(value: &str) -> Result<Self, String> {
        match value.trim() {
            "" | "off" => Ok(Self::Off),
            "spatial" => Ok(Self::Spatial),
            "temporal" => Ok(Self::Temporal),
            "interpolation" => Ok(Self::Interpolation),
            other => Err(format!(
                "invalid metalfx mode {other:?}; expected off, spatial, temporal or interpolation"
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

    /// Whether this mode requests spatial upscaling specifically.
    #[must_use]
    pub const fn is_spatial(self) -> bool {
        matches!(self, Self::Spatial)
    }
}

/// Parses a value in the shape [`MetalFxMode::from_env`] receives.
pub fn mode_from_env_value(value: Option<&str>) -> Result<MetalFxMode, String> {
    value.map_or(Ok(MetalFxMode::Off), MetalFxMode::parse)
}

/// Environment variable selecting the QoS class promoted onto the
/// presenter encode thread when a MetalFX stage engages
/// (`user-interactive|user-initiated|utility|off`); unset or empty means
/// `user-interactive`, matching MetalX's `VICTORY_METAL_THREAD_QOS`
/// default (`crates/victory-metal/src/thread_qos.rs` in saltignefer/MetalX).
/// `0`, `off` and `default` ask for nothing; an unknown value logs once
/// and asks for nothing. MetalX reports a self-reported 11% mean
/// frame-time reduction from user-interactive QoS on its Metal and title
/// threads on one M3 Max (MetalWatch disclosure); that figure is
/// MetalX's, not a Xenora measurement, and is not claimed here.
pub const METALFX_QOS_ENV_VAR: &str = "XENORA_METALFX_QOS";

/// A macOS QoS class this present path may promote its encode thread to.
/// Raw values are `qos_class_t` (`sys/qos.h`), as in MetalX.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MetalFxThreadQos {
    UserInteractive,
    UserInitiated,
    Utility,
}

impl MetalFxThreadQos {
    /// The `qos_class_t` value for this class.
    #[must_use]
    pub const fn raw(self) -> u32 {
        match self {
            Self::UserInteractive => 0x21,
            Self::UserInitiated => 0x19,
            Self::Utility => 0x11,
        }
    }

    /// Stable lowercase option value.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::UserInteractive => "user-interactive",
            Self::UserInitiated => "user-initiated",
            Self::Utility => "utility",
        }
    }

    /// Parses an environment value with MetalX's semantics: unset or
    /// empty is `user-interactive`; `0`/`off`/`default` ask for nothing
    /// (`Ok(None)`); anything else unknown is `Err` carrying the value.
    pub fn parse(value: Option<&OsStr>) -> Result<Option<Self>, String> {
        let Some(value) = value else {
            return Ok(Some(Self::UserInteractive));
        };
        let text = value.to_string_lossy();
        match text.trim() {
            "" => Ok(Some(Self::UserInteractive)),
            "0" | "off" | "default" => Ok(None),
            "user-interactive" => Ok(Some(Self::UserInteractive)),
            "user-initiated" => Ok(Some(Self::UserInitiated)),
            "utility" => Ok(Some(Self::Utility)),
            other => Err(other.to_owned()),
        }
    }
}

/// Parses a QoS value in the shape the environment lookup receives.
pub fn metalfx_thread_qos_from_env_value(
    value: Option<&OsStr>,
) -> Result<Option<MetalFxThreadQos>, String> {
    MetalFxThreadQos::parse(value)
}

/// The QoS class `XENORA_METALFX_QOS` asks for, resolved once per process.
/// An unknown value logs once and asks for nothing (the caller then
/// leaves the thread's class untouched).
#[must_use]
pub fn metalfx_present_thread_qos() -> Option<MetalFxThreadQos> {
    static CELL: OnceLock<Option<MetalFxThreadQos>> = OnceLock::new();
    *CELL.get_or_init(|| {
        match metalfx_thread_qos_from_env_value(std::env::var_os(METALFX_QOS_ENV_VAR).as_deref()) {
            Ok(class) => class,
            Err(value) => {
                eprintln!(
                    "[metalfx] unknown {METALFX_QOS_ENV_VAR} value {value:?} \
                     (user-interactive, user-initiated, utility; 0/off/default for none); \
                     no QoS class is set"
                );
                None
            }
        }
    })
}

unsafe extern "C" {
    /// `pthread_set_qos_class_self_np(qos_class_t, relative_priority)`
    /// from libSystem; `relative_priority` 0 mirrors MetalX's native
    /// bridge (`_VM_ThreadQos` in `winemetal_unix.c`).
    fn pthread_set_qos_class_self_np(qos_class: u32, relative_priority: i32) -> i32;
}

thread_local! {
    /// Raw QoS class already attempted on this thread (0 = none yet);
    /// promotion is once per thread, so repeat `ensure` calls are free.
    static METALFX_QOS_ATTEMPTED: Cell<u32> = const { Cell::new(0) };
}

/// Promote the calling thread to the class `XENORA_METALFX_QOS` asks
/// for, at most once per thread. Called when a spatial/Lanczos stage
/// engages so the presenter encode thread (the stage's single encode
/// thread) carries an interactive QoS class instead of inheriting
/// whatever a plain worker thread started with. Returns `true` when
/// the requested class is in effect on this thread after the call
/// (set now, or already attempted this thread); `false` when nothing
/// was asked for or the set was refused (logged once per thread).
pub fn apply_metalfx_present_thread_qos() -> bool {
    let Some(class) = metalfx_present_thread_qos() else {
        return false;
    };
    let raw = class.raw();
    let already = METALFX_QOS_ATTEMPTED.with(|cell| {
        let attempted = cell.get();
        if attempted == 0 {
            cell.set(raw);
        }
        attempted == raw
    });
    if already {
        return true;
    }
    // SAFETY: `raw` is a valid `qos_class_t` from the closed set above;
    // the `_self_np` form applies to the calling thread only.
    let error = unsafe { pthread_set_qos_class_self_np(raw, 0) };
    if error != 0 {
        eprintln!(
            "[metalfx] setting {} QoS on the present thread failed (errno {error})",
            class.name()
        );
        return false;
    }
    true
}

/// Running macOS major version, via `NSProcessInfo`.
#[must_use]
pub fn macos_major_version() -> isize {
    NSProcessInfo::processInfo()
        .operatingSystemVersion()
        .majorVersion
}

/// Running macOS version as `(major, minor, patch)` via `NSProcessInfo`,
/// the same access pattern as [`macos_major_version`]. This module is
/// compiled only on macOS, so there is no non-macOS fallback here.
#[must_use]
pub fn macos_version() -> (isize, isize, isize) {
    let version = NSProcessInfo::processInfo().operatingSystemVersion();
    (
        version.majorVersion,
        version.minorVersion,
        version.patchVersion,
    )
}

/// Whether a macOS major version carries the temporal scaler API.
#[must_use]
pub const fn os_supports_metalfx_temporal(major_version: isize) -> bool {
    major_version >= METALFX_TEMPORAL_MIN_MACOS_MAJOR
}

fn operating_system_at_least(major_version: isize) -> bool {
    NSProcessInfo::processInfo().isOperatingSystemAtLeastVersion(NSOperatingSystemVersion {
        majorVersion: major_version,
        minorVersion: 0,
        patchVersion: 0,
    })
}

/// Whether this process runs on a macOS version with the temporal scaler API.
#[must_use]
pub fn temporal_scaler_os_supported() -> bool {
    operating_system_at_least(METALFX_TEMPORAL_MIN_MACOS_MAJOR)
}

/// Whether a macOS major version carries the spatial scaler API.
#[must_use]
pub const fn os_supports_metalfx_spatial(major_version: isize) -> bool {
    major_version >= METALFX_SPATIAL_MIN_MACOS_MAJOR
}

/// Whether this process runs on a macOS version with the spatial scaler API.
#[must_use]
pub fn spatial_scaler_os_supported() -> bool {
    operating_system_at_least(METALFX_SPATIAL_MIN_MACOS_MAJOR)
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
fn same_scaler_shape(live: MetalFxSpatialConfig, requested: MetalFxSpatialConfig) -> bool {
    live.input_width == requested.input_width
        && live.input_height == requested.input_height
        && live.input_content_width == requested.input_content_width
        && live.input_content_height == requested.input_content_height
        && live.output_width == requested.output_width
        && live.output_height == requested.output_height
        && live.output_format == requested.output_format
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
fn build_spatial_scaler(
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

/// Reusable spatial-scaling stage: one `MTLFXSpatialScaler` plus its
/// private output texture, recreated only when the configuration changes.
///
/// Not thread-safe; the presenter uses it from its single encode thread.
/// Every failure is remembered for its configuration and logged once per
/// reason, after which the caller falls back to conventional scaling.
pub struct MetalFxSpatialStage {
    config: Option<MetalFxSpatialConfig>,
    scaler: Option<Retained<ProtocolObject<dyn MTLFXSpatialScaler>>>,
    output_texture: Option<Retained<ProtocolObject<dyn MTLTexture>>>,
    failed_config: Option<MetalFxSpatialConfig>,
    /// Scalers created by `ensure` over the stage's lifetime (the Swift
    /// stage's `scalerCreations`): reuse and live-resize suppression are
    /// observable through it. Encode-time format adaptation is not
    /// counted; it replaces the scaler for the same configuration.
    scaler_creations: u64,
    logged_reasons: HashSet<&'static str>,
    /// Input format whose encode-time adaptation already returned nil;
    /// remembered so an unsupported format does not retry scaler creation
    /// every frame. Cleared with the stage on configuration change.
    unsupported_adapted_format: Option<MTLPixelFormat>,
    adaptation_logged: bool,
}

impl Default for MetalFxSpatialStage {
    fn default() -> Self {
        Self::new()
    }
}

impl MetalFxSpatialStage {
    #[must_use]
    pub fn new() -> Self {
        Self {
            config: None,
            scaler: None,
            output_texture: None,
            failed_config: None,
            scaler_creations: 0,
            logged_reasons: HashSet::new(),
            unsupported_adapted_format: None,
            adaptation_logged: false,
        }
    }

    /// The configuration of the live scaler, if one is active.
    #[must_use]
    pub const fn config(&self) -> Option<MetalFxSpatialConfig> {
        self.config
    }

    /// Scalers created by `ensure` over the stage's lifetime.
    #[must_use]
    pub const fn scaler_creations(&self) -> u64 {
        self.scaler_creations
    }

    /// The live private intermediate when it already matches an output
    /// extent/format the Lanczos stage could reuse (see
    /// [`lanczos_intermediate_reusable`]); `None` otherwise.
    #[must_use]
    pub fn intermediate_for(
        &self,
        output_width: usize,
        output_height: usize,
        output_format: MTLPixelFormat,
    ) -> Option<Retained<ProtocolObject<dyn MTLTexture>>> {
        let texture = self.output_texture.as_ref()?;
        lanczos_intermediate_reusable(
            texture.width(),
            texture.height(),
            texture.pixelFormat(),
            texture.storageMode(),
            texture.usage(),
            output_width,
            output_height,
            output_format,
        )
        .then(|| texture.clone())
    }

    fn log_fallback_once(&mut self, reason: &'static str, detail: String) {
        if self.logged_reasons.insert(reason) {
            eprintln!(
                "[metalfx] spatial scaling falling back to conventional scaling ({reason}): {detail}"
            );
        }
    }

    fn fail(&mut self, config: MetalFxSpatialConfig, reason: &'static str, detail: String) {
        self.config = None;
        self.scaler = None;
        self.output_texture = None;
        self.failed_config = Some(config);
        self.unsupported_adapted_format = None;
        self.adaptation_logged = false;
        self.log_fallback_once(reason, detail);
    }

    /// Create or reuse the scaler and private output texture for `config`.
    ///
    /// Returns `None` (with a one-time log) when the OS or device lacks
    /// spatial scaling, the configuration is not an upscale, or creation
    /// fails; the caller then uses the conventional path for this frame.
    pub fn ensure(
        &mut self,
        device: &ProtocolObject<dyn MTLDevice>,
        config: MetalFxSpatialConfig,
    ) -> Option<MetalFxSpatialPrepared> {
        if let Some(rejection) = metalfx_spatial_config_rejection(&config) {
            let detail = format!(
                "spatial scaling needs a strictly larger destination, \
                 got {}x{} -> {}x{}",
                config.input_width, config.input_height, config.output_width, config.output_height,
            );
            self.fail(config, rejection, detail);
            return None;
        }
        // Cache hit ignores the requested input format (see
        // `same_scaler_shape`): the live scaler may already have adapted
        // to the actual source format at encode time.
        if matches!(self.config, Some(live) if same_scaler_shape(live, config))
            && let (Some(scaler), Some(output_texture)) = (&self.scaler, &self.output_texture)
        {
            // SAFETY: `scaler` was created by this stage for this device.
            let required_color_usage = unsafe { scaler.colorTextureUsage() };
            apply_metalfx_present_thread_qos();
            return Some(MetalFxSpatialPrepared {
                required_color_usage,
                output_texture: output_texture.clone(),
            });
        }
        if self.failed_config == Some(config) {
            return None;
        }
        // Configuration changed (or first use): drop the previous scaler
        // before attempting creation so a failure cannot encode stale work.
        // The encode-time format-adaptation block is per-configuration
        // too: an extents/format combination whose adapted scaler build
        // returned nil must not suppress the retry for a *different*
        // configuration that arrives later (see the field docs).
        self.config = None;
        self.scaler = None;
        self.output_texture = None;
        self.unsupported_adapted_format = None;
        self.adaptation_logged = false;

        if !spatial_scaler_os_supported() {
            let detail = format!(
                "spatial scaling requires macOS {METALFX_SPATIAL_MIN_MACOS_MAJOR} or later \
                 (this Mac runs macOS {})",
                macos_major_version()
            );
            self.fail(config, "unsupported-os", detail);
            return None;
        }
        // SAFETY: `device` is the presenter's live Metal device.
        if !unsafe { MTLFXSpatialScalerDescriptor::supportsDevice(device) } {
            self.fail(
                config,
                "unsupported-device",
                "MTLFXSpatialScalerDescriptor.supportsDevice returned false for this GPU".into(),
            );
            return None;
        }

        let Some(scaler) = build_spatial_scaler(device, config) else {
            self.fail(
                config,
                "scaler-creation-failed",
                format!(
                    "newSpatialScalerWithDevice returned nil for {}x{} -> {}x{}",
                    config.input_width,
                    config.input_height,
                    config.output_width,
                    config.output_height
                ),
            );
            return None;
        };
        // SAFETY: `scaler` was just created above for this configuration.
        let output_usage = unsafe { scaler.outputTextureUsage() } | MTLTextureUsage::ShaderRead;
        // SAFETY: extents were validated above and RGBA8Unorm is valid on all
        // Apple GPUs; the descriptor is fully initialized before allocation.
        let texture_descriptor = unsafe {
            MTLTextureDescriptor::texture2DDescriptorWithPixelFormat_width_height_mipmapped(
                config.output_format,
                config.output_width,
                config.output_height,
                false,
            )
        };
        texture_descriptor.setStorageMode(MTLStorageMode::Private);
        texture_descriptor.setUsage(output_usage);
        let Some(output_texture) = device.newTextureWithDescriptor(&texture_descriptor) else {
            self.fail(
                config,
                "output-allocation-failed",
                format!(
                    "private RGBA8 output texture allocation failed for {}x{}",
                    config.output_width, config.output_height
                ),
            );
            return None;
        };
        // SAFETY: `scaler` was just created above for this configuration.
        let required_color_usage = unsafe { scaler.colorTextureUsage() };
        eprintln!(
            "[metalfx] spatial scaling active ({}x{} {:?} -> {}x{} {:?}, private intermediate)",
            config.input_width,
            config.input_height,
            config.input_format,
            config.output_width,
            config.output_height,
            config.output_format,
        );
        self.scaler_creations += 1;
        self.config = Some(config);
        self.scaler = Some(scaler);
        self.output_texture = Some(output_texture.clone());
        self.failed_config = None;
        apply_metalfx_present_thread_qos();
        Some(MetalFxSpatialPrepared {
            required_color_usage,
            output_texture,
        })
    }

    /// Encode one upscale of `color_texture` into `command_buffer`.
    ///
    /// The caller must invoke this after the source upload and with no
    /// encoder open on the buffer. Returns `false` (logging once per
    /// reason) when the stage is inactive or the source texture does not
    /// match the configuration, so the caller samples the source directly.
    pub fn encode(
        &mut self,
        command_buffer: &ProtocolObject<dyn MTLCommandBuffer>,
        color_texture: &ProtocolObject<dyn MTLTexture>,
    ) -> bool {
        let Some(config) = self.config else {
            return false;
        };
        if self.scaler.is_none() || self.output_texture.is_none() {
            return false;
        }
        if color_texture.width() != config.input_width
            || color_texture.height() != config.input_height
        {
            let detail = format!(
                "source texture is {}x{} format {:?}, expected {}x{} {:?}",
                color_texture.width(),
                color_texture.height(),
                color_texture.pixelFormat(),
                config.input_width,
                config.input_height,
                config.input_format,
            );
            self.log_fallback_once("input-mismatch", detail);
            return false;
        }
        // The configuration's input format is only the presenter's initial
        // guess; the texture in hand is authoritative. Adapt the scaler
        // to a supported source format (same extents, same private output
        // texture) so e.g. BGRA8 texture-path sources engage instead of
        // bypassing on every frame. Unsupported formats fall back exactly
        // as an input mismatch did before.
        if color_texture.pixelFormat() != config.input_format {
            let source_format = color_texture.pixelFormat();
            if !spatial_supported_input_format(source_format) {
                let detail = format!(
                    "source texture format {source_format:?} is not a supported \
                     spatial input format ({}x{} {:?} scaler)",
                    config.input_width, config.input_height, config.input_format,
                );
                self.log_fallback_once("input-format", detail);
                return false;
            }
            if self.unsupported_adapted_format == Some(source_format) {
                return false;
            }
            let adapted = MetalFxSpatialConfig {
                input_format: source_format,
                ..config
            };
            let device = color_texture.device();
            match build_spatial_scaler(&device, adapted) {
                Some(scaler) => {
                    self.scaler = Some(scaler);
                    self.config = Some(adapted);
                    if !self.adaptation_logged {
                        self.adaptation_logged = true;
                        eprintln!(
                            "[metalfx] spatial scaling adapted to {source_format:?} input \
                             ({}x{} -> {}x{})",
                            adapted.input_width,
                            adapted.input_height,
                            adapted.output_width,
                            adapted.output_height,
                        );
                    }
                }
                None => {
                    self.unsupported_adapted_format = Some(source_format);
                    let detail = format!(
                        "newSpatialScalerWithDevice returned nil for {source_format:?} \
                         input ({}x{} -> {}x{})",
                        adapted.input_width,
                        adapted.input_height,
                        adapted.output_width,
                        adapted.output_height,
                    );
                    self.log_fallback_once("input-format", detail);
                    return false;
                }
            }
        }
        let (Some(scaler), Some(output_texture), Some(config)) =
            (&self.scaler, &self.output_texture, &self.config)
        else {
            return false;
        };
        // SAFETY: `scaler` is this stage's live scaler.
        let required = unsafe { scaler.colorTextureUsage() };
        if !color_texture.usage().contains(required) {
            let detail = format!(
                "source texture usage {:?} lacks required {:?}",
                color_texture.usage(),
                required
            );
            self.log_fallback_once("input-usage", detail);
            return false;
        }
        // Geometry guard (module docs, larp-amd #622): the presented
        // texture must match the descriptor extent the live scaler
        // was created for, and the picture must lie inside it. On
        // mismatch, fall back conventionally for this frame instead
        // of encoding a stale-size scaler.
        let Some((content_width, content_height)) =
            metalfx_spatial_input_content(config, (color_texture.width(), color_texture.height()))
        else {
            let detail = format!(
                "picture {}x{} does not lie inside presented texture {}x{} \
                 (scaler descriptor {}x{})",
                config.input_content_width,
                config.input_content_height,
                color_texture.width(),
                color_texture.height(),
                config.input_width,
                config.input_height,
            );
            self.log_fallback_once("input-content", detail);
            return false;
        };
        // SAFETY: the caller uploaded `color_texture` into this command
        // buffer's timeline and no encoder is open; both textures outlive
        // the encode (the presenter retains them). `output_texture` is the
        // stage's private RGBA8 texture with the scaler's required usage.
        // `content_width`/`content_height` were validated above to lie
        // inside `color_texture`, matching the descriptor extent.
        unsafe {
            scaler.setColorTexture(Some(color_texture));
            scaler.setInputContentWidth(content_width);
            scaler.setInputContentHeight(content_height);
            scaler.setOutputTexture(Some(output_texture));
            scaler.encodeToCommandBuffer(command_buffer);
        }
        true
    }
}

/// Which encode stage a present frame routes to. Pure decision —
/// see [`metalfx_route`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MetalFxRoute {
    /// Conventional quad scaling (also: `off`, temporal/interpolation
    /// refusals, equal extents, invalid extents, live resize).
    Conventional,
    /// `MTLFXSpatialScaler` upscale into the private intermediate.
    Spatial,
    /// `MPSImageLanczosScale` pass into the private intermediate:
    /// downscales spatial cannot do, and upscales when spatial is
    /// unavailable.
    Lanczos,
}

/// Route decision for one present frame, mirroring the Swift plan:
/// only `Spatial` engages a MetalFX stage (`Off` never does;
/// `Temporal`/`Interpolation` stay refused), extents must be valid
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
    if mode != MetalFxMode::Spatial || live_resize {
        return MetalFxRoute::Conventional;
    }
    for (width, height) in [input, output] {
        if width == 0
            || height == 0
            || width > MAX_PRESENT_DIMENSION
            || height > MAX_PRESENT_DIMENSION
        {
            return MetalFxRoute::Conventional;
        }
    }
    if input == output {
        return MetalFxRoute::Conventional;
    }
    if output.0 < input.0 || output.1 < input.1 {
        return MetalFxRoute::Lanczos;
    }
    if spatial_supported {
        MetalFxRoute::Spatial
    } else {
        MetalFxRoute::Lanczos
    }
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

/// Reusable Lanczos downscale stage beside the spatial stage: one
/// `MPSImageLanczosScale` per device (the kernel is
/// extent-independent; with a null scale transform it rescales the
/// source to fit the destination exactly) plus one private RGBA8
/// intermediate, recreated only when the output configuration
/// changes. A same-shape spatial intermediate may be reused instead
/// of allocating (see [`lanczos_intermediate_reusable`]).
///
/// Not thread-safe; the presenter uses it from its single encode
/// thread. Every failure logs once per reason and falls back to the
/// conventional quad. Counters: `fallback_frames` advances once per
/// routed frame that fails to encode (`ensure` returning `None` or
/// `encode` returning `false` — the presenter calls at most one
/// failing path per frame), `encoded_frames` per encoded pass, and
/// `kernel_creations` per `MPSImageLanczosScale` created.
pub struct MetalFxLanczosStage {
    config: Option<MetalFxLanczosConfig>,
    kernel: Option<Retained<MPSImageLanczosScale>>,
    kernel_device: Option<Retained<ProtocolObject<dyn MTLDevice>>>,
    intermediate: Option<Retained<ProtocolObject<dyn MTLTexture>>>,
    failed_config: Option<MetalFxLanczosConfig>,
    logged_reasons: HashSet<&'static str>,
    kernel_creations: u64,
    encoded_frames: u64,
    fallback_frames: u64,
}

impl Default for MetalFxLanczosStage {
    fn default() -> Self {
        Self::new()
    }
}

impl MetalFxLanczosStage {
    #[must_use]
    pub fn new() -> Self {
        Self {
            config: None,
            kernel: None,
            kernel_device: None,
            intermediate: None,
            failed_config: None,
            logged_reasons: HashSet::new(),
            kernel_creations: 0,
            encoded_frames: 0,
            fallback_frames: 0,
        }
    }

    /// The configuration of the live intermediate, if one is active.
    #[must_use]
    pub const fn config(&self) -> Option<MetalFxLanczosConfig> {
        self.config
    }

    /// `MPSImageLanczosScale` kernels created (one per device).
    #[must_use]
    pub const fn kernel_creations(&self) -> u64 {
        self.kernel_creations
    }

    /// Frames whose Lanczos pass encoded successfully.
    #[must_use]
    pub const fn encoded_frames(&self) -> u64 {
        self.encoded_frames
    }

    /// Routed frames that fell back to conventional scaling.
    #[must_use]
    pub const fn fallback_frames(&self) -> u64 {
        self.fallback_frames
    }

    fn log_fallback_once(&mut self, reason: &'static str, detail: String) {
        if self.logged_reasons.insert(reason) {
            eprintln!(
                "[metalfx] lanczos scaling falling back to conventional scaling ({reason}): {detail}"
            );
        }
    }

    /// Record a failed configuration. The device kernel (extent
    /// independent) is kept; the stale intermediate is dropped.
    fn fail(&mut self, config: MetalFxLanczosConfig, reason: &'static str, detail: String) {
        self.fallback_frames += 1;
        self.config = None;
        self.intermediate = None;
        self.failed_config = Some(config);
        self.log_fallback_once(reason, detail);
    }

    /// Create or reuse the kernel and private intermediate for
    /// `config`. Returns `None` (with a one-time log) when the
    /// configuration is unusable or allocation fails; the caller then
    /// uses the conventional path for this frame.
    pub fn ensure(
        &mut self,
        device: &ProtocolObject<dyn MTLDevice>,
        config: MetalFxLanczosConfig,
        reusable_intermediate: Option<&Retained<ProtocolObject<dyn MTLTexture>>>,
    ) -> Option<MetalFxLanczosPrepared> {
        if let Some(rejection) = metalfx_lanczos_config_rejection(&config) {
            let detail = format!(
                "lanczos scaling refused for {}x{} -> {}x{}",
                config.input_width, config.input_height, config.output_width, config.output_height,
            );
            self.fail(config, rejection, detail);
            return None;
        }
        if !spatial_supported_input_format(config.input_format) {
            let detail = format!(
                "lanczos input format {:?} is not a supported 8-bit present format",
                config.input_format
            );
            self.fail(config, "input-format", detail);
            return None;
        }
        // A cache hit must also be for this device: the kernel and the
        // intermediate were created on the device that configured them,
        // and encoding another device's texture into this device's
        // command buffer would be invalid. A device change falls
        // through to recreation below.
        let same_config = self.config == Some(config)
            && self
                .kernel_device
                .as_ref()
                .is_some_and(|d| std::ptr::eq(&**d, device));
        if same_config
            && let (Some(_kernel), Some(intermediate)) = (&self.kernel, &self.intermediate)
        {
            apply_metalfx_present_thread_qos();
            return Some(MetalFxLanczosPrepared {
                required_usage: MTLTextureUsage::ShaderRead,
                output_texture: intermediate.clone(),
            });
        }
        if self.failed_config == Some(config) {
            self.fallback_frames += 1;
            return None;
        }
        // Configuration changed (or first use): the intermediate is
        // extent-bound, so drop it before recreating. The kernel is
        // reused across configurations on the same device.
        self.config = None;
        self.intermediate = None;

        let kernel = match &self.kernel {
            Some(kernel)
                if self
                    .kernel_device
                    .as_ref()
                    .is_some_and(|d| std::ptr::eq(&**d, device)) =>
            {
                kernel.clone()
            }
            _ => {
                // SAFETY: `device` is the presenter's live Metal
                // device; the kernel retains what it needs of it.
                let kernel = unsafe {
                    MPSImageLanczosScale::initWithDevice(MPSImageLanczosScale::alloc(), device)
                };
                self.kernel_creations += 1;
                self.kernel = Some(kernel.clone());
                self.kernel_device = Some(Message::retain(device));
                kernel
            }
        };
        let _ = &kernel;

        // A reused intermediate must also belong to this device; a
        // texture from another device cannot be the destination of
        // this device's MPS encode.
        let reusable_ok = reusable_intermediate.is_some_and(|texture| {
            std::ptr::eq(&*texture.device(), device)
                && lanczos_intermediate_reusable(
                    texture.width(),
                    texture.height(),
                    texture.pixelFormat(),
                    texture.storageMode(),
                    texture.usage(),
                    config.output_width,
                    config.output_height,
                    config.output_format,
                )
        });
        let intermediate = match reusable_intermediate {
            Some(texture) if reusable_ok => texture.clone(),
            _ => {
                // SAFETY: extents were validated above and RGBA8Unorm
                // is valid on all Apple GPUs; the descriptor is fully
                // initialized before allocation.
                let descriptor = unsafe {
                    MTLTextureDescriptor::texture2DDescriptorWithPixelFormat_width_height_mipmapped(
                        config.output_format,
                        config.output_width,
                        config.output_height,
                        false,
                    )
                };
                descriptor.setStorageMode(MTLStorageMode::Private);
                descriptor.setUsage(MTLTextureUsage::ShaderRead | MTLTextureUsage::ShaderWrite);
                let Some(texture) = device.newTextureWithDescriptor(&descriptor) else {
                    self.fail(
                        config,
                        "output-allocation-failed",
                        format!(
                            "private RGBA8 intermediate allocation failed for {}x{}",
                            config.output_width, config.output_height
                        ),
                    );
                    return None;
                };
                eprintln!(
                    "[metalfx] lanczos scaling active ({}x{} {:?} -> {}x{} {:?}, private intermediate)",
                    config.input_width,
                    config.input_height,
                    config.input_format,
                    config.output_width,
                    config.output_height,
                    config.output_format,
                );
                texture
            }
        };
        self.config = Some(config);
        self.intermediate = Some(intermediate.clone());
        self.failed_config = None;
        apply_metalfx_present_thread_qos();
        Some(MetalFxLanczosPrepared {
            required_usage: MTLTextureUsage::ShaderRead,
            output_texture: intermediate,
        })
    }

    /// Encode one Lanczos resample of `color_texture` into
    /// `command_buffer`. The caller must invoke this after the source
    /// upload and with no encoder open on the buffer. Returns `false`
    /// (logging once per reason, counting a fallback frame) when the
    /// stage is inactive or the source does not match the
    /// configuration, so the caller samples the source directly.
    pub fn encode(
        &mut self,
        command_buffer: &ProtocolObject<dyn MTLCommandBuffer>,
        color_texture: &ProtocolObject<dyn MTLTexture>,
    ) -> bool {
        let Some(config) = self.config else {
            self.fallback_frames += 1;
            return false;
        };
        if self.kernel.is_none() || self.intermediate.is_none() {
            self.fallback_frames += 1;
            return false;
        }
        if color_texture.width() != config.input_width
            || color_texture.height() != config.input_height
        {
            let detail = format!(
                "source texture is {}x{} format {:?}, expected {}x{} {:?}",
                color_texture.width(),
                color_texture.height(),
                color_texture.pixelFormat(),
                config.input_width,
                config.input_height,
                config.input_format,
            );
            self.fallback_frames += 1;
            self.log_fallback_once("input-mismatch", detail);
            return false;
        }
        // The configuration's input format is the presenter's initial
        // guess; the texture in hand is authoritative. Only the same
        // supported 8-bit formats the spatial stage admits encode
        // here; everything else keeps the conventional fallback.
        if color_texture.pixelFormat() != config.input_format
            && !spatial_supported_input_format(color_texture.pixelFormat())
        {
            let detail = format!(
                "source texture format {:?} is not a supported lanczos input format ({}x{} {:?} kernel)",
                color_texture.pixelFormat(),
                config.input_width,
                config.input_height,
                config.input_format,
            );
            self.fallback_frames += 1;
            self.log_fallback_once("input-format", detail);
            return false;
        }
        if !color_texture.usage().contains(MTLTextureUsage::ShaderRead) {
            let detail = format!(
                "source texture usage {:?} lacks required {:?}",
                color_texture.usage(),
                MTLTextureUsage::ShaderRead
            );
            self.fallback_frames += 1;
            self.log_fallback_once("input-usage", detail);
            return false;
        }
        let (Some(kernel), Some(intermediate)) = (&self.kernel, &self.intermediate) else {
            self.fallback_frames += 1;
            return false;
        };
        // SAFETY: the caller uploaded `color_texture` into this command
        // buffer's timeline and no encoder is open; both textures
        // outlive the encode (the presenter retains them).
        // `intermediate` is this stage's private RGBA8 texture at the
        // destination extent; the kernel's null scale transform
        // rescales the source to fit it exactly.
        unsafe {
            kernel.encodeToCommandBuffer_sourceTexture_destinationTexture(
                command_buffer,
                color_texture,
                intermediate,
            );
        }
        self.encoded_frames += 1;
        true
    }
}

/// Validation post-processor attached when spatial or temporal scaling is
/// requested on a supported OS. It validates stage extents and counts
/// frames. For `Temporal` it also logs the refusal once (the colour-only
/// stream has no depth/motion/jitter) and leaves the conventional path
/// untouched. For `Spatial` it encodes nothing itself — the presenter
/// reads [`MetalFxMode`] back through the trait and drives
/// [`MetalFxSpatialStage`] in its encode path, which the
/// `PresentationPostProcessor` hook cannot do.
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
        if self.mode == MetalFxMode::Temporal && !self.refusal_logged {
            self.refusal_logged = true;
            eprintln!(
                "[metalfx] temporal upscaling requested ({}x{} -> {}x{}) but the \
                 present stream carries colour only (no depth, motion vectors \
                 or jitter); falling back to conventional scaling",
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
///   colour-only refusal once (see module docs) and falls back.
/// - `Spatial` on macOS < 13 → logs the version refusal, returns `None`.
/// - `Spatial` on macOS 13+ → a validating post-processor whose mode the
///   presenter reads back to enable its spatial encode stage.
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
        assert_eq!(MetalFxMode::parse("spatial").unwrap(), MetalFxMode::Spatial);
        assert!(MetalFxMode::parse("on").is_err());
        assert_eq!(MetalFxMode::Spatial.name(), "spatial");
        assert!(MetalFxMode::Spatial.is_spatial());
        assert!(!MetalFxMode::Spatial.is_temporal());
        assert_eq!(MetalFxMode::Temporal.name(), "temporal");
        assert_eq!(MetalFxMode::Interpolation.name(), "interpolation");
        assert_eq!(MetalFxMode::default(), MetalFxMode::Off);
    }

    #[test]
    fn metalfx_mode_from_env_value() {
        assert_eq!(mode_from_env_value(None).unwrap(), MetalFxMode::Off);
        assert_eq!(mode_from_env_value(Some("")).unwrap(), MetalFxMode::Off);
        assert_eq!(
            mode_from_env_value(Some("spatial")).unwrap(),
            MetalFxMode::Spatial
        );
        assert_eq!(
            mode_from_env_value(Some("temporal")).unwrap(),
            MetalFxMode::Temporal
        );
        assert!(mode_from_env_value(Some("banana")).is_err());
    }

    #[test]
    fn metalfx_spatial_config_rejects_downscales_and_bad_extents() {
        let upscale = MetalFxSpatialConfig::new((1280, 720), (1920, 1080));
        assert_eq!(metalfx_spatial_config_rejection(&upscale), None);
        // Equal extents refuse (`not-an-upscale`), matching the Swift
        // stage: a same-size scaler pass is wasted work next to the
        // conventional quad.
        let same = MetalFxSpatialConfig::new((1280, 720), (1280, 720));
        assert_eq!(
            metalfx_spatial_config_rejection(&same),
            Some("not-an-upscale")
        );
        // One axis equal, the other enlarged also engages.
        let mixed = MetalFxSpatialConfig::new((1280, 720), (1280, 1080));
        assert_eq!(metalfx_spatial_config_rejection(&mixed), None);
        let downscale = MetalFxSpatialConfig::new((1920, 1080), (1280, 720));
        assert_eq!(
            metalfx_spatial_config_rejection(&downscale),
            Some("not-an-upscale")
        );
        let zero = MetalFxSpatialConfig::new((0, 720), (1920, 1080));
        assert_eq!(
            metalfx_spatial_config_rejection(&zero),
            Some("invalid-extent")
        );
        let huge = MetalFxSpatialConfig::new((1280, 720), (MAX_PRESENT_DIMENSION + 1, 1080));
        assert_eq!(
            metalfx_spatial_config_rejection(&huge),
            Some("invalid-extent")
        );
        assert_eq!(upscale.input_format, MTLPixelFormat::RGBA8Unorm);
        assert_eq!(upscale.output_format, MTLPixelFormat::RGBA8Unorm);
    }

    #[test]
    fn metalfx_spatial_picture_in_buffer_geometry_validates_content_rect() {
        // larp-amd #622 geometry: a 2560x1440 picture inside a
        // 3840x2160 presented buffer, upscaled to the 3840x2160
        // destination, is a real upscale (judged content -> output),
        // even though output equals the buffer extent.
        let in_buffer =
            MetalFxSpatialConfig::new_with_input_content((3840, 2160), (2560, 1440), (3840, 2160));
        assert_eq!(metalfx_spatial_config_rejection(&in_buffer), None);
        // The validated content for the matching presented texture
        // is the picture rect, not the whole buffer.
        assert_eq!(
            metalfx_spatial_input_content(&in_buffer, (3840, 2160)),
            Some((2560, 1440))
        );
        // A presented texture that is not the descriptor buffer
        // extent (stale-size scaler) never validates.
        assert_eq!(
            metalfx_spatial_input_content(&in_buffer, (2560, 1440)),
            None
        );
        assert_eq!(
            metalfx_spatial_input_content(&in_buffer, (1920, 1080)),
            None
        );
        // Picture larger than its buffer, empty picture, and
        // picture == output all refuse with stable reasons.
        let too_big =
            MetalFxSpatialConfig::new_with_input_content((2560, 1440), (3840, 2160), (3840, 2160));
        assert_eq!(
            metalfx_spatial_config_rejection(&too_big),
            Some("input-content-out-of-range")
        );
        assert_eq!(metalfx_spatial_input_content(&too_big, (2560, 1440)), None);
        let empty =
            MetalFxSpatialConfig::new_with_input_content((3840, 2160), (0, 1440), (3840, 2160));
        assert_eq!(
            metalfx_spatial_config_rejection(&empty),
            Some("input-content-out-of-range")
        );
        let same_size_picture =
            MetalFxSpatialConfig::new_with_input_content((3840, 2160), (2560, 1440), (2560, 1440));
        assert_eq!(
            metalfx_spatial_config_rejection(&same_size_picture),
            Some("not-an-upscale")
        );
        // `new` defaults the content to the whole input texture, so
        // every existing caller keeps its previous geometry.
        let whole = MetalFxSpatialConfig::new((1280, 720), (1920, 1080));
        assert_eq!(whole.input_content_width, 1280);
        assert_eq!(whole.input_content_height, 720);
        assert_eq!(
            metalfx_spatial_input_content(&whole, (1280, 720)),
            Some((1280, 720))
        );
    }

    #[test]
    fn metalfx_spatial_supported_input_formats_are_the_8bit_present_formats() {
        assert!(spatial_supported_input_format(MTLPixelFormat::RGBA8Unorm));
        assert!(spatial_supported_input_format(MTLPixelFormat::BGRA8Unorm));
        assert!(!spatial_supported_input_format(
            MTLPixelFormat::RGBA8Unorm_sRGB
        ));
        assert!(!spatial_supported_input_format(
            MTLPixelFormat::BGRA8Unorm_sRGB
        ));
        assert!(!spatial_supported_input_format(MTLPixelFormat::RGBA16Float));
    }

    #[test]
    fn metalfx_spatial_same_shape_ignores_advisory_input_format() {
        let rgba = MetalFxSpatialConfig::new((1920, 1080), (2560, 1440));
        let bgra = MetalFxSpatialConfig {
            input_format: MTLPixelFormat::BGRA8Unorm,
            ..rgba
        };
        // Same extents/output: the live (adapted) scaler is reused even
        // though the presenter keeps requesting its RGBA8 guess.
        assert!(same_scaler_shape(bgra, rgba));
        assert!(same_scaler_shape(rgba, bgra));
        // A picture-rect change on the same buffer/output is a real
        // reconfiguration: `encode` feeds the stored config's content
        // rect to the scaler, so reusing the live scaler would scale
        // the stale region.
        let picture_in_buffer =
            MetalFxSpatialConfig::new_with_input_content((1920, 1080), (1280, 720), (2560, 1440));
        assert!(!same_scaler_shape(picture_in_buffer, rgba));
        assert!(!same_scaler_shape(rgba, picture_in_buffer));
        // Any extent or output-format change is a real reconfiguration.
        let other_out = MetalFxSpatialConfig::new((1920, 1080), (1920, 1080));
        assert!(!same_scaler_shape(rgba, other_out));
        let other_out_format = MetalFxSpatialConfig {
            output_format: MTLPixelFormat::BGRA8Unorm,
            ..rgba
        };
        assert!(!same_scaler_shape(rgba, other_out_format));
    }

    #[test]
    fn metalfx_spatial_post_processor_reports_mode_and_name() {
        let processor = MetalFxPostProcessor::new(MetalFxMode::Spatial);
        assert_eq!(processor.name(), "metalfx-spatial");
        assert_eq!(processor.metalfx_mode(), MetalFxMode::Spatial);
        // The presenter-facing factory mirrors the OS gate.
        assert_eq!(
            post_processor_for_mode(MetalFxMode::Spatial).is_some(),
            spatial_scaler_os_supported()
        );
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
    fn metalfx_post_processor_rejects_viewport_outside_target() {
        let mut processor = MetalFxPostProcessor::new(MetalFxMode::Spatial);
        // The test helper's viewport is the full target: valid.
        processor
            .prepare(&stage((1280, 720), (1920, 1080)))
            .unwrap();
        assert_eq!(processor.frames_seen(), 1);
        // Zero-size, overflowing and out-of-target viewports refuse
        // before counting a frame.
        for viewport in [
            (0, 0, 0, 1080),
            (0, 0, 1920, 0),
            (100, 0, 1920, 1080),
            (0, 100, 1920, 1080),
            (usize::MAX, 0, 2, 1080),
        ] {
            let mut bad = stage((1280, 720), (1920, 1080));
            bad.viewport = viewport;
            assert!(
                processor.prepare(&bad).is_err(),
                "viewport {viewport:?} must refuse"
            );
        }
        assert_eq!(processor.frames_seen(), 1);
    }

    #[test]
    fn metalfx_spatial_ensure_config_change_clears_format_adaptation_block() {
        // No GPU on this host: nothing to verify (same early-return
        // shape as the presenter tests in `presentation.rs`).
        let Ok(gpu) = crate::compute::NativeCompute::new() else {
            return;
        };
        let mut stage = MetalFxSpatialStage::new();
        stage.unsupported_adapted_format = Some(MTLPixelFormat::BGRA8Unorm);
        stage.adaptation_logged = true;
        // A configuration change (here: first use of a new extent)
        // must clear the previous configuration's format block, so a
        // later encode retries adaptation instead of permanently
        // falling back. The clear happens whether scaler creation
        // succeeds or fails, so only the cleared state is asserted.
        let _ = stage.ensure(
            gpu.device(),
            MetalFxSpatialConfig::new((1280, 720), (1920, 1080)),
        );
        assert_eq!(stage.unsupported_adapted_format, None);
        assert!(!stage.adaptation_logged);
    }

    #[test]
    fn metalfx_route_matrix_off_temporal_equal_downscale_and_live_resize() {
        let down = ((1920, 1080), (1280, 720));
        let up = ((1280, 720), (1920, 1080));
        let same = ((1280, 720), (1280, 720));
        // `off` never engages any stage, even for a downscale.
        assert_eq!(
            metalfx_route(MetalFxMode::Off, down.0, down.1, true, false),
            MetalFxRoute::Conventional
        );
        assert_eq!(
            metalfx_route(MetalFxMode::Off, up.0, up.1, false, false),
            MetalFxRoute::Conventional
        );
        // Temporal/interpolation stay refused (conventional), never Lanczos.
        assert_eq!(
            metalfx_route(MetalFxMode::Temporal, down.0, down.1, true, false),
            MetalFxRoute::Conventional
        );
        assert_eq!(
            metalfx_route(MetalFxMode::Interpolation, down.0, down.1, false, false),
            MetalFxRoute::Conventional
        );
        // Spatial: downscale on either axis routes to Lanczos.
        assert_eq!(
            metalfx_route(MetalFxMode::Spatial, down.0, down.1, true, false),
            MetalFxRoute::Lanczos
        );
        assert_eq!(
            metalfx_route(MetalFxMode::Spatial, (1920, 720), (1280, 1080), true, false),
            MetalFxRoute::Lanczos
        );
        assert_eq!(
            metalfx_route(MetalFxMode::Spatial, (1280, 1080), (1920, 720), true, false),
            MetalFxRoute::Lanczos
        );
        // Spatial: strict upscale uses spatial when supported, Lanczos
        // when spatial is unavailable; equal extents stay conventional.
        assert_eq!(
            metalfx_route(MetalFxMode::Spatial, up.0, up.1, true, false),
            MetalFxRoute::Spatial
        );
        assert_eq!(
            metalfx_route(MetalFxMode::Spatial, up.0, up.1, false, false),
            MetalFxRoute::Lanczos
        );
        assert_eq!(
            metalfx_route(MetalFxMode::Spatial, same.0, same.1, true, false),
            MetalFxRoute::Conventional
        );
        assert_eq!(
            metalfx_route(MetalFxMode::Spatial, same.0, same.1, false, false),
            MetalFxRoute::Conventional
        );
        // One axis enlarged, the other equal is still a strict upscale.
        assert_eq!(
            metalfx_route(MetalFxMode::Spatial, (1280, 720), (1280, 1080), true, false),
            MetalFxRoute::Spatial
        );
        // Live resize suppresses every MetalFX stage.
        assert_eq!(
            metalfx_route(MetalFxMode::Spatial, up.0, up.1, true, true),
            MetalFxRoute::Conventional
        );
        assert_eq!(
            metalfx_route(MetalFxMode::Spatial, down.0, down.1, true, true),
            MetalFxRoute::Conventional
        );
        // Invalid extents stay conventional on every path.
        assert_eq!(
            metalfx_route(MetalFxMode::Spatial, (0, 720), (1920, 1080), true, false),
            MetalFxRoute::Conventional
        );
        assert_eq!(
            metalfx_route(
                MetalFxMode::Spatial,
                (1280, 720),
                (MAX_PRESENT_DIMENSION + 1, 1080),
                false,
                false
            ),
            MetalFxRoute::Conventional
        );
    }

    #[test]
    fn metalfx_lanczos_config_rejects_equal_and_invalid_but_not_downscale() {
        let downscale = MetalFxLanczosConfig::new((1920, 1080), (1280, 720));
        assert_eq!(metalfx_lanczos_config_rejection(&downscale), None);
        // Upscale passes too: Lanczos is the fallback when spatial is
        // unavailable.
        let upscale = MetalFxLanczosConfig::new((1280, 720), (1920, 1080));
        assert_eq!(metalfx_lanczos_config_rejection(&upscale), None);
        let same = MetalFxLanczosConfig::new((1280, 720), (1280, 720));
        assert_eq!(
            metalfx_lanczos_config_rejection(&same),
            Some("equal-extent")
        );
        let zero = MetalFxLanczosConfig::new((1920, 0), (1280, 720));
        assert_eq!(
            metalfx_lanczos_config_rejection(&zero),
            Some("invalid-extent")
        );
        let huge = MetalFxLanczosConfig::new((1920, 1080), (1280, MAX_PRESENT_DIMENSION + 1));
        assert_eq!(
            metalfx_lanczos_config_rejection(&huge),
            Some("invalid-extent")
        );
        // The Lanczos input-format gate is the spatial stage's 8-bit set.
        assert!(spatial_supported_input_format(downscale.input_format));
        assert!(spatial_supported_input_format(MTLPixelFormat::BGRA8Unorm));
        assert!(!spatial_supported_input_format(
            MTLPixelFormat::RGBA8Unorm_sRGB
        ));
        assert!(!spatial_supported_input_format(MTLPixelFormat::RGBA16Float));
    }

    #[test]
    fn lanczos_intermediate_reuse_requires_exact_private_shader_shape() {
        let usage = MTLTextureUsage::ShaderRead | MTLTextureUsage::ShaderWrite;
        assert!(lanczos_intermediate_reusable(
            1280,
            720,
            MTLPixelFormat::RGBA8Unorm,
            MTLStorageMode::Private,
            usage,
            1280,
            720,
            MTLPixelFormat::RGBA8Unorm,
        ));
        // Wrong extent, format, storage or missing write/read usage refuse.
        assert!(!lanczos_intermediate_reusable(
            1920,
            720,
            MTLPixelFormat::RGBA8Unorm,
            MTLStorageMode::Private,
            usage,
            1280,
            720,
            MTLPixelFormat::RGBA8Unorm,
        ));
        assert!(!lanczos_intermediate_reusable(
            1280,
            720,
            MTLPixelFormat::BGRA8Unorm,
            MTLStorageMode::Private,
            usage,
            1280,
            720,
            MTLPixelFormat::RGBA8Unorm,
        ));
        assert!(!lanczos_intermediate_reusable(
            1280,
            720,
            MTLPixelFormat::RGBA8Unorm,
            MTLStorageMode::Shared,
            usage,
            1280,
            720,
            MTLPixelFormat::RGBA8Unorm,
        ));
        assert!(!lanczos_intermediate_reusable(
            1280,
            720,
            MTLPixelFormat::RGBA8Unorm,
            MTLStorageMode::Private,
            MTLTextureUsage::ShaderRead,
            1280,
            720,
            MTLPixelFormat::RGBA8Unorm,
        ));
    }

    #[test]
    fn metalfx_lanczos_stage_counters_count_fallbacks_without_encoding() {
        let mut stage = MetalFxLanczosStage::new();
        assert_eq!(stage.kernel_creations(), 0);
        assert_eq!(stage.encoded_frames(), 0);
        assert_eq!(stage.fallback_frames(), 0);
        // A failed configuration counts one fallback frame and drops
        // any live intermediate, without creating a kernel.
        stage.config = Some(MetalFxLanczosConfig::new((1920, 1080), (1280, 720)));
        stage.fail(
            MetalFxLanczosConfig::new((0, 1080), (1280, 720)),
            "invalid-extent",
            "test failure".into(),
        );
        assert_eq!(stage.config(), None);
        assert_eq!(stage.fallback_frames(), 1);
        assert_eq!(stage.encoded_frames(), 0);
        assert_eq!(stage.kernel_creations(), 0);
        // The spatial stage's creation counter starts at zero and only
        // `ensure` advances it (no GPU needed to observe the baseline).
        let spatial = MetalFxSpatialStage::new();
        assert_eq!(spatial.scaler_creations(), 0);
        assert_eq!(spatial.config(), None);
    }

    #[test]
    fn metalfx_thread_qos_parse_mirrors_metalx_switch_semantics() {
        use std::ffi::OsStr;
        // Unset/empty defaults to user-interactive (MetalX
        // VICTORY_METAL_THREAD_QOS behaviour).
        assert_eq!(
            MetalFxThreadQos::parse(None),
            Ok(Some(MetalFxThreadQos::UserInteractive))
        );
        assert_eq!(
            MetalFxThreadQos::parse(Some(OsStr::new(""))),
            Ok(Some(MetalFxThreadQos::UserInteractive))
        );
        // Explicit opt-outs ask for nothing.
        for off in ["0", "off", "default"] {
            assert_eq!(
                MetalFxThreadQos::parse(Some(OsStr::new(off))),
                Ok(None),
                "{off:?}"
            );
        }
        assert_eq!(
            MetalFxThreadQos::parse(Some(OsStr::new("user-interactive"))),
            Ok(Some(MetalFxThreadQos::UserInteractive))
        );
        assert_eq!(
            MetalFxThreadQos::parse(Some(OsStr::new("user-initiated"))),
            Ok(Some(MetalFxThreadQos::UserInitiated))
        );
        assert_eq!(
            MetalFxThreadQos::parse(Some(OsStr::new("utility"))),
            Ok(Some(MetalFxThreadQos::Utility))
        );
        // Unknown values are rejected, never silently mapped.
        assert_eq!(
            MetalFxThreadQos::parse(Some(OsStr::new("1"))),
            Err("1".to_owned())
        );
        assert_eq!(
            MetalFxThreadQos::parse(Some(OsStr::new("background"))),
            Err("background".to_owned())
        );
        // Raw qos_class_t values and stable names.
        assert_eq!(MetalFxThreadQos::UserInteractive.raw(), 0x21);
        assert_eq!(MetalFxThreadQos::UserInitiated.raw(), 0x19);
        assert_eq!(MetalFxThreadQos::Utility.raw(), 0x11);
        assert_eq!(MetalFxThreadQos::UserInteractive.name(), "user-interactive");
        assert_eq!(MetalFxThreadQos::UserInitiated.name(), "user-initiated");
        assert_eq!(MetalFxThreadQos::Utility.name(), "utility");
        // The env-value shim goes through the same parser.
        assert_eq!(
            metalfx_thread_qos_from_env_value(Some(OsStr::new("utility"))),
            Ok(Some(MetalFxThreadQos::Utility))
        );
        assert_eq!(METALFX_QOS_ENV_VAR, "XENORA_METALFX_QOS");
    }

    #[test]
    fn metalfx_post_processor_for_mode_off_and_interpolation() {
        assert!(post_processor_for_mode(MetalFxMode::Off).is_none());
        assert!(post_processor_for_mode(MetalFxMode::Interpolation).is_none());
    }
}
