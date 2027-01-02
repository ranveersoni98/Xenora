use super::{GuestMemory, PHOENIX_PHYSICAL_PAGE as PAGE, RegionData};
use std::sync::{Arc, RwLock};
use xenora_metal::{APPLE_VM_PAGE_SIZE, MAX_UMA_BUFFER_BYTES, uma::SharedHostRegion};

#[path = "stitch_vm.rs"]
mod vm;

struct PinnedWindow {
    // Field order releases the aliases before dropping any source owner.
    window: vm::Window,
    _owners: Vec<Arc<RwLock<Vec<u8>>>>,
}

impl GuestMemory {
    /// Opt in to a single no-copy host region in the supplied guest page order.
    /// Only distinct, host-aligned, dense 64 KiB RW pages qualify. Refusal or
    /// any VM failure returns `None` without publishing a partial mapping.
    ///
    /// # Safety
    /// Quiesce guest and other device access to these pages until all wrappers
    /// and commands have finished. Use only as GPU input, retain the wrapper
    /// through completion, and do not resize or remap the sources during use.
    pub unsafe fn stitch_dense_uma_pages(&mut self, pages: &[u64]) -> Option<SharedHostRegion> {
        let pinned = self.pin_dense_pages(pages)?;
        let ptr = std::ptr::NonNull::new(pinned.window.base() as *mut u8)?;
        // SAFETY: the window covers exactly the initialized pages validated
        // below. Its keeper owns every mapping; the caller excludes races.
        unsafe { SharedHostRegion::new(ptr, pages.len() * PAGE, pinned) }.ok()
    }

    fn pin_dense_pages(&mut self, pages: &[u64]) -> Option<PinnedWindow> {
        if !(2..=MAX_UMA_BUFFER_BYTES / PAGE).contains(&pages.len()) {
            return None;
        }
        let mut seen = std::collections::BTreeSet::new();
        let mut owners = Vec::with_capacity(pages.len());
        let mut sources = Vec::with_capacity(pages.len());
        for &address in pages {
            if !address.is_multiple_of(PAGE as u64) || !seen.insert(address) {
                return None;
            }
            address.checked_add(PAGE as u64)?;
            let (_, region) = self.first_ending_after(address)?;
            let permissions = &region.permissions;
            if region.guard || !permissions.read || !permissions.write || permissions.execute {
                return None;
            }
            let RegionData::Dense(dense) = &region.data else {
                return None;
            };
            let offset = usize::try_from(address.checked_sub(region.base)?).ok()?;
            let bytes = dense.bytes.read().ok()?;
            let page = bytes.get(offset..offset.checked_add(PAGE)?)?;
            let source = page.as_ptr() as usize;
            if !source.is_multiple_of(APPLE_VM_PAGE_SIZE) {
                return None;
            }
            sources.push(source);
            owners.push(Arc::clone(&dense.bytes));
        }
        // SAFETY: each source spans a whole initialized page inside a pinned
        // dense allocation. DenseRegion detaches before changing Vec capacity.
        let window = unsafe { vm::Window::map(&sources, PAGE, APPLE_VM_PAGE_SIZE) }?;
        Some(PinnedWindow {
            window,
            _owners: owners,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory::MemoryPermissions;

    #[test]
    fn separate_dense_pools_stay_pinned_after_guest_drop() {
        let mut memory = GuestMemory::new();
        let pages = [4 * PAGE as u64, 8 * PAGE as u64];
        for (index, address) in pages.into_iter().enumerate() {
            memory
                .map_region(
                    address,
                    PAGE + APPLE_VM_PAGE_SIZE,
                    MemoryPermissions::READ_WRITE,
                )
                .unwrap();
            // Place the synthetic guest page at the first aligned host byte
            // regardless of the allocator's alignment.
            let region = &mut memory.regions[index];
            let RegionData::Dense(dense) = &region.data else {
                panic!()
            };
            let padding = dense.as_ptr().align_offset(APPLE_VM_PAGE_SIZE);
            region.base -= padding as u64;
            dense.fill(padding..padding + PAGE, 10 + index as u8);
        }
        assert!(memory.pin_dense_pages(&[pages[0]; 2]).is_none());
        memory.regions[1].guard = true;
        assert!(memory.pin_dense_pages(&pages).is_none());
        memory.regions[1].guard = false;
        let pinned = memory.pin_dense_pages(&pages).unwrap();
        drop(memory);
        let ptr = pinned.window.base() as *const u8;
        // SAFETY: pinned owns both initialized pages, with no other accesses.
        unsafe {
            assert_eq!(ptr.add(PAGE - 1).read_volatile(), 10);
            assert_eq!(ptr.add(PAGE).read_volatile(), 11);
        }
    }

    #[test]
    fn refuses_invalid_page_lists_and_permissions() {
        let mut memory = GuestMemory::new();
        let a = PAGE as u64;
        let b = 3 * a;
        for pages in [
            &[][..],
            &[a],
            &[a, a],
            &[a + 1, b],
            &[u64::MAX - a + 1, b],
            &[a, b],
        ] {
            assert!(memory.pin_dense_pages(pages).is_none());
        }
        assert!(
            memory
                .pin_dense_pages(&vec![a; MAX_UMA_BUFFER_BYTES / PAGE + 1])
                .is_none()
        );
        for permissions in [
            MemoryPermissions::READ_ONLY,
            MemoryPermissions::NO_ACCESS,
            MemoryPermissions {
                execute: true,
                ..MemoryPermissions::READ_WRITE
            },
        ] {
            let mut memory = GuestMemory::new();
            memory.map_region(a, PAGE, permissions).unwrap();
            memory
                .map_region(b, PAGE, MemoryPermissions::READ_WRITE)
                .unwrap();
            assert!(memory.pin_dense_pages(&[a, b]).is_none());
        }
    }
}
