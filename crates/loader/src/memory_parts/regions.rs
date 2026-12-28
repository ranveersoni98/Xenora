impl GuestMemory {
    /// Map a new region into guest virtual memory.
    pub fn map_region(
        &mut self,
        base: u64,
        size: usize,
        permissions: MemoryPermissions,
    ) -> Result<(), MemoryError> {
        self.map_region_with_data(base, size, permissions, &[])
    }

    /// Map a new region and initialize it with initial data, bypassing runtime write permission checks.
    pub fn map_region_with_data(
        &mut self,
        base: u64,
        size: usize,
        permissions: MemoryPermissions,
        initial_data: &[u8],
    ) -> Result<(), MemoryError> {
        self.insert_region(
            base,
            size,
            permissions,
            initial_data,
            AllocationKind::ImageOrStatic,
        )
    }

    fn insert_region(
        &mut self,
        base: u64,
        size: usize,
        permissions: MemoryPermissions,
        initial_data: &[u8],
        allocation: AllocationKind,
    ) -> Result<(), MemoryError> {
        let size_u64 = size as u64;
        let end = base.checked_add(size_u64).ok_or(MemoryError::Overflow)?;
        // The table is base-sorted and no region's base lies strictly
        // inside another (see `first_ending_after`), so an overlap can
        // only come from the successor by base or from the equal-base
        // group ending at the insertion point. That group's ends need
        // not be sorted (an empty marker can grow over a same-base
        // mapping), so the whole group is checked; earlier distinct-base
        // groups end at or before its base, and later regions start at
        // or after the successor.
        let position = self.regions.partition_point(|region| region.base <= base);
        let mut group_start = position;
        if let Some(predecessor) = position.checked_sub(1) {
            let predecessor_base = self.regions[predecessor].base;
            while group_start > 0 && self.regions[group_start - 1].base == predecessor_base {
                group_start -= 1;
            }
        }
        let overlaps = self.regions[group_start..position]
            .iter()
            .chain(self.regions.get(position))
            .any(|region| base < region.base + region.data.len() as u64 && region.base < end);
        if overlaps {
            return Err(MemoryError::OverlappingRegion {
                base,
                size: size_u64,
            });
        }
        let empty_in_reservation = size_u64 == 0
            && self
                .module_reservations
                .iter()
                .copied()
                .chain(self.wave48_sparse.iter().copied())
                .chain(self.virtual_reservations.iter().map(|r| (r.base, r.end)))
                .any(|(reservation_base, reservation_end)| {
                    reservation_base <= base && base < reservation_end
                });
        if self.reservation_overlaps(base, end) || empty_in_reservation {
            return Err(MemoryError::OverlappingRegion {
                base,
                size: size_u64,
            });
        }

        let data = if allocation == AllocationKind::Wave49Committed {
            if !initial_data.is_empty() {
                return Err(MemoryError::AllocationFailed);
            }
            RegionData::Wave49 {
                len: size,
                pages: std::collections::BTreeMap::new(),
            }
        } else {
            let mut bytes = Vec::new();
            bytes
                .try_reserve_exact(size)
                .map_err(|_| MemoryError::AllocationFailed)?;
            bytes.resize(size, 0);
            let copy_len = size.min(initial_data.len());
            bytes[..copy_len].copy_from_slice(&initial_data[..copy_len]);
            RegionData::Dense(DenseRegion::new(bytes))
        };

        // The table is already sorted. Insert at the sorted position computed
        // above, after any equal-base markers, preserving the stable
        // ordering the sort provided.
        self.regions.insert(
            position,
            MappedRegion {
                base,
                data,
                permissions,
                guard: false,
                allocation,
                allocation_base: base,
                allocation_protect: 0,
            },
        );
        Ok(())
    }

    /// The first committed region intersecting `[base, end)`. An empty region
    /// inside the span counts because it can later be grown in place.
    pub(crate) fn first_region_overlap(&self, base: u64, end: u64) -> Option<(u64, u64)> {
        self.regions
            .iter()
            .map(|region| (region.base, region.base + region.data.len() as u64))
            .find(|&(region_base, region_end)| {
                (base < region_end && region_base < end)
                    || (region_base == region_end && base <= region_base && region_base < end)
            })
    }

    /// Debug/diagnostic summaries of committed regions intersecting a span.
    pub(crate) fn overlapping_region_summaries(
        &self,
        base: u64,
        end: u64,
    ) -> Vec<(u64, u64, String)> {
        self.regions
            .iter()
            .filter(|region| {
                let region_end = region.base + region.data.len() as u64;
                base < region_end && region.base < end
            })
            .map(|region| {
                (
                    region.base,
                    region.base + region.data.len() as u64,
                    format!("{:?}", region.allocation),
                )
            })
            .collect()
    }

    fn reservation_overlaps(&self, base: u64, end: u64) -> bool {
        self.module_reservations
            .iter()
            .copied()
            .chain(self.wave48_sparse.iter().copied())
            .chain(self.virtual_reservations.iter().map(|r| (r.base, r.end)))
            .any(|(reservation_base, reservation_end)| {
                base < reservation_end && reservation_base < end
            })
    }

    /// Exact image base and admitted span for resource lookup. Null selects the main image.
    pub(crate) fn phoenix_xxxvi_resource_image_span(&self, handle: u64) -> Option<(u64, u64)> {
        if let Some(image) = self.main_image {
            if handle == 0 || handle == image.base {
                return Some((image.base, u64::from(image.size)));
            }
        }
        if handle == 0 {
            return None;
        }
        self.module_reservations.iter().find_map(|&(base, end)| {
            if base == handle {
                end.checked_sub(base).map(|size| (base, size))
            } else {
                None
            }
        })
    }

    /// Retain a complete explicit-module image span without committing its
    /// holes. Module batch mapping calls this only after the image's own
    /// headers and sections have been inserted, so those committed regions are
    /// deliberately allowed to lie inside the retained span.
    pub(crate) fn reserve_module_image_span(
        &mut self,
        base: u64,
        end: u64,
    ) -> Result<(), MemoryError> {
        if end <= base {
            return Err(MemoryError::Overflow);
        }
        if self.reservation_overlaps(base, end) {
            return Err(MemoryError::OverlappingRegion {
                base,
                size: end - base,
            });
        }
        self.module_reservations.push((base, end));
        self.module_reservations.sort_unstable();
        Ok(())
    }

    /// Release one retained explicit-module image span: every committed
    /// region inside `[base, end)` goes away together with the reservation
    /// itself, so the holes become allocatable again. The image's function
    /// table goes with it — unwind metadata must never outlive the memory it
    /// describes. Exception frames are keyed by thread and stack, not by
    /// image, so nothing here rekeys them. Reservations refuse overlaps at creation
    /// and allocations avoid retained holes, so no unrelated region can lie
    /// inside the span. True when the reservation existed.
    pub(crate) fn release_module_image(&mut self, base: u64) -> bool {
        let Some(index) = self
            .module_reservations
            .iter()
            .position(|&(reservation_base, _)| reservation_base == base)
        else {
            return false;
        };
        let (base, end) = self.module_reservations.remove(index);
        // Runtime static TLS storage belongs jointly to the module and the
        // thread. Module unload clears each of its still-live slots before
        // releasing the corresponding independently owned storage.
        let released: Vec<_> = self
            .runtime_tls_slots
            .extract_if(.., |slot| slot.owner == base)
            .collect();
        for slot in released {
            self.release_runtime_tls_slot(slot);
        }
        self.regions
            .retain(|region| !(base <= region.base && region.base < end));
        self.phoenix_physical_compact_stores();
        self.function_tables
            .retain(|table| table.image_base() != base);
        true
    }

    /// Configure a synthetic, guest-only GPU VA aperture. No host pointer,
    /// Metal resource, physical page or CPU/GPU alias is created here.
    pub(crate) fn wave107_sparse_bounds_preflight(&self, count: u32) -> Result<(u64, u64), u32> {
        if !matches!(count, 3 | 4) {
            return Err(0x80004001);
        }
        if self.wave48_gpu_count.is_some_and(|old| old != count) {
            return Err(0x800700aa);
        }
        // A software address domain, not an Xbox or Metal GPU address.
        Ok((0x10_0000_0000, 0x20_0000_0000 - 1))
    }

    pub(crate) fn wave48_configure_gpu_va(&mut self, count: u32) -> Result<(u64, u64), u32> {
        let bounds = self.wave107_sparse_bounds_preflight(count)?;
        self.wave48_gpu_count = Some(count);
        Ok(bounds)
    }

    /// Reserve a half-open span without committing any backing bytes.
    /// Uses the same collision authority as module and heap placement.
    pub(crate) fn wave48_reserve_gpu_va(
        &mut self,
        requested: u64,
        size: u64,
    ) -> Result<u64, MemoryError> {
        const LOW: u64 = 0x10_0000_0000;
        const END: u64 = 0x20_0000_0000;
        const ALIGN: u64 = 0x1_0000;
        let max = match self.wave48_gpu_count {
            Some(3) => 16u64 << 30,
            Some(4) => 24u64 << 30,
            _ => return Err(MemoryError::AllocationFailed),
        };
        if size == 0 || !size.is_multiple_of(ALIGN) || size > max || self.wave48_sparse.len() >= 4096
        {
            return Err(MemoryError::AllocationFailed);
        }
        let intervals = self.occupied_intervals();
        let base = if requested != 0 {
            if !requested.is_multiple_of(ALIGN) || requested < LOW {
                return Err(MemoryError::AllocationFailed);
            }
            requested
        } else {
            let mut candidate = LOW;
            for (lo, hi) in intervals.iter().copied() {
                let stop = candidate.checked_add(size).ok_or(MemoryError::Overflow)?;
                if stop <= lo {
                    break;
                }
                if candidate < hi {
                    candidate = hi
                        .checked_next_multiple_of(ALIGN)
                        .ok_or(MemoryError::Overflow)?;
                }
            }
            candidate
        };
        let end = base.checked_add(size).ok_or(MemoryError::Overflow)?;
        if base < LOW
            || end > END
            || self.first_region_overlap(base, end).is_some()
            || self.reservation_overlaps(base, end)
        {
            return Err(MemoryError::OverlappingRegion { base, size });
        }
        self.wave48_sparse.push((base, end));
        self.wave48_sparse.sort_unstable();
        Ok(base)
    }

    /// Descriptor metadata only. No access rights or backing are implied.
    pub(crate) fn uncommitted_gpu_span(&self, address: u64, size: u64) -> bool {
        let Some(end) = address.checked_add(size) else { return false };
        size != 0
            && self.wave48_sparse.iter().any(|&(lo, hi)| lo <= address && end <= hi)
            && self.query_memory(address).is_some_and(|info| {
                info.state == 0x2000 && end <= info.base + info.region_size
            })
    }

    // These ranges remain in wave48_sparse until a physical mapping is
    // actually installed. None = placeholder, Some = replacement protection.
    pub(crate) fn cxxvi_reserve_placeholder(&mut self, size: u64) -> Result<u64, MemoryError> {
        let base = self.wave48_reserve_gpu_va(0, size)?;
        self.cxxvi_placeholders.insert(base, (base + size, None));
        Ok(base)
    }

    pub(crate) fn cxxvi_split_placeholder(
        &mut self,
        base: u64,
        size: u64,
    ) -> Result<(), VirtualError> {
        const ALIGN: u64 = 65536;
        if size == 0 || base % ALIGN != 0 || size % ALIGN != 0 {
            return Err(VirtualError::InvalidParameter);
        }
        let end = base
            .checked_add(size)
            .ok_or(VirtualError::InvalidParameter)?;
        let (&lo, &(hi, protection)) = self
            .cxxvi_placeholders
            .range(..=base)
            .next_back()
            .ok_or(VirtualError::InvalidAddress)?;
        if protection.is_some() || end > hi || (base == lo && end == hi) {
            return Err(VirtualError::InvalidAddress);
        }
        let index = self
            .wave48_sparse
            .iter()
            .position(|&r| r == (lo, hi))
            .ok_or(VirtualError::InvalidAddress)?;
        let mut parts = Vec::with_capacity(3);
        if lo < base {
            parts.push((lo, base));
        }
        parts.push((base, end));
        if end < hi {
            parts.push((end, hi));
        }
        if self.wave48_sparse.len() + parts.len() - 1 > 32 {
            return Err(VirtualError::OutOfMemory);
        }
        self.wave48_sparse
            .try_reserve(parts.len() - 1)
            .map_err(|_| VirtualError::OutOfMemory)?;
        self.wave48_sparse.remove(index);
        self.cxxvi_placeholders.remove(&lo);
        for (start, stop) in parts {
            self.wave48_sparse.push((start, stop));
            self.cxxvi_placeholders.insert(start, (stop, None));
        }
        self.wave48_sparse.sort_unstable();
        Ok(())
    }

    pub(crate) fn cxxvi_replace_placeholder(
        &mut self,
        base: u64,
        size: u64,
        protection: u32,
    ) -> Result<u64, VirtualError> {
        if size == 0
            || base % 65536 != 0
            || size % 65536 != 0
            || !matches!(protection, 0x1004 | 0x1404 | 0x8404 | 0x2404 | 0x2004)
        {
            return Err(VirtualError::InvalidParameter);
        }
        let end = base
            .checked_add(size)
            .ok_or(VirtualError::InvalidParameter)?;
        if self.cxxvi_placeholders.get(&base) != Some(&(end, None))
            || !self.wave48_sparse.contains(&(base, end))
        {
            return Err(VirtualError::InvalidAddress);
        }
        self.cxxvi_placeholders
            .insert(base, (end, Some(protection)));
        Ok(base)
    }

    /// Permissions for one physical-page view, decoded from that view's
    /// own placeholder protection. The high bits of the admitted shapes
    /// (`0x1004`/`0x1404`/`0x8404`/`0x2404`/`0x2004`) are Xbox physical
    /// attributes; the low byte is the PAGE_* base, `0x04` (read/write)
    /// for every shape admitted today. Decoding per view (rather than
    /// copying a sibling window's region permissions) keeps a read-only
    /// second window read-only if a future shape admits one, while the
    /// aliased bytes stay shared either way.
    fn phoenix_physical_permissions(protect: u32) -> MemoryPermissions {
        match protect & 0xff {
            0x01 => MemoryPermissions::NO_ACCESS,
            0x02 => MemoryPermissions::READ_ONLY,
            _ => MemoryPermissions::READ_WRITE,
        }
    }

    // Called only after ownership, VA and size validation. Reuse the same
    // backing for every view of a token; group fresh tokens in one store.
    fn phoenix_physical_views(&mut self, tokens: &[u64]) -> Vec<PhoenixPhysicalSlice> {
        let mut new_store = SparsePageStorage::default();
        new_store.set_len(tokens.len() as u64 * PHOENIX_PHYSICAL_PAGE as u64);
        let store = Arc::new(Mutex::new(new_store));
        let mut next = 0u64;
        let mut views = Vec::with_capacity(tokens.len());
        for &token in tokens {
            let view = self
                .phoenix_physical_bindings
                .entry(token)
                .or_insert_with(|| {
                    let offset = next;
                    next += PHOENIX_PHYSICAL_PAGE as u64;
                    PhoenixPhysicalSlice {
                        store: Arc::clone(&store),
                        offset,
                    }
                });
            views.push(view.clone());
        }
        if next != 0 {
            store.lock().expect("physical backing").set_len(next);
            self.phoenix_physical_stores.push(store);
        }
        views
    }

    /// Conservative reclaim of canonical physical bindings and stores.
    ///
    /// A binding is dropped only when its token is gone on every authority:
    /// not in `cxxvii_mapped_tokens`, no longer allocated as a CXIV page
    /// (i.e. `cxiv_free_pages` actually freed it), and its slice is not
    /// reachable from any live region view. `cxiv_free_pages` skips tokens
    /// that are still mapped, and both map paths require a mapped token's
    /// canonical binding to alias a second window onto the identical
    /// backing (dropping it would split the views), so a live mapping keeps
    /// its binding. Stores are then retained only while a surviving binding
    /// or a live region view references them, tracked by `(store ptr,
    /// offset)` identity within this address space rather than
    /// `Arc::strong_count`, which other holders (cloned/rolled-back copies)
    /// could skew either way.
    ///
    /// A scatter unmap erases the unmapped page's token from
    /// `cxxvii_mapped_tokens` once no remaining `cxxvii_mapped_ranges`
    /// entry still lists it. The canonical binding survives that unmap,
    /// but only until the CXIV page itself is freed: `cxiv_free_pages` no
    /// longer skips the token, and the next compaction drops the binding
    /// and its store. This runs at the contiguous/scatter commit points,
    /// after module-image teardown and after a scatter unmap --
    /// deliberately not inside `phoenix_physical_views`, which scatter
    /// calls once per run.
    fn phoenix_physical_compact_stores(&mut self) {
        let mut region_slices: std::collections::BTreeSet<(usize, u64)> =
            std::collections::BTreeSet::new();
        for region in &self.regions {
            if let RegionData::PhoenixPhysical { views } = &region.data {
                for view in views {
                    region_slices.insert((Arc::as_ptr(&view.store) as usize, view.offset));
                }
            }
        }
        let dead: Vec<u64> = self
            .phoenix_physical_bindings
            .iter()
            .filter(|(token, slice)| {
                !self.cxxvii_mapped_tokens.contains(token)
                    && !self.cxiv_physical_pages.contains_key(token)
                    && !region_slices.contains(&(Arc::as_ptr(&slice.store) as usize, slice.offset))
            })
            .map(|(&token, _)| token)
            .collect();
        for token in dead {
            self.phoenix_physical_bindings.remove(&token);
        }
        let mut live_stores: std::collections::BTreeSet<usize> =
            region_slices.iter().map(|&(store, _)| store).collect();
        for slice in self.phoenix_physical_bindings.values() {
            live_stores.insert(Arc::as_ptr(&slice.store) as usize);
        }
        self.phoenix_physical_stores
            .retain(|store| live_stores.contains(&(Arc::as_ptr(store) as usize)));
    }

    /// Map a page inside a demand-backed allocation, or one complete
    /// attributed reservation using logical 64 KiB page
    /// tokens. Prior CXIV pages have no accessible backing until mapped.
    /// The destination reservation is installed exactly once, but its
    /// tokens need not be fresh: the guest streaming pager maps the same
    /// pool pages under two windows (a CPU window by scatter and a GPU
    /// window by this contiguous call, or the reverse), so a token that
    /// already has a canonical `phoenix_physical_bindings` slice is
    /// aliased into this view over that identical host backing, with this
    /// view's own placeholder protection. A mapped token without a
    /// canonical binding is rejected rather than given distinct backing
    /// that would read back as a different page. Unmapping, transfer and
    /// host GPU coherency are not modeled.
    pub(crate) fn cxxvii_map_physical_pages(
        &mut self,
        base: u64,
        count: u64,
        array: u64,
    ) -> Result<u64, u32> {
        const PAGE: u64 = 65536;
        if base == 0
            || base % PAGE != 0
            || count == 0
            || count > 262144
            || array == 0
            || array % 8 != 0
        {
            return Err(87);
        }
        let size = count.checked_mul(PAGE).ok_or(87u32)?;
        let end = base.checked_add(size).ok_or(87u32)?;
        let (protect, index) = if let Some(&(stop, Some(protect))) =
            self.cxxvi_placeholders.get(&base)
        {
            if stop != end || !matches!(protect, 0x1004 | 0x1404 | 0x8404 | 0x2404 | 0x2004) {
                return Err(487);
            }
            let index = self.wave48_sparse.iter()
                .position(|&range| range == (base, end))
                .ok_or(487u32)?;
            (protect, Some(index))
        } else if let Some(i) = self.wave48_sparse.iter().position(|&(lo, hi)| {
            count == 1 && lo <= base && end <= hi && !self.cxxvi_placeholders.contains_key(&lo)
        }) {
            let (lo, hi) = self.wave48_sparse[i];
            eprintln!("[phoenix-cxxvii] pager base={base:#x} reservation={lo:#x}..{hi:#x}");
            self.wave48_sparse.try_reserve(1).map_err(|_| 8u32)?;
            (4, Some(i))
        } else if count == 1 && self.wave48_gpu_count.is_some()
            && base >= 0x10_0000_0000 && end <= 0x20_0000_0000
            && !self.reservation_overlaps(base, end)
            && !self.cxxvi_placeholders.contains_key(&base)
        {
            if self.first_region_overlap(base, end).is_some() {
                return self.map_committed_page(base, end, array);
            }
            // A pager window can occupy free VA in an allocation alignment gap.
            // No reservation needs consuming or restoring on failure.
            (4, None)
        } else {
            return Err(487);
        };
        let bytes = usize::try_from(count.checked_mul(8).ok_or(87u32)?).map_err(|_| 87u32)?;
        self.validate_access(array, bytes, "read")
            .map_err(|_| 998u32)?;
        let mut tokens = std::collections::BTreeSet::new();
        let mut ordered = Vec::new();
        ordered
            .try_reserve_exact(count as usize)
            .map_err(|_| 8u32)?;
        for i in 0..count {
            let token = self
                .read_u64(array.checked_add(i * 8).ok_or(87u32)?)
                .map_err(|_| 998u32)?;
            let Some(page) = self.cxiv_physical_pages.get(&token) else {
                return Err(87);
            };
            if !tokens.insert(token) {
                return Err(87);
            }
            if self.cxxvii_mapped_tokens.contains(&token) {
                // A second window over an already-mapped page: alias the
                // canonical slice `phoenix_physical_views` reuses below.
                // Without one there is nothing honest to alias, and
                // inventing fresh backing would split the views.
                if !self.phoenix_physical_bindings.contains_key(&token) {
                    return Err(50);
                }
            } else if page.len() != PAGE || page.allocated_bytes() != 0 {
                // Fresh tokens only: no nonzero CXIV backing can be
                // silently discarded. An aliased token's live bytes are
                // in its canonical phoenix store, not this descriptor.
                return Err(50);
            }
            ordered.push(token);
        }
        // Charge the shared logical pool once per fresh unique token,
        // mirroring `wave50_xmem_usage`: an alias window over already
        // bound tokens adds no logical bytes. The Wave49 region-count
        // cap inside `wave101_check_sparse_commit` must not refuse the
        // streaming pager's later windows. Refusal stays Err(8) and
        // precedes any state change (placeholder survives for retry).
        let fresh = tokens
            .iter()
            .filter(|token| !self.phoenix_physical_bindings.contains_key(*token))
            .count() as u64;
        let fresh_bytes = fresh.checked_mul(PAGE).ok_or(8u32)?;
        let (logical_used, _) = self.wave50_xmem_usage();
        let logical_cap = self.wave50_budget().logical;
        if fresh_bytes > logical_cap.saturating_sub(logical_used) {
            return Err(8);
        }
        let len = usize::try_from(size).map_err(|_| 8u32)?;
        let removed = index.map(|i| (i, self.wave48_sparse.remove(i)));
        if self
            .insert_region(
                base,
                len,
                Self::phoenix_physical_permissions(protect),
                &[],
                AllocationKind::Wave49Committed,
            )
            .is_err()
        {
            if let Some((i, range)) = removed {
                self.wave48_sparse.insert(i, range);
            }
            return Err(8);
        }
        if let Some((i, (lo, hi))) = removed {
            if end < hi {
                self.wave48_sparse.insert(i, (end, hi));
            }
            if lo < base {
                self.wave48_sparse.insert(i, (lo, base));
            }
        }
        self.phoenix_physical_compact_stores();
        let views = self.phoenix_physical_views(&ordered);
        let region = self
            .regions
            .iter_mut()
            .find(|r| r.base == base && r.allocation == AllocationKind::Wave49Committed)
            .expect("physical region just inserted");
        region.data = RegionData::PhoenixPhysical { views };
        self.cxxvi_placeholders.remove(&base);
        self.cxxvii_mapped_ranges
            .insert(base, (end, protect, ordered));
        self.cxxvii_mapped_tokens.extend(tokens);
        Ok(base)
    }

    /// Replace only the requested software page. Its existing logical charge
    /// covers a fresh token; an alias already has a charge in the pool.
    fn map_committed_page(&mut self, base: u64, end: u64, array: u64) -> Result<u64, u32> {
        let index = self.regions.iter().position(|r| {
            r.allocation == AllocationKind::Wave49Committed
                && matches!(r.data, RegionData::Wave49 { .. })
                && !r.guard && r.permissions == MemoryPermissions::READ_WRITE
                && r.base <= base && end <= r.base + r.data.len() as u64
        }).ok_or(487u32)?;
        let token = self.read_u64(array).map_err(|_| 998u32)?;
        let page = self.cxiv_physical_pages.get(&token).ok_or(87u32)?;
        if page.len() != end - base || page.allocated_bytes() != 0
            || (self.cxxvii_mapped_tokens.contains(&token)
                && !self.phoenix_physical_bindings.contains_key(&token))
        {
            return Err(50);
        }
        self.regions.try_reserve(2).map_err(|_| 8u32)?;
        let views = self.phoenix_physical_views(&[token]);
        let original = self.regions.remove(index);
        let RegionData::Wave49 { len, mut pages } = original.data else {
            unreachable!("validated sparse allocation")
        };
        let left = (base - original.base) as usize;
        let right = (end - original.base) as usize;
        let split = right / W49_PAGE;
        let tail = pages.split_off(&split);
        pages.split_off(&(left / W49_PAGE));
        let piece = |base, data| MappedRegion {
            base, data, permissions: original.permissions, guard: false,
            allocation: original.allocation, allocation_base: original.allocation_base,
            allocation_protect: original.allocation_protect,
        };
        if right < len {
            self.regions.insert(index, piece(end, RegionData::Wave49 {
                len: len - right,
                pages: tail.into_iter().map(|(i, bytes)| (i - split, bytes)).collect(),
            }));
        }
        self.regions.insert(index, piece(base, RegionData::PhoenixPhysical { views }));
        if left != 0 {
            self.regions.insert(index, piece(original.base, RegionData::Wave49 { len: left, pages }));
        }
        self.cxxvii_mapped_ranges.insert(base, (end, 4, vec![token]));
        self.cxxvii_mapped_tokens.insert(token);
        Ok(base)
    }

    /// Experimental scatter mapping.
    /// Validate the entire batch before publishing any mappings.
    /// Shared aliases into reserved holes are supported: a token already
    /// mapped contiguously (or by an earlier scatter) resolves to its
    /// canonical binding, matching the contiguous path's second-window
    /// aliasing. Token-0 entries unmap their page (the pager's unmap
    /// shape): the PhoenixPhysical page is torn down and its span
    /// returns to the reservation holes, split-aware for multi-page
    /// regions; unmapping an already-free hole page is a no-op success.
    /// Canonical bindings are retained across the unmap, so a later remap
    /// of the same token restores its bytes while its CXIV page is still
    /// allocated. Unmapping erases a token from the mapped set once no
    /// window still lists it, so freeing that page afterwards lets
    /// compaction reclaim the binding. Live destination replacement (map
    /// onto a still-mapped span) remains unsupported.
    pub(crate) fn phoenix_scatter_map(
        &mut self,
        addresses: u64,
        count: u64,
        pages: u64,
    ) -> Result<(), u32> {
        const PAGE: u64 = 65536;
        const MAX_BATCH: u64 = 65536;
        const MAX_RUNS: usize = 8192;

        if addresses == 0 || addresses % 8 != 0 {
            return Err(87);
        }
        if count == 0 {
            return Ok(());
        }
        if count > MAX_BATCH || pages == 0 || pages % 8 != 0 {
            return Err(87);
        }
        if self.wave48_gpu_count.is_none() {
            return Err(487);
        }

        let bytes = usize::try_from(count * 8).map_err(|_| 87u32)?;

        self.validate_access(addresses, bytes, "read")
            .map_err(|_| 998u32)?;
        self.validate_access(pages, bytes, "read")
            .map_err(|_| 998u32)?;

        let mut requested = Vec::new();
        requested
            .try_reserve_exact(count as usize)
            .map_err(|_| 8u32)?;

        let mut tokens = std::collections::BTreeSet::new();
        let mut unmaps: Vec<u64> = Vec::new();
        let mut validated_unmap = 0..0;

        for i in 0..count {
            let addr = self.read_u64(addresses + i * 8).map_err(|_| 998u32)?;
            let token = self.read_u64(pages + i * 8).map_err(|_| 998u32)?;

            if addr == 0 || addr % PAGE != 0 || addr.checked_add(PAGE).is_none() {
                eprintln!("[XMEM-SCATTER-REJECT] index={i} invalid address={addr:#x}");
                return Err(87);
            }

            if token == 0 {
                // Unmap entry: the page must be a live PhoenixPhysical
                // mapping or an already-free reservation hole (no-op).
                // The table is unchanged throughout preflight. Consecutive
                // pages in a large window need just one containment search.
                if addr < validated_unmap.start || addr + PAGE > validated_unmap.end {
                    let window = self
                        .wave48_sparse
                        .iter()
                        .copied()
                        .find(|&(lo, hi)| addr >= lo && addr + PAGE <= hi)
                        .or_else(|| {
                            self.regions.iter().find_map(|r| {
                                if !matches!(r.data, RegionData::PhoenixPhysical { .. })
                                    || addr < r.base
                                {
                                    return None;
                                }
                                let end = r.base + r.data.len() as u64;
                                (addr + PAGE <= end).then_some((r.base, end))
                            })
                        });
                    let Some((lo, hi)) = window else {
                        eprintln!(
                            "[XMEM-SCATTER-REJECT] index={i} unmap outside mapping address={addr:#x}"
                        );
                        return Err(487);
                    };
                    validated_unmap = lo..hi;
                }
                unmaps.push(addr);
                continue;
            }

            let Some(backing) = self.cxiv_physical_pages.get(&token) else {
                eprintln!("[XMEM-SCATTER-REJECT] index={i} unknown token={token:#x}");
                return Err(87);
            };

            if backing.len() != PAGE || backing.allocated_bytes() != 0 {
                eprintln!("[XMEM-SCATTER-REJECT] index={i} token={token:#x} unexpected backing");
                return Err(50);
            }
            if self.cxxvii_mapped_tokens.contains(&token)
                && !self.phoenix_physical_bindings.contains_key(&token)
            {
                eprintln!(
                    "[XMEM-SCATTER-REJECT] index={i} token={token:#x} missing canonical backing"
                );
                return Err(50);
            }
            // Duplicate tokens are valid aliases at distinct virtual addresses.
            tokens.insert(token);

            requested.push((addr, token));
        }

        requested.sort_unstable_by_key(|p| p.0);

        struct Run {
            base: u64,
            end: u64,
            reservation: (u64, u64),
            protect: u32,
            tokens: Vec<u64>,
        }

        let mut runs: Vec<Run> = Vec::new();

        for (addr, token) in requested {
            let index = self.wave48_sparse.partition_point(|&(lo, _)| lo <= addr);

            let Some(&(lo, hi)) = index.checked_sub(1).and_then(|i| self.wave48_sparse.get(i))
            else {
                eprintln!("[XMEM-SCATTER-REJECT] unreserved address={addr:#x}");
                return Err(487);
            };

            if addr < lo || addr + PAGE > hi {
                eprintln!("[XMEM-SCATTER-REJECT] outside reservation address={addr:#x}");
                return Err(487);
            }

            let protect = self
                .cxxvi_placeholders
                .get(&lo)
                .and_then(|&(end, prot)| if end == hi { prot } else { None })
                .unwrap_or(4);

            if let Some(last) = runs.last_mut() {
                if addr < last.end {
                    return Err(87);
                }
                if addr == last.end && last.reservation == (lo, hi) {
                    last.end += PAGE;
                    last.tokens.push(token);
                    continue;
                }
            }

            runs.push(Run {
                base: addr,
                end: addr + PAGE,
                reservation: (lo, hi),
                protect,
                tokens: vec![token],
            });
        }

        if runs.len() > MAX_RUNS.saturating_sub(self.scatter_regions.len()) {
            return Err(8);
        }

        // Charge once per fresh unique token, mirroring
        // `wave50_xmem_usage`: duplicate tokens in the batch and tokens
        // already bound by an earlier window add no logical bytes, so
        // an alias remap must not be refused as if it were fresh pool.
        let fresh = tokens
            .iter()
            .filter(|token| !self.phoenix_physical_bindings.contains_key(*token))
            .count() as u64;
        let fresh_bytes = fresh.checked_mul(PAGE).ok_or(8u32)?;
        let (logical, _) = self.wave50_xmem_usage();
        let cap = self.wave50_budget().logical;

        if fresh_bytes > cap.saturating_sub(logical) {
            eprintln!("[XMEM-SCATTER-REJECT] logical memory budget");
            return Err(8);
        }

        for run in &runs {
            if self.first_region_overlap(run.base, run.end).is_some() {
                return Err(487);
            }
        }

        // Apply unmaps before hole planning so freed spans rejoin the
        // reservation holes the planning below consumes.
        // Unmaps only remove views. Keep their original order for placeholder
        // merging, then settle aliases and reclaim once before any fallible
        // hole planning. A failed mixed batch still commits its unmaps.
        let mut removed = std::collections::BTreeSet::new();
        let mut changed = false;
        let mut pending = unmaps.as_slice();
        while !pending.is_empty() {
            let consumed = self.phoenix_scatter_unmap_run(pending, &mut removed);
            changed |= consumed != 0;
            pending = &pending[consumed.max(1)..];
        }
        if changed {
            self.regions.sort_by_key(|r| r.base);
            for (_, _, live) in self.cxxvii_mapped_ranges.values() {
                if removed.is_empty() {
                    break;
                }
                for token in live {
                    removed.remove(token);
                }
            }
            for token in removed {
                self.cxxvii_mapped_tokens.remove(&token);
            }
            self.phoenix_physical_compact_stores();
        }

        // Plan remaining reservation holes independently of live state.
        let mut holes = Vec::new();
        let mut placeholders = self.cxxvi_placeholders.clone();

        for &(lo, hi) in &self.wave48_sparse {
            let mut cursor = lo;
            let mut affected = false;

            let old = placeholders.get(&lo).copied();

            for run in runs.iter().filter(|r| r.reservation == (lo, hi)) {
                affected = true;

                if cursor < run.base {
                    holes.push((cursor, run.base));
                }

                cursor = run.end;
            }

            if cursor < hi {
                holes.push((cursor, hi));
            }

            if affected {
                placeholders.remove(&lo);

                if let Some((_, protection)) = old {
                    for &(start, stop) in holes
                        .iter()
                        .filter(|&&(start, stop)| start >= lo && stop <= hi)
                    {
                        placeholders.insert(start, (stop, protection));
                    }
                }
            }
        }

        if holes.len() > MAX_RUNS {
            return Err(8);
        }

        self.regions.try_reserve(runs.len()).map_err(|_| 8u32)?;

        let run_count = runs.len();

        // Commit only after all validation has passed.
        self.wave48_sparse = holes;
        self.cxxvi_placeholders = placeholders;
        if !changed {
            self.phoenix_physical_compact_stores();
        }

        for run in runs {
            let views = self.phoenix_physical_views(&run.tokens);
            self.regions.push(MappedRegion {
                base: run.base,
                data: RegionData::PhoenixPhysical { views },
                permissions: Self::phoenix_physical_permissions(run.protect),
                guard: false,
                allocation: AllocationKind::Wave49Committed,
                allocation_base: run.base,
                allocation_protect: run.protect,
            });

            self.scatter_regions.insert(run.base);

            self.cxxvii_mapped_ranges
                .insert(run.base, (run.end, run.protect, run.tokens));
        }

        if run_count != 0 {
            self.regions.sort_by_key(|r| r.base);
        }
        self.cxxvii_mapped_tokens.extend(tokens);

        eprintln!(
            "[XMEM-SCATTER] mapped pages={} runs={run_count} unmapped={} bytes={}",
            count - unmaps.len() as u64,
            unmaps.len(),
            (count - unmaps.len() as u64) * PAGE
        );

        Ok(())
    }

    /// Tear down an ascending run within one physical mapping. Split its
    /// region and mapped-range record once, drop the run's
    /// mapping, and return the freed span to the reservation holes
    /// (merged with neighbours) plus placeholders. Already-free hole
    /// pages are a no-op. The caller restores region order and checks the
    /// removed tokens against surviving aliases after the last page.
    fn phoenix_scatter_unmap_run(
        &mut self,
        pending: &[u64],
        removed: &mut std::collections::BTreeSet<u64>,
    ) -> usize {
        const PAGE: u64 = 65536;
        let addr = pending[0];
        let Some(idx) = self.regions.iter().position(|r| {
            matches!(r.data, RegionData::PhoenixPhysical { .. })
                && addr >= r.base
                && addr + PAGE <= r.base + r.data.len() as u64
        }) else {
            return 0;
        };
        let region = self.regions.remove(idx);
        let RegionData::PhoenixPhysical { views } = region.data else {
            unreachable!("selected a physical mapping");
        };
        let base = region.base;
        let end = base + views.len() as u64 * PAGE;
        let k = ((addr - base) / PAGE) as usize;
        let mut count = 1;
        while k + count < views.len() && pending.get(count) == Some(&(addr + count as u64 * PAGE)) {
            count += 1;
        }
        let right = k + count;
        let protect = region.allocation_protect;
        self.scatter_regions.remove(&base);
        let range = self.cxxvii_mapped_ranges.remove(&base);
        if k > 0 {
            self.regions.push(MappedRegion {
                base,
                data: RegionData::PhoenixPhysical {
                    views: views[..k].to_vec(),
                },
                permissions: region.permissions,
                guard: false,
                allocation: region.allocation,
                allocation_base: region.allocation_base,
                allocation_protect: protect,
            });
            self.scatter_regions.insert(base);
            if let Some((rend, rprot, rtokens)) = &range {
                if *rend == end && rtokens.len() > k {
                    self.cxxvii_mapped_ranges
                        .insert(base, (addr, *rprot, rtokens[..k].to_vec()));
                }
            }
        }
        if right < views.len() {
            let rbase = addr + count as u64 * PAGE;
            self.regions.push(MappedRegion {
                base: rbase,
                data: RegionData::PhoenixPhysical {
                    views: views[right..].to_vec(),
                },
                permissions: region.permissions,
                guard: false,
                allocation: region.allocation,
                allocation_base: region.allocation_base,
                allocation_protect: protect,
            });
            self.scatter_regions.insert(rbase);
            if let Some((rend, rprot, rtokens)) = &range {
                if *rend == end && rtokens.len() > right {
                    self.cxxvii_mapped_ranges
                        .insert(rbase, (end, *rprot, rtokens[right..].to_vec()));
                }
            }
        }
        if let Some((_, _, tokens)) = range {
            removed.extend(tokens.into_iter().skip(k).take(count));
        }
        // Preserve page order even when an adjacent hole has a different
        // protection: the first merge determines the surviving placeholder.
        for &page in &pending[..count] {
            self.phoenix_scatter_restore_hole(page, protect);
        }
        count
    }

    fn phoenix_scatter_restore_hole(&mut self, addr: u64, protect: u32) {
        const PAGE: u64 = 65536;
        // Freed span rejoins the reservation holes, merged with any
        // directly adjacent holes; placeholders follow the merge.
        let mut start = addr;
        let mut stop = addr + PAGE;
        let pos = self.wave48_sparse.partition_point(|&(lo, _)| lo <= start);
        let merge_prev = pos > 0 && self.wave48_sparse[pos - 1].1 == start;
        if merge_prev {
            start = self.wave48_sparse[pos - 1].0;
        }
        let merge_next = pos < self.wave48_sparse.len() && self.wave48_sparse[pos].0 == stop;
        if merge_next {
            stop = self.wave48_sparse[pos].1;
        }
        let remove_from = if merge_prev { pos - 1 } else { pos };
        let remove_to = if merge_next { pos + 1 } else { pos };
        self.wave48_sparse
            .splice(remove_from..remove_to, [(start, stop)]);
        if merge_prev {
            if let Some((ph_end, _)) = self.cxxvi_placeholders.get_mut(&start) {
                *ph_end = stop;
            } else {
                self.cxxvi_placeholders.insert(start, (stop, Some(protect)));
            }
            if merge_next {
                self.cxxvi_placeholders.remove(&(addr + PAGE));
            }
        } else {
            let prot = self
                .cxxvi_placeholders
                .get(&(addr + PAGE))
                .map(|&(_, p)| p)
                .unwrap_or(Some(protect));
            if merge_next {
                self.cxxvi_placeholders.remove(&(addr + PAGE));
            }
            self.cxxvi_placeholders.insert(start, (stop, prot));
        }
    }

    /// Verify an entire span belongs to contiguous, live CXXVII mappings.
    /// Ordinary heap allocations and holes cannot serve as placed backing.
    pub(crate) fn cxxviii_is_physical_span(&self, base: u64, size: u64) -> bool {
        if size == 0 {
            return false;
        }
        let Some(end) = base.checked_add(size) else {
            return false;
        };
        let Ok(len) = usize::try_from(size) else {
            return false;
        };
        let mut cursor = base;
        while cursor < end {
            let Some((&lo, &(hi, _, _))) = self.cxxvii_mapped_ranges.range(..=cursor).next_back()
            else {
                return false;
            };
            if lo > cursor || hi <= cursor {
                return false;
            }
            cursor = hi.min(end);
        }
        self.can_read(base, len) && self.can_write(base, len)
    }

    /// Explicit fixture-only teardown of an uncommitted reservation. Do not
    /// conflate the as-yet-unverified native free contract with this operation.
    pub(crate) fn wave48_release_gpu_va(&mut self, base: u64) -> bool {
        let Some(i) = self.wave48_sparse.iter().position(|&(lo, _)| lo == base) else {
            return false;
        };
        self.wave48_sparse.remove(i);
        self.cxxvi_placeholders.remove(&base);
        true
    }
}

