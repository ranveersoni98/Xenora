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
//!   Adaptation never builds a scaler on the encode thread in the default
//!   configuration: it kicks the same utility-QoS prewarm worker (see the
//!   prewarm section below), falls back conventionally for the frames
//!   until the adapted scaler publishes, and adopts it on a later frame.
//!   Only the explicit `XENORA_METALFX_PREWARM=0` opt-out builds the
//!   adapted scaler synchronously at encode time, as before. Other
//!   formats (sRGB-tagged, 16-bit float) keep the conventional fallback.
//!   Local probes confirmed BGRA8-in/RGBA8-out encodes with correct
//!   channel order on the probe machine.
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
//!
//! ## Async scaler prewarm (first-present kick)
//!
//! `newSpatialScalerWithDevice:` can stall for hundreds of milliseconds
//! while Metal compiles the scaler's internal shaders — on the present
//! path that stall lands on the first scaled frame. The spatial stage
//! therefore kicks scaler creation onto a utility-QoS worker thread at
//! the first present for a configuration (`ensure` cache miss) and
//! falls back conventionally/Lanczos for the frames until the worker
//! publishes, instead of blocking the encode thread. The worker
//! persists the exact configuration key `{in, out, formats, flags}`
//! beside the shader/binary-archive cache
//! (`metal-binary-archives/metalfx-prewarm.key` under the same
//! `~/Library/Caches/local.xenora.Xenora` root, or
//! `XENORA_BINARY_ARCHIVE_DIR` when set); on a later run whose
//! persisted key matches exactly, Metal's own scaler shader cache is
//! warm, so `ensure` may wait — bounded, and only on that exact match —
//! for the in-flight creation. A missing or mismatched key never
//! waits. Temporal scaling is not wired on this colour-only stream
//! (above), so prewarm covers the spatial scaler; the key carries the
//! mode so a future temporal stage reuses the same shape.
//! Encode-time input-format adaptation (RGBA8 guess → BGRA8 source)
//! uses the same registry/worker, but builds only the adapted scaler
//! (its worker carries a clone of the already-prepared output texture
//! purely so an adopted payload is self-contained; adoption swaps just
//! the scaler and keeps the presenter's prepared output texture) and
//! never waits: `encode` falls back this frame while the adapted
//! scaler is pending, in-default-configuration, exactly like a
//! prewarm-pending `ensure`. The adaptation worker does not overwrite
//! the persisted key — the `ensure` key stays authoritative, so a
//! BGRA texture path does not evict the RGBA exact-match wait on the
//! next launch (and vice versa under the presenter wiring that passes
//! the real source format to `ensure`). A successful key store is the
//! only event that updates the in-process persisted-key copy; a failed
//! or unavailable store leaves the next run on the no-wait path.
//! `XENORA_METALFX_PREWARM=0` restores synchronous `ensure` creation
//! and synchronous encode-time adaptation.

use std::cell::Cell;
use std::collections::{HashMap, HashSet};
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

use objc2::AnyThread;
use objc2::Message;
use objc2::rc::{Retained, autoreleasepool};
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
use objc2_metal_performance_shaders::{MPSImageEdgeMode, MPSImageLanczosScale};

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
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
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

/// Environment opt-out for async scaler prewarm (`XENORA_METALFX_PREWARM=0`
/// restores synchronous scaler creation on the present path).
pub const METALFX_PREWARM_ENV_VAR: &str = "XENORA_METALFX_PREWARM";

/// Bounded wait `ensure` may spend on an in-flight prewarm, and only
/// when the persisted key from a previous run matches the requested
/// configuration exactly (Metal's scaler shader cache is then warm, so
/// creation is expected to finish well inside this bound). A missing
/// or mismatched persisted key never waits at all.
pub const METALFX_PREWARM_EXACT_MATCH_WAIT: Duration = Duration::from_millis(250);

/// Prewarm key file name, beside the binary archives in the shared
/// `metal-binary-archives` cache directory (see
/// [`metalfx_prewarm_key_path`]).
pub const METALFX_PREWARM_KEY_FILE: &str = "metalfx-prewarm.key";

/// Prewarm key flag bit: perceptual colour processing (the only mode
/// `build_spatial_scaler` builds today).
pub const METALFX_PREWARM_FLAG_PERCEPTUAL: u32 = 1 << 0;

/// Exact configuration a prewarmed scaler was created for: input and
/// output extents, input-content (picture-in-buffer) extents, both
/// pixel formats and descriptor flags, plus the scaling mode. The
/// persisted form is the stable text [`MetalFxPrewarmKey::encode`]
/// produces; adoption and waiting require structural equality with the
/// requested key, never a prefix or partial match.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct MetalFxPrewarmKey {
    pub mode: MetalFxMode,
    pub input_width: usize,
    pub input_height: usize,
    pub input_content_width: usize,
    pub input_content_height: usize,
    pub output_width: usize,
    pub output_height: usize,
    pub input_format: MTLPixelFormat,
    pub output_format: MTLPixelFormat,
    pub flags: u32,
}

impl MetalFxPrewarmKey {
    /// Key for the spatial scaler `config` describes (perceptual mode,
    /// matching `build_spatial_scaler`).
    #[must_use]
    pub const fn for_spatial(config: MetalFxSpatialConfig) -> Self {
        Self {
            mode: MetalFxMode::Spatial,
            input_width: config.input_width,
            input_height: config.input_height,
            input_content_width: config.input_content_width,
            input_content_height: config.input_content_height,
            output_width: config.output_width,
            output_height: config.output_height,
            input_format: config.input_format,
            output_format: config.output_format,
            flags: METALFX_PREWARM_FLAG_PERCEPTUAL,
        }
    }

    /// Stable one-line persisted form, e.g.
    /// `xenora-metalfx-prewarm-v1 mode=spatial in=1280x720 content=1280x720 out=1920x1080 formats=70,70 flags=0x1`.
    /// Formats are the numeric `MTLPixelFormat` values, which are part
    /// of Metal's stable ABI and safe to persist across runs.
    #[must_use]
    pub fn encode(self) -> String {
        format!(
            "xenora-metalfx-prewarm-v1 mode={} in={}x{} content={}x{} out={}x{} formats={},{} flags={:#x}",
            self.mode.name(),
            self.input_width,
            self.input_height,
            self.input_content_width,
            self.input_content_height,
            self.output_width,
            self.output_height,
            self.input_format.0,
            self.output_format.0,
            self.flags,
        )
    }

