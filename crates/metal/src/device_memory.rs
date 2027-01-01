// SPDX-License-Identifier: GPL-3.0-or-later

//! Native device capabilities and allocation readings for diagnostics.
//!
//! This module stays advisory at the Metal boundary: nothing here attaches
//! a residency set, commits an allocation, or changes purgeable state. The
//! pure bookkeeping below ([`ResidencyPressure`], [`ResidencyLedger`]) only
//! *proposes* which tracked entries the caller may evict under pressure;
//! applying that proposal (a Metal `removeAllocation:` + `commit`, or
//! `endResidency` on a detached set) is the caller's step, taken only after
//! the keep-until-done completion point for the entry (see
//! [`ResidencyLedger::complete`]).

use std::collections::BTreeMap;

use objc2::{runtime::NSObjectProtocol, sel};
use objc2_metal::{MTLArgumentBuffersTier, MTLDevice, MTLGPUFamily};

use crate::NativeCompute;

// Family identifiers describe API contracts. Future devices can advertise
// any of these contracts without needing a new entry for their model.
const APPLE_FAMILIES: [MTLGPUFamily; 11] = [
    MTLGPUFamily::Apple1,
    MTLGPUFamily::Apple2,
    MTLGPUFamily::Apple3,
    MTLGPUFamily::Apple4,
    MTLGPUFamily::Apple5,
    MTLGPUFamily::Apple6,
    MTLGPUFamily::Apple7,
    MTLGPUFamily::Apple8,
    MTLGPUFamily::Apple9,
    MTLGPUFamily::Apple10,
    // macOS 27 SDK, MTLDevice.h: MTLGPUFamilyApple11. Missing in objc2-metal 0.3.2.
    MTLGPUFamily(1011),
];

fn highest_known_family(supported: &[bool; APPLE_FAMILIES.len()]) -> Option<u16> {
    supported
        .iter()
        .rposition(|&present| present)
        .map(|index| (index + 1) as u16)
}

/// Least margin between the effective working-set budget and the target
/// derived from it (see [`MetalDeviceMemory::target_bytes`]).
const MIN_WORKING_SET_MARGIN_BYTES: u64 = 256 << 20;

/// Effective working-set budget for a recommendation and an asked cap:
/// the recommendation, lowered to `asked_bytes` when the caller names a
/// smaller cap (`asked_bytes == 0` names none). 0 = unknown recommendation.
fn budget_for(recommended_working_set_bytes: u64, asked_bytes: u64) -> u64 {
    if recommended_working_set_bytes == 0 {
        0
    } else if asked_bytes == 0 {
        recommended_working_set_bytes
    } else if asked_bytes < recommended_working_set_bytes {
        asked_bytes
    } else {
        recommended_working_set_bytes
    }
}

/// [`MetalDeviceMemory::target_bytes`] for raw readings: the effective
/// budget less a sixteenth of it, floor [`MIN_WORKING_SET_MARGIN_BYTES`].
fn target_for(recommended_working_set_bytes: u64, asked_bytes: u64) -> u64 {
    let budget = budget_for(recommended_working_set_bytes, asked_bytes);
    let margin = (budget / 16).max(MIN_WORKING_SET_MARGIN_BYTES);
    match budget.checked_sub(margin) {
        Some(target) => target,
        None => 0,
    }
}

/// Pressure classification of one allocation reading against its target.
/// Advisory ordering for caller policy only (see [`ResidencyLedger`]);
/// never a quota and never a fault prediction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResidencyPressure {
    /// Recommendation unknown (zero): no comparison is possible.
    Unknown,
    /// Allocated bytes below three quarters of the target.
    Low,
    /// At or above three quarters of the target, below the target.
    Elevated,
    /// At or past the target (for a saturated zero target, any non-zero
    /// allocation counts as at target).
    High,
}

impl ResidencyPressure {
    /// Stable lowercase label for log lines.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Unknown => "unknown",
            Self::Low => "low",
            Self::Elevated => "elevated",
            Self::High => "high",
        }
    }
}

/// [`ResidencyPressure`] for raw readings. Pure and saturating.
#[must_use]
pub fn residency_pressure_for(
    allocated_bytes: u64,
    recommended_working_set_bytes: u64,
    asked_bytes: u64,
) -> ResidencyPressure {
    if recommended_working_set_bytes == 0 {
        return ResidencyPressure::Unknown;
    }
    if allocated_bytes == 0 {
        return ResidencyPressure::Low;
    }
    let target = target_for(recommended_working_set_bytes, asked_bytes);
    if allocated_bytes >= target {
        ResidencyPressure::High
    } else if u128::from(allocated_bytes) * 4 >= u128::from(target) * 3 {
        ResidencyPressure::Elevated
    } else {
        ResidencyPressure::Low
    }
}

