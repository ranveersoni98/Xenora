// SPDX-License-Identifier: GPL-3.0-or-later

//! Native device capabilities and allocation readings for diagnostics.

use objc2_metal::{MTLArgumentBuffersTier, MTLDevice, MTLGPUFamily};

use crate::NativeCompute;

/// Least margin between the effective working-set budget and the target
/// derived from it (see [`MetalDeviceMemory::target_bytes`]).
const MIN_WORKING_SET_MARGIN_BYTES: u64 = 256 << 20;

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
    /// Highest Apple family the current bindings can query on this device.
    pub highest_known_apple_family: Option<u16>,
    pub metal4_family_supported: bool,
    pub argument_buffer_tier: Option<u8>,
    pub bc_texture_compression_supported: bool,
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
        if self.recommended_working_set_bytes == 0 {
            return 0;
        }
        if asked_bytes == 0 {
            self.recommended_working_set_bytes
        } else {
            self.recommended_working_set_bytes.min(asked_bytes)
        }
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
        let budget = self.budget_bytes(asked_bytes);
        budget.saturating_sub((budget / 16).max(MIN_WORKING_SET_MARGIN_BYTES))
    }

    /// Bytes between the allocated total (plus `grown_bytes` allocated
    /// since this snapshot) and [`Self::target_bytes`]; 0 at or past the
    /// target, and 0 when the recommendation is unknown.
    #[must_use]
    pub fn room_to_target_bytes(&self, asked_bytes: u64, grown_bytes: u64) -> u64 {
        self.target_bytes(asked_bytes)
            .saturating_sub(self.allocated_bytes.saturating_add(grown_bytes))
    }

    /// Bytes the allocated total (plus `grown_bytes` since this snapshot)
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

impl NativeCompute {
    /// Read the actual device owned by this backend. The working set is an
    /// advisory recommendation. No resource allocations or waits occur here.
    pub fn device_memory_snapshot(&self) -> MetalDeviceMemory {
        let device = self.device();
        let families = [
            (10, MTLGPUFamily::Apple10),
            (9, MTLGPUFamily::Apple9),
            (8, MTLGPUFamily::Apple8),
            (7, MTLGPUFamily::Apple7),
            (6, MTLGPUFamily::Apple6),
            (5, MTLGPUFamily::Apple5),
            (4, MTLGPUFamily::Apple4),
            (3, MTLGPUFamily::Apple3),
            (2, MTLGPUFamily::Apple2),
            (1, MTLGPUFamily::Apple1),
        ];
        let max_threads = device.maxThreadsPerThreadgroup();
        MetalDeviceMemory {
            allocated_bytes: device.currentAllocatedSize() as u64,
            recommended_working_set_bytes: device.recommendedMaxWorkingSetSize(),
            max_buffer_length_bytes: device.maxBufferLength() as u64,
            unified_memory: device.hasUnifiedMemory(),
            highest_known_apple_family: families
                .iter()
                .find_map(|&(number, family)| device.supportsFamily(family).then_some(number)),
            metal4_family_supported: device.supportsFamily(MTLGPUFamily::Metal4),
            argument_buffer_tier: match device.argumentBuffersSupport() {
                MTLArgumentBuffersTier::Tier1 => Some(1),
                MTLArgumentBuffersTier::Tier2 => Some(2),
                _ => None,
            },
            bc_texture_compression_supported: device.supportsBCTextureCompression(),
            max_threads_per_threadgroup: [
                max_threads.width as u64,
                max_threads.height as u64,
                max_threads.depth as u64,
            ],
            max_threadgroup_memory_bytes: device.maxThreadgroupMemoryLength() as u64,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{MetalDeviceMemory, ResidencyAdvice};

    fn snapshot(allocated_bytes: u64, recommended_working_set_bytes: u64) -> MetalDeviceMemory {
        MetalDeviceMemory {
            allocated_bytes,
            recommended_working_set_bytes,
            max_buffer_length_bytes: 0,
            unified_memory: true,
            highest_known_apple_family: None,
            metal4_family_supported: false,
            argument_buffer_tier: None,
            bc_texture_compression_supported: false,
            max_threads_per_threadgroup: [0; 3],
            max_threadgroup_memory_bytes: 0,
        }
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
}
