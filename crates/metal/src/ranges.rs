// SPDX-License-Identifier: GPL-3.0-or-later

//! Sorted, disjoint coalescing byte-range set for dirty-memory batching.

/// Sorted list of non-overlapping half-open byte ranges `[start, end)`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Ranges {
    inner: Vec<(usize, usize)>,
}

impl Ranges {
    pub const fn new() -> Self {
        Self { inner: Vec::new() }
    }

    pub fn as_slice(&self) -> &[(usize, usize)] {
        &self.inner
    }

    pub fn is_empty(&self) -> bool {
        self.inner.is_empty()
    }

    pub fn clear(&mut self) {
        self.inner.clear();
    }

    /// Inserts `[from, to)`, coalescing overlaps and ranges separated by at
    /// most `gap` bytes.
    pub fn insert(&mut self, from: usize, to: usize, gap: usize) {
        if from >= to {
            return;
        }
        let first = self
            .inner
            .partition_point(|&(_, end)| end.saturating_add(gap) < from);
        let last = self
            .inner
            .partition_point(|&(start, _)| start <= to.saturating_add(gap));
        if first == last {
            self.inner.insert(first, (from, to));
            return;
        }
        let merged_start = from.min(self.inner[first].0);
        let merged_end = to.max(self.inner[last - 1].1);
        self.inner[first] = (merged_start, merged_end);
        if last > first + 1 {
            self.inner.drain(first + 1..last);
        }
    }

    /// Returns the sub-ranges of `[from, to)` not already covered.
    pub fn missing(&self, from: usize, to: usize) -> Vec<(usize, usize)> {
        if from >= to {
            return Vec::new();
        }
        let mut out = Vec::new();
        let mut cursor = from;
        let start_idx = self.inner.partition_point(|&(_, end)| end <= from);
        for &(start, end) in &self.inner[start_idx..] {
            if start >= to {
                break;
            }
            if start > cursor {
                out.push((cursor, start));
            }
            cursor = cursor.max(end);
            if cursor >= to {
                break;
            }
        }
        if cursor < to {
            out.push((cursor, to));
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn coalesces_overlaps_and_gaps_and_computes_missing() {
        let mut r = Ranges::new();
        r.insert(10, 20, 0);
        r.insert(24, 30, 0);
        assert_eq!(r.as_slice(), &[(10, 20), (24, 30)]);
        assert_eq!(r.missing(0, 40), vec![(0, 10), (20, 24), (30, 40)]);
        r.insert(22, 23, 2);
        assert_eq!(r.as_slice(), &[(10, 30)]);
        assert_eq!(r.missing(12, 28), Vec::<(usize, usize)>::new());
    }
}