/// Whether a periodic footprint sample is due on a monotonic-millisecond
/// timebase whose only meaning is differences: at or past `interval_ms`
/// since `last_sample_ms`. A backwards reading (`now_ms < last_sample_ms`)
/// is never due. Pure, for the heartbeat sampling gate.
#[must_use]
pub const fn footprint_sample_due(last_sample_ms: u64, now_ms: u64, interval_ms: u64) -> bool {
    now_ms >= last_sample_ms && now_ms - last_sample_ms >= interval_ms
}

/// Lean allocation reading: exactly the two device counters a periodic
/// footprint sample needs (`currentAllocatedSize` and
/// `recommendedMaxWorkingSetSize`), with none of the capability queries in
/// a full [`MetalDeviceMemory`] snapshot. Sampling this on a heartbeat
/// cadence is two Objective-C messages per sample.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AllocatedReading {
    pub allocated_bytes: u64,
    pub recommended_working_set_bytes: u64,
}

impl AllocatedReading {
    /// [`ResidencyPressure`] of this reading against an asked cap.
    #[must_use]
    pub fn pressure(&self, asked_bytes: u64) -> ResidencyPressure {
        residency_pressure_for(
            self.allocated_bytes,
            self.recommended_working_set_bytes,
            asked_bytes,
        )
    }

    /// Effective working-set budget in bytes: the recommendation lowered
    /// to `asked_bytes` when the caller names a smaller cap. Same values
    /// as [`MetalDeviceMemory::budget_bytes`], from the two counters
    /// alone.
    #[must_use]
    pub fn budget_bytes(&self, asked_bytes: u64) -> u64 {
        budget_for(self.recommended_working_set_bytes, asked_bytes)
    }

    /// Eviction/pressure target: the budget less a sixteenth of it, floor
    /// [`MIN_WORKING_SET_MARGIN_BYTES`]. Same values as
    /// [`MetalDeviceMemory::target_bytes`], from the two counters alone.
    #[must_use]
    pub fn target_bytes(&self, asked_bytes: u64) -> u64 {
        target_for(self.recommended_working_set_bytes, asked_bytes)
    }

    /// Bytes between the allocated total (plus `grown_bytes` allocated
    /// since this reading) and [`Self::target_bytes`]; 0 at or past the
    /// target, and 0 when the recommendation is unknown.
    #[must_use]
    pub fn room_to_target_bytes(&self, asked_bytes: u64, grown_bytes: u64) -> u64 {
        self.target_bytes(asked_bytes)
            .saturating_sub(self.allocated_bytes.saturating_add(grown_bytes))
    }

    /// Bytes the allocated total (plus `grown_bytes` since this reading)
    /// is past [`Self::target_bytes`]; 0 at or under the target, and 0
    /// when the recommendation is unknown (no comparison is possible).
    #[must_use]
    pub fn bytes_over_target(&self, asked_bytes: u64, grown_bytes: u64) -> u64 {
        if self.recommended_working_set_bytes == 0 {
            return 0;
        }
        self.allocated_bytes
            .saturating_add(grown_bytes)
            .saturating_sub(self.target_bytes(asked_bytes))
    }

    /// Recommended working set minus allocated bytes; `None` when the
    /// recommendation is unknown (zero). Saturates instead of wrapping.
    #[must_use]
    pub fn headroom_bytes(&self) -> Option<i64> {
        if self.recommended_working_set_bytes == 0 {
            return None;
        }
        let headroom =
            i128::from(self.recommended_working_set_bytes) - i128::from(self.allocated_bytes);
        Some(match i64::try_from(headroom) {
            Ok(headroom) => headroom,
            Err(_) if headroom < 0 => i64::MIN,
            Err(_) => i64::MAX,
        })
    }

    /// One `[phase-footprint]`-shaped line carrying this reading's Metal
    /// counters, for a heartbeat sampler to emit verbatim. Values are
    /// mebibytes with one decimal; unknown halves print `unknown`.
    #[must_use]
    pub fn phase_line(&self, phase: &str) -> String {
        fn mib(bytes: u64) -> String {
            format!("{:.1}", bytes as f64 / 1_048_576.0)
        }
        let recommended = if self.recommended_working_set_bytes == 0 {
            "unknown".to_string()
        } else {
            mib(self.recommended_working_set_bytes)
        };
        let headroom = self.headroom_bytes().map_or_else(
            || "unknown".to_string(),
            |bytes| format!("{:.1}", bytes as f64 / 1_048_576.0),
        );
        format!(
            "[phase-footprint] phase={phase} metal_allocated_mb={} metal_recommended_mb={recommended} metal_headroom_mb={headroom} pressure={}",
            mib(self.allocated_bytes),
            self.pressure(0).label(),
        )
    }
}

/// One tracked residency entry: byte size, keep-until-done pin state, and
/// the caller's LRU tick of last use.
#[derive(Clone, Copy, Debug)]
struct LedgerEntry {
    bytes: u64,
    pinned: bool,
    last_touch: u64,
}