#[cfg(test)]
mod pager_window_alias_tests {
    use super::{GuestMemory, MemoryPermissions};

    const PAGE: u64 = 65536;
    const SCRATCH: u64 = 0x100000;
    const TOKENS: u64 = SCRATCH + 0x100;
    const ADDRS: u64 = SCRATCH + 0x200;
    const PAGE_LIST: u64 = SCRATCH + 0x300;

    fn pager_memory(pages: u64) -> (GuestMemory, Vec<u64>) {
        let mut m = GuestMemory::new();
        m.wave48_configure_gpu_va(4).unwrap();
        m.map_region(SCRATCH, 4096, MemoryPermissions::READ_WRITE)
            .unwrap();
        m.write_u64(SCRATCH, pages).unwrap();
        assert_eq!(m.cxiv_allocate_pages(0x280, SCRATCH, TOKENS), Ok(pages));
        let tokens = (0..pages)
            .map(|i| m.read_u64(TOKENS + i * 8).unwrap())
            .collect();
        (m, tokens)
    }

    fn write_list(m: &mut GuestMemory, at: u64, values: &[u64]) {
        for (i, value) in values.iter().enumerate() {
            m.write_u64(at + i as u64 * 8, *value).unwrap();
        }
    }

    fn placeholder(m: &mut GuestMemory, pages: u64, protect: u32) -> u64 {
        let base = m.cxxvi_reserve_placeholder(pages * PAGE).unwrap();
        m.cxxvi_replace_placeholder(base, pages * PAGE, protect)
            .unwrap();
        base
    }

