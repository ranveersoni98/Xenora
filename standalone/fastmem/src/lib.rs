//! Guest byte translation. The owner supplies exact resolution and keeps
//! access checks, permissions, backing storage and fault handling.
#![forbid(unsafe_code)]

use std::sync::{
    OnceLock,
    atomic::{AtomicU64, AtomicUsize, Ordering::Relaxed},
};

pub const PAGE_SIZE: u64 = 4096;
const LEAF_BITS: usize = 12;
const LEAF_SIZE: usize = 1 << LEAF_BITS;
const ROOT_SIZE: usize = 1 << (40 - 12 - LEAF_BITS);
const MAX_LEAVES: usize = 512; // Bound sparse guest-driven allocation to 16 MiB.
// A fixed length keeps directory pointers thin and proves the masked slot is in bounds.
type Leaf = Box<[AtomicU64; LEAF_SIZE]>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Translation {
    pub index: usize,
    pub offset: u64,
}

/// Implementations must keep mappings stable across shared accesses.
/// All layout and protection changes must go through [FastMem::edit].
pub trait Regions {
    /// Resolve one mapped byte, including any overlay precedence rules.
    fn exact(&self, address: u64) -> Option<Translation>;
    /// Return the guest base of the indexed region.
    fn base(&self, index: usize) -> u64;
    /// True only if every byte of this aligned page resolves to this index
    /// with linear offsets. Return false for ambiguous or partial mappings.
    fn covers_page(&self, index: usize, page_base: u64) -> bool;
}

/// Owns the mapping metadata so even a panicking edit invalidates old hits.
pub struct FastMem<R> {
    regions: R,
    root: Box<[OnceLock<Leaf>]>,
    allocated: AtomicUsize,
    epoch: u16,
}

impl<R> FastMem<R> {
    pub fn new(regions: R) -> Self {
        Self {
            regions,
            root: (0..ROOT_SIZE).map(|_| OnceLock::new()).collect(),
            allocated: AtomicUsize::new(0),
            epoch: 1,
        }
    }
    pub fn regions(&self) -> &R {
        &self.regions
    }
    pub fn edit(&mut self) -> &mut R {
        if self.epoch == u16::MAX {
            for slot in &mut self.root {
                slot.take();
            }
            *self.allocated.get_mut() = 0;
            self.epoch = 1;
        } else {
            self.epoch += 1;
        }
        &mut self.regions
    }
}

impl<R: Regions> FastMem<R> {
    #[inline]
    pub fn resolve(&self, address: u64) -> Option<Translation> {
        let page = (address >> 12) as usize;
        let Some(directory) = self.root.get(page >> LEAF_BITS) else {
            return self.regions.exact(address);
        };

        if let Some(leaf) = directory.get() {
            return self.resolve_leaf(address, directory, leaf);
        }
        self.fill(address, directory)
    }

    /// Borrow an already allocated 16 MiB directory range for repeated
    /// reads. Warm it with resolve first. Edits require dropping this view.
    pub fn window(&self, address: u64) -> Option<Window<'_, R>> {
        let key = address >> (12 + LEAF_BITS);
        let directory = self.root.get(key as usize)?;
        Some(Window {
            cache: self,
            key,
            directory,
            leaf: directory.get()?,
        })
    }

    #[inline]
    fn resolve_leaf(
        &self,
        address: u64,
        directory: &OnceLock<Leaf>,
        leaf: &[AtomicU64; LEAF_SIZE],
    ) -> Option<Translation> {
        let slot = (address >> 12) as usize & (LEAF_SIZE - 1);
        // A single atomic word publishes epoch, page offset and index together. Shared
        // readers see immutable metadata and can only fill the same mapping.
        let entry = leaf[slot].load(Relaxed);
        if (entry >> 48) as u16 == self.epoch {
            let index = (entry & 0xffffff) as usize;
            let hit = Some(Translation {
                index,
                offset: ((entry >> 24) & 0xffffff) + (address & (PAGE_SIZE - 1)),
            });
            debug_assert_eq!(hit, self.regions.exact(address));
            return hit;
        }
        self.fill(address, directory)
    }

    #[cold]
    fn fill(&self, address: u64, directory: &OnceLock<Leaf>) -> Option<Translation> {
        let result = self.regions.exact(address)?;
        let page_base = address & !(PAGE_SIZE - 1);
        if result.index <= 0xffffff
            && let Some(offset) = page_base.checked_sub(self.regions.base(result.index))
            && offset <= 0xffffff
            && self.regions.covers_page(result.index, page_base)
            && let Some(leaf) = self.leaf(directory)
        {
            let slot = (address >> 12) as usize & (LEAF_SIZE - 1);
            leaf[slot].store(
                (u64::from(self.epoch) << 48) | (offset << 24) | result.index as u64,
                Relaxed,
            );
        }
        Some(result)
    }

    fn leaf<'a>(&self, directory: &'a OnceLock<Leaf>) -> Option<&'a Leaf> {
        if let Some(leaf) = directory.get() {
            return Some(leaf);
        }
        self.allocated
            .try_update(Relaxed, Relaxed, |n| (n < MAX_LEAVES).then_some(n + 1))
            .ok()?;
        let mut created = false;
        let leaf = directory.get_or_init(|| {
            created = true;
            Box::new([const { AtomicU64::new(0) }; LEAF_SIZE])
        });
        if !created {
            self.allocated.fetch_sub(1, Relaxed);
        }
        Some(leaf)
    }
}

/// A borrowed directory range. Addresses outside it use ordinary resolution.
pub struct Window<'a, R> {
    cache: &'a FastMem<R>,
    key: u64,
    directory: &'a OnceLock<Leaf>,
    leaf: &'a [AtomicU64; LEAF_SIZE],
}
impl<R: Regions> Window<'_, R> {
    #[inline]
    pub fn resolve(&self, address: u64) -> Option<Translation> {
        if address >> (12 + LEAF_BITS) == self.key {
            self.cache.resolve_leaf(address, self.directory, self.leaf)
        } else {
            self.cache.resolve(address)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    struct CountingMap(Cell<usize>);
    impl Regions for CountingMap {
        fn exact(&self, address: u64) -> Option<Translation> {
            self.0.set(self.0.get() + 1);
            Some(Translation {
                index: 9,
                offset: address - 7,
            })
        }
        fn base(&self, _: usize) -> u64 {
            7
        }
        fn covers_page(&self, _: usize, page: u64) -> bool {
            page >= 7
        }
    }

    #[test]
    fn warm_page_skips_search_except_for_debug_validation() {
        let mut cache = FastMem::new(CountingMap(Cell::new(0)));
        cache.resolve(PAGE_SIZE);
        assert_eq!(
            cache.resolve(PAGE_SIZE + 33),
            Some(Translation {
                index: 9,
                offset: PAGE_SIZE + 26
            })
        );
        let searches = if cfg!(debug_assertions) { 2 } else { 1 };
        assert_eq!(cache.regions().0.get(), searches);
        cache.edit();
        cache.resolve(PAGE_SIZE);
        assert_eq!(cache.regions().0.get(), searches + 1);
    }
}