/// Pure residency bookkeeping: tracks byte totals and keep-until-done pins
/// per entry id, and proposes eviction candidates under [`High`]
/// pressure.
///
/// Safety contract (the panic this prevents): an entry is a candidate
/// only while unpinned, and the only transition that unpins is
/// [`Self::complete`] — the completion point of the command work that
/// pinned it. So a candidate is never referenced by in-flight GPU work,
/// and evicting it through the Metal removal APIs (`removeAllocation:` +
/// `commit`, or `endResidency` on a detached set) cannot fault a running
/// command. The ledger itself touches no Metal object and never panics:
/// operations on unknown ids are no-ops returning `false`/`None`, and
/// totals saturate. Applying a proposal is the caller's step; after a
/// successful Metal-side removal the caller calls [`Self::unregister`].
#[derive(Clone, Debug, Default)]
pub struct ResidencyLedger {
    entries: BTreeMap<u64, LedgerEntry>,
    total_bytes: u64,
}

impl ResidencyLedger {
    #[must_use]
    pub const fn new() -> Self {
        Self {
            entries: BTreeMap::new(),
            total_bytes: 0,
        }
    }

    /// Track `id` at `bytes`. Re-registering a live id is refused
    /// (`false`, nothing changes) so totals cannot double-count.
    pub fn register(&mut self, id: u64, bytes: u64) -> bool {
        if self.entries.contains_key(&id) {
            return false;
        }
        self.entries.insert(
            id,
            LedgerEntry {
                bytes,
                pinned: false,
                last_touch: 0,
            },
        );
        self.total_bytes = self.total_bytes.saturating_add(bytes);
        true
    }

    /// Pin `id` as referenced by in-flight command work.
    pub fn pin(&mut self, id: u64) -> bool {
        match self.entries.get_mut(&id) {
            Some(entry) => {
                entry.pinned = true;
                true
            }
            None => false,
        }
    }

    /// Keep-until-done release: mark `id`'s pinning work complete. Only
    /// after this may the entry be proposed for eviction.
    pub fn complete(&mut self, id: u64) -> bool {
        match self.entries.get_mut(&id) {
            Some(entry) => {
                entry.pinned = false;
                true
            }
            None => false,
        }
    }

    /// Stamp `id`'s last-use tick (any monotonic caller counter).
    pub fn touch(&mut self, id: u64, tick: u64) -> bool {
        match self.entries.get_mut(&id) {
            Some(entry) => {
                entry.last_touch = tick;
                true
            }
            None => false,
        }
    }

    /// Stop tracking `id` (after its Metal-side removal). Returns its
    /// bytes, or `None` for an unknown id.
    pub fn unregister(&mut self, id: u64) -> Option<u64> {
        let entry = self.entries.remove(&id)?;
        self.total_bytes = self.total_bytes.saturating_sub(entry.bytes);
        Some(entry.bytes)
    }

    #[must_use]
    pub fn is_pinned(&self, id: u64) -> bool {
        self.entries.get(&id).is_some_and(|entry| entry.pinned)
    }

    #[must_use]
    pub fn entry_count(&self) -> usize {
        self.entries.len()
    }

    #[must_use]
    pub fn pinned_count(&self) -> usize {
        self.entries.values().filter(|entry| entry.pinned).count()
    }

    #[must_use]
    pub const fn total_bytes(&self) -> u64 {
        self.total_bytes
    }

    /// Eviction candidates at `pressure`, least-recently-used first
    /// (ties by id, for determinism). Empty unless pressure is
    /// [`ResidencyPressure::High`], and pinned entries are never
    /// proposed at any pressure. The caller applies removals one at a
    /// time and re-samples pressure between them, so this list is a
    /// standing order, not a batch order.
    #[must_use]
    pub fn eviction_candidates(&self, pressure: ResidencyPressure) -> Vec<u64> {
        if pressure != ResidencyPressure::High {
            return Vec::new();
        }
        let mut candidates: Vec<(u64, u64)> = self
            .entries
            .iter()
            .filter(|(_, entry)| !entry.pinned)
            .map(|(&id, entry)| (entry.last_touch, id))
            .collect();
        candidates.sort_unstable();
        candidates.into_iter().map(|(_, id)| id).collect()
    }
}

/// Separate device readings. Allocated bytes may also appear in process memory.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MetalDeviceMemory {
    /// Bytes from `currentAllocatedSize`: all resources allocated by the device.
    pub allocated_bytes: u64,
    /// Bytes from `recommendedMaxWorkingSetSize`. Advisory only: Apple
    /// describes it as an approximation of how much memory the device can
    /// use with good performance, not a hard limit or quota.
    pub recommended_working_set_bytes: u64,
    pub max_buffer_length_bytes: u64,
    pub unified_memory: bool,
    /// Highest queried Apple family supported by this device.
    pub highest_known_apple_family: Option<u16>,
    /// Independent `supportsFamily:` answers, indexed by Apple family minus one.
    pub apple_families: [bool; APPLE_FAMILIES.len()],
    pub metal4_family_supported: bool,
    pub argument_buffer_tier: Option<u8>,
    pub bc_texture_compression_supported: bool,
    /// Device sample counts queried by this backend: 1, 2, 4 and 8.
    pub texture_sample_counts: [bool; 4],
    pub float32_filtering_supported: bool,
    pub msaa_32bit_supported: bool,
    pub raster_order_groups_supported: bool,
    pub shader_barycentrics_supported: bool,
    /// API availability alone does not establish hardware acceleration.
    pub raytracing_supported: bool,
    /// `None` when the runtime lacks the macOS 12 render-stage query.
    pub raytracing_from_render_supported: Option<bool>,
    /// Maximum threads along the x, y and z axes, respectively.
    pub max_threads_per_threadgroup: [u64; 3],
    pub max_threadgroup_memory_bytes: u64,
}