    #[test]
    fn physical_page_in_alignment_gap() {
        for count in [3, 4] {
            let mut m = GuestMemory::new();
            m.wave48_configure_gpu_va(count).unwrap();
            m.map_region(SCRATCH, 4096, MemoryPermissions::READ_WRITE).unwrap();
            m.write_u64(SCRATCH, 1).unwrap();
            m.cxiv_allocate_pages(0x280, SCRATCH, TOKENS).unwrap();
            let left = m.wave49_commit_gpu_va(0x100000).unwrap();
            let right = m.wave49_commit_gpu_va(PAGE).unwrap();
            let gap = left + 0x190000;
            assert_eq!(right - gap, 7 * PAGE);
            assert_eq!(m.cxxvii_map_physical_pages(gap, 1, PAGE_LIST), Err(87));
            assert!(!m.can_read(gap, 1));
            assert_eq!(m.cxxvii_map_physical_pages(gap, 1, TOKENS), Ok(gap));
            assert!(!m.can_read(gap - 1, 1));
            assert!(!m.can_read(gap + PAGE, 1));
            m.write_u64(gap, 42).unwrap();
            assert_eq!(m.cxxvii_map_physical_pages(gap, 1, TOKENS), Err(487));
            assert_eq!(m.read_u64(gap).unwrap(), 42);
        }
    }