    /// Parse a persisted key line. Returns `None` for anything that is
    /// not exactly the [`Self::encode`] shape: a malformed or foreign
    /// file must read as "no exact match", never as a partial one.
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        let mut tokens = text.split_whitespace();
        if tokens.next() != Some("xenora-metalfx-prewarm-v1") {
            return None;
        }
        let mut mode = None;
        let mut input = None;
        let mut content = None;
        let mut output = None;
        let mut formats = None;
        let mut flags = None;
        for token in tokens {
            let (field, value) = token.split_once('=')?;
            match field {
                "mode" if mode.is_none() => mode = Some(MetalFxMode::parse(value).ok()?),
                "in" if input.is_none() => input = Some(parse_prewarm_extent(value)?),
                "content" if content.is_none() => content = Some(parse_prewarm_extent(value)?),
                "out" if output.is_none() => output = Some(parse_prewarm_extent(value)?),
                "formats" if formats.is_none() => {
                    let (input_format, output_format) = value.split_once(',')?;
                    formats = Some((
                        MTLPixelFormat(input_format.parse().ok()?),
                        MTLPixelFormat(output_format.parse().ok()?),
                    ));
                }
                "flags" if flags.is_none() => {
                    flags = Some(u32::from_str_radix(value.strip_prefix("0x")?, 16).ok()?);
                }
                _ => return None,
            }
        }
        Some(Self {
            mode: mode?,
            input_width: input?.0,
            input_height: input?.1,
            input_content_width: content?.0,
            input_content_height: content?.1,
            output_width: output?.0,
            output_height: output?.1,
            input_format: formats?.0,
            output_format: formats?.1,
            flags: flags?,
        })
    }

    /// Whether persisted key `text` (when present) is exactly this key.
    #[must_use]
    pub fn matches_persisted(self, text: Option<&str>) -> bool {
        text.is_some_and(|text| Self::parse(text) == Some(self))
    }
}

fn parse_prewarm_extent(text: &str) -> Option<(usize, usize)> {
    let (width, height) = text.split_once('x')?;
    Some((width.parse().ok()?, height.parse().ok()?))
}

/// Whether async prewarm is enabled for an environment value in the
/// shape [`metalfx_prewarm_enabled`] receives: unset or anything but
/// exactly `0` enables it; `0` opts out to synchronous creation.
#[must_use]
pub fn metalfx_prewarm_enabled_from(value: Option<&str>) -> bool {
    value.map_or(true, |value| value.trim() != "0")
}

/// Whether async prewarm is enabled, resolved once per process.
#[must_use]
pub fn metalfx_prewarm_enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| {
        metalfx_prewarm_enabled_from(std::env::var(METALFX_PREWARM_ENV_VAR).ok().as_deref())
    })
}

/// The prewarm cache directory for `home` and an optional binary-archive
/// override directory, mirroring the existing cache conventions: an
/// absolute `XENORA_BINARY_ARCHIVE_DIR` wins (a relative override is
/// refused, as in the binary-archive session); otherwise the key lives
/// in `metal-binary-archives` under the shared macOS cache root
/// `~/Library/Caches/local.xenora.Xenora` (the `macos_cache_directory`
/// pattern in `crates/loader/src/output_path.rs`), beside the shader
/// binary archives. `None` when neither source yields an absolute path.
#[must_use]
pub fn metalfx_prewarm_dir_from(
    home: Option<&Path>,
    archive_override: Option<&Path>,
) -> Option<PathBuf> {
    if let Some(override_dir) = archive_override {
        return override_dir
            .is_absolute()
            .then(|| override_dir.to_path_buf());
    }
    let home = home?;
    home.is_absolute()
        .then(|| home.join("Library/Caches/local.xenora.Xenora/metal-binary-archives"))
}

/// Path of the persisted prewarm key file in this process, or `None`
/// when no absolute cache directory is available. Unit tests never
/// touch a developer's real cache through the global wrappers
/// (mirroring `slot86_used_pipelines_path` in the loader); tests use
/// [`load_prewarm_key_from`] / [`store_prewarm_key_to`] on explicit
/// paths instead.
#[must_use]
pub fn metalfx_prewarm_key_path() -> Option<PathBuf> {
    #[cfg(test)]
    {
        None
    }
    #[cfg(not(test))]
    {
        let override_dir = std::env::var_os("XENORA_BINARY_ARCHIVE_DIR").map(PathBuf::from);
        let home = std::env::var_os("HOME").map(PathBuf::from);
        metalfx_prewarm_dir_from(home.as_deref(), override_dir.as_deref())
            .map(|dir| dir.join(METALFX_PREWARM_KEY_FILE))
    }
}

/// Read and validate a persisted prewarm key at `path`; `None` when the
/// file is absent, unreadable, or not exactly a parseable key.
#[must_use]
pub fn load_prewarm_key_from(path: &Path) -> Option<String> {
    let text = std::fs::read_to_string(path).ok()?;
    let text = text.trim();
    MetalFxPrewarmKey::parse(text)?;
    Some(text.to_owned())
}

/// Persist `key_text` at `path` atomically (temporary sibling file then
/// rename, as the binary-archive writers do). Fail-open by contract:
/// callers log and continue, because a lost key only means the next run
/// takes the no-wait path again. The temporary sibling name is unique
/// per store (`<key>.tmp-<n>`), because two configurations may persist
/// concurrently (an `ensure` creation and a resize-settled creation):
/// a shared temporary name would let one store rename the other's
/// bytes, leaving the file holding a key this store never wrote.
pub fn store_prewarm_key_to(path: &Path, key_text: &str) -> std::io::Result<()> {
    static STORE_SEQUENCE: AtomicU64 = AtomicU64::new(0);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let sequence = STORE_SEQUENCE.fetch_add(1, Ordering::Relaxed);
    let mut temporary = path.to_path_buf();
    temporary.set_extension(format!("tmp-{sequence}"));
    std::fs::write(&temporary, key_text)?;
    std::fs::rename(&temporary, path)
}

struct PersistedPrewarmKey {
    loaded: bool,
    key: Option<String>,
}

fn persisted_key_cache() -> &'static Mutex<PersistedPrewarmKey> {
    static CACHE: OnceLock<Mutex<PersistedPrewarmKey>> = OnceLock::new();
    CACHE.get_or_init(|| {
        Mutex::new(PersistedPrewarmKey {
            loaded: false,
            key: None,
        })
    })
}

/// The persisted key text, loaded from disk once per process and then
/// served from memory, so per-frame `ensure` calls never touch the
/// filesystem. A successful worker creation updates the in-process
/// copy through [`note_prewarm_key_persisted`].
fn persisted_prewarm_key_text() -> Option<String> {
    let mut cache = persisted_key_cache()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if !cache.loaded {
        cache.loaded = true;
        cache.key = metalfx_prewarm_key_path().and_then(|path| load_prewarm_key_from(&path));
    }
    cache.key.clone()
}

fn note_prewarm_key_persisted(key_text: &str) {
    let mut cache = persisted_key_cache()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    cache.loaded = true;
    cache.key = Some(key_text.to_owned());
}

/// One prewarmed scaler plus its private output texture, built by the
/// worker for one exact [`MetalFxPrewarmKey`].
struct PrewarmPayload {
    config: MetalFxSpatialConfig,
    scaler: Retained<ProtocolObject<dyn MTLFXSpatialScaler>>,
    output_texture: Retained<ProtocolObject<dyn MTLTexture>>,
}

// SAFETY: the scaler and texture are created by the worker thread
// inside its autorelease pool and handed to the present thread exactly
// once, through the slot mutex. Metal documents its device-created
// objects as usable from any thread once creation completes; the
// payload is never touched concurrently (the slot mutex serializes
// publish/take, and `take_ready` moves ownership to a single taker).
unsafe impl Send for PrewarmPayload {}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PrewarmSlotKind {
    Pending,
    Ready,
    Failed,
    Consumed,
}

enum PrewarmState {
    Pending,
    Ready(Option<PrewarmPayload>),
    Failed(String),
    Consumed,
}

/// One in-flight or finished prewarm creation. The worker publishes
/// exactly once; present-path callers observe through `kind` and may
/// `take_ready` at most once (a second stage for the same key kicks a
/// fresh creation instead of sharing a stateful scaler object).
struct PrewarmSlot {
    state: Mutex<PrewarmState>,
    changed: Condvar,
}