/// Advisory comparison of a snapshot's allocated bytes against its
/// recommended working set.
///
/// This classifies device-wide readings only. It says nothing about the
/// contents or committed state of any individual `MTLResidencySet`, and
/// `OverBudget` is not a quota, eviction trigger, or impending GPU fault:
/// exceeding the recommendation means the device is likely overcommitted
/// and may incur a performance penalty.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResidencyAdvice {
    /// Allocated bytes are at or below the recommended working set.
    WithinBudget,
    /// Allocated bytes exceed a known (non-zero) recommended working set.
    OverBudget,
    /// The recommended working set is zero, so no comparison is possible.
    Unknown,
}

impl MetalDeviceMemory {
    /// Unqueried families remain unknown, even on a newer device.
    #[must_use]
    pub fn supports_apple_family(&self, family: u16) -> Option<bool> {
        self.apple_families
            .get(usize::from(family.checked_sub(1)?))
            .copied()
    }

    /// Returns `None` outside the set of sample counts queried by the backend.
    #[must_use]
    pub fn supports_texture_sample_count(&self, count: usize) -> Option<bool> {
        TEXTURE_SAMPLE_COUNTS
            .iter()
            .position(|&n| n == count)
            .map(|i| self.texture_sample_counts[i])
    }

    /// Recommended working set minus allocated bytes, in bytes.
    ///
    /// Advisory only (see [`ResidencyAdvice`]). Returns `None` when the
    /// recommended working set is zero, which this snapshot treats as
    /// unknown. A negative value means allocated bytes exceed the
    /// recommendation by that amount. Values that do not fit in an `i64`
    /// saturate instead of wrapping.
    #[must_use]
    pub fn working_set_headroom(&self) -> Option<i64> {
        if self.recommended_working_set_bytes == 0 {
            return None;
        }
        let headroom =
            i128::from(self.recommended_working_set_bytes) - i128::from(self.allocated_bytes);
        Some(match i64::try_from(headroom) {
            Ok(headroom) => headroom,
            Err(_) if headroom < 0 => i64::MIN,
            Err(_) => i64::MAX,
        })
    }

    /// Whether allocated bytes exceed a known (non-zero) recommended
    /// working set. Advisory only: never present this as a quota breach.
    #[must_use]
    pub fn over_working_set(&self) -> bool {
        self.recommended_working_set_bytes > 0
            && self.allocated_bytes > self.recommended_working_set_bytes
    }

    /// Effective working-set budget in bytes: the recommended working set,
    /// lowered to `asked_bytes` when the caller names a smaller cap
    /// (`asked_bytes == 0` names none). Returns 0 when the recommendation
    /// is unknown (zero), in which case no clamp can be derived from this
    /// snapshot. This is the one place the advisory recommendation becomes
    /// a concrete budget; callers that allocate against it should compare
    /// a single allocation (or their own cumulative total) against this
    /// value instead of ignoring the recommendation entirely.
    #[must_use]
    pub fn budget_bytes(&self, asked_bytes: u64) -> u64 {
        self.allocated_reading().budget_bytes(asked_bytes)
    }

    /// Target the device should stay under: the effective budget less a
    /// sixteenth of it, with a least margin of
    /// [`MIN_WORKING_SET_MARGIN_BYTES`]. Saturates at 0 for budgets at or
    /// below the margin. The target is an eviction/pressure signal for
    /// callers that can shed cached resources, not an allocation refusal:
    /// exceeding the budget itself does not fault by contract, but a
    /// device driven to its recommendation has been observed to fault, so
    /// new work should be refused well before the target is reached by
    /// callers that enforce one.
    #[must_use]
    pub fn target_bytes(&self, asked_bytes: u64) -> u64 {
        self.allocated_reading().target_bytes(asked_bytes)
    }

    /// [`ResidencyPressure`] of this snapshot against an asked cap.
    #[must_use]
    pub fn pressure(&self, asked_bytes: u64) -> ResidencyPressure {
        residency_pressure_for(
            self.allocated_bytes,
            self.recommended_working_set_bytes,
            asked_bytes,
        )
    }