    #[test]
    fn committed_page_preserves_neighbors_and_aliases_pool() {
        for count in [3, 4] {
            let mut m = GuestMemory::new();
            m.wave48_configure_gpu_va(count).unwrap();
            m.map_region(SCRATCH, 4096, MemoryPermissions::READ_WRITE).unwrap();
            m.write_u64(SCRATCH, 1).unwrap();
            m.cxiv_allocate_pages(0x280, SCRATCH, TOKENS).unwrap();
            let base = m.wave49_commit_gpu_va(3 * PAGE).unwrap();
            let mid = base + PAGE;
            m.write_u64(mid - 8, 11).unwrap();
            m.write_u64(mid, 22).unwrap();
            m.write_u64(mid + PAGE, 33).unwrap();
            assert_eq!(m.cxxvii_map_physical_pages(mid, 1, PAGE_LIST), Err(87));
            assert_eq!(m.read_u64(mid).unwrap(), 22);
            let alias = placeholder(&mut m, 1, 0x2004);
            m.cxxvii_map_physical_pages(alias, 1, TOKENS).unwrap();
            m.write_u64(alias, 44).unwrap();
            assert_eq!(m.cxxvii_map_physical_pages(mid, 1, TOKENS), Ok(mid));
            assert_eq!(m.read_u64(mid).unwrap(), 44);
            m.write_u64(mid, 55).unwrap();
            assert_eq!(m.read_u64(alias).unwrap(), 55);
            assert_eq!(m.read_u64(mid - 8).unwrap(), 11);
            assert_eq!(m.read_u64(mid + PAGE).unwrap(), 33);
            assert!(!m.wave49_release_gpu_va(base));
            assert!(!m.wave49_release_gpu_va(mid + PAGE));
        }
    }

