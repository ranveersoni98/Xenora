// SPDX-License-Identifier: GPL-3.0-or-later
//! x86-TSO memory-ordering primitives for concurrent guest execution.
//!
//! x86 permits most instruction reordering but never a store followed by
//! a load (StoreLoad): a load cannot be observed before an earlier store
//! to a different address. Apple's ARM64 cores are weaker and can reorder
//! them, so guest threads that rely on x86 ordering need the store and
//! load forms below plus an explicit [`TsoWord::fence`] where a thread
//! stores and then loads a shared word.
//!
//! # Why this is not wired into the scheduler yet
//!
//! The guest executor still runs one guest thread at a time (cooperative
//! dispatch, or host threads serialized by the execution token). With a
//! single executing guest thread no other guest thread can observe a
//! memory operation while it is in flight:
//!
//! - the host thread's own loads already see its own stores, so the
//!   StoreLoad outcome cannot be witnessed by a second thread;
//! - slice handoff goes through a host mutex, condvar, kernel word wait or
//!   thread join, and each of those is a release/acquire pair, so the next
//!   guest thread sees every store of the previous one;
//! - guest memory is touched by one thread at a time, so the plain byte
//!   copies in `GuestMemory` are not data races.
//!
//! That is why `TsoWord`/`TsoU32` are only used by tests today, and why
//! the memory paths keep plain copies.
//!
//! # What overlapping slices break
//!
//! Once two guest slices execute on different host threads at the same
//! time, that reasoning is gone. The x86 StoreLoad guarantee is the first
//! casualty: thread A stores `flag = 1` and then loads `other`, thread B
//! stores `other = 1` and then loads `flag`; x86 forbids both loads from
//! reading 0, while ARM's store buffers allow exactly that. A release
//! store only keeps *earlier* accesses before it, and an acquire load only
//! keeps *later* accesses after it, so neither one orders the store/load
//! pair; the full [`TsoWord::fence`] between them does. Publication is the
//! second casualty: a waiter woken by a plain store to a flag may read the
//! flag before the data the flag is supposed to publish unless the flag
//! store is a release store (and the waiter's read an acquire load).
//! Finally, concurrent plain byte copies to the same word are a Rust data
//! race and can tear or lose updates even when a per-region lock serializes
//! each individual copy.

use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};

/// A guest 64-bit word accessed with x86-TSO ordering.
#[repr(transparent)]
#[derive(Default)]
pub(crate) struct TsoWord(AtomicU64);

/// A guest 32-bit word accessed with x86-TSO ordering: the width
/// `host_threads` waits on and `GuestWord` exposes.
#[repr(transparent)]
#[derive(Default)]
pub(crate) struct TsoU32(AtomicU32);

/// Proof that a store used x86's release ordering.
///
/// The token is zero-sized: it exists only so the ordering is part of the
/// expression's type. Code that must not accept an unordered store bounds
/// itself on [`ReleaseOrdered`], which only this token implements.
#[derive(Debug)]
pub(crate) struct ReleaseStore(());

/// Proof that a store was deliberately unordered (relaxed).
#[derive(Debug)]
pub(crate) struct RelaxedStore(());

mod sealed {
    pub(crate) trait Sealed {}
}

/// What a store token promises about ordering.
pub(crate) trait StoreOrder: sealed::Sealed {
    /// True only for the x86 release store.
    const IS_RELEASE: bool;
}

/// Marker implemented only by [`ReleaseStore`]: a generic function bounded
/// on it cannot be called with a [`RelaxedStore`] token.
pub(crate) trait ReleaseOrdered: StoreOrder {}

impl sealed::Sealed for ReleaseStore {}
impl sealed::Sealed for RelaxedStore {}
impl StoreOrder for ReleaseStore {
    const IS_RELEASE: bool = true;
}
impl StoreOrder for RelaxedStore {
    const IS_RELEASE: bool = false;
}
impl ReleaseOrdered for ReleaseStore {}

impl TsoWord {
    pub(crate) const fn new(value: u64) -> Self {
        Self(AtomicU64::new(value))
    }

    /// View an existing 8-byte atomic guest word with TSO ordering.
    pub(crate) fn from_atomic(word: &AtomicU64) -> &Self {
        // SAFETY: `TsoWord` is `repr(transparent)` over `AtomicU64`, so the
        // two types have the same layout and alignment.
        unsafe { &*std::ptr::from_ref(word).cast::<Self>() }
    }

    /// An x86 store: release-ordered, so nothing after it moves before it.
    pub(crate) fn store(&self, value: u64) -> ReleaseStore {
        self.0.store(value, Ordering::Release);
        ReleaseStore(())
    }

    /// Explicit spelling of [`Self::store`] for call sites that publish.
    pub(crate) fn store_release(&self, value: u64) -> ReleaseStore {
        self.store(value)
    }

    /// A deliberately unordered store, for a word no other thread can
    /// observe. Its token type differs from [`ReleaseStore`], so it cannot
    /// stand in at a call site that requires [`ReleaseOrdered`].
    pub(crate) fn store_relaxed(&self, value: u64) -> RelaxedStore {
        self.0.store(value, Ordering::Relaxed);
        RelaxedStore(())
    }