    /// The lean two-counter view of this snapshot, for periodic sampling
    /// (see [`AllocatedReading`]).
    #[must_use]
    pub const fn allocated_reading(&self) -> AllocatedReading {
        AllocatedReading {
            allocated_bytes: self.allocated_bytes,
            recommended_working_set_bytes: self.recommended_working_set_bytes,
        }
    }

    /// Bytes between the allocated total (plus `grown_bytes` allocated
    /// since this snapshot) and [`Self::target_bytes`]; 0 at or past the
    /// target, and 0 when the recommendation is unknown.
    #[must_use]
    pub fn room_to_target_bytes(&self, asked_bytes: u64, grown_bytes: u64) -> u64 {
        self.allocated_reading()
            .room_to_target_bytes(asked_bytes, grown_bytes)
    }

    /// Bytes the allocated total (plus `grown_bytes` since this snapshot)
    /// is past [`Self::target_bytes`]; 0 at or under the target, and 0
    /// when the recommendation is unknown (no comparison is possible).
    #[must_use]
    pub fn bytes_over_target(&self, asked_bytes: u64, grown_bytes: u64) -> u64 {
        self.allocated_reading()
            .bytes_over_target(asked_bytes, grown_bytes)
    }

    /// Advisory classification of this snapshot; see [`ResidencyAdvice`].
    /// Pure: reads only this snapshot's fields, so callers can apply any
    /// policy (if any) themselves. Nothing here attaches a residency set
    /// or changes purgeable state.
    #[must_use]
    pub fn residency_advice(&self) -> ResidencyAdvice {
        if self.recommended_working_set_bytes == 0 {
            ResidencyAdvice::Unknown
        } else if self.over_working_set() {
            ResidencyAdvice::OverBudget
        } else {
            ResidencyAdvice::WithinBudget
        }
    }
}

const TEXTURE_SAMPLE_COUNTS: [usize; 4] = [1, 2, 4, 8];

impl NativeCompute {
    /// Read the actual device owned by this backend. The working set is an
    /// advisory recommendation. No resource allocations or waits occur here.
    pub fn device_memory_snapshot(&self) -> MetalDeviceMemory {
        let device = self.device();
        let apple_families = APPLE_FAMILIES.map(|family| device.supportsFamily(family));
        let max_threads = device.maxThreadsPerThreadgroup();
        MetalDeviceMemory {
            allocated_bytes: device.currentAllocatedSize() as u64,
            recommended_working_set_bytes: device.recommendedMaxWorkingSetSize(),
            max_buffer_length_bytes: device.maxBufferLength() as u64,
            unified_memory: device.hasUnifiedMemory(),
            highest_known_apple_family: highest_known_family(&apple_families),
            apple_families,
            metal4_family_supported: device.supportsFamily(MTLGPUFamily::Metal4),
            argument_buffer_tier: match device.argumentBuffersSupport() {
                MTLArgumentBuffersTier::Tier1 => Some(1),
                MTLArgumentBuffersTier::Tier2 => Some(2),
                _ => None,
            },
            bc_texture_compression_supported: device.supportsBCTextureCompression(),
            texture_sample_counts: TEXTURE_SAMPLE_COUNTS
                .map(|n| device.supportsTextureSampleCount(n)),
            float32_filtering_supported: device.supports32BitFloatFiltering(),
            msaa_32bit_supported: device.supports32BitMSAA(),
            raster_order_groups_supported: device.areRasterOrderGroupsSupported(),
            shader_barycentrics_supported: device.supportsShaderBarycentricCoordinates(),
            raytracing_supported: device.supportsRaytracing(),
            raytracing_from_render_supported: device
                .respondsToSelector(sel!(supportsRaytracingFromRender))
                .then(|| device.supportsRaytracingFromRender()),
            max_threads_per_threadgroup: [
                max_threads.width as u64,
                max_threads.height as u64,
                max_threads.depth as u64,
            ],
            max_threadgroup_memory_bytes: device.maxThreadgroupMemoryLength() as u64,
        }
    }