    /// The pager order: scatter into the CPU window first, then the
    /// title's direct contiguous map into the GPU window over the same
    /// tokens. Both views must resolve to the identical host backing.
    #[test]
    fn contiguous_gpu_window_aliases_scatter_cpu_window() {
        let (mut m, tokens) = pager_memory(3);

        let cpu_va = m.wave48_reserve_gpu_va(0, 3 * PAGE).unwrap();
        let addrs: Vec<u64> = (0..3).map(|i| cpu_va + i * PAGE).collect();
        write_list(&mut m, ADDRS, &addrs);
        write_list(&mut m, PAGE_LIST, &tokens);
        assert_eq!(m.phoenix_scatter_map(ADDRS, 3, PAGE_LIST), Ok(()));
        m.write_u64(cpu_va + 8, 0x1122_3344_5566_7788).unwrap();

        let gpu_va = placeholder(&mut m, 3, 0x2004);
        assert_eq!(
            m.cxxvii_map_physical_pages(gpu_va, 3, PAGE_LIST),
            Ok(gpu_va)
        );

        // Reads land on the scatter-written bytes, writes land back.
        assert_eq!(m.read_u64(gpu_va + 8).unwrap(), 0x1122_3344_5566_7788);
        m.write_u64(gpu_va + PAGE - 8, 0xaabb_ccdd_eeff_0011)
            .unwrap();
        assert_eq!(
            m.read_u64(cpu_va + PAGE - 8).unwrap(),
            0xaabb_ccdd_eeff_0011
        );
        m.write_bytes(cpu_va + PAGE - 4, &[1, 2, 3, 4, 5, 6, 7, 8])
            .unwrap();
        let mut observed = [0u8; 8];
        m.read_bytes(gpu_va + PAGE - 4, &mut observed).unwrap();
        assert_eq!(observed, [1, 2, 3, 4, 5, 6, 7, 8]);

        // Per-view records: the GPU view keeps its own placeholder
        // protection while sharing the tokens' backing with the CPU view.
        assert_eq!(m.cxxvii_mapped_ranges[&gpu_va].1, 0x2004);
        assert!(m.cxxviii_is_physical_span(cpu_va, 3 * PAGE));
        assert!(m.cxxviii_is_physical_span(gpu_va, 3 * PAGE));

        // The destination reservation is still single-install: mapping
        // the same VA again fails without disturbing the live views.
        assert_eq!(m.cxxvii_map_physical_pages(gpu_va, 3, PAGE_LIST), Err(487));
        assert_eq!(m.read_u64(gpu_va + 8).unwrap(), 0x1122_3344_5566_7788);

        // A duplicate token within one contiguous call is still rejected
        // atomically: the third window's placeholder survives for a
        // correct retry that then aliases the same backing.
        let third = placeholder(&mut m, 3, 0x1004);
        let before = m.wave50_xmem_usage();
        write_list(&mut m, PAGE_LIST, &[tokens[0], tokens[0], tokens[1]]);
        assert_eq!(m.cxxvii_map_physical_pages(third, 3, PAGE_LIST), Err(87));
        assert_eq!(m.wave50_xmem_usage(), before);
        assert!(!m.can_read(third, 1));
        write_list(&mut m, PAGE_LIST, &tokens);
        assert_eq!(m.cxxvii_map_physical_pages(third, 3, PAGE_LIST), Ok(third));
        assert_eq!(m.read_u64(third + 8).unwrap(), 0x1122_3344_5566_7788);
    }

