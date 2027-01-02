// SPDX-License-Identifier: GPL-3.0-or-later

//! Targeted Metal 4 alias-barrier pipeline registry (`ALIAS_NAMED_MAX = 16`).
//!
//! Callers register pipeline handles that alias memory across two GPU
//! addresses, and must call [`AliasBeforeRegistry::forget`] **before**
//! releasing the pipeline handle so Metal cannot reuse the pointer address.

use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

/// Maximum number of tracked aliased pipeline handles.
pub const ALIAS_NAMED_MAX: usize = 16;

/// Lock-free-read fixed table of pipeline handles requiring alias barriers.
pub struct AliasBeforeRegistry {
    slots: [AtomicU64; ALIAS_NAMED_MAX],
    len: AtomicUsize,
}

impl Default for AliasBeforeRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl AliasBeforeRegistry {
    pub const fn new() -> Self {
        Self {
            slots: [const { AtomicU64::new(0) }; ALIAS_NAMED_MAX],
            len: AtomicUsize::new(0),
        }
    }

    /// Registers a non-zero pipeline handle. Returns `false` if already full.
    pub fn register(&self, handle: u64) -> bool {
        if handle == 0 {
            return false;
        }
        if self.contains(handle) {
            return true;
        }
        for slot in &self.slots {
            if slot
                .compare_exchange(0, handle, Ordering::Release, Ordering::Relaxed)
                .is_ok()
            {
                self.len.fetch_add(1, Ordering::Release);
                return true;
            }
        }
        false
    }

    /// Zeroes `handle`'s slot. Must be called **before** releasing the handle.
    pub fn forget(&self, handle: u64) -> bool {
        if handle == 0 {
            return false;
        }
        for slot in &self.slots {
            if slot
                .compare_exchange(handle, 0, Ordering::Release, Ordering::Relaxed)
                .is_ok()
            {
                self.len.fetch_sub(1, Ordering::Release);
                return true;
            }
        }
        false
    }

    /// Returns `true` if `handle` is currently registered.
    pub fn contains(&self, handle: u64) -> bool {
        if handle == 0 || self.len.load(Ordering::Acquire) == 0 {
            return false;
        }
        self.slots
            .iter()
            .any(|slot| slot.load(Ordering::Acquire) == handle)
    }

    pub fn len(&self) -> usize {
        self.len.load(Ordering::Acquire)
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn register_lookup_forget_and_cap() {
        let reg = AliasBeforeRegistry::new();
        assert!(reg.is_empty());
        assert!(!reg.register(0));
        for i in 1..=ALIAS_NAMED_MAX as u64 {
            assert!(reg.register(i));
        }
        assert!(!reg.register(999));
        assert_eq!(reg.len(), ALIAS_NAMED_MAX);
        assert!(reg.contains(7));
        assert!(reg.forget(7));
        assert!(!reg.contains(7));
        assert!(reg.register(999));
        assert!(reg.contains(999));
    }
}
