// SPDX-License-Identifier: GPL-3.0-or-later

//! Power-aware benchmark annotations.
//!
//! Apple's [`ProcessInfo.isLowPowerModeEnabled`] reports whether the user
//! enabled Low Power Mode, which reduces CPU and GPU performance, screen
//! brightness and discretionary background work (macOS 12 and later).
//! [`ProcessInfo.thermalState`] reports a categorical thermal pressure level
//! instead (macOS 10.10.3 and later). A benchmark that records neither can
//! attribute a slower run to its change under test when the host was merely
//! throttled or on battery.
//!
//! This module is the CPU-testable model: it parses the platform values,
//! merges them into benchmark metadata, and derives an opt-in policy for
//! lighter defaults. It performs no Objective-C calls, so it never changes
//! benchmark work by itself.
//!
//! [`ProcessInfo.isLowPowerModeEnabled`]: https://developer.apple.com/documentation/foundation/processinfo/islowpowermodeenabled
//! [`ProcessInfo.thermalState`]: https://developer.apple.com/documentation/foundation/processinfo/thermalstate-swift.property
//!
//! # Platform-layer plan
//!
//! - `crates/cli/src/present_window.rs:2889` already samples
//!   `+[NSProcessInfo processInfo]` behind `respondsToSelector:` guards and
//!   returns `Option<(isize, bool)>` for the thermal raw value and Low Power
//!   Mode. Pass that pair to [`PowerSnapshot::from_platform`].
//! - `crates/cli/src/present_window.rs:2825` names the thermal raw values
//!   (`Nominal=0`, `Fair=1`, `Serious=2`, `Critical=3`), matching
//!   [`ThermalState::from_process_info_raw`].
//! - `benchmarks/src/main.rs:584` defines the benchmark `Metadata`. Its
//!   `pmset`-derived fields start at `:679` (`power_source`) and `:694`
//!   (`thermal_state`). [`BenchmarkMetadata::merge_fields`] is the intended
//!   merge point, and `:847` is where a non-AC power source already makes
//!   timings non-compliant release evidence.
//! - The real host read stays in the platform layer above. This module only
//!   receives its result, so its policy and annotations are testable on any
//!   CPU without a Mac power state.

/// `ProcessInfo.thermalState`, in the SDK's `NSProcessInfoThermalState`
/// declaration order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ThermalState {
    Nominal,
    Fair,
    Serious,
    Critical,
    /// The platform did not report a thermal state (for example an older OS).
    Unknown,
}

impl ThermalState {
    /// Map `NSProcessInfoThermalState`'s raw value. Out-of-range values are
    /// treated as unknown rather than guessed.
    pub fn from_process_info_raw(raw: isize) -> Self {
        match raw {
            0 => Self::Nominal,
            1 => Self::Fair,
            2 => Self::Serious,
            3 => Self::Critical,
            _ => Self::Unknown,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Nominal => "nominal",
            Self::Fair => "fair",
            Self::Serious => "serious",
            Self::Critical => "critical",
            Self::Unknown => "unknown",
        }
    }

    /// Whether the state warrants lighter default work. `Fair` is recorded but
    /// does not reduce work; `Serious` and `Critical` do.
    pub fn is_elevated(self) -> bool {
        matches!(self, Self::Serious | Self::Critical)
    }
}

/// The machine's power source as reported by the host (currently `pmset`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PowerSource {
    Ac,
    Battery,
    /// The source could not be determined, for example off macOS.
    Unknown,
}

impl PowerSource {
    pub fn name(self) -> &'static str {
        match self {
            Self::Ac => "ac",
            Self::Battery => "battery",
            Self::Unknown => "unknown",
        }
    }
}

/// One observation of the host power state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PowerSnapshot {
    /// `None` when `isLowPowerModeEnabled` is unavailable.
    pub low_power_mode: Option<bool>,
    pub thermal_state: ThermalState,
    pub power_source: PowerSource,
}

