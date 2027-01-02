// SPDX-License-Identifier: GPL-3.0-or-later

//! Bounded lazy residency-removal queue.
//!
//! Defers residency-set removals into slices of up to [`DEFAULT_SLICE`] items
//! so release bursts do not trigger standalone commits, draining faster when
//! frame intervals stay below [`DEFAULT_LONG_FRAME_MS`] and flushing all
//! queued items once held bytes reach [`DEFAULT_HELD_LIMIT_BYTES`].

use std::collections::VecDeque;

pub const DEFAULT_SLICE: usize = 256;
pub const DEFAULT_LONG_FRAME_MS: u64 = 50;
pub const DEFAULT_HELD_LIMIT_BYTES: u64 = 1024 * 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PendingRemoval {
    pub id: u64,
    pub bytes: u64,
}

#[derive(Debug)]
pub struct LazyResidencyQueue {
    queue: VecDeque<PendingRemoval>,
    held_bytes: u64,
    slice_cap: usize,
    long_frame_ns: u64,
    held_limit_bytes: u64,
}

impl Default for LazyResidencyQueue {
    fn default() -> Self {
        Self::new(
            DEFAULT_SLICE,
            DEFAULT_LONG_FRAME_MS,
            DEFAULT_HELD_LIMIT_BYTES,
        )
    }
}

impl LazyResidencyQueue {
    pub fn new(slice_cap: usize, long_frame_ms: u64, held_limit_bytes: u64) -> Self {
        Self {
            queue: VecDeque::new(),
            held_bytes: 0,
            slice_cap: slice_cap.clamp(16, 16_384),
            long_frame_ns: long_frame_ms.clamp(5, 5_000) * 1_000_000,
            held_limit_bytes,
        }
    }

    pub fn push(&mut self, id: u64, bytes: u64) {
        self.queue.push_back(PendingRemoval { id, bytes });
        self.held_bytes = self.held_bytes.saturating_add(bytes);
    }

    pub fn cancel(&mut self, id: u64) -> bool {
        if let Some(pos) = self.queue.iter().position(|entry| entry.id == id) {
            if let Some(removed) = self.queue.remove(pos) {
                self.held_bytes = self.held_bytes.saturating_sub(removed.bytes);
            }
            return true;
        }
        false
    }

    pub fn held_bytes(&self) -> u64 {
        self.held_bytes
    }

    pub fn len(&self) -> usize {
        self.queue.len()
    }

    pub fn is_empty(&self) -> bool {
        self.queue.is_empty()
    }

    pub fn over_held_limit(&self) -> bool {
        self.held_limit_bytes > 0 && self.held_bytes >= self.held_limit_bytes
    }

    /// Drains up to `slice_cap` items, or everything if `held_bytes` reached
    /// the limit or `frame_dt_ns` is below `long_frame_ns` (or `None`).
    pub fn drain_for_present(&mut self, frame_dt_ns: Option<u64>) -> Vec<u64> {
        if self.over_held_limit() {
            return self.drain_all();
        }
        if let Some(dt) = frame_dt_ns
            && dt >= self.long_frame_ns
        {
            return Vec::new();
        }
        self.drain_slice()
    }

    pub fn drain_slice(&mut self) -> Vec<u64> {
        let count = self.queue.len().min(self.slice_cap);
        let mut out = Vec::with_capacity(count);
        for _ in 0..count {
            if let Some(entry) = self.queue.pop_front() {
                self.held_bytes = self.held_bytes.saturating_sub(entry.bytes);
                out.push(entry.id);
            }
        }
        out
    }

    pub fn drain_all(&mut self) -> Vec<u64> {
        self.held_bytes = 0;
        self.queue.drain(..).map(|entry| entry.id).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slices_cancels_and_flushes_on_limit() {
        let mut q = LazyResidencyQueue::new(16, 50, 1000);
        for i in 0..20 {
            q.push(i, 40);
        }
        assert!(q.cancel(3));
        assert_eq!(q.len(), 19);
        assert!(q.drain_for_present(Some(60_000_000)).is_empty());
        let first = q.drain_for_present(Some(16_000_000));
        assert_eq!(first.len(), 16);
        assert_eq!(q.len(), 3);
        q.push(99, 1000);
        let flushed = q.drain_for_present(Some(60_000_000));
        assert_eq!(flushed.len(), 4);
        assert!(q.is_empty());
        assert_eq!(q.held_bytes(), 0);
    }
}