    /// Scatter unmap (token 0, the pager shape): tears down one page
    /// of a contiguous mapping (splitting the region), leaves the
    /// neighbour page readable, and a remap of the same token
    /// restores its bytes from the retained canonical binding.
    /// Unmapping an already-free hole page is a no-op success.
    #[test]
    fn scatter_large_unmap_preflights_the_window_end_before_mutating() {
        const N: u64 = 6720;
        let mut m = GuestMemory::new();
        m.wave48_configure_gpu_va(4).unwrap();
        m.map_region(SCRATCH, 0x40000, MemoryPermissions::READ_WRITE)
            .unwrap();
        m.write_u64(SCRATCH, N).unwrap();
        m.cxiv_allocate_pages(0x280, SCRATCH, TOKENS).unwrap();
        let va = placeholder(&mut m, N, 0x1004);
        m.cxxvii_map_physical_pages(va, N, TOKENS).unwrap();
        let addresses = SCRATCH + 0x10000;
        let zeros = SCRATCH + 0x20000;
        for i in 0..N {
            m.write_u64(addresses + 8 * i, va + i * PAGE).unwrap();
        }
        m.write_u64(addresses + 8 * N, SCRATCH).unwrap();
        assert_eq!(m.phoenix_scatter_map(addresses, N + 1, zeros), Err(487));
        assert_eq!(m.cxxvii_mapped_tokens.len(), N as usize);
        assert!(m.can_read(va, 1));
        m.phoenix_scatter_map(addresses, N, zeros).unwrap();
        assert!(m.cxxvii_mapped_tokens.is_empty());
        assert!(!m.can_read(va, 1));
        assert!(!m.can_read(va + N * PAGE - 1, 1));
        assert!(m.wave48_sparse.contains(&(va, va + N * PAGE)));
        assert_eq!(m.phoenix_physical_bindings.len(), N as usize);
    }