    /// An x86 load: acquire-ordered, so nothing before it moves after it.
    pub(crate) fn load(&self) -> u64 {
        self.0.load(Ordering::Acquire)
    }

    /// Explicit spelling of [`Self::load`] for call sites that consume a
    /// published value.
    pub(crate) fn load_acquire(&self) -> u64 {
        self.load()
    }

    /// The StoreLoad fence x86 gives for free and ARM does not: needed
    /// between a store and a later load when another thread must observe
    /// the store first. Lowers to `dmb ish` on Apple Silicon.
    pub(crate) fn fence() {
        Self::fence_store_load();
    }

    /// Descriptive alias of [`Self::fence`].
    pub(crate) fn fence_store_load() {
        store_load_fence();
    }
}

impl TsoU32 {
    pub(crate) const fn new(value: u32) -> Self {
        Self(AtomicU32::new(value))
    }

    /// View an existing 4-byte atomic guest word with TSO ordering.
    pub(crate) fn from_atomic(word: &AtomicU32) -> &Self {
        // SAFETY: `TsoU32` is `repr(transparent)` over `AtomicU32`, so the
        // two types have the same layout and alignment.
        unsafe { &*std::ptr::from_ref(word).cast::<Self>() }
    }

    /// An x86 store: release-ordered, so nothing after it moves before it.
    pub(crate) fn store(&self, value: u32) -> ReleaseStore {
        self.0.store(value, Ordering::Release);
        ReleaseStore(())
    }

    /// Explicit spelling of [`Self::store`] for call sites that publish.
    pub(crate) fn store_release(&self, value: u32) -> ReleaseStore {
        self.store(value)
    }

    /// A deliberately unordered store (see [`TsoWord::store_relaxed`]).
    pub(crate) fn store_relaxed(&self, value: u32) -> RelaxedStore {
        self.0.store(value, Ordering::Relaxed);
        RelaxedStore(())
    }

    /// An x86 load: acquire-ordered, so nothing before it moves after it.
    pub(crate) fn load(&self) -> u32 {
        self.0.load(Ordering::Acquire)
    }

    /// Explicit spelling of [`Self::load`] for call sites that consume a
    /// published value.
    pub(crate) fn load_acquire(&self) -> u32 {
        self.load()
    }
}

/// The one StoreLoad barrier both word widths use.
///
/// `SeqCst` is deliberate: a release store orders earlier accesses before
/// itself and an acquire load orders later accesses after itself, but
/// neither orders the store/load pair, and an `AcqRel` fence does not
/// either. Only the sequentially consistent fence does. On AArch64 the
/// standard library lowers it to `dmb ish`, ARM's full inner-shareable
/// barrier; the one-way `STLR`/`LDAR` barriers do not cover StoreLoad.
pub(crate) fn store_load_fence() {
    std::sync::atomic::fence(Ordering::SeqCst);
}

#[cfg(test)]
mod tests {
    use super::{
        store_load_fence, RelaxedStore, ReleaseOrdered, ReleaseStore, StoreOrder, TsoU32, TsoWord,
    };
    use std::any::TypeId;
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

    /// Message-passing litmus: the writer fills `data` with an unordered
    /// store and then publishes `flag` with a release store; the reader
    /// spins on an acquire load of `flag` and must see the data. Without
    /// the release/acquire pair ARM could show `flag == 1, data == 0`.
    #[test]
    fn release_store_publishes_prior_writes_to_an_acquire_load() {
        const DATA: u64 = 0xfeed_face_cafe_beef;
        for _ in 0..1_000 {
            let data = Arc::new(TsoWord::new(0));
            let flag = Arc::new(TsoWord::new(0));
            let (writer_data, writer_flag) = (Arc::clone(&data), Arc::clone(&flag));
            let writer = std::thread::spawn(move || {
                writer_data.store_relaxed(DATA);
                writer_flag.store_release(1);
            });
            while flag.load_acquire() == 0 {
                std::hint::spin_loop();
            }
            assert_eq!(
                data.load_acquire(),
                DATA,
                "flag was visible before the data it publishes"
            );
            writer.join().unwrap();
        }
    }

    /// Message-passing litmus at the width the guest wait words use, through
    /// the same helpers a wait-word store and a waiter read must use: the
    /// writer fills `data` and publishes the 32-bit flag with a release
    /// store, the reader spins on an acquire load of that flag and must then
    /// see the data. A relaxed flag store has no synchronizes-with edge, so
    /// the reader may observe the flag before the data it publishes.
    #[test]
    fn u32_flag_publication_needs_a_release_store_and_an_acquire_load() {
        use std::sync::atomic::AtomicU32;

        const DATA: u64 = 0x0123_4567_89ab_cdef;
        for _ in 0..1_000 {
            let data = Arc::new(TsoWord::new(0));
            let flag = Arc::new(AtomicU32::new(0));
            let (writer_data, writer_flag) = (Arc::clone(&data), Arc::clone(&flag));
            let writer = std::thread::spawn(move || {
                writer_data.store_relaxed(DATA);
                let published: ReleaseStore =
                    TsoU32::from_atomic(&writer_flag).store_release(1);
                drop(published);
            });
            while TsoU32::from_atomic(&flag).load_acquire() == 0 {
                std::hint::spin_loop();
            }
            assert_eq!(
                data.load_acquire(),
                DATA,
                "the flag was visible before the data it publishes"
            );
            writer.join().unwrap();
        }
    }