impl PowerSnapshot {
    /// A snapshot with every field unavailable.
    pub const UNAVAILABLE: Self = Self {
        low_power_mode: None,
        thermal_state: ThermalState::Unknown,
        power_source: PowerSource::Unknown,
    };

    /// Build a snapshot from platform-layer values. Argument order follows the
    /// existing `sample_thermal_power` pair at
    /// `crates/cli/src/present_window.rs:2889` with the power source appended.
    pub fn from_platform(
        low_power_mode: Option<bool>,
        thermal_state_raw: Option<isize>,
        power_source: PowerSource,
    ) -> Self {
        Self {
            low_power_mode,
            thermal_state: thermal_state_raw
                .map(ThermalState::from_process_info_raw)
                .unwrap_or(ThermalState::Unknown),
            power_source,
        }
    }

    pub fn on_battery(&self) -> bool {
        self.power_source == PowerSource::Battery
    }

    /// Whether the host is constrained enough that lighter defaults may be
    /// offered. An unknown value is never treated as constrained.
    pub fn is_constrained(&self) -> bool {
        self.low_power_mode == Some(true) || self.on_battery() || self.thermal_state.is_elevated()
    }

    fn low_power_mode_name(&self) -> &'static str {
        match self.low_power_mode {
            Some(true) => "on",
            Some(false) => "off",
            None => "unavailable",
        }
    }

    /// Deterministic, fixed-order annotation: power, thermal, low power.
    pub fn annotation(&self) -> String {
        format!(
            "power={} thermal={} low_power_mode={}",
            self.power_source.name(),
            self.thermal_state.name(),
            self.low_power_mode_name()
        )
    }
}

/// The number of benchmark slices used when the host is unconstrained.
pub const DEFAULT_SLICES: u32 = 4;
/// The cap applied when light defaults are opted into on a constrained host.
pub const LIGHT_DEFAULT_SLICES: u32 = 2;

/// Slice count and whether lighter defaults were selected.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BenchmarkPolicy {
    pub slices: u32,
    pub light_defaults: bool,
}

impl BenchmarkPolicy {
    pub fn annotation(&self) -> String {
        format!(
            "slices={} light_defaults={}",
            self.slices, self.light_defaults
        )
    }
}

/// A power snapshot merged with the benchmark policy it produced.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BenchmarkMetadata {
    pub power: PowerSnapshot,
    pub policy: BenchmarkPolicy,
}

impl BenchmarkMetadata {
    /// Derive metadata from a snapshot. Lighter defaults are only selected when
    /// the caller opts in *and* the host is constrained. A requested slice
    /// count is never increased.
    pub fn collect(
        power: PowerSnapshot,
        requested_slices: u32,
        opt_into_light_defaults: bool,
    ) -> Self {
        let light_defaults = opt_into_light_defaults && power.is_constrained();
        let slices = if light_defaults {
            requested_slices.min(LIGHT_DEFAULT_SLICES)
        } else {
            requested_slices
        };
        Self {
            power,
            policy: BenchmarkPolicy {
                slices,
                light_defaults,
            },
        }
    }