    #[test]
    fn scatter_batch_splits_runs_and_retains_surviving_aliases() {
        let (mut m, tokens) = pager_memory(5);
        let va = placeholder(&mut m, 6, 0x1004);
        let addresses: Vec<_> = (0..6).map(|i| va + i * PAGE).collect();
        let mut list = tokens.clone();
        list.push(tokens[2]);
        write_list(&mut m, ADDRS, &addresses);
        write_list(&mut m, PAGE_LIST, &list);
        m.phoenix_scatter_map(ADDRS, 6, PAGE_LIST).unwrap();
        m.write_u64(addresses[2], 0x1234).unwrap();
        write_list(
            &mut m,
            ADDRS,
            &[addresses[1], addresses[2], addresses[3], addresses[1], va],
        );
        write_list(&mut m, PAGE_LIST, &[0; 5]);
        m.phoenix_scatter_map(ADDRS, 5, PAGE_LIST).unwrap();
        assert!(!m.can_read(va, 1));
        assert_eq!(m.read_u64(addresses[5]).unwrap(), 0x1234);
        assert!(m.wave48_sparse.contains(&(va, addresses[4])));
        assert_eq!(m.cxxvii_mapped_tokens.len(), 2);
        assert!(m.cxxvii_mapped_tokens.contains(&tokens[2]));
        assert!(m.cxxvii_mapped_tokens.contains(&tokens[4]));
        assert_eq!(m.phoenix_physical_bindings.len(), 5);
    }

    #[test]
    fn scatter_late_hole_limit_error_commits_only_unmaps() {
        let (mut m, tokens) = pager_memory(4);
        let va = placeholder(&mut m, 3, 0x1004);
        write_list(&mut m, PAGE_LIST, &tokens[..3]);
        m.cxxvii_map_physical_pages(va, 3, PAGE_LIST).unwrap();
        let dst = placeholder(&mut m, 2, 0x1004);
        // Simulate a fragmented reservation table at the run limit.
        let mut next = m.wave48_sparse.last().unwrap().1.max(va + 3 * PAGE) + PAGE;
        while m.wave48_sparse.len() < 8192 {
            m.wave48_sparse.push((next, next + PAGE));
            next += 2 * PAGE;
        }
        write_list(&mut m, ADDRS, &[va + PAGE, dst]);
        write_list(&mut m, PAGE_LIST, &[0, tokens[3]]);
        assert_eq!(m.phoenix_scatter_map(ADDRS, 2, PAGE_LIST), Err(8));
        assert!(!m.can_read(va + PAGE, 1));
        assert!(!m.can_read(dst, 1));
        assert!(m.can_read(va, 1));
        assert!(m.can_read(va + 2 * PAGE, 1));
        assert!(!m.cxxvii_mapped_tokens.contains(&tokens[1]));
        assert!(!m.cxxvii_mapped_tokens.contains(&tokens[3]));
        assert!(m.regions.is_sorted_by_key(|r| r.base));
        write_list(&mut m, PAGE_LIST, &[tokens[1]]);
        m.cxiv_free_pages(1, PAGE_LIST).unwrap();
        assert!(!m.cxiv_physical_pages.contains_key(&tokens[1]));
        m.phoenix_physical_compact_stores();
        assert!(!m.phoenix_physical_bindings.contains_key(&tokens[1]));
    }

