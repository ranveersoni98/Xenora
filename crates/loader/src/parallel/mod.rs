// SPDX-License-Identifier: GPL-3.0-or-later

//! Native multi-worker guest execution building blocks.
//!
//! These primitives are opt-in. The default cooperative scheduler remains the
//! deterministic execution and validation path.

pub mod dispatch;
pub mod page_locks;
pub mod shared_memory;
pub mod translation_cache;

pub use dispatch::{Claim, Dispatch, DispatchError, GuestId, Lease, MAX_WORKERS, Quiescence};
pub use page_locks::Announcement;
pub use page_locks::{
    MAX_STRIPES, PageLockTable, ReadSpan, StructureRead, StructureWrite, WriteSpan,
};
pub use shared_memory::{SharedGuestMemory, SharedMemoryError};
pub use translation_cache::{
    CacheError, CodeChange, CodeRange, Publication, TranslationCache, TranslationKey,
};