impl PrewarmSlot {
    fn new() -> Self {
        Self {
            state: Mutex::new(PrewarmState::Pending),
            changed: Condvar::new(),
        }
    }

    fn kind(&self) -> PrewarmSlotKind {
        let state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match &*state {
            PrewarmState::Pending => PrewarmSlotKind::Pending,
            PrewarmState::Ready(_) => PrewarmSlotKind::Ready,
            PrewarmState::Failed(_) => PrewarmSlotKind::Failed,
            PrewarmState::Consumed => PrewarmSlotKind::Consumed,
        }
    }

    fn publish_ready(&self, payload: PrewarmPayload) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *state = PrewarmState::Ready(Some(payload));
        self.changed.notify_all();
    }

    fn publish_failed(&self, detail: String) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *state = PrewarmState::Failed(detail);
        self.changed.notify_all();
    }

    fn failed_detail(&self) -> Option<String> {
        let state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match &*state {
            PrewarmState::Failed(detail) => Some(detail.clone()),
            _ => None,
        }
    }

    fn take_ready(&self) -> Option<PrewarmPayload> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match &mut *state {
            PrewarmState::Ready(payload) => {
                let taken = payload.take();
                if taken.is_some() {
                    *state = PrewarmState::Consumed;
                }
                taken
            }
            _ => None,
        }
    }

    /// Block until the worker publishes or `timeout` elapses. Callers
    /// re-check `kind` afterwards; this is only ever called on the
    /// exact-persisted-match path (see [`prewarm_decision`]). The wait
    /// loops to the deadline instead of returning on the first wakeup,
    /// so a spurious wakeup cannot shorten the bounded wait into an
    /// immediate fallback while the worker is about to publish.
    fn wait_ready(&self, timeout: Duration) {
        let deadline = Instant::now().checked_add(timeout);
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        loop {
            if !matches!(&*state, PrewarmState::Pending) {
                return;
            }
            let Some(deadline) = deadline else {
                return;
            };
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                return;
            };
            if remaining.is_zero() {
                return;
            }
            match self.changed.wait_timeout(state, remaining) {
                Ok((guard, _)) => state = guard,
                Err(poisoned) => state = poisoned.into_inner().0,
            }
        }
    }
}

/// What `ensure` should do about prewarm for one configuration. Pure
/// so the wait policy (the correctness-sensitive part) is testable
/// without a GPU or a worker thread.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PrewarmDecision {
    /// A ready scaler for exactly this key exists: adopt it.
    Adopt,
    /// In flight and the persisted key matches exactly: bounded wait.
    WaitExactMatch,
    /// In flight (or just consumed by another stage) without an exact
    /// persisted match: fall back this frame, never block.
    FallbackWhilePending,
    /// The worker's creation failed: fail this configuration.
    FailSlot,
    /// No slot yet: kick the worker (the caller then re-decides on the
    /// fresh Pending slot, which may still wait on an exact match).
    Kick,
    /// Prewarm disabled: synchronous creation, the pre-existing path.
    Synchronous,
}

fn prewarm_decision(
    slot: Option<PrewarmSlotKind>,
    persisted_exact_match: bool,
    enabled: bool,
) -> PrewarmDecision {
    if !enabled {
        return PrewarmDecision::Synchronous;
    }
    match slot {
        None => PrewarmDecision::Kick,
        Some(PrewarmSlotKind::Ready) => PrewarmDecision::Adopt,
        Some(PrewarmSlotKind::Failed) => PrewarmDecision::FailSlot,
        Some(PrewarmSlotKind::Pending) => {
            if persisted_exact_match {
                PrewarmDecision::WaitExactMatch
            } else {
                PrewarmDecision::FallbackWhilePending
            }
        }
        // Consumed by another stage: this caller cannot adopt a
        // stateful scaler someone else owns, so it falls back and a
        // later frame kicks a fresh creation if still unconfigured.
        Some(PrewarmSlotKind::Consumed) => PrewarmDecision::FallbackWhilePending,
    }
}

/// What `encode` should do about an input-format adaptation for one
/// configuration. Unlike [`prewarm_decision`] there is no wait arm:
/// `encode` runs on the present/encode thread and must never block on
/// scaler creation, exact persisted match or not. Pure so the policy
/// is testable without a GPU or a worker thread.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AdaptationDecision {
    /// A ready adapted scaler exists: adopt it and encode this frame.
    Adopt,
    /// Still creating (or just kicked): fall back this frame.
    FallbackPending,
    /// The adapted creation failed: fall back and remember the format.
    FallbackFailed,
    /// Prewarm disabled: build the adapted scaler synchronously (the
    /// explicit `XENORA_METALFX_PREWARM=0` opt-out only).
    Synchronous,
}

fn adaptation_decision(slot: Option<PrewarmSlotKind>, prewarm_enabled: bool) -> AdaptationDecision {
    if !prewarm_enabled {
        return AdaptationDecision::Synchronous;
    }
    match slot {
        Some(PrewarmSlotKind::Ready) => AdaptationDecision::Adopt,
        Some(PrewarmSlotKind::Failed) => AdaptationDecision::FallbackFailed,
        // Pending/Consumed/None: the caller kicks (or re-kicks after a
        // consume) through the registry and falls back this frame.
        _ => AdaptationDecision::FallbackPending,
    }
}

/// Process-wide prewarm registry, keyed by (device object identity,
/// exact key). Initialised once (the dispatch-once shape); insertion
/// of a Pending slot is the once-per-key kick: only the inserter
/// spawns the worker, so creation for a key happens at most once per
/// adoption cycle no matter how many frames race it.
fn prewarm_registry() -> &'static Mutex<HashMap<(usize, MetalFxPrewarmKey), Arc<PrewarmSlot>>> {
    static REGISTRY: OnceLock<Mutex<HashMap<(usize, MetalFxPrewarmKey), Arc<PrewarmSlot>>>> =
        OnceLock::new();
    REGISTRY.get_or_init(|| Mutex::new(HashMap::new()))
}

fn prewarm_slot_for(device_ptr: usize, key: MetalFxPrewarmKey) -> (Arc<PrewarmSlot>, bool) {
    let mut registry = prewarm_registry()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(slot) = registry.get(&(device_ptr, key))
        && slot.kind() != PrewarmSlotKind::Consumed
    {
        return (slot.clone(), false);
    }
    let slot = Arc::new(PrewarmSlot::new());
    registry.insert((device_ptr, key), slot.clone());
    (slot, true)
}

/// Remove `slot` from the registry for `(device_ptr, key)` — but only
/// if it is still the registered slot. A stage that observed this
/// slot's failure evicts it (its own `failed_config` /
/// unsupported-format memory keeps the failure sticky for that stage),
/// so a *later* stage in the same process may retry creation for the
/// key instead of inheriting one transient failure forever. The
/// identity guard keeps a slow observer from evicting a fresh slot a
/// racing stage has already kicked.
fn evict_prewarm_slot(device_ptr: usize, key: MetalFxPrewarmKey, slot: &Arc<PrewarmSlot>) {
    let mut registry = prewarm_registry()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let still_registered = registry
        .get(&(device_ptr, key))
        .is_some_and(|current| Arc::ptr_eq(current, slot));
    if still_registered {
        registry.remove(&(device_ptr, key));
    }
}

