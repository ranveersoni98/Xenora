impl GuestMemory {
    pub(crate) fn map_thread_region(
        &mut self,
        base: u64,
        size: usize,
        permissions: MemoryPermissions,
    ) -> Result<u64, MemoryError> {
        self.map_dynamic_allocation(base, size, permissions, AllocationKind::Thread)
    }

    pub(crate) fn release_thread_region(&mut self, base: u64) -> bool {
        if !self.release_dynamic_allocation(base, AllocationKind::Thread) {
            return false;
        }
        // A worker owns its pointer array. If it exits before a runtime DLL
        // unloads, its DLL storage is reclaimed when that array is released.
        self.release_runtime_tls_array(base);
        true
    }

    /// Drop the runtime TLS of a terminated thread even if its pointer array
    /// is part of the fixed initial process layout rather than a worker region.
    pub(crate) fn release_runtime_tls_array(&mut self, base: u64) {
        let released: Vec<_> = self
            .runtime_tls_slots
            .extract_if(.., |slot| slot.array == base)
            .collect();
        for slot in released {
            self.release_runtime_tls_slot(slot);
        }
    }

    fn release_runtime_tls_slot(&mut self, slot: RuntimeTlsSlot) {
        let address = slot.array + u64::from(slot.index) * 8;
        // Worker cleanup may already have removed its pointer array; there
        // is no slot left to clear in that case.
        if self.can_write(address, 8) {
            self.write_u64(address, 0)
                .expect("mapped writable static TLS slot");
        }
        if let Some(storage) = slot.storage {
            self.release_dynamic_allocation(storage, AllocationKind::Thread);
        }
    }

    pub(crate) fn record_runtime_tls_slot(
        &mut self,
        owner: u64,
        array: u64,
        index: u32,
        storage: Option<u64>,
    ) {
        self.runtime_tls_slots.push(RuntimeTlsSlot {
            owner,
            array,
            index,
            storage,
        });
    }

    pub(crate) fn reserve_initial_tls_index(&mut self, index: u32) {
        self.initial_tls_indexes.insert(index);
    }

    pub(crate) fn runtime_tls_index_in_use(&self, index: u32) -> bool {
        self.initial_tls_indexes.contains(&index)
            || self
                .runtime_tls_slots
                .iter()
                .any(|slot| slot.index == index)
    }

    pub(crate) fn module_has_runtime_tls(&self, owner: u64) -> bool {
        self.runtime_tls_slots
            .iter()
            .any(|slot| slot.owner == owner)
    }

    #[cfg(test)]
    pub(crate) fn release_virtual_allocation(&mut self, base: u64) -> bool {
        self.release_dynamic_allocation(base, AllocationKind::Virtual)
    }

    pub(crate) fn release_xmem_allocation(&mut self, base: u64) -> bool {
        self.release_dynamic_allocation(base, AllocationKind::Xmem)
    }

    pub(crate) fn release_heap_allocation(&mut self, heap: u64, base: u64) -> bool {
        self.release_dynamic_allocation(base, AllocationKind::Heap(heap))
    }

    /// Base of the image allocation a region belongs to, when Xenora knows
    /// it as part of the main image or of an explicit module reservation.
    fn image_allocation_base(&self, region: &MappedRegion) -> Option<u64> {
        if region.allocation != AllocationKind::ImageOrStatic {
            return None;
        }
        if let Some(image) = self.main_image {
            let image_end = image.base.checked_add(u64::from(image.size))?;
            if image.base <= region.base && region.base < image_end {
                return Some(image.base);
            }
        }
        self.module_reservations
            .iter()
            .find(|&&(base, end)| base <= region.base && region.base < end)
            .map(|&(base, _)| base)
    }

    fn allocation_identity(&self, region: &MappedRegion) -> u64 {
        self.image_allocation_base(region)
            .unwrap_or(region.allocation_base)
    }

    /// Describe the committed region containing `address`. Holes in retained
    /// module reservations are not committed memory and therefore return none.
    pub(crate) fn committed_region_info(&self, address: u64) -> Option<CommittedRegionInfo> {
        let (_, region) = self.first_ending_after(address)?;
        if region.base > address || region.data.is_empty() {
            return None;
        }
        let end = region.base.checked_add(region.data.len() as u64)?;
        Some(CommittedRegionInfo {
            base: region.base,
            end,
            allocation_base: self.allocation_identity(region),
            permissions: region.permissions,
            image: self.image_allocation_base(region).is_some(),
        })
    }

    /// Validate the already page-rounded `[start, end)` span for a protection
    /// change and return the first page's current permissions. No mutation is
    /// made, so a service can validate its output pointer before committing.
    #[cfg(test)]
    pub(crate) fn validate_committed_protection_range(
        &self,
        start: u64,
        end: u64,
    ) -> Result<MemoryPermissions, ProtectionError> {
        self.validate_committed_protection_range_with_guard(start, end)
            .map(|(permissions, _)| permissions)
    }

    pub(crate) fn validate_committed_protection_range_with_guard(
        &self,
        start: u64,
        end: u64,
    ) -> Result<(MemoryPermissions, bool), ProtectionError> {
        if end <= start {
            return Err(ProtectionError::Overflow);
        }
        let len = usize::try_from(end - start).map_err(|_| ProtectionError::Overflow)?;
        let pieces = self
            .resolve(start, len, None)
            .map_err(|error| match error {
                MemoryError::UnmappedAddress(address) => ProtectionError::Unmapped(address),
                _ => ProtectionError::Overflow,
            })?;
        let first = pieces
            .first()
            .and_then(|&(index, _, _)| self.regions.get(index))
            .ok_or(ProtectionError::Unmapped(start))?;
        let old = (first.permissions, first.guard);
        if !matches!(
            first.allocation,
            AllocationKind::ImageOrStatic | AllocationKind::Virtual
        ) {
            return Err(ProtectionError::UnsupportedAllocation);
        }
        let identity = (first.allocation, self.allocation_identity(first));
        for &(index, _, _) in &pieces {
            let region = &self.regions[index];
            if (region.allocation, self.allocation_identity(region)) != identity {
                return Err(ProtectionError::CrossesAllocations);
            }
        }
        Ok(old)
    }

    /// Change permissions over the already page-rounded `[start, end)` span.
    /// The caller has validated the public arguments. Complete committed
    /// coverage and one allocation ownership domain are checked before
    /// mutating, so an invalid span leaves every region unchanged.
    pub(crate) fn protect_committed_range(
        &mut self,
        start: u64,
        end: u64,
        permissions: MemoryPermissions,
    ) -> Result<MemoryPermissions, ProtectionError> {
        self.protect_committed_range_with_guard(start, end, permissions, false)
            .map(|(old, _)| old)
    }

    pub(crate) fn protect_committed_range_with_guard(
        &mut self,
        start: u64,
        end: u64,
        permissions: MemoryPermissions,
        guard: bool,
    ) -> Result<(MemoryPermissions, bool), ProtectionError> {
        let len = usize::try_from(end - start).map_err(|_| ProtectionError::Overflow)?;
        let pieces = self
            .resolve(start, len, None)
            .map_err(|error| match error {
                MemoryError::UnmappedAddress(address) => ProtectionError::Unmapped(address),
                _ => ProtectionError::Overflow,
            })?;
        let old = self.validate_committed_protection_range_with_guard(start, end)?;

        let regions = std::mem::take(&mut self.regions);
        let mut rebuilt = Vec::with_capacity(regions.len() + pieces.len() * 2);
        for mut region in regions {
            let region_end = region.base + region.data.len() as u64;
            if region.data.is_empty() || end <= region.base || region_end <= start {
                rebuilt.push(region);
                continue;
            }
            if start <= region.base && region_end <= end {
                region.permissions = permissions;
                region.guard = guard;
                rebuilt.push(region);
                continue;
            }

            let middle_start = start.max(region.base);
            let middle_end = end.min(region_end);
            let base = region.base;
            let allocation = region.allocation;
            let allocation_base = region.allocation_base;
            let allocation_protect = region.allocation_protect;
            let old_permissions = region.permissions;
            let old_guard = region.guard;
            // Sparse (Wave49) regions split by rebasing materialized
            // pages onto each piece, preserving shape; dense slices
            // copy bytes (RAM audit R7).
            let data = region.data;
            let mut push_piece =
                |piece_base: u64, offset: usize, len: usize, piece_permissions, piece_guard| {
                    if len != 0 {
                        rebuilt.push(MappedRegion {
                            base: piece_base,
                            data: Self::virtual_piece_data(&data, offset, len),
                            permissions: piece_permissions,
                            guard: piece_guard,
                            allocation,
                            allocation_base,
                            allocation_protect,
                        });
                    }
                };
            let prefix_len = (middle_start - base) as usize;
            push_piece(base, 0, prefix_len, old_permissions, old_guard);
            let middle_offset = prefix_len;
            let middle_len = (middle_end - middle_start) as usize;
            push_piece(middle_start, middle_offset, middle_len, permissions, guard);
            let suffix_offset = middle_offset + middle_len;
            let suffix_len = (region_end - middle_end) as usize;
            push_piece(
                middle_end,
                suffix_offset,
                suffix_len,
                old_permissions,
                old_guard,
            );
        }
        self.regions = rebuilt;
        Ok(old)
    }

    pub(crate) fn heap_allocation_size(&self, heap: u64, base: u64) -> Option<usize> {
        // The table is sorted by base, so only the equal-base group at
        // `base` can match; binary-search it instead of scanning every
        // region (the same group search as `release_dynamic_allocation`).
        let first = self.regions.partition_point(|region| region.base < base);
        let end = self.regions.partition_point(|region| region.base <= base);
        self.regions[first..end].iter().find(|region| {
            region.allocation == AllocationKind::Heap(heap)
                // Host COM vtables are recorded under PROCESS_HEAP in
                // the exact-size table (see map_com_object_allocation).
                || (heap == PROCESS_HEAP && region.allocation == AllocationKind::HostCom)
        })?;
        self.heap_exact_bytes.get(&(heap, base)).copied()
    }

    fn release_dynamic_allocation(&mut self, base: u64, allocation: AllocationKind) -> bool {
        if allocation == AllocationKind::Virtual {
            let before = self.regions.len();
            // VirtualProtect may split one virtual allocation into adjacent
            // regions. Its original allocation base, not the current piece
            // base, is the ownership key. Other allocation kinds cannot be
            // split by the supported protection surface, and heap allocations
            // may share a base while empty, so they keep exact-base removal.
            self.regions.retain(|region| {
                !(region.allocation == allocation && region.allocation_base == base)
            });
            return self.regions.len() != before;
        }
        // Equal-base empty heap markers can form a small cluster, but the
        // sorted table lets the search skip every unrelated region.
        let first = self.regions.partition_point(|region| region.base < base);
        let end = self.regions.partition_point(|region| region.base <= base);
        let Some(index) = self.regions[first..end]
            .iter()
            .position(|region| {
                region.allocation == allocation
                    // Host COM vtables are released through the heap
                    // release path by existing destroy code.
                    || (matches!(allocation, AllocationKind::Heap(_))
                        && region.allocation == AllocationKind::HostCom)
            })
            .map(|index| first + index)
        else {
            return false;
        };
        let removed = self.regions.remove(index).allocation;
        let heap_key = match removed {
            AllocationKind::Heap(heap) => Some(heap),
            AllocationKind::HostCom => Some(PROCESS_HEAP),
            _ => None,
        };
        if let Some(heap) = heap_key
            // Empty markers may share a base with another live allocation.
            // Keeping a stale zero is harmless, whereas erasing the record
            // could hide that other allocation's exact size.
            && self.heap_exact_bytes.get(&(heap, base)).copied() != Some(0)
        {
            self.heap_exact_bytes.remove(&(heap, base));
        }
        true
    }
}
