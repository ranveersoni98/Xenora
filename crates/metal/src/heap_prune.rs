// SPDX-License-Identifier: GPL-3.0-or-later

//! Budget-driven empty-heap pool pruning policy.

/// Empty-heap keep counts under budget: `(textures, render_targets, buffers)`.
pub const DEFAULT_KEEP_HEAPS: [usize; 3] = [2, 1, 2];

/// Computes how many empty heaps each pool should retain.
///
/// Below budget, returns `keep_below` (typically [`DEFAULT_KEEP_HEAPS`]).
/// Above `budget_bytes` (when non-zero), drops all keep counts to `0` so empty
/// heaps are returned to macOS immediately.
pub const fn heap_keep_counts(
    allocated_bytes: u64,
    budget_bytes: u64,
    keep_below: [usize; 3],
) -> [usize; 3] {
    if budget_bytes > 0 && allocated_bytes > budget_bytes {
        [0, 0, 0]
    } else {
        keep_below
    }
}

/// Returns how many empty heaps to evict from a pool of `total_empty` heaps.
pub const fn empty_heaps_to_prune(total_empty: usize, keep: usize) -> usize {
    total_empty.saturating_sub(keep)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_below_budget_and_drops_to_zero_above() {
        assert_eq!(
            heap_keep_counts(100, 200, DEFAULT_KEEP_HEAPS),
            DEFAULT_KEEP_HEAPS
        );
        assert_eq!(heap_keep_counts(201, 200, DEFAULT_KEEP_HEAPS), [0, 0, 0]);
        assert_eq!(heap_keep_counts(999, 0, DEFAULT_KEEP_HEAPS), DEFAULT_KEEP_HEAPS);
        assert_eq!(empty_heaps_to_prune(5, 2), 3);
        assert_eq!(empty_heaps_to_prune(2, 2), 0);
        assert_eq!(empty_heaps_to_prune(1, 0), 1);
    }
}