#[derive(Debug)]
enum SpatialBuildError {
    ScalerCreationFailed,
    OutputAllocationFailed,
}

/// Build the scaler and its private output texture for `config` off
/// the present thread (worker) or on it (synchronous fallback). The
/// two failure kinds stay distinct so one-time fallback logging keeps
/// its existing reasons on the synchronous path.
fn build_spatial_scaler_and_output(
    device: &ProtocolObject<dyn MTLDevice>,
    config: MetalFxSpatialConfig,
) -> Result<PrewarmPayload, SpatialBuildError> {
    let scaler =
        build_spatial_scaler(device, config).ok_or(SpatialBuildError::ScalerCreationFailed)?;
    // SAFETY: `scaler` was just created above for this configuration.
    let output_usage = spatial_output_texture_usage(unsafe { scaler.outputTextureUsage() });
    // SAFETY: extents were validated by the caller before the kick
    // (`metalfx_spatial_config_rejection` in `ensure`) and RGBA8Unorm
    // is valid on all Apple GPUs; the descriptor is fully initialized
    // before allocation.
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
    let output_texture = device
        .newTextureWithDescriptor(&texture_descriptor)
        .ok_or(SpatialBuildError::OutputAllocationFailed)?;
    Ok(PrewarmPayload {
        config,
        scaler,
        output_texture,
    })
}

/// What a prewarm worker builds. `Full` is the `ensure` path (scaler
/// plus a fresh private output texture, and the persisted key on
/// success). `ScalerOnly` is encode-time format adaptation: the stage
/// already owns the output texture the presenter samples, so the
/// worker builds just the adapted scaler and carries a clone of that
/// texture in its payload (adoption swaps only the scaler). Adaptation
/// builds never persist a key, so they cannot evict the `ensure` key
/// the next launch's bounded wait depends on.
enum PrewarmBuild {
    Full,
    ScalerOnly {
        output_texture: Retained<ProtocolObject<dyn MTLTexture>>,
    },
}

// SAFETY: same shape as `PrewarmPayload` below — the output texture
// clone is handed to the worker exactly once (through the spawn) and
// inside the worker is only moved into the payload and published
// through the slot mutex; it is never messaged concurrently.
unsafe impl Send for PrewarmBuild {}

/// Spawn the utility-QoS worker that builds the scaler for `key` and
/// publishes it into `slot`. A `Full` success also persists the exact
/// key, so the next run may take the bounded-wait path for this
/// configuration; the in-process persisted-key copy is updated only
/// when that store actually succeeded. Spawn failure publishes a
/// failed slot instead of stranding callers.
fn spawn_spatial_prewarm(
    device: Retained<ProtocolObject<dyn MTLDevice>>,
    config: MetalFxSpatialConfig,
    key: MetalFxPrewarmKey,
    slot: Arc<PrewarmSlot>,
    build_kind: PrewarmBuild,
) {
    let persist_key = matches!(build_kind, PrewarmBuild::Full);
    let slot_for_worker = slot.clone();
    let build = move || {
        let slot = &slot_for_worker;
        // SAFETY: the utility raw value comes from the closed
        // `MetalFxThreadQos` set; the `_self_np` form applies to this
        // worker thread only. Utility QoS keeps the (potentially
        // shader-compiling) creation off the present thread's budget
        // without starving it entirely.
        let _ = unsafe { pthread_set_qos_class_self_np(MetalFxThreadQos::Utility.raw(), 0) };
        autoreleasepool(|_| {
            let built = match build_kind {
                PrewarmBuild::Full => build_spatial_scaler_and_output(&device, config),
                PrewarmBuild::ScalerOnly { output_texture } => {
                    build_spatial_scaler(&device, config)
                        .map(|scaler| PrewarmPayload {
                            config,
                            scaler,
                            output_texture,
                        })
                        .ok_or(SpatialBuildError::ScalerCreationFailed)
                }
            };
            match built {
                Ok(payload) => {
                    if persist_key {
                        let key_text = key.encode();
                        match metalfx_prewarm_key_path() {
                            Some(path) => match store_prewarm_key_to(&path, &key_text) {
                                Ok(()) => note_prewarm_key_persisted(&key_text),
                                Err(error) => {
                                    eprintln!(
                                        "[metalfx] persisting scaler prewarm key to {} failed ({error}); \
                                         next run will not take the exact-match wait for this configuration",
                                        path.display()
                                    );
                                }
                            },
                            None => {
                                eprintln!(
                                    "[metalfx] no absolute cache directory for the scaler prewarm key; \
                                 next run will not take the exact-match wait for this configuration"
                                );
                            }
                        }
                    }
                    slot.publish_ready(payload);
                }
                Err(SpatialBuildError::ScalerCreationFailed) => {
                    let context = if persist_key { "prewarm" } else { "adaptation" };
                    slot.publish_failed(format!(
                    "newSpatialScalerWithDevice returned nil for {:?} input {}x{} -> {}x{} ({context})",
                    config.input_format,
                    config.input_width,
                    config.input_height,
                    config.output_width,
                    config.output_height,
                ));
                }
                Err(SpatialBuildError::OutputAllocationFailed) => {
                    slot.publish_failed(format!(
                        "private RGBA8 output texture allocation failed for {}x{} (prewarm)",
                        config.output_width, config.output_height
                    ));
                }
            }
        });
    };
    match std::thread::Builder::new()
        .name("xenora-metalfx-prewarm".to_owned())
        .spawn(build)
    {
        Ok(_) => {}
        Err(error) => {
            slot.publish_failed(format!("prewarm worker thread spawn failed: {error}"));
        }
    }
}

fn log_spatial_active(config: MetalFxSpatialConfig) {
    eprintln!(
        "[metalfx] spatial scaling active ({}x{} {:?} -> {}x{} {:?}, private intermediate)",
        config.input_width,
        config.input_height,
        config.input_format,
        config.output_width,
        config.output_height,
        config.output_format,
    );
}

/// Outcome of one async encode-time format adaptation attempt.
enum AdaptationAttempt {
    /// The adapted scaler is live; encode may proceed this frame.
    Adopted,
    /// Still creating: fall back this frame, retry adoption next frame.
    Pending,
    /// Creation failed: the caller remembers the format as unsupported.
    Failed(String),
}

/// Outcome of the prewarm branch in `MetalFxSpatialStage::ensure`.
enum PrewarmAdoption {
    Adopted(MetalFxSpatialPrepared),
    /// Still creating (or just kicked): fall back this frame.
    Pending,
    Failed(String),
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
    /// Scalers created by this stage over its lifetime (the Swift
    /// stage's `scalerCreations`): reuse and live-resize suppression are
    /// observable through it. Encode-time format adaptations count too:
    /// each adopted adapted scaler is a creation for the same extents
    /// configuration.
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