    #[test]
    fn scatter_unmap_tears_down_page_and_remap_restores_bytes() {
        let (mut m, tokens) = pager_memory(2);
        let va = placeholder(&mut m, 2, 0x1004);
        write_list(&mut m, PAGE_LIST, &tokens);
        assert_eq!(m.cxxvii_map_physical_pages(va, 2, PAGE_LIST), Ok(va));
        m.write_u64(va, 0x1111).unwrap();
        m.write_u64(va + PAGE, 0x2222).unwrap();

        write_list(&mut m, ADDRS, &[va]);
        write_list(&mut m, PAGE_LIST, &[0]);
        assert_eq!(m.phoenix_scatter_map(ADDRS, 1, PAGE_LIST), Ok(()));
        assert!(!m.can_read(va, 1));
        assert_eq!(m.read_u64(va + PAGE).unwrap(), 0x2222);

        write_list(&mut m, PAGE_LIST, &[tokens[0]]);
        assert_eq!(m.phoenix_scatter_map(ADDRS, 1, PAGE_LIST), Ok(()));
        assert_eq!(m.read_u64(va).unwrap(), 0x1111);

        // Unmap again, then once more on the free hole: both succeed,
        // the second is a no-op, and the sibling page stays live.
        write_list(&mut m, PAGE_LIST, &[0]);
        assert_eq!(m.phoenix_scatter_map(ADDRS, 1, PAGE_LIST), Ok(()));
        assert_eq!(m.phoenix_scatter_map(ADDRS, 1, PAGE_LIST), Ok(()));
        assert!(!m.can_read(va, 1));
        assert_eq!(m.read_u64(va + PAGE).unwrap(), 0x2222);
    }

    /// Contiguous after contiguous also aliases (no distinct backing is
    /// minted for the second window), and an unknown-token batch leaves
    /// the destination placeholder installable.
    #[test]
    fn contiguous_second_window_aliases_first_and_rejects_atomically() {
        let (mut m, tokens) = pager_memory(2);
        write_list(&mut m, PAGE_LIST, &tokens);

        let window_a = placeholder(&mut m, 2, 0x1004);
        assert_eq!(
            m.cxxvii_map_physical_pages(window_a, 2, PAGE_LIST),
            Ok(window_a)
        );
        m.write_u64(window_a, 0xdead_beef_cafe_f00d).unwrap();

        let window_b = placeholder(&mut m, 2, 0x8404);
        assert_eq!(
            m.cxxvii_map_physical_pages(window_b, 2, PAGE_LIST),
            Ok(window_b)
        );
        assert_eq!(m.read_u64(window_b).unwrap(), 0xdead_beef_cafe_f00d);
        m.write_u64(window_b + PAGE, 0x0123_4567_89ab_cdef).unwrap();
        assert_eq!(m.read_u64(window_a + PAGE).unwrap(), 0x0123_4567_89ab_cdef);
        assert_eq!(m.cxxvii_mapped_ranges[&window_a].1, 0x1004);
        assert_eq!(m.cxxvii_mapped_ranges[&window_b].1, 0x8404);

        let window_c = placeholder(&mut m, 2, 0x2404);
        let before = m.wave50_xmem_usage();
        write_list(&mut m, PAGE_LIST, &[tokens[0], u64::MAX]);
        assert_eq!(m.cxxvii_map_physical_pages(window_c, 2, PAGE_LIST), Err(87));
        assert_eq!(m.wave50_xmem_usage(), before);
        assert!(m.cxxvi_placeholders.contains_key(&window_c));
        assert!(!m.can_read(window_c, 1));
        write_list(&mut m, PAGE_LIST, &tokens);
        assert_eq!(
            m.cxxvii_map_physical_pages(window_c, 2, PAGE_LIST),
            Ok(window_c)
        );
        assert_eq!(m.read_u64(window_c).unwrap(), 0xdead_beef_cafe_f00d);
    }

    /// Logical budget charges each unique physical token once, however
    /// many alias windows view it (here: scatter CPU window + contiguous
    /// GPU window over the same 3 tokens), and compaction keeps the
    /// canonical bindings/stores behind live aliases.
    #[test]
    fn alias_windows_charge_logical_once_per_unique_token() {
        let (mut m, tokens) = pager_memory(3);

        let cpu_va = m.wave48_reserve_gpu_va(0, 3 * PAGE).unwrap();
        let addrs: Vec<u64> = (0..3).map(|i| cpu_va + i * PAGE).collect();
        write_list(&mut m, ADDRS, &addrs);
        write_list(&mut m, PAGE_LIST, &tokens);
        assert_eq!(m.phoenix_scatter_map(ADDRS, 3, PAGE_LIST), Ok(()));
        assert_eq!(m.wave50_xmem_usage().0, 3 * PAGE);

        let gpu_va = placeholder(&mut m, 3, 0x2004);
        assert_eq!(
            m.cxxvii_map_physical_pages(gpu_va, 3, PAGE_LIST),
            Ok(gpu_va)
        );
        // Second window over the same tokens: no additional logical bytes.
        assert_eq!(m.wave50_xmem_usage().0, 3 * PAGE);
        assert_eq!(m.phoenix_physical_bindings.len(), 3);

        m.write_u64(cpu_va, 0x1122_3344_5566_7788).unwrap();
        let stores_before = m.phoenix_physical_stores.len();
        m.phoenix_physical_compact_stores();
        assert_eq!(m.phoenix_physical_bindings.len(), 3);
        assert_eq!(m.phoenix_physical_stores.len(), stores_before);
        assert_eq!(m.wave50_xmem_usage().0, 3 * PAGE);
        assert_eq!(m.read_u64(gpu_va).unwrap(), 0x1122_3344_5566_7788);
    }

    /// Scatter unmap drops only the page's token from the mapped set; the
    /// canonical binding survives until the CXIV page is freed, at which
    /// point compaction reclaims it and the logical usage returns to the
    /// pre-mapping baseline once the surviving window is torn down too.
    #[test]
    fn scatter_unmap_erases_only_unreferenced_token_then_reclaims_binding() {
        let (mut m, tokens) = pager_memory(2);
        let baseline = m.wave50_xmem_usage();

        let va = placeholder(&mut m, 2, 0x1004);
        write_list(&mut m, PAGE_LIST, &tokens);
        assert_eq!(m.cxxvii_map_physical_pages(va, 2, PAGE_LIST), Ok(va));
        assert_eq!(m.wave50_xmem_usage().0, baseline.0 + 2 * PAGE);
        assert_eq!(m.phoenix_physical_bindings.len(), 2);

        // Scatter-unmap the first page of the two-page mapping.
        write_list(&mut m, ADDRS, &[va]);
        write_list(&mut m, PAGE_LIST, &[0]);
        assert_eq!(m.phoenix_scatter_map(ADDRS, 1, PAGE_LIST), Ok(()));

        // Only the unmapped page's token leaves the mapped set; the other
        // page still lists its token.
        assert!(!m.cxxvii_mapped_tokens.contains(&tokens[0]));
        assert!(m.cxxvii_mapped_tokens.contains(&tokens[1]));
        // The binding survives the unmap because its CXIV page is live.
        assert!(m.phoenix_physical_bindings.contains_key(&tokens[0]));
        assert_eq!(m.wave50_xmem_usage().0, baseline.0 + 2 * PAGE);

        // Freeing the unmapped token now reaches it (it is no longer in the
        // mapped set), and compaction drops the binding and its share.
        write_list(&mut m, PAGE_LIST, &[tokens[0]]);
        assert_eq!(m.cxiv_free_pages(1, PAGE_LIST), Ok(()));
        m.phoenix_physical_compact_stores();
        assert!(!m.phoenix_physical_bindings.contains_key(&tokens[0]));
        assert!(m.phoenix_physical_bindings.contains_key(&tokens[1]));
        assert_eq!(m.wave50_xmem_usage().0, baseline.0 + PAGE);

        // Tear down the surviving window: its token is erased, the page is
        // freed, and compaction returns the usage to the baseline.
        write_list(&mut m, ADDRS, &[va + PAGE]);
        write_list(&mut m, PAGE_LIST, &[0]);
        assert_eq!(m.phoenix_scatter_map(ADDRS, 1, PAGE_LIST), Ok(()));
        assert!(m.cxxvii_mapped_tokens.is_empty());
        write_list(&mut m, PAGE_LIST, &[tokens[1]]);
        assert_eq!(m.cxiv_free_pages(1, PAGE_LIST), Ok(()));
        m.phoenix_physical_compact_stores();
        assert!(m.phoenix_physical_bindings.is_empty());
        assert_eq!(m.wave50_xmem_usage(), baseline);
    }
}