    /// Lean allocation reading for periodic footprint sampling: two
    /// device counters (`currentAllocatedSize`,
    /// `recommendedMaxWorkingSetSize`) and nothing else, so a heartbeat
    /// sampler can afford it on a fixed cadence. No allocations or waits
    /// occur here beyond the two counter reads themselves.
    #[must_use]
    pub fn allocated_reading(&self) -> AllocatedReading {
        let device = self.device();
        AllocatedReading {
            allocated_bytes: device.currentAllocatedSize() as u64,
            recommended_working_set_bytes: device.recommendedMaxWorkingSetSize(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        AllocatedReading, MetalDeviceMemory, ResidencyAdvice, ResidencyLedger, ResidencyPressure,
        footprint_sample_due, residency_pressure_for,
    };

    fn snapshot(allocated_bytes: u64, recommended_working_set_bytes: u64) -> MetalDeviceMemory {
        MetalDeviceMemory {
            allocated_bytes,
            recommended_working_set_bytes,
            max_buffer_length_bytes: 0,
            unified_memory: true,
            highest_known_apple_family: None,
            apple_families: [false; super::APPLE_FAMILIES.len()],
            metal4_family_supported: false,
            argument_buffer_tier: None,
            bc_texture_compression_supported: false,
            texture_sample_counts: [false; 4],
            float32_filtering_supported: false,
            msaa_32bit_supported: false,
            raster_order_groups_supported: false,
            shader_barycentrics_supported: false,
            raytracing_supported: false,
            raytracing_from_render_supported: None,
            max_threads_per_threadgroup: [0; 3],
            max_threadgroup_memory_bytes: 0,
        }
    }

    #[test]
    fn family_queries_preserve_gaps_and_unknown_families() {
        let mut reading = snapshot(0, 0);
        assert_eq!(super::highest_known_family(&reading.apple_families), None);
        for family in 7_u16..=11 {
            reading.apple_families[usize::from(family - 1)] = true;
            assert_eq!(
                super::highest_known_family(&reading.apple_families),
                Some(family)
            );
        }
        reading.apple_families[8] = false;
        assert_eq!(reading.supports_apple_family(9), Some(false));
        assert_eq!(reading.supports_apple_family(10), Some(true));
        assert_eq!(reading.supports_apple_family(0), None);
        assert_eq!(reading.supports_apple_family(u16::MAX), None);
    }

    #[test]
    fn sample_counts_distinguish_unsupported_from_unqueried() {
        let mut reading = snapshot(0, 0);
        reading.texture_sample_counts = [true, false, true, false];
        for (count, expected) in [(1, true), (2, false), (4, true), (8, false)] {
            assert_eq!(reading.supports_texture_sample_count(count), Some(expected));
        }
        assert_eq!(reading.supports_texture_sample_count(16), None);
    }

    #[test]
    fn within_budget_has_positive_headroom() {
        let reading = snapshot(4, 10);
        assert_eq!(reading.working_set_headroom(), Some(6));
        assert!(!reading.over_working_set());
        assert_eq!(reading.residency_advice(), ResidencyAdvice::WithinBudget);
    }

    #[test]
    fn exactly_at_recommendation_is_within_budget_with_zero_headroom() {
        let reading = snapshot(10, 10);
        assert_eq!(reading.working_set_headroom(), Some(0));
        assert!(!reading.over_working_set());
        assert_eq!(reading.residency_advice(), ResidencyAdvice::WithinBudget);
    }

    #[test]
    fn over_recommendation_has_negative_headroom() {
        let reading = snapshot(12, 10);
        assert_eq!(reading.working_set_headroom(), Some(-2));
        assert!(reading.over_working_set());
        assert_eq!(reading.residency_advice(), ResidencyAdvice::OverBudget);
    }

    #[test]
    fn zero_recommendation_is_unknown_regardless_of_allocated_bytes() {
        for allocated_bytes in [0, 1, u64::MAX] {
            let reading = snapshot(allocated_bytes, 0);
            assert_eq!(reading.working_set_headroom(), None);
            assert!(!reading.over_working_set());
            assert_eq!(reading.residency_advice(), ResidencyAdvice::Unknown);
        }
    }

    #[test]
    fn headroom_saturates_rather_than_wrapping() {
        assert_eq!(snapshot(0, u64::MAX).working_set_headroom(), Some(i64::MAX));
        assert_eq!(snapshot(u64::MAX, 1).working_set_headroom(), Some(i64::MIN));
    }

    #[test]
    fn budget_is_recommendation_lowered_by_asked_cap() {
        let reading = snapshot(0, 1600);
        assert_eq!(reading.budget_bytes(0), 1600);
        assert_eq!(reading.budget_bytes(2000), 1600);
        assert_eq!(reading.budget_bytes(800), 800);
        // Unknown recommendation: no budget is derivable at any ask.
        let unknown = snapshot(0, 0);
        assert_eq!(unknown.budget_bytes(0), 0);
        assert_eq!(unknown.budget_bytes(800), 0);
    }

    #[test]
    fn target_leaves_a_sixteenth_margin_with_a_least_floor() {
        // 16 GiB budget: margin is a sixteenth (1 GiB), above the floor.
        let gib = 1u64 << 30;
        let reading = snapshot(0, 16 * gib);
        assert_eq!(reading.target_bytes(0), 15 * gib);
        // An asked cap lowers the budget the target derives from.
        assert_eq!(reading.target_bytes(8 * gib), 8 * gib - gib / 2);
        // Small budget: the 256 MiB least margin saturates the target.
        let small = snapshot(0, 128 << 20);
        assert_eq!(small.target_bytes(0), 0);
        assert_eq!(snapshot(0, 0).target_bytes(0), 0);
    }

    #[test]
    fn room_and_over_target_account_for_grown_bytes_and_saturate() {
        let gib = 1u64 << 30;
        // Target is 15 GiB on a 16 GiB recommendation.
        let reading = snapshot(14 * gib, 16 * gib);
        assert_eq!(reading.room_to_target_bytes(0, 0), gib);
        assert_eq!(reading.bytes_over_target(0, 0), 0);
        // Growth since the snapshot counts toward the target.
        assert_eq!(reading.room_to_target_bytes(0, gib / 2), gib / 2);
        assert_eq!(reading.bytes_over_target(0, 2 * gib), gib);
        // Overflow of allocated + grown saturates instead of wrapping.
        let full = snapshot(u64::MAX, 16 * gib);
        assert_eq!(full.room_to_target_bytes(0, u64::MAX), 0);
        assert_eq!(full.bytes_over_target(0, u64::MAX), u64::MAX - 15 * gib);
        // Unknown recommendation never claims room or excess.
        let unknown = snapshot(u64::MAX, 0);
        assert_eq!(unknown.room_to_target_bytes(0, 0), 0);
        assert_eq!(unknown.bytes_over_target(0, 0), 0);
    }

    #[test]
    fn advice_agrees_with_headroom_sign() {
        let cases = [(0, 1), (1, 1), (2, 1), (0, 0), (7, 0)];
        for (allocated_bytes, recommended_working_set_bytes) in cases {
            let reading = snapshot(allocated_bytes, recommended_working_set_bytes);
            match reading.residency_advice() {
                ResidencyAdvice::Unknown => {
                    assert_eq!(reading.working_set_headroom(), None);
                    assert!(!reading.over_working_set());
                }
                ResidencyAdvice::WithinBudget => {
                    assert!(
                        reading
                            .working_set_headroom()
                            .is_some_and(|headroom| headroom >= 0)
                    );
                    assert!(!reading.over_working_set());
                }
                ResidencyAdvice::OverBudget => {
                    assert!(
                        reading
                            .working_set_headroom()
                            .is_some_and(|headroom| headroom < 0)
                    );
                    assert!(reading.over_working_set());
                }
            }
        }
    }

    #[test]
    fn pressure_classifies_against_target_with_unknown_and_zero_cases() {
        let gib = 1u64 << 30;
        // 16 GiB recommendation -> 15 GiB target; three quarters is exact.
        let three_quarters = 15 * gib * 3 / 4;
        assert_eq!(
            residency_pressure_for(0, 16 * gib, 0),
            ResidencyPressure::Low
        );
        assert_eq!(
            residency_pressure_for(three_quarters - 1, 16 * gib, 0),
            ResidencyPressure::Low
        );
        assert_eq!(
            residency_pressure_for(three_quarters, 16 * gib, 0),
            ResidencyPressure::Elevated
        );
        assert_eq!(
            residency_pressure_for(15 * gib - 1, 16 * gib, 0),
            ResidencyPressure::Elevated
        );
        assert_eq!(
            residency_pressure_for(15 * gib, 16 * gib, 0),
            ResidencyPressure::High
        );
        assert_eq!(
            residency_pressure_for(u64::MAX, 16 * gib, 0),
            ResidencyPressure::High
        );
        // Unknown recommendation never classifies, at any allocation.
        for allocated in [0, 1, u64::MAX] {
            assert_eq!(
                residency_pressure_for(allocated, 0, 0),
                ResidencyPressure::Unknown
            );
        }
        // Saturated zero target (tiny recommendation): any non-zero
        // allocation is at target; zero stays Low.
        assert_eq!(
            residency_pressure_for(1, 128 << 20, 0),
            ResidencyPressure::High
        );
        assert_eq!(
            residency_pressure_for(0, 128 << 20, 0),
            ResidencyPressure::Low
        );
        // Asked cap lowers the target the pressure derives from.
        assert_eq!(
            snapshot(8 * gib, 16 * gib).pressure(8 * gib),
            ResidencyPressure::High
        );
        assert_eq!(ResidencyPressure::High.label(), "high");
        assert_eq!(ResidencyPressure::Unknown.label(), "unknown");
    }

    #[test]
    fn allocated_reading_agrees_with_snapshot_and_formats_phase_line() {
        let gib = 1u64 << 30;
        let reading = snapshot(4 * gib, 16 * gib).allocated_reading();
        assert_eq!(reading.allocated_bytes, 4 * gib);
        assert_eq!(reading.recommended_working_set_bytes, 16 * gib);
        assert_eq!(
            reading.headroom_bytes(),
            Some(12 * i64::try_from(gib).unwrap())
        );
        assert_eq!(reading.pressure(0), ResidencyPressure::Low);
        assert_eq!(
            reading.phase_line("heartbeat"),
            "[phase-footprint] phase=heartbeat metal_allocated_mb=4096.0 \
             metal_recommended_mb=16384.0 metal_headroom_mb=12288.0 pressure=low"
        );
        let unknown = AllocatedReading {
            allocated_bytes: 1 << 20,
            recommended_working_set_bytes: 0,
        };
        assert_eq!(unknown.headroom_bytes(), None);
        assert_eq!(unknown.pressure(0), ResidencyPressure::Unknown);
        let line = unknown.phase_line("heartbeat");
        assert!(line.contains("metal_recommended_mb=unknown"), "{line}");
        assert!(line.contains("metal_headroom_mb=unknown"), "{line}");
        assert!(line.contains("pressure=unknown"), "{line}");
    }

    #[test]
    fn allocated_reading_exposes_budget_target_and_overage_without_a_snapshot() {
        let gib = 1u64 << 30;
        let reading = AllocatedReading {
            allocated_bytes: 14 * gib,
            recommended_working_set_bytes: 16 * gib,
        };
        // Values derived from the two counters alone: a 16 GiB
        // recommendation is a 16 GiB budget and a 15 GiB target.
        assert_eq!(reading.budget_bytes(0), 16 * gib);
        assert_eq!(reading.target_bytes(0), 15 * gib);
        assert_eq!(reading.room_to_target_bytes(0, 0), gib);
        assert_eq!(reading.bytes_over_target(0, 0), 0);
        assert_eq!(reading.bytes_over_target(0, 2 * gib), gib);
        // An asked cap lowers the budget and the target derived from it.
        assert_eq!(reading.budget_bytes(8 * gib), 8 * gib);
        assert_eq!(reading.target_bytes(8 * gib), 8 * gib - gib / 2);
        // Unknown recommendation: no budget, no target, no claimed excess.
        let unknown = AllocatedReading {
            allocated_bytes: u64::MAX,
            recommended_working_set_bytes: 0,
        };
        assert_eq!(unknown.budget_bytes(0), 0);
        assert_eq!(unknown.target_bytes(0), 0);
        assert_eq!(unknown.room_to_target_bytes(0, 0), 0);
        assert_eq!(unknown.bytes_over_target(0, 0), 0);
    }

    #[test]
    fn footprint_sampling_gate_is_due_at_interval_and_never_backwards() {
        assert!(!footprint_sample_due(1_000, 1_000, 30_000));
        assert!(!footprint_sample_due(1_000, 30_999, 30_000));
        assert!(footprint_sample_due(1_000, 31_000, 30_000));
        assert!(footprint_sample_due(1_000, 9_999_999, 30_000));
        assert!(!footprint_sample_due(31_000, 1_000, 30_000));
        assert!(footprint_sample_due(0, 0, 0));
    }

    #[test]
    fn ledger_never_proposes_pinned_entries_and_complete_releases_them() {
        let mut ledger = ResidencyLedger::new();
        assert!(ledger.register(1, 100));
        assert!(ledger.register(2, 200));
        assert!(ledger.register(3, 300));
        // Duplicate registration refused; total unchanged.
        assert!(!ledger.register(1, 999));
        assert_eq!(ledger.total_bytes(), 600);

        assert!(ledger.pin(2));
        assert!(ledger.is_pinned(2));
        assert_eq!(ledger.pinned_count(), 1);
        // Under High pressure only unpinned entries are proposed, in
        // registration (touch-0, id) order, never the pinned id 2.
        assert_eq!(
            ledger.eviction_candidates(ResidencyPressure::High),
            vec![1, 3]
        );
        // The keep-until-done completion point releases the pin.
        assert!(ledger.complete(2));
        assert!(!ledger.is_pinned(2));
        assert_eq!(
            ledger.eviction_candidates(ResidencyPressure::High),
            vec![1, 2, 3]
        );
    }

    #[test]
    fn ledger_proposes_lru_first_and_only_under_high_pressure() {
        let mut ledger = ResidencyLedger::new();
        for id in [1, 2, 3] {
            assert!(ledger.register(id, 10));
        }
        assert!(ledger.touch(1, 30));
        assert!(ledger.touch(2, 10));
        assert!(ledger.touch(3, 20));
        assert_eq!(
            ledger.eviction_candidates(ResidencyPressure::High),
            vec![2, 3, 1]
        );
        for pressure in [
            ResidencyPressure::Unknown,
            ResidencyPressure::Low,
            ResidencyPressure::Elevated,
        ] {
            assert!(ledger.eviction_candidates(pressure).is_empty());
        }
    }

    #[test]
    fn ledger_unknown_ids_are_noops_and_totals_saturate() {
        let mut ledger = ResidencyLedger::new();
        assert!(!ledger.pin(9));
        assert!(!ledger.complete(9));
        assert!(!ledger.touch(9, 1));
        assert!(!ledger.is_pinned(9));
        assert_eq!(ledger.unregister(9), None);
        assert_eq!(ledger.total_bytes(), 0);

        assert!(ledger.register(1, u64::MAX));
        assert!(ledger.register(2, u64::MAX));
        // Saturating total, no wrap.
        assert_eq!(ledger.total_bytes(), u64::MAX);
        assert_eq!(ledger.unregister(1), Some(u64::MAX));
        assert_eq!(ledger.total_bytes(), 0);
        assert_eq!(ledger.entry_count(), 1);
        assert_eq!(ledger.unregister(2), Some(u64::MAX));
        assert_eq!(ledger.entry_count(), 0);
    }
}