    /// Store-buffering litmus through the 32-bit helpers [`TsoU32`], the
    /// width `host_threads` waits on: each thread stores its own word and
    /// then loads the other's. x86 forbids both loads reading 0.
    ///
    /// The checked phase uses the release store and the TSO StoreLoad fence
    /// and must never reorder. The control phase uses a relaxed store and no
    /// fence: it is the same loop with the ordering removed, and it must
    /// still reorder, otherwise the first assertion would prove nothing. A
    /// release store alone is not enough here (it orders earlier accesses
    /// before itself, not itself before a later load); the fence is what
    /// closes the StoreLoad window.
    #[test]
    fn u32_store_load_is_not_reordered_with_the_tso_fence() {
        fn reorders(ordered: bool, iterations: usize) -> usize {
            let mut observed = 0usize;
            for _ in 0..iterations {
                let x = Arc::new(TsoU32::new(0));
                let y = Arc::new(TsoU32::new(0));
                let (x1, y1) = (Arc::clone(&x), Arc::clone(&y));
                let first = std::thread::spawn(move || {
                    if ordered {
                        let _token = x1.store_release(1);
                        store_load_fence();
                    } else {
                        let _token = x1.store_relaxed(1);
                    }
                    y1.load_acquire()
                });
                let (x2, y2) = (Arc::clone(&x), Arc::clone(&y));
                let second = std::thread::spawn(move || {
                    if ordered {
                        let _token = y2.store_release(1);
                        store_load_fence();
                    } else {
                        let _token = y2.store_relaxed(1);
                    }
                    x2.load_acquire()
                });
                let (a, b) = (first.join().unwrap(), second.join().unwrap());
                if a == 0 && b == 0 {
                    observed += 1;
                }
            }
            observed
        }

        assert_eq!(
            reorders(true, 20_000),
            0,
            "both loads read 0 despite the release stores and the TSO fence"
        );
        assert!(
            reorders(false, 50_000) > 0,
            "the relaxed control never reordered: the litmus proves nothing"
        );
    }

    /// The same publication contract at the width the guest wait words
    /// actually use.
    #[test]
    fn u32_release_store_publishes_to_an_acquire_load() {
        let word = TsoU32::new(0);
        let token: ReleaseStore = word.store_release(7);
        assert!(<ReleaseStore as StoreOrder>::IS_RELEASE);
        drop(token);
        assert_eq!(word.load_acquire(), 7);
    }

    /// A relaxed store returns a different type from a release store, and
    /// only the release token satisfies [`ReleaseOrdered`]. The negative
    /// half (`publish(word.store_relaxed(..))`) is rejected by the compiler,
    /// so it is documented here instead of executed.
    #[test]
    fn a_relaxed_store_is_distinguishable_from_a_release_store() {
        let word = TsoWord::new(0);
        let release: ReleaseStore = word.store(1);
        let relaxed: RelaxedStore = word.store_relaxed(2);

        assert_ne!(
            TypeId::of::<ReleaseStore>(),
            TypeId::of::<RelaxedStore>(),
            "the two store tokens must be different types"
        );
        assert!(ReleaseStore::IS_RELEASE);
        assert!(!RelaxedStore::IS_RELEASE);

        fn publish<T: ReleaseOrdered>(_token: T) -> bool {
            T::IS_RELEASE
        }
        assert!(publish(release));
        // `publish(relaxed)` does not compile: `RelaxedStore` is not
        // `ReleaseOrdered`. Keep the token alive so the type is used.
        assert_eq!(word.load(), 2);
        drop(relaxed);
    }

    /// A relaxed store is still an atomic store: it is only the ordering
    /// promise that is missing, not the value transfer.
    #[test]
    fn relaxed_store_is_atomic_but_makes_no_ordering_claim() {
        let word = TsoU32::new(3);
        let token = word.store_relaxed(9);
        assert!(!<RelaxedStore as StoreOrder>::IS_RELEASE);
        drop(token);
        assert_eq!(word.load(), 9);
    }

    /// The TSO view shares the storage of an atomic the guest memory path
    /// already exposes, so adopting it needs no second copy of the word.
    #[test]
    fn atomic_view_shares_the_underlying_word() {
        use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
        let atomic = AtomicU32::new(0);
        let view = TsoU32::from_atomic(&atomic);
        view.store_release(5);
        assert_eq!(atomic.load(Ordering::Relaxed), 5);

        let wide = AtomicU64::new(0);
        let wide_view = TsoWord::from_atomic(&wide);
        wide_view.store_release(11);
        assert_eq!(wide.load(Ordering::Relaxed), 11);
    }
}