    /// Scalers created by this stage over its lifetime.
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
    /// With prewarm enabled (default), the first miss for a configuration
    /// also returns `None` (logged once as `prewarm-pending`) while a
    /// utility-QoS worker creates the scaler; a later frame adopts the
    /// finished scaler for exactly this configuration. See the prewarm
    /// section above `build_spatial_scaler_and_output`.
    pub fn ensure(
        &mut self,
        device: &ProtocolObject<dyn MTLDevice>,
        config: MetalFxSpatialConfig,
    ) -> Option<MetalFxSpatialPrepared> {
        if let Some(rejection) = metalfx_spatial_config_rejection(&config) {
            let detail = match rejection {
                "invalid-extent" => format!(
                    "spatial scaling needs valid nonzero extents within {MAX_PRESENT_DIMENSION}, \
                     got {}x{} -> {}x{}",
                    config.input_width,
                    config.input_height,
                    config.output_width,
                    config.output_height,
                ),
                "input-content-out-of-range" => format!(
                    "spatial scaling picture {}x{} does not lie inside presented buffer {}x{}",
                    config.input_content_width,
                    config.input_content_height,
                    config.input_width,
                    config.input_height,
                ),
                _ => format!(
                    "spatial scaling needs a strictly larger destination than the \
                     {}x{} picture, got destination {}x{}",
                    config.input_content_width,
                    config.input_content_height,
                    config.output_width,
                    config.output_height,
                ),
            };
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

        // Async prewarm (first present for this configuration): kick
        // creation on the utility-QoS worker and fall back this frame
        // instead of stalling the encode thread on scaler creation.
        // `try_prewarm` adopts a ready scaler for exactly this key,
        // waits boundedly only on an exact persisted-key match, and
        // otherwise reports Pending — `failed_config` stays clear, so
        // the next frame retries adoption without recreating anything.
        if metalfx_prewarm_enabled() {
            match self.try_prewarm(device, config) {
                PrewarmAdoption::Adopted(prepared) => return Some(prepared),
                PrewarmAdoption::Pending => {
                    self.log_fallback_once(
                        "prewarm-pending",
                        format!(
                            "spatial scaler for {}x{} -> {}x{} is being created on a \
                             background thread; conventional scaling until it is ready",
                            config.input_width,
                            config.input_height,
                            config.output_width,
                            config.output_height,
                        ),
                    );
                    return None;
                }
                PrewarmAdoption::Failed(detail) => {
                    self.fail(config, "scaler-creation-failed", detail);
                    return None;
                }
            }
        }

        let payload = match build_spatial_scaler_and_output(device, config) {
            Ok(payload) => payload,
            Err(SpatialBuildError::ScalerCreationFailed) => {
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
            }
            Err(SpatialBuildError::OutputAllocationFailed) => {
                self.fail(
                    config,
                    "output-allocation-failed",
                    format!(
                        "private RGBA8 output texture allocation failed for {}x{}",
                        config.output_width, config.output_height
                    ),
                );
                return None;
            }
        };
        // SAFETY: `scaler` was just created above for this configuration.
        let required_color_usage = unsafe { payload.scaler.colorTextureUsage() };
        log_spatial_active(config);
        self.scaler_creations += 1;
        self.config = Some(config);
        self.output_texture = Some(payload.output_texture.clone());
        self.scaler = Some(payload.scaler);
        self.failed_config = None;
        apply_metalfx_present_thread_qos();
        Some(MetalFxSpatialPrepared {
            required_color_usage,
            output_texture: payload.output_texture,
        })
    }

    /// Consult (and on first sight, kick) the async prewarm for
    /// `config` on `device`. See the prewarm section above: adoption
    /// requires the slot's key to be exactly `config`'s key, and the
    /// only blocking case is a bounded wait when the persisted key
    /// from a previous run matches exactly.
    fn try_prewarm(
        &mut self,
        device: &ProtocolObject<dyn MTLDevice>,
        config: MetalFxSpatialConfig,
    ) -> PrewarmAdoption {
        let key = MetalFxPrewarmKey::for_spatial(config);
        let persisted_exact = key.matches_persisted(persisted_prewarm_key_text().as_deref());
        // Retain the device once: the registry keys slots by device
        // object identity, and the worker needs its own retain.
        let device_retained = Message::retain(device);
        let device_ptr = Retained::as_ptr(&device_retained) as usize;
        let (slot, inserted) = prewarm_slot_for(device_ptr, key);
        if inserted {
            spawn_spatial_prewarm(
                device_retained,
                config,
                key,
                slot.clone(),
                PrewarmBuild::Full,
            );
        }
        // The decision is re-derived after a bounded wait as well as
        // before it: a wait that times out falls back, a wait that
        // lands adopts below without a second decision round.
        for waited in [false, true] {
            match prewarm_decision(Some(slot.kind()), persisted_exact, true) {
                PrewarmDecision::Adopt => {
                    let Some(payload) = slot.take_ready() else {
                        // Another stage took it between the kind check
                        // and the take: fall back and retry next frame.
                        return PrewarmAdoption::Pending;
                    };
                    debug_assert_eq!(payload.config, config);
                    // SAFETY: `payload.scaler` was created by the worker
                    // for exactly this configuration on this device.
                    let required_color_usage = unsafe { payload.scaler.colorTextureUsage() };
                    log_spatial_active(config);
                    self.scaler_creations += 1;
                    self.config = Some(config);
                    self.output_texture = Some(payload.output_texture.clone());
                    self.scaler = Some(payload.scaler);
                    self.failed_config = None;
                    apply_metalfx_present_thread_qos();
                    return PrewarmAdoption::Adopted(MetalFxSpatialPrepared {
                        required_color_usage,
                        output_texture: payload.output_texture,
                    });
                }
                PrewarmDecision::WaitExactMatch if !waited => {
                    slot.wait_ready(METALFX_PREWARM_EXACT_MATCH_WAIT);
                }
                PrewarmDecision::FailSlot => {
                    // Evict so a later stage may retry this key; this
                    // stage's `failed_config` (set by the caller from
                    // the returned failure) keeps it sticky here.
                    evict_prewarm_slot(device_ptr, key, &slot);
                    return PrewarmAdoption::Failed(
                        slot.failed_detail()
                            .unwrap_or_else(|| "prewarm scaler creation failed".to_owned()),
                    );
                }
                PrewarmDecision::FallbackWhilePending
                | PrewarmDecision::WaitExactMatch
                | PrewarmDecision::Kick
                | PrewarmDecision::Synchronous => {
                    return PrewarmAdoption::Pending;
                }
            }
        }
        PrewarmAdoption::Pending
    }

    /// Swap in an adapted scaler for the same extents/output (only the
    /// input format changed), count the creation, and log the adaptation
    /// once per configuration. The prepared output texture is kept.
    fn adopt_adapted_scaler(
        &mut self,
        scaler: Retained<ProtocolObject<dyn MTLFXSpatialScaler>>,
        adapted: MetalFxSpatialConfig,
    ) {
        self.scaler = Some(scaler);
        self.config = Some(adapted);
        self.scaler_creations += 1;
        if !self.adaptation_logged {
            self.adaptation_logged = true;
            eprintln!(
                "[metalfx] spatial scaling adapted to {:?} input ({}x{} -> {}x{})",
                adapted.input_format,
                adapted.input_width,
                adapted.input_height,
                adapted.output_width,
                adapted.output_height,
            );
        }
    }

    /// Consult (and on first sight, kick) the async adaptation worker
    /// for `adapted` on `device`. Never waits: a pending slot reports
    /// `Pending` so `encode` falls back this frame instead of stalling
    /// the encode thread on `newSpatialScalerWithDevice:`. A failed
    /// slot is evicted (a later stage may retry); this stage remembers
    /// the format through `unsupported_adapted_format`, set by the
    /// caller from the returned `Failed`.
    fn try_adapt_scaler(
        &mut self,
        device: Retained<ProtocolObject<dyn MTLDevice>>,
        adapted: MetalFxSpatialConfig,
    ) -> AdaptationAttempt {
        let Some(output_texture) = self.output_texture.clone() else {
            return AdaptationAttempt::Failed("no prepared output texture to adapt to".to_owned());
        };
        let key = MetalFxPrewarmKey::for_spatial(adapted);
        let device_ptr = Retained::as_ptr(&device) as usize;
        let (slot, inserted) = prewarm_slot_for(device_ptr, key);
        if inserted {
            spawn_spatial_prewarm(
                device,
                adapted,
                key,
                slot.clone(),
                PrewarmBuild::ScalerOnly { output_texture },
            );
        }
        match adaptation_decision(Some(slot.kind()), true) {
            AdaptationDecision::Adopt => {
                let Some(payload) = slot.take_ready() else {
                    // Another stage took it between the kind check and
                    // the take: fall back and retry next frame.
                    return AdaptationAttempt::Pending;
                };
                debug_assert_eq!(payload.config, adapted);
                self.adopt_adapted_scaler(payload.scaler, adapted);
                AdaptationAttempt::Adopted
            }
            AdaptationDecision::FallbackFailed => {
                let detail = slot
                    .failed_detail()
                    .unwrap_or_else(|| "adapted scaler creation failed".to_owned());
                evict_prewarm_slot(device_ptr, key, &slot);
                AdaptationAttempt::Failed(detail)
            }
            AdaptationDecision::FallbackPending | AdaptationDecision::Synchronous => {
                // Synchronous is unreachable here (the decision is
                // queried with prewarm enabled); pending covers it.
                AdaptationAttempt::Pending
            }
        }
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
        // bypassing on every frame. In the default configuration the
        // adapted scaler is built on the prewarm worker —
        // `newSpatialScalerWithDevice:` can stall for hundreds of
        // milliseconds and must not land on the encode thread — so this
        // frame falls back conventionally while it is pending and a
        // later frame adopts it. Synchronous adaptation remains only
        // under the explicit `XENORA_METALFX_PREWARM=0` opt-out.
        // Unsupported formats fall back exactly as an input mismatch did
        // before.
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
            if metalfx_prewarm_enabled() {
                match self.try_adapt_scaler(device, adapted) {
                    AdaptationAttempt::Adopted => {}
                    AdaptationAttempt::Pending => {
                        let detail = format!(
                            "spatial scaler for {source_format:?} input \
                             ({}x{} -> {}x{}) is being created on a background \
                             thread; conventional scaling until it is ready",
                            adapted.input_width,
                            adapted.input_height,
                            adapted.output_width,
                            adapted.output_height,
                        );
                        self.log_fallback_once("adaptation-pending", detail);
                        return false;
                    }
                    AdaptationAttempt::Failed(detail) => {
                        self.unsupported_adapted_format = Some(source_format);
                        self.log_fallback_once("input-format", detail);
                        return false;
                    }
                }
            } else {
                match build_spatial_scaler(&device, adapted) {
                    Some(scaler) => self.adopt_adapted_scaler(scaler, adapted),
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
        }
        // Never sample a stale-shape intermediate: the presenter's quad
        // samples whatever `false` here would have left it sampling, so
        // a mismatched output texture falls back to the source (the
        // caller keeps `sampled_texture` as the source on `false`)
        // instead of presenting black or stretched scaler output.
        // Adaptation changes only the input format, so the pre-adaptation
        // `config` copy describes the expected output shape either way.
        let output_facts = self.output_texture.as_ref().map(|texture| {
            (
                texture.width(),
                texture.height(),
                texture.pixelFormat(),
                texture.storageMode(),
            )
        });
        let output_ok = output_facts.is_some_and(|(width, height, format, storage)| {
            spatial_output_matches(&config, width, height, format, storage)
        });
        if !output_ok {
            let (width, height, format, storage) =
                output_facts.unwrap_or((0, 0, config.output_format, MTLStorageMode::Shared));
            let detail = format!(
                "private output texture is {width}x{height} {format:?} {storage:?}, \
                 expected {}x{} {:?} Private",
                config.output_width, config.output_height, config.output_format,
            );
            self.log_fallback_once("output-mismatch", detail);
            return false;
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
                // Match the presentation sampler at image boundaries. Zero padding
                // mixes transparent black into opaque edge texels during scaling.
                // SAFETY: configure this new kernel before sharing or encoding it.
                unsafe { kernel.setEdgeMode(MPSImageEdgeMode::Clamp) };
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

    #[test]
    fn prewarm_key_encode_parse_roundtrip_and_exact_match_only() {
        let config =
            MetalFxSpatialConfig::new_with_input_content((3840, 2160), (2560, 1440), (3840, 2160));
        let key = MetalFxPrewarmKey::for_spatial(config);
        let text = key.encode();
        // Numeric MTLPixelFormat values are the persisted form.
        assert!(text.contains(&format!(
            "formats={},{}",
            config.input_format.0, config.output_format.0
        )));
        assert!(text.contains("flags=0x1"));
        assert_eq!(MetalFxPrewarmKey::parse(&key.encode()), Some(key));
        assert!(key.matches_persisted(Some(&text)));
        assert!(key.matches_persisted(Some(&format!("  {text}\n"))));
        assert!(!key.matches_persisted(None));
        assert!(!key.matches_persisted(Some("")));
        // Every field participates: changing any one breaks the match.
        let variants = [
            MetalFxPrewarmKey {
                mode: MetalFxMode::Temporal,
                ..key
            },
            MetalFxPrewarmKey {
                input_width: 1920,
                ..key
            },
            MetalFxPrewarmKey {
                input_content_width: 3840,
                ..key
            },
            MetalFxPrewarmKey {
                output_height: 1080,
                ..key
            },
            MetalFxPrewarmKey {
                input_format: MTLPixelFormat::BGRA8Unorm,
                ..key
            },
            MetalFxPrewarmKey {
                output_format: MTLPixelFormat::BGRA8Unorm,
                ..key
            },
            MetalFxPrewarmKey {
                flags: METALFX_PREWARM_FLAG_PERCEPTUAL | 0x2,
                ..key
            },
        ];
        for variant in variants {
            assert_ne!(MetalFxPrewarmKey::parse(&variant.encode()), Some(key));
            assert!(!key.matches_persisted(Some(&variant.encode())));
        }
        // Malformed or foreign persisted text never parses as a match.
        for garbage in [
            "xenora-metalfx-prewarm-v1 mode=spatial in=1280x720",
            "xenora-metalfx-prewarm-v2 mode=spatial in=1x1 content=1x1 out=2x2 formats=70,70 flags=0x1",
            "xenora-metalfx-prewarm-v1 mode=spatial in=1x1 content=1x1 out=2x2 formats=70 flags=0x1",
            "xenora-metalfx-prewarm-v1 mode=banana in=1x1 content=1x1 out=2x2 formats=70,70 flags=0x1",
            "xenora-metalfx-prewarm-v1 mode=spatial in=1x1 content=1x1 out=2x2 formats=70,70 flags=zz",
            "xenora-metalfx-prewarm-v1 mode=spatial in=1x1 content=1x1 out=2x2 formats=70,70 flags=0x1 extra=1",
            "spatial 1280x720 1920x1080",
        ] {
            assert_eq!(MetalFxPrewarmKey::parse(garbage), None, "{garbage:?}");
            assert!(!key.matches_persisted(Some(garbage)));
        }
    }

    #[test]
    fn prewarm_key_file_roundtrip_and_absent_is_no_match() {
        let dir = std::env::temp_dir().join(format!(
            "xenora-metalfx-prewarm-test-{}-{:?}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let path = dir
            .join("metal-binary-archives")
            .join(METALFX_PREWARM_KEY_FILE);
        assert_eq!(
            load_prewarm_key_from(&path),
            None,
            "absent file reads as no key"
        );
        let key =
            MetalFxPrewarmKey::for_spatial(MetalFxSpatialConfig::new((1280, 720), (1920, 1080)));
        store_prewarm_key_to(&path, &key.encode()).expect("store prewarm key");
        assert_eq!(
            load_prewarm_key_from(&path).as_deref(),
            Some(key.encode().as_str())
        );
        // The atomic temp sibling does not linger after rename.
        assert!(!path.with_extension("tmp").exists());
        let names: Vec<String> = std::fs::read_dir(dir.join("metal-binary-archives"))
            .expect("archive dir")
            .map(|entry| {
                entry
                    .expect("dir entry")
                    .file_name()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect();
        assert!(
            names.iter().all(|name| !name.contains(".tmp-")),
            "unique temporary siblings cleaned up: {names:?}"
        );
        // Corrupt content reads as no key, never a partial match.
        std::fs::write(&path, "not a key").expect("corrupt key file");
        assert_eq!(load_prewarm_key_from(&path), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn prewarm_cache_dir_mirrors_binary_archive_conventions() {
        let home = Path::new("/Users/example");
        // Default: shared macOS cache root, beside the binary archives.
        assert_eq!(
            metalfx_prewarm_dir_from(Some(home), None),
            Some(home.join("Library/Caches/local.xenora.Xenora/metal-binary-archives"))
        );
        // Absolute archive override wins.
        let override_dir = Path::new("/tmp/xenora-archives");
        assert_eq!(
            metalfx_prewarm_dir_from(Some(home), Some(override_dir)),
            Some(override_dir.to_path_buf())
        );
        // Relative override is refused (mirrors the archive session),
        // and a relative or missing HOME yields no directory.
        assert_eq!(
            metalfx_prewarm_dir_from(Some(home), Some(Path::new("rel"))),
            None
        );
        assert_eq!(
            metalfx_prewarm_dir_from(Some(Path::new("relative-home")), None),
            None
        );
        assert_eq!(metalfx_prewarm_dir_from(None, None), None);
        assert_eq!(METALFX_PREWARM_KEY_FILE, "metalfx-prewarm.key");
        assert_eq!(METALFX_PREWARM_ENV_VAR, "XENORA_METALFX_PREWARM");
    }

    #[test]
    fn prewarm_decision_waits_only_on_exact_persisted_match() {
        use PrewarmDecision::*;
        use PrewarmSlotKind::*;
        // Disabled prewarm is always the synchronous path.
        for slot in [None, Some(Pending), Some(Ready), Some(Failed)] {
            assert_eq!(prewarm_decision(slot, true, false), Synchronous);
            assert_eq!(prewarm_decision(slot, false, false), Synchronous);
        }
        // No slot: kick (regardless of persisted state; the caller
        // re-decides on the fresh Pending slot).
        assert_eq!(prewarm_decision(None, true, true), Kick);
        assert_eq!(prewarm_decision(None, false, true), Kick);
        // Ready adopts; failed fails — persisted state irrelevant.
        assert_eq!(prewarm_decision(Some(Ready), true, true), Adopt);
        assert_eq!(prewarm_decision(Some(Ready), false, true), Adopt);
        assert_eq!(prewarm_decision(Some(Failed), true, true), FailSlot);
        assert_eq!(prewarm_decision(Some(Failed), false, true), FailSlot);
        // Pending: bounded wait ONLY on an exact persisted match.
        assert_eq!(prewarm_decision(Some(Pending), true, true), WaitExactMatch);
        assert_eq!(
            prewarm_decision(Some(Pending), false, true),
            FallbackWhilePending
        );
        // Consumed by another stage: never wait, fall back.
        assert_eq!(
            prewarm_decision(Some(Consumed), true, true),
            FallbackWhilePending
        );
        assert_eq!(
            prewarm_decision(Some(Consumed), false, true),
            FallbackWhilePending
        );
        // Opt-out parsing: only exactly "0" disables.
        assert!(metalfx_prewarm_enabled_from(None));
        assert!(metalfx_prewarm_enabled_from(Some("")));
        assert!(metalfx_prewarm_enabled_from(Some("1")));
        assert!(!metalfx_prewarm_enabled_from(Some("0")));
        assert!(!metalfx_prewarm_enabled_from(Some(" 0 ")));
    }

    #[test]
    fn prewarm_slot_publishes_once_and_consumes_once() {
        // No GPU needed: slots never touch Metal until a payload is
        // published, and the failed/kind transitions are pure state.
        let slot = PrewarmSlot::new();
        assert_eq!(slot.kind(), PrewarmSlotKind::Pending);
        assert!(slot.take_ready().is_none());
        slot.publish_failed("test failure".into());
        assert_eq!(slot.kind(), PrewarmSlotKind::Failed);
        assert_eq!(slot.failed_detail().as_deref(), Some("test failure"));
        assert!(slot.take_ready().is_none());
    }

    #[test]
    fn spatial_output_usage_and_shape_guards() {
        // The intermediate is sampled by the quad (shader-read) and
        // written by the scaler (shader-write), whatever the scaler
        // reports as its own output usage.
        let usage = spatial_output_texture_usage(MTLTextureUsage::ShaderRead);
        assert!(usage.contains(MTLTextureUsage::ShaderRead | MTLTextureUsage::ShaderWrite));
        let config = MetalFxSpatialConfig::new((1280, 720), (1920, 1080));
        assert!(spatial_output_matches(
            &config,
            1920,
            1080,
            MTLPixelFormat::RGBA8Unorm,
            MTLStorageMode::Private,
        ));
        // Wrong extent, format or storage refuses: `encode` falls back
        // to sampling the source instead of a stale intermediate.
        assert!(!spatial_output_matches(
            &config,
            1280,
            1080,
            MTLPixelFormat::RGBA8Unorm,
            MTLStorageMode::Private,
        ));
        assert!(!spatial_output_matches(
            &config,
            1920,
            1080,
            MTLPixelFormat::BGRA8Unorm,
            MTLStorageMode::Private,
        ));
        assert!(!spatial_output_matches(
            &config,
            1920,
            1080,
            MTLPixelFormat::RGBA8Unorm,
            MTLStorageMode::Shared,
        ));
    }

    #[test]
    fn adaptation_decision_never_waits_and_sync_is_opt_out_only() {
        use AdaptationDecision::*;
        use PrewarmSlotKind::*;
        // Opt-out: every slot state is the synchronous build.
        for slot in [
            None,
            Some(Pending),
            Some(Ready),
            Some(Failed),
            Some(Consumed),
        ] {
            assert_eq!(adaptation_decision(slot, false), Synchronous, "{slot:?}");
        }
        // Default: adopt-ready, fail-failed, and pending in every other
        // state — there is no wait arm, on any persisted-key state.
        assert_eq!(adaptation_decision(Some(Ready), true), Adopt);
        assert_eq!(adaptation_decision(Some(Failed), true), FallbackFailed);
        for slot in [None, Some(Pending), Some(Consumed)] {
            assert_eq!(adaptation_decision(slot, true), FallbackPending, "{slot:?}");
        }
    }

    #[test]
    fn prewarm_failed_slot_eviction_lets_later_stage_retry() {
        // No GPU needed: slots are pure state until a payload publishes.
        // A unique fake device identity keeps this test's registry key
        // away from the parallel GPU tests.
        let device_ptr = 0xF17A_11usize;
        let key = MetalFxPrewarmKey::for_spatial(MetalFxSpatialConfig::new((640, 360), (960, 540)));
        let (slot, inserted) = prewarm_slot_for(device_ptr, key);
        assert!(inserted);
        let (same, inserted) = prewarm_slot_for(device_ptr, key);
        assert!(!inserted && Arc::ptr_eq(&slot, &same));
        slot.publish_failed("transient".into());
        // Sticky until the observing stage evicts it.
        let (sticky, inserted) = prewarm_slot_for(device_ptr, key);
        assert!(!inserted && Arc::ptr_eq(&slot, &sticky));
        // Evicting with a different slot must not remove this one.
        evict_prewarm_slot(device_ptr, key, &Arc::new(PrewarmSlot::new()));
        let (still, inserted) = prewarm_slot_for(device_ptr, key);
        assert!(!inserted && Arc::ptr_eq(&slot, &still));
        evict_prewarm_slot(device_ptr, key, &slot);
        let (fresh, inserted) = prewarm_slot_for(device_ptr, key);
        assert!(inserted && !Arc::ptr_eq(&slot, &fresh));
        assert_eq!(fresh.kind(), PrewarmSlotKind::Pending);
    }

    #[test]
    fn prewarm_slot_wait_ready_loops_to_publish_or_timeout() {
        let slot = Arc::new(PrewarmSlot::new());
        // Pending + short timeout: returns pending (no hang).
        slot.wait_ready(Duration::from_millis(20));
        assert_eq!(slot.kind(), PrewarmSlotKind::Pending);
        // A late publish still lands inside a generous wait.
        let publisher = Arc::clone(&slot);
        let handle = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(20));
            publisher.publish_failed("late failure".into());
        });
        slot.wait_ready(Duration::from_secs(2));
        handle.join().expect("publisher thread");
        assert_eq!(slot.kind(), PrewarmSlotKind::Failed);
        assert_eq!(slot.failed_detail().as_deref(), Some("late failure"));
    }

    #[test]
    fn metalfx_route_with_content_judges_picture_not_buffer() {
        // larp-amd geometry: 2560x1440 picture in a 3840x2160 buffer,
        // destination 3840x2160. Buffer==output reads conventional to
        // the buffer-only route, but picture->output is a real upscale.
        assert_eq!(
            metalfx_route(
                MetalFxMode::Spatial,
                (3840, 2160),
                (3840, 2160),
                true,
                false
            ),
            MetalFxRoute::Conventional
        );
        assert_eq!(
            metalfx_route_with_content(
                MetalFxMode::Spatial,
                (3840, 2160),
                (2560, 1440),
                (3840, 2160),
                true,
                false
            ),
            MetalFxRoute::Spatial
        );
        // Picture == output stays conventional even in a larger buffer.
        assert_eq!(
            metalfx_route_with_content(
                MetalFxMode::Spatial,
                (3840, 2160),
                (1920, 1080),
                (1920, 1080),
                true,
                false
            ),
            MetalFxRoute::Conventional
        );
        // Destination smaller than the picture routes Lanczos;
        // unsupported spatial does too. Off/live-resize never engage.
        assert_eq!(
            metalfx_route_with_content(
                MetalFxMode::Spatial,
                (3840, 2160),
                (2560, 1440),
                (1920, 1080),
                true,
                false
            ),
            MetalFxRoute::Lanczos
        );
        assert_eq!(
            metalfx_route_with_content(
                MetalFxMode::Spatial,
                (3840, 2160),
                (2560, 1440),
                (3840, 2160),
                false,
                false
            ),
            MetalFxRoute::Lanczos
        );
        assert_eq!(
            metalfx_route_with_content(
                MetalFxMode::Off,
                (3840, 2160),
                (2560, 1440),
                (3840, 2160),
                true,
                false
            ),
            MetalFxRoute::Conventional
        );
        assert_eq!(
            metalfx_route_with_content(
                MetalFxMode::Spatial,
                (3840, 2160),
                (2560, 1440),
                (3840, 2160),
                true,
                true
            ),
            MetalFxRoute::Conventional
        );
        // Malformed geometry (picture outside buffer, zero picture)
        // stays conventional, never a scaler encode.
        assert_eq!(
            metalfx_route_with_content(
                MetalFxMode::Spatial,
                (1280, 720),
                (1920, 1080),
                (2560, 1440),
                true,
                false
            ),
            MetalFxRoute::Conventional
        );
        assert_eq!(
            metalfx_route_with_content(
                MetalFxMode::Spatial,
                (1280, 720),
                (0, 720),
                (2560, 1440),
                true,
                false
            ),
            MetalFxRoute::Conventional
        );
    }

    #[test]
    fn metalfx_spatial_bgra_adaptation_adopts_async_on_later_attempt() {
        // Real-GPU test on hosts that have one; early-returns without
        // one, mirroring `metalfx_spatial_ensure_config_change_*`. It
        // drives the adaptation state machine directly (no command
        // buffer): the first attempts kick/pend on the worker, a later
        // attempt adopts the BGRA scaler for the same extents.
        let Ok(gpu) = crate::compute::NativeCompute::new() else {
            return;
        };
        let device = gpu.device();
        let rgba = MetalFxSpatialConfig::new((640, 360), (960, 540));
        let mut stage = MetalFxSpatialStage::new();
        let mut adopted_rgba = false;
        for _ in 0..200 {
            if stage.ensure(device, rgba).is_some() {
                adopted_rgba = true;
                break;
            }
            if stage.failed_config.is_some() {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        if !adopted_rgba {
            // Spatial unsupported/creation-failed on this host: `ensure`
            // has recorded the failure; there is nothing to adapt. This
            // return is not GPU verification of the adaptation path.
            assert!(stage.failed_config.is_some());
            return;
        }
        assert_eq!(stage.config(), Some(rgba));
        let creations_before = stage.scaler_creations();
        let adapted = MetalFxSpatialConfig {
            input_format: MTLPixelFormat::BGRA8Unorm,
            ..rgba
        };
        let mut adopted_bgra = false;
        for _ in 0..200 {
            match stage.try_adapt_scaler(Message::retain(device), adapted) {
                AdaptationAttempt::Adopted => {
                    adopted_bgra = true;
                    break;
                }
                AdaptationAttempt::Failed(detail) => {
                    panic!("BGRA adaptation failed on this GPU: {detail}")
                }
                AdaptationAttempt::Pending => {
                    std::thread::sleep(Duration::from_millis(10));
                }
            }
        }
        assert!(adopted_bgra, "adapted BGRA scaler never published");
        assert_eq!(stage.config(), Some(adapted));
        assert_eq!(stage.scaler_creations(), creations_before + 1);
    }
}
