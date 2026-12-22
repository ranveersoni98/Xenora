// SPDX-License-Identifier: GPL-3.0-or-later

//! MetalFX mode selection, environment parsing, macOS gating and the
//! present-thread QoS promotion shared by the scaling stages.

use std::cell::Cell;
use std::ffi::OsStr;
use std::sync::OnceLock;

use objc2_foundation::{NSOperatingSystemVersion, NSProcessInfo};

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
    /// Engages only when the caller supplies depth, motion vectors and
    /// finite jitter; a colour-only stream falls back (see module docs).
    Temporal,
    /// Frame interpolation. Parsed so the option keeps parity with the app,
    /// but the automatic present path cannot supply its inputs and refuses
    /// it with a logged reason; generated frames come only from the explicit
    /// intermediate-frame API. Never silently on.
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
    pub(super) fn pthread_set_qos_class_self_np(qos_class: u32, relative_priority: i32) -> i32;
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
