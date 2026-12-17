// SPDX-License-Identifier: GPL-3.0-or-later
//! x86-TSO memory-ordering primitives for concurrent guest execution.
//!
//! x86 permits most instruction reordering but never a store followed by
//! a load (StoreLoad): a load cannot be observed before an earlier store
//! to a different address. Apple's ARM64 cores are weaker and can reorder
//! them, so guest threads that rely on x86 ordering need the store and
//! load forms below plus an explicit [`TsoWord::fence`] where a thread
//! stores and then loads a shared word. These are the building blocks the
//! preemptive executor uses for guest-visible memory; they are not wired
//! into the scheduler yet.

use std::sync::atomic::{AtomicU64, Ordering};

/// A guest word accessed with x86-TSO ordering.
#[derive(Default)]
pub(crate) struct TsoWord(AtomicU64);

impl TsoWord {
    pub(crate) const fn new(value: u64) -> Self {
        Self(AtomicU64::new(value))
    }

    /// An x86 store: release-ordered, so nothing after it moves before it.
    pub(crate) fn store(&self, value: u64) {
        self.0.store(value, Ordering::Release);
    }

    /// An x86 load: acquire-ordered, so nothing before it moves after it.
    pub(crate) fn load(&self) -> u64 {
        self.0.load(Ordering::Acquire)
    }

    /// The StoreLoad fence x86 gives for free and ARM does not: needed
    /// between a store and a later load when another thread must observe
    /// the store first. Lowers to `dmb ish` on Apple Silicon.
    pub(crate) fn fence() {
        std::sync::atomic::fence(Ordering::SeqCst);
    }
}

#[cfg(test)]
mod tests {
    use super::TsoWord;
    use std::sync::Arc;

    /// Store-buffering litmus (the classic x86-TSO forbidden outcome):
    /// both threads store then load the other's word. ARM may let both
    /// loads read 0 without a fence; with the TSO fence it never may.
    #[test]
    fn store_load_is_not_reordered_under_tso() {
        let remembered = std::env::var_os("XENORA_TSO_STRESS").is_some();
        let iterations = if remembered { 50_000 } else { 2_000 };
        for _ in 0..iterations {
            let x = Arc::new(TsoWord::new(0));
            let y = Arc::new(TsoWord::new(0));
            let (x1, y1) = (Arc::clone(&x), Arc::clone(&y));
            let first = std::thread::spawn(move || {
                x1.store(1);
                TsoWord::fence();
                y1.load()
            });
            let (x2, y2) = (Arc::clone(&x), Arc::clone(&y));
            let second = std::thread::spawn(move || {
                y2.store(1);
                TsoWord::fence();
                x2.load()
            });
            let (a, b) = (first.join().unwrap(), second.join().unwrap());
            assert!(
                !(a == 0 && b == 0),
                "both loads read 0: StoreLoad was reordered despite the TSO fence"
            );
        }
    }
}