    /// Append the metadata fields in a stable order. The first three extend the
    /// existing `power` and `thermal` keys at `benchmarks/src/main.rs:644`.
    pub fn merge_fields(&self, fields: &mut Vec<(&'static str, String)>) {
        fields.push(("power", self.power.power_source.name().to_owned()));
        fields.push(("thermal", self.power.thermal_state.name().to_owned()));
        fields.push((
            "low_power_mode",
            self.power.low_power_mode_name().to_owned(),
        ));
        fields.push(("slices", self.policy.slices.to_string()));
        fields.push(("light_defaults", self.policy.light_defaults.to_string()));
    }

    /// Deterministic, fixed-order annotation of the snapshot and its policy.
    pub fn annotation(&self) -> String {
        format!("{} {}", self.power.annotation(), self.policy.annotation())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn thermal_raw_values_follow_process_info_order() {
        assert_eq!(
            ThermalState::from_process_info_raw(0),
            ThermalState::Nominal
        );
        assert_eq!(ThermalState::from_process_info_raw(1), ThermalState::Fair);
        assert_eq!(
            ThermalState::from_process_info_raw(2),
            ThermalState::Serious
        );
        assert_eq!(
            ThermalState::from_process_info_raw(3),
            ThermalState::Critical
        );
        assert_eq!(
            ThermalState::from_process_info_raw(4),
            ThermalState::Unknown
        );
        assert_eq!(
            ThermalState::from_process_info_raw(-1),
            ThermalState::Unknown
        );
    }

    #[test]
    fn unavailable_snapshot_is_unknown_and_keeps_requested_slices() {
        let snapshot = PowerSnapshot::from_platform(None, None, PowerSource::Unknown);
        assert_eq!(snapshot, PowerSnapshot::UNAVAILABLE);

        let metadata = BenchmarkMetadata::collect(snapshot, DEFAULT_SLICES, true);
        assert_eq!(metadata.policy.slices, DEFAULT_SLICES);
        assert!(!metadata.policy.light_defaults);
        assert_eq!(
            metadata.annotation(),
            "power=unknown thermal=unknown low_power_mode=unavailable slices=4 light_defaults=false"
        );
    }

    #[test]
    fn each_constraint_opts_into_light_defaults_only_when_requested() {
        for snapshot in [
            PowerSnapshot::from_platform(Some(true), Some(0), PowerSource::Ac),
            PowerSnapshot::from_platform(Some(false), Some(0), PowerSource::Battery),
            PowerSnapshot::from_platform(Some(false), Some(2), PowerSource::Ac),
        ] {
            assert!(snapshot.is_constrained(), "{snapshot:?}");

            let opted_in = BenchmarkMetadata::collect(snapshot, DEFAULT_SLICES, true);
            assert_eq!(opted_in.policy.slices, LIGHT_DEFAULT_SLICES);
            assert!(opted_in.policy.light_defaults);

            let opted_out = BenchmarkMetadata::collect(snapshot, DEFAULT_SLICES, false);
            assert_eq!(opted_out.policy.slices, DEFAULT_SLICES);
            assert!(!opted_out.policy.light_defaults);
        }
    }

    #[test]
    fn fair_thermal_state_is_recorded_without_reducing_work() {
        let snapshot = PowerSnapshot::from_platform(Some(false), Some(1), PowerSource::Ac);
        assert!(!snapshot.is_constrained());

        let metadata = BenchmarkMetadata::collect(snapshot, 8, true);
        assert_eq!(metadata.policy.slices, 8);
        assert!(!metadata.policy.light_defaults);
        assert_eq!(metadata.power.thermal_state.name(), "fair");
    }

    #[test]
    fn light_defaults_never_increase_requested_slices() {
        let snapshot = PowerSnapshot::from_platform(Some(true), Some(3), PowerSource::Battery);
        assert_eq!(
            BenchmarkMetadata::collect(snapshot, 1, true).policy.slices,
            1
        );
        assert_eq!(
            BenchmarkMetadata::collect(snapshot, 0, true).policy.slices,
            0
        );
    }

    #[test]
    fn metadata_fields_are_stable_and_ordered() {
        let metadata = BenchmarkMetadata::collect(
            PowerSnapshot::from_platform(Some(true), Some(2), PowerSource::Battery),
            DEFAULT_SLICES,
            true,
        );
        let mut fields = Vec::new();
        metadata.merge_fields(&mut fields);
        assert_eq!(
            fields,
            [
                ("power", "battery".to_owned()),
                ("thermal", "serious".to_owned()),
                ("low_power_mode", "on".to_owned()),
                ("slices", "2".to_owned()),
                ("light_defaults", "true".to_owned()),
            ]
        );
    }
}
