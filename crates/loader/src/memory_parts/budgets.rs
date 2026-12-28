impl GuestMemory {
    /// Experimental reserve+commit subset. Guest-visible bytes are demand-backed
    /// by private 4 KiB software pages, not physical Xbox pages or Metal storage.
    /// Limits are sampled once per address space and are independent of guest VA size.
    fn wave50_budget(&mut self) -> Wave50Budget {
        *self
            .wave50_limits
            .get_or_insert_with(Wave50Budget::from_host)
    }

    /// Logical bytes and materialized page payload bytes, not total process RSS.
    ///
    /// Computed by a full scan, including one lock per PhoenixPhysical
    /// store. No cached resident counter is maintained yet: that needs a
    /// new field plus updates on every materialization and region-table
    /// or store mutation path, and `new_pages * W49_PAGE` alone is not
    /// the resident delta (zero-reclaiming writes shrink resident bytes,
    /// aliased PhoenixPhysical views can double-count), so an incremental
    /// cache could refuse writes this scan admits.
    pub(crate) fn wave50_xmem_usage(&self) -> (u64, u64) {
        let mut logical = 0u64;
        let mut resident = 0u64;
        for region in &self.regions {
            match &region.data {
                RegionData::Wave49 { len, pages } => {
                    logical += *len as u64;
                    resident += pages.len() as u64 * W49_PAGE as u64;
                }
                _ => {}
            }
        }
        // PhoenixPhysical: charge logical once per unique canonical token,
        // not per alias view (CPU/GPU windows, duplicate scatter slots all
        // clone the one binding slice for a token). Mirrors the resident
        // loop below, which counts each store once. Compaction in
        // regions.rs drops a binding (and then its store) only when the
        // token is gone, so this charge is released with it.
        logical += self.phoenix_physical_bindings.len() as u64 * PHOENIX_PHYSICAL_PAGE as u64;
        for store in &self.phoenix_physical_stores {
            resident += store.lock().expect("physical backing").allocated_bytes() as u64;
        }
        (logical, resident)
    }

    /// Preflight the entire write before any guest bytes change. A write
    /// needing new pages over budget must fail atomically. This is a per-address
    /// space payload cap; dense regions and cloned address spaces cost extra.
    fn wave50_check_new_pages(&mut self, new_pages: u64) -> Result<(), MemoryError> {
        if new_pages == 0 {
            return Ok(());
        }
        let cap = self.wave50_budget().resident;
        let (_, used) = self.wave50_xmem_usage();
        let added = new_pages
            .checked_mul(W49_PAGE as u64)
            .ok_or(MemoryError::Overflow)?;
        if added > cap.saturating_sub(used) {
            return Err(MemoryError::AllocationFailed);
        }
        Ok(())
    }

    /// Shared bounds for the software sparse commit paths.
    fn wave101_check_sparse_commit(&mut self, size: u64) -> Result<(), MemoryError> {
        if self.wave48_gpu_count.is_none()
            || size == 0
            || !size.is_multiple_of(ALLOCATION_GRANULARITY)
        {
            return Err(MemoryError::AllocationFailed);
        }
        let mut used = 0u64;
        let mut count = 0;
        for region in &self.regions {
            if region.allocation == AllocationKind::Wave49Committed {
                used = used
                    .checked_add(region.data.len() as u64)
                    .ok_or(MemoryError::Overflow)?;
                // Mapping a page splits the backing, not the allocation.
                if region.base == region.allocation_base
                    && !self.scatter_regions.contains(&region.base)
                {
                    count += 1;
                }
            }
        }
        let cap = self.wave50_budget().logical;
        if count >= W49_MAX_REGIONS || size > cap.saturating_sub(used) {
            return Err(MemoryError::AllocationFailed);
        }
        Ok(())
    }

    /// Reserve and commit a bounded guest-only span.
    pub(crate) fn wave49_commit_gpu_va(&mut self, size: u64) -> Result<u64, MemoryError> {
        const LOW: u64 = 0x10_0000_0000;
        const END: u64 = 0x20_0000_0000;
        self.wave101_check_sparse_commit(size)?;
        let mut base = LOW;
        for (lo, hi) in self.occupied_intervals() {
            if base.checked_add(size).ok_or(MemoryError::Overflow)? <= lo {
                break;
            }
            if base < hi {
                base = hi
                    .checked_next_multiple_of(W49_ALIGN)
                    .ok_or(MemoryError::Overflow)?;
            }
        }
        let end = base.checked_add(size).ok_or(MemoryError::Overflow)?;
        if end > END
            || self.first_region_overlap(base, end).is_some()
            || self.reservation_overlaps(base, end)
        {
            return Err(MemoryError::AllocationFailed);
        }
        let len = usize::try_from(size).map_err(|_| MemoryError::AllocationFailed)?;
        self.insert_region(
            base,
            len,
            MemoryPermissions::READ_WRITE,
            &[],
            AllocationKind::Wave49Committed,
        )?;
        Ok(base)
    }

    /// Promote an entire explicitly reserved software range in place.
    /// The base must be exact and commit-aligned. No partial commit, native
    /// console flags, host GPU mapping or implicit reservation is supported.
    pub(crate) fn wave101_commit_reserved_gpu_va(&mut self, base: u64) -> Result<u64, MemoryError> {
        if self.cxxvi_placeholders.contains_key(&base) {
            return Err(MemoryError::AllocationFailed);
        }
        let index = self
            .wave48_sparse
            .iter()
            .position(|&(lo, _)| lo == base)
            .ok_or(MemoryError::AllocationFailed)?;
        let (lo, hi) = self.wave48_sparse[index];
        if lo % W49_ALIGN != 0 {
            return Err(MemoryError::AllocationFailed);
        }
        let size = hi.checked_sub(lo).ok_or(MemoryError::Overflow)?;
        self.wave101_check_sparse_commit(size)?;
        let len = usize::try_from(size).map_err(|_| MemoryError::AllocationFailed)?;
        // insert_region refuses overlap with reservations, so temporarily
        // remove only this exact reservation. On failure restore its position.
        self.wave48_sparse.remove(index);
        match self.insert_region(
            lo,
            len,
            MemoryPermissions::READ_WRITE,
            &[],
            AllocationKind::Wave49Committed,
        ) {
            Ok(()) => Ok(lo),
            Err(error) => {
                self.wave48_sparse.insert(index, (lo, hi));
                Err(error)
            }
        }
    }

    /// Return one entire committed software allocation to an inaccessible
    /// reservation, discarding its private backing pages. Exact-base only.
    /// This is the inverse of fixture promotion, not a native console API.
    pub(crate) fn wave103_decommit_to_reservation(&mut self, base: u64) -> bool {
        if self.wave48_sparse.len() >= 32 {
            return false;
        }
        let Some(region) = self
            .regions
            .iter()
            .find(|r| r.base == base && r.allocation == AllocationKind::Wave49Committed)
        else {
            return false;
        };
        let size = region.data.len() as u64;
        let max = match self.wave48_gpu_count {
            Some(3) => 16u64 << 30,
            Some(4) => 24u64 << 30,
            _ => return false,
        };
        let Some(end) = base.checked_add(size) else {
            return false;
        };
        if size == 0 || size > max || self.reservation_overlaps(base, end) {
            return false;
        }
        // Reserve table capacity before removing the committed allocation.
        if self.wave48_sparse.try_reserve(1).is_err() {
            return false;
        }
        if !self.wave49_release_gpu_va(base) {
            return false;
        }
        self.wave48_sparse.push((base, end));
        self.wave48_sparse.sort_unstable();
        true
    }

    /// CLXXVII: identify a readable span contained in one live
    /// software sparse allocation, excluding physical mappings.
    /// This is admission-time provenance, not a lifetime token.
    pub(crate) fn clxxvii_sparse_backing(&self, base: u64, size: u64) -> Option<(u64, u64)> {
        if size == 0 {
            return None;
        }

        let end = base.checked_add(size)?;
        let len = usize::try_from(size).ok()?;

        let region = self.regions.iter().find(|r| {
            r.allocation == AllocationKind::Wave49Committed
                && matches!(&r.data, RegionData::Wave49 { .. })
                && base >= r.base
                && r.base
                    .checked_add(r.data.len() as u64)
                    .is_some_and(|hi| end <= hi)
        })?;

        if !self.can_read(base, len) {
            return None;
        }

        if self
            .cxxvii_mapped_ranges
            .iter()
            .any(|(&lo, &(hi, _, _))| base < hi && lo < end)
        {
            return None;
        }

        Some((region.base, region.data.len() as u64))
    }

    /// Metadata-only volume views may reference ordinary guest allocations.
    /// Require one readable allocation with no physical overlays.
    pub(crate) fn volume_allocation(&self, base: u64, bytes: usize) -> bool {
        let Some(end) = base.checked_add(bytes as u64) else { return false };
        bytes != 0 && self.first_ending_after(base).is_some_and(|(index, r)| {
            matches!(r.allocation, AllocationKind::Xmem | AllocationKind::Virtual | AllocationKind::Heap(_) | AllocationKind::MappedView)
                && !r.guard && r.permissions.read && !r.permissions.execute
                && r.contains(base, bytes)
                && self.regions.get(index + 1).is_none_or(|next| next.base >= end)
                && !self.cxxvii_mapped_ranges.iter().any(|(&lo, &(hi, _, _))| base < hi && lo < end)
        })
    }

    /// Explicit fixture release only; native Xbox release flags remain unknown.
    pub(crate) fn wave49_release_gpu_va(&mut self, base: u64) -> bool {
        if self.cxxvii_mapped_ranges.contains_key(&base)
            || self.regions.iter().any(|r| {
                r.allocation == AllocationKind::Wave49Committed
                    && (r.base == base || r.allocation_base == base)
                    && r.base != r.allocation_base
            })
        {
            return false;
        }
        self.release_dynamic_allocation(base, AllocationKind::Wave49Committed)
    }

    pub(crate) fn map_module_data(&mut self, bytes: &[u8]) -> Result<u64, MemoryError> {
        let size = bytes.len();
        if size == 0 || size > MAX_DYNAMIC_BYTES - self.dynamic_bytes(AllocationKind::ModuleData) {
            return Err(MemoryError::AllocationFailed);
        }
        let base = self.find_dynamic_base_aligned(size, ALLOCATION_GRANULARITY)?;
        self.insert_region(
            base,
            size,
            MemoryPermissions::READ_ONLY,
            bytes,
            AllocationKind::ModuleData,
        )?;
        Ok(base)
    }

    pub(crate) fn release_module_data(&mut self, base: u64) -> bool {
        self.release_dynamic_allocation(base, AllocationKind::ModuleData)
    }

    /// Commit zeroed read-write pages for a mapped frame-pipeline buffer. The
    /// guest cannot release or reprotect them with the virtual-memory APIs.
    pub(crate) fn map_graphics_allocation(&mut self, size: usize) -> Result<u64, MemoryError> {
        self.map_dynamic_allocation(
            0,
            heap_commit(size),
            MemoryPermissions::READ_WRITE,
            AllocationKind::Graphics,
        )
    }

    pub(crate) fn release_graphics_allocation(&mut self, base: u64) -> bool {
        self.release_dynamic_allocation(base, AllocationKind::Graphics)
    }

    pub(crate) fn map_virtual_allocation(
        &mut self,
        requested_base: u64,
        size: usize,
        permissions: MemoryPermissions,
    ) -> Result<u64, MemoryError> {
        self.map_dynamic_allocation(requested_base, size, permissions, AllocationKind::Virtual)
    }

    pub(crate) fn map_xmem_allocation(
        &mut self,
        requested_base: u64,
        size: usize,
        permissions: MemoryPermissions,
    ) -> Result<u64, MemoryError> {
        self.map_xmem_allocation_sized(requested_base, size, permissions, ALLOCATION_GRANULARITY)
    }

    /// XMem allocation at a caller-requested alignment through the dynamic
    /// arena search, which already honours alignments above the 64 KiB
    /// allocation granularity.
    pub(crate) fn map_xmem_allocation_aligned(
        &mut self,
        size: usize,
        permissions: MemoryPermissions,
        alignment: u64,
    ) -> Result<u64, MemoryError> {
        if alignment == 0 || !alignment.is_power_of_two() {
            return Err(MemoryError::AllocationFailed);
        }
        self.map_xmem_allocation_sized(0, size, permissions, alignment)
    }

    /// Phased XMem placement: dense host-backed bytes first, demand-backed
    /// (sparse) bytes once the shared Virtual/XMem dense budget is full.
    ///
    /// The guest-visible title limit reported by `XMemGetWorkingSetStatistics`
    /// (Series X: 13.5 GiB modelled) is several orders of magnitude above the
    /// 64 MiB (128 MiB opt-in) dense budget, and boot-time texture
    /// allocations legitimately exceed that budget: a single 2048x2048 RGBA
    /// texture with mips is ~21 MiB. Failing those allocations returned NULL
    /// from `XMemAlloc`/`XMemAllocDefault`, although the guest address space
    /// it was promised is modelled, its host backing need not be committed
    /// up front.
    ///
    /// Trade-off, and why host memory stays bounded: a sparse allocation
    /// commits no host bytes at allocation time. The first nonzero write to
    /// each 4 KiB page materializes it, preflighted atomically against the
    /// Wave50 resident budget (`wave50_check_new_pages`, derived from host
    /// RAM and clamped, env-overridable) -- the same resident pool the
    /// Wave49 GPU-VA path already draws on. Logical sparse bytes draw on
    /// the Wave50 logical pool shared with that path. A guest that writes
    /// nonzero data to every sparse page therefore still stops at the
    /// resident cap (the write fails, nothing is partially applied); a
    /// guest that allocates more than the logical pool is refused at
    /// allocation time. Host commit is thus bounded by dense budget +
    /// resident cap, never by guest logical size.
    ///
    /// Sparse regions keep `AllocationKind::Xmem`: exact-base release,
    /// working-set accounting and protection rejection behave exactly as
    /// for dense XMem regions, and no sparse-GPU-VA surface (`Wave49Committed`
    /// release/decommit/protection) can observe them. Only `Virtual`
    /// allocations keep failing at the dense budget.
    fn map_xmem_allocation_sized(
        &mut self,
        requested_base: u64,
        size: usize,
        permissions: MemoryPermissions,
        alignment: u64,
    ) -> Result<u64, MemoryError> {
        let dense_used = self.dynamic_bytes(AllocationKind::Xmem) as u64;
        let dense_budget = clxviii_dynamic_budget(AllocationKind::Xmem) as u64;
        // Swap audit: dense regions are zero-touched at commit
        // (`resize(size, 0)`), so filling the whole dense budget first
        // materializes every page even where the guest writes sparsely.
        // Route anything above a small threshold straight to the proven
        // demand-backed sparse path; dense stays for small blocks where
        // the fast contiguous paths matter most.
        const DENSE_DIRECT_MAX: u64 = 4 << 20;
        if size == 0
            || ((size as u64) <= dense_budget.saturating_sub(dense_used)
                && (size as u64) <= DENSE_DIRECT_MAX)
        {
            return self.map_dynamic_allocation_aligned(
                requested_base,
                size,
                permissions,
                AllocationKind::Xmem,
                alignment,
            );
        }
        self.map_xmem_sparse_allocation(requested_base, size, permissions, alignment)
    }

    /// Overflow placement for [`Self::map_xmem_allocation_sized`]: one
    /// demand-backed region, no host bytes committed. See that method for
    /// the accounting contract.
    fn map_xmem_sparse_allocation(
        &mut self,
        requested_base: u64,
        size: usize,
        permissions: MemoryPermissions,
        alignment: u64,
    ) -> Result<u64, MemoryError> {
        let base = if requested_base == 0 {
            self.find_dynamic_base_aligned(size, alignment)?
        } else {
            requested_base
        };
        self.insert_wave49_sparse_retagged(base, size, permissions, AllocationKind::Xmem)?;
        Ok(base)
    }

    /// Insert one demand-backed (Wave49) region at `base` and retag its
    /// ownership to `allocation`. Shared by the XMem overflow path above
    /// and the large descriptor-heap mappings in `heaps.rs`.
    ///
    /// The logical pool is shared with the Wave49 GPU-VA,
    /// PhoenixPhysical, sparse Virtual and sparse XMem regions:
    /// `wave50_xmem_usage` counts every `Wave49`-data region by length,
    /// whatever its allocation kind, so a region inserted here draws on
    /// the same pool exactly once, and releasing it (where a release
    /// path exists for `allocation`) frees the charge. One region per
    /// allocation, mirroring the heap/HostCom region-count bound in
    /// `map_dynamic_allocation_aligned`: the logical cap bounds total
    /// bytes, this bounds table growth from many tiny requests.
    ///
    /// `insert_region` builds demand-backed pages only for
    /// `Wave49Committed`; insert under that kind to reuse its exact
    /// overlap/reservation checks, then retag ownership. `insert_region`
    /// already sets `allocation_base == base`, so the retagged region's
    /// ownership identity is unchanged: exact-base release paths (XMem,
    /// HostCom-via-heap) find it exactly as a dense region, and no
    /// guest-visible state is observable between the two steps (one
    /// `&mut self`, no callouts). Retagged regions are deliberately
    /// invisible to the `Wave49Committed`-only surfaces (`wave49_release_gpu_va`,
    /// `clxxvii_sparse_backing`, sparse decommit), exactly as for sparse
    /// XMem/Virtual regions.
    fn insert_wave49_sparse_retagged(
        &mut self,
        base: u64,
        size: usize,
        permissions: MemoryPermissions,
        allocation: AllocationKind,
    ) -> Result<(), MemoryError> {
        let (logical_used, _) = self.wave50_xmem_usage();
        let logical_cap = self.wave50_budget().logical;
        if (size as u64) > logical_cap.saturating_sub(logical_used) {
            return Err(MemoryError::AllocationFailed);
        }
        // A subset cannot reach the cap before the full table does.
        const SPARSE_LIMIT: usize = 262_144;
        if self.regions.len() >= SPARSE_LIMIT
            && self
                .regions
                .iter()
                .filter(|region| {
                    region.allocation == allocation
                        && matches!(region.data, RegionData::Wave49 { .. })
                })
                .take(SPARSE_LIMIT)
                .count()
                == SPARSE_LIMIT
        {
            return Err(MemoryError::AllocationFailed);
        }
        self.insert_region(
            base,
            size,
            permissions,
            &[],
            AllocationKind::Wave49Committed,
        )?;
        let region = self
            .regions
            .iter_mut()
            .find(|region| {
                region.base == base
                    && region.allocation == AllocationKind::Wave49Committed
                    && region.data.len() == size
            })
            .expect("sparse region just inserted");
        region.allocation = allocation;
        Ok(())
    }

    /// Committed private bytes outside XMem allocations, and bytes held by
    /// XMem allocations, counted in one pass over the region table so no
    /// region is counted twice. Heap, virtual, thread and sparse-committed
    /// regions are private; image, host-COM, module-view, graphics-pipeline
    /// and file-mapping regions are not title-private and are excluded.
    /// Page-committed sizes are reported (heap slack included), matching
    /// `usage`. Frees are reflected immediately because the regions leave
    /// the table.
    pub(crate) fn xmem_working_set_bytes(&self) -> (u64, u64) {
        let (mut private, mut xmem) = (0u64, 0u64);
        for region in &self.regions {
            let len = region.data.len() as u64;
            match region.allocation {
                AllocationKind::Xmem => xmem = xmem.saturating_add(len),
                AllocationKind::Heap(_)
                | AllocationKind::Virtual
                | AllocationKind::Thread
                | AllocationKind::Wave49Committed => {
                    private = private.saturating_add(len);
                }
                _ => {}
            }
        }
        (private, xmem)
    }

    /// Bytes mapped in total, held by dense virtual allocations, and held by
    /// dense heap blocks (sparse heap overflow blocks hold no dense bytes).
    /// Dense-backed bytes of each kind are bounded by
    /// [`DYNAMIC_BUDGET`]; demand-backed XMem overflow regions hold no dense
    /// bytes and are accounted by the Wave50 logical/resident budgets (see
    /// `map_xmem_allocation_sized`).
    pub(crate) fn usage(&self) -> (u64, u64, u64) {
        let mapped = self
            .regions
            .iter()
            .map(|region| region.data.len())
            .sum::<usize>();
        let virtual_bytes = self.dynamic_bytes(AllocationKind::Virtual);
        let heap_bytes = self.dynamic_bytes(AllocationKind::Heap(PROCESS_HEAP));
        (mapped as u64, virtual_bytes as u64, heap_bytes as u64)
    }

    pub(crate) fn phoenix_private_heap(&mut self, aligned: bool) -> Option<u64> {
        let existing = if aligned {
            self.phoenix_private_aligned_heap
        } else {
            self.phoenix_private_heap
        };
        if let Some(heap) = existing.filter(|h| self.has_heap(*h)) {
            return Some(heap);
        }
        let heap = self.create_private_heap(0)?;
        if aligned {
            self.phoenix_private_aligned_heap = Some(heap);
        } else {
            self.phoenix_private_heap = Some(heap);
        }
        Some(heap)
    }

    pub(crate) fn private_crt_errno_address(&mut self, teb: u64) -> Result<u64, MemoryError> {
        if let Some(&address) = self.private_crt_errno.get(&teb) {
            return Ok(address);
        }
        if self.private_crt_errno.len() >= 1024 {
            return Err(MemoryError::AllocationFailed);
        }
        let address = self.find_dynamic_base(4)?;
        self.map_region(address, 4, MemoryPermissions::READ_WRITE)?;
        self.private_crt_errno.insert(teb, address);
        Ok(address)
    }

    pub(crate) fn phoenix_locale_id_cell(&mut self, index: usize) -> Result<u64, MemoryError> {
        let existing = *self
            .phoenix_locale_ids
            .get(index)
            .ok_or(MemoryError::Overflow)?;
        if let Some(address) = existing {
            return Ok(address);
        }
        let address = self.find_dynamic_base(8)?;
        self.map_region(address, 8, MemoryPermissions::READ_WRITE)?;
        self.write_u64(address, 0)?;
        self.phoenix_locale_ids[index] = Some(address);
        Ok(address)
    }

    pub(crate) fn crt_errno_address(&mut self, teb: u64) -> Result<u64, MemoryError> {
        if let Some(&address) = self.crt_errno.get(&teb) {
            return Ok(address);
        }
        if self.crt_errno.len() >= 1024 {
            return Err(MemoryError::AllocationFailed);
        }
        let address = self.find_dynamic_base(4)?;
        self.map_region(address, 4, MemoryPermissions::READ_WRITE)?;
        self.crt_errno.insert(teb, address);
        Ok(address)
    }

    pub(crate) fn create_private_heap(&mut self, initial: u64) -> Option<u64> {
        if initial > MAX_DYNAMIC_BYTES as u64
            || self.private_heaps.len() >= 256
            || self.private_heap_serial >= i64::MAX as u64 - 3
        {
            return None;
        }
        self.private_heap_serial += 1;
        let heap = PROCESS_HEAP - self.private_heap_serial;
        self.private_heaps.insert(heap);
        Some(heap)
    }

    pub(crate) fn has_heap(&self, heap: u64) -> bool {
        heap == PROCESS_HEAP || self.private_heaps.contains(&heap)
    }

    pub(crate) fn destroy_private_heap(&mut self, heap: u64) -> bool {
        if !self.private_heaps.remove(&heap) {
            return false;
        }
        self.regions
            .retain(|region| region.allocation != AllocationKind::Heap(heap));
        self.heap_exact_bytes.retain(|&(owner, _), _| owner != heap);
        true
    }

    /// Heap commits are page granular, reproducing the Windows CRT heap,
    /// which carves allocations out of page-committed arenas: bytes just
    /// past a small block stay committed, and guest code that strays a few
    /// bytes past the exact size - the mingw CRT stdio macros do - completes
    /// instead of faulting. The exact requested size is tracked separately
    /// so `heap_allocation_size` keeps answering what the guest asked for.
    pub(crate) fn map_heap_allocation(
        &mut self,
        heap: u64,
        size: usize,
    ) -> Result<u64, MemoryError> {
        self.map_heap_allocation_aligned(heap, size, ALLOCATION_GRANULARITY)
    }

    pub(crate) fn map_heap_allocation_aligned(
        &mut self,
        heap: u64,
        size: usize,
        alignment: u64,
    ) -> Result<u64, MemoryError> {
        if !self.has_heap(heap) || alignment == 0 || !alignment.is_power_of_two() {
            return Err(MemoryError::AllocationFailed);
        }
        let commit = heap_commit(size);
        // Large heap blocks (movie frame buffers are tens of MiB per
        // plane set) go demand-backed sparse, mirroring the XMem and
        // VirtualAlloc overflow routes: the shared 64 MiB dense heap
        // budget would otherwise answer null for any single block (or
        // combination) above it. The region keeps `AllocationKind::Heap`
        // and its exact requested size, so heap size queries, release
        // and the sparse-resize branch in `resize_heap_allocation`
        // behave exactly as for a dense block; untouched pages read
        // zero and host bytes materialize on first nonzero write under
        // the Wave50 resident cap. On sparse-pool exhaustion this falls
        // through to the dense path, which budget-refuses as before.
        const DENSE_DIRECT_MAX: u64 = 4 << 20;
        if size > 0 && (commit as u64) > DENSE_DIRECT_MAX {
            if let Ok(base) = self.find_dynamic_base_aligned(commit, alignment)
                && self
                    .insert_wave49_sparse_retagged(
                        base,
                        commit,
                        MemoryPermissions::READ_WRITE,
                        AllocationKind::Heap(heap),
                    )
                    .is_ok()
            {
                self.heap_exact_bytes.insert((heap, base), size);
                return Ok(base);
            }
        }
        // A zero-size allocation commits nothing, so the free-span search
        // can hand back the base of a live same-heap block — and recording
        // the exact size there would overwrite that block's size. When
        // the candidate base already carries a nonzero same-heap record,
        // step above it. Sharing a base with a non-heap mapping or with
        // another empty marker remains allowed, as before.
        let requested = if size == 0 {
            let step = ALLOCATION_GRANULARITY.max(alignment);
            let mut candidate = self.find_dynamic_base_aligned(0, alignment)?;
            while self
                .heap_exact_bytes
                .get(&(heap, candidate))
                .is_some_and(|&exact| exact > 0)
            {
                let lower = candidate.checked_add(step).ok_or(MemoryError::Overflow)?;
                candidate = self.find_free_span(0, lower, u64::MAX, step)?;
            }
            candidate
        } else {
            0
        };
        let base = self.map_dynamic_allocation_aligned(
            requested,
            commit,
            MemoryPermissions::READ_WRITE,
            AllocationKind::Heap(heap),
            alignment,
        )?;
        self.heap_exact_bytes.insert((heap, base), size);
        Ok(base)
    }

    /// Host COM object vtable allocation: page-committed like a heap
    /// block and recorded in the exact-size table under PROCESS_HEAP
    /// (so heap size queries and the shared release path keep working),
    /// but accounted under AllocationKind::HostCom with its own budget.
    pub(crate) fn map_com_object_allocation(&mut self, size: usize) -> Result<u64, MemoryError> {
        let commit = heap_commit(size);
        let base = self.map_dynamic_allocation_aligned(
            0,
            commit,
            MemoryPermissions::READ_WRITE,
            AllocationKind::HostCom,
            ALLOCATION_GRANULARITY,
        )?;
        self.heap_exact_bytes.insert((PROCESS_HEAP, base), size);
        Ok(base)
    }

    /// Guest backing for an extended-form descriptor heap
    /// (`CreateDescriptorHeap` with a zero requested address and a byte
    /// span; see `heaps.rs`). Small spans keep the dense
    /// [`Self::map_com_object_allocation`] path exactly. Spans above
    /// 4 MiB commit no host bytes up front: one demand-backed Wave49
    /// region retagged to `HostCom` (see
    /// [`Self::insert_wave49_sparse_retagged`]), bounded by the Wave50
    /// logical pool at allocation and the resident pool at first
    /// nonzero write. A 1,245,184-slot heap is ~38 MiB; mapping it
    /// dense charged that much host memory before any descriptor was
    /// written.
    ///
    /// Ownership is unchanged from the dense path: the region sits at
    /// its exact base under `HostCom` with the exact requested size in
    /// `heap_exact_bytes` under `PROCESS_HEAP`, so
    /// `release_heap_allocation(PROCESS_HEAP, base)` (the heap release
    /// path's HostCom special case) and `heap_allocation_size` behave
    /// exactly as for a dense backing. If the sparse pools are
    /// exhausted, fall back to the dense mapping rather than failing
    /// heap creation the dense path would have admitted.
    pub(crate) fn map_descriptor_backing_allocation(
        &mut self,
        size: usize,
    ) -> Result<u64, MemoryError> {
        const DENSE_DIRECT_MAX: u64 = 4 << 20;
        let commit = heap_commit(size);
        if (commit as u64) <= DENSE_DIRECT_MAX {
            return self.map_com_object_allocation(size);
        }
        let base = self.find_dynamic_base_aligned(commit, ALLOCATION_GRANULARITY)?;
        match self.insert_wave49_sparse_retagged(
            base,
            commit,
            MemoryPermissions::READ_WRITE,
            AllocationKind::HostCom,
        ) {
            Ok(()) => {
                self.heap_exact_bytes.insert((PROCESS_HEAP, base), size);
                Ok(base)
            }
            Err(_) => self.map_com_object_allocation(size),
        }
    }

    /// Map the CPU-handle range of a synthetic/token descriptor heap at
    /// a fixed `base` (see `heaps.rs`), preserving `map_region`'s
    /// ownership kind (`ImageOrStatic`, `allocation_base == base`).
    /// Small ranges stay dense, where the `dense_read_span` fast paths
    /// (DBT probe, guest/host copies) apply. Ranges above 4 MiB become
    /// one demand-backed Wave49 region retagged to `ImageOrStatic`:
    /// those fast paths return `None` for Wave49 data and every caller
    /// already falls through to the checked read/write paths, and
    /// writes materialize pages one at a time under the Wave50 resident
    /// cap. There is no release path for these ranges today (dense or
    /// sparse): they live for the process lifetime, so a sparse range
    /// holds its Wave50 logical charge for that lifetime too. On sparse
    /// failure, fall back to dense `map_region` so the caller's
    /// best-effort semantics are unchanged.
    pub(crate) fn map_descriptor_heap_range(
        &mut self,
        base: u64,
        size: usize,
        permissions: MemoryPermissions,
    ) -> Result<(), MemoryError> {
        const DENSE_DIRECT_MAX: u64 = 4 << 20;
        if (size as u64) <= DENSE_DIRECT_MAX {
            return self.map_region(base, size, permissions);
        }
        match self.insert_wave49_sparse_retagged(
            base,
            size,
            permissions,
            AllocationKind::ImageOrStatic,
        ) {
            Ok(()) => Ok(()),
            Err(_) => self.map_region(base, size, permissions),
        }
    }

    fn map_dynamic_allocation(
        &mut self,
        requested_base: u64,
        size: usize,
        permissions: MemoryPermissions,
        allocation: AllocationKind,
    ) -> Result<u64, MemoryError> {
        self.map_dynamic_allocation_aligned(
            requested_base,
            size,
            permissions,
            allocation,
            ALLOCATION_GRANULARITY,
        )
    }

    fn map_dynamic_allocation_aligned(
        &mut self,
        requested_base: u64,
        size: usize,
        permissions: MemoryPermissions,
        allocation: AllocationKind,
        alignment: u64,
    ) -> Result<u64, MemoryError> {
        // Bound retained host storage independently for each allocation kind.
        let allocated = self.dynamic_bytes(allocation);
        const HEAP_REGION_LIMIT: usize = 262_144;
        if size > clxviii_dynamic_budget(allocation).saturating_sub(allocated)
            || (matches!(allocation, AllocationKind::Heap(_))
                && self.regions.len() >= HEAP_REGION_LIMIT
                // PHOENIX_V70_CAPACITY: guest shader warmups materialize
                // thousands of live COM objects (each a small heap-region
                // vtable allocation); the former 4096-region count bound
                // stopped pipeline creation with AllocationFailed while
                // the per-kind byte budget still has headroom. The byte
                // budget above remains the binding host-storage limit.
                && self
                    .regions
                    .iter()
                    .filter(|r| {
                        matches!(r.allocation, AllocationKind::Heap(_) | AllocationKind::HostCom)
                    })
                    .take(HEAP_REGION_LIMIT)
                    .count()
                    == HEAP_REGION_LIMIT)
        {
            return Err(MemoryError::AllocationFailed);
        }

        let base = if requested_base == 0 {
            self.find_dynamic_base_aligned(size, alignment)?
        } else {
            requested_base
        };
        self.insert_region(base, size, permissions, &[], allocation)?;
        Ok(base)
    }

    /// Host-backed (dense) bytes held by one allocation kind. The
    /// Virtual/XMem pair shares one budget, but only their dense bytes draw
    /// on it: demand-backed XMem overflow regions (`map_xmem_sparse_allocation`)
    /// commit nothing at allocation time and are bounded instead by the
    /// Wave50 logical pool at allocation and the resident pool at first
    /// write. The same dense-only rule now covers HostCom: large
    /// descriptor-heap backing (`map_descriptor_backing_allocation`)
    /// inserts demand-backed HostCom regions that must not charge the
    /// dense HostCom budget, or later small COM vtable allocations would
    /// be refused against bytes that hold no host storage. Heap follows
    /// the same dense-only rule for its own sparse overflow blocks
    /// (`map_heap_allocation_aligned`): they hold no dense host bytes
    /// and are bounded by the Wave50 logical pool instead. Other kinds
    /// are dense by construction and keep counting every region.
    fn dynamic_bytes(&self, allocation: AllocationKind) -> usize {
        self.regions
            .iter()
            .filter(|region| match allocation {
                AllocationKind::Heap(_) => {
                    matches!(region.allocation, AllocationKind::Heap(_))
                        && matches!(region.data, RegionData::Dense(_))
                }
                AllocationKind::Virtual | AllocationKind::Xmem => {
                    matches!(
                        region.allocation,
                        AllocationKind::Virtual | AllocationKind::Xmem
                    ) && matches!(region.data, RegionData::Dense(_))
                }
                AllocationKind::HostCom => {
                    region.allocation == AllocationKind::HostCom
                        && matches!(region.data, RegionData::Dense(_))
                }
                _ => region.allocation == allocation,
            })
            .map(|region| region.data.len())
            .sum()
    }

    fn find_dynamic_base(&self, size: usize) -> Result<u64, MemoryError> {
        self.find_dynamic_base_aligned(size, ALLOCATION_GRANULARITY)
    }

    fn find_dynamic_base_aligned(&self, size: usize, alignment: u64) -> Result<u64, MemoryError> {
        self.find_free_span(
            size as u64,
            0x0000_0003_0000_0000,
            u64::MAX,
            ALLOCATION_GRANULARITY.max(alignment),
        )
    }

    pub(crate) fn find_free_span(
        &self,
        size: u64,
        lower: u64,
        upper: u64,
        alignment: u64,
    ) -> Result<u64, MemoryError> {
        let mut base = lower
            .checked_next_multiple_of(alignment)
            .ok_or(MemoryError::Overflow)?;
        if size != 0 {
            // A collision rules out every aligned start up to the interval's
            // end, regardless of the other streams. Walk the large region
            // table without comparing three reservation heads per mapping.
            // Revisit each paused stream whenever another advances the cursor.
            // Empty requests still need the merged adjacency rules below.
            let mut regions = self
                .regions
                .iter()
                .map(|r| (r.base, r.base + r.data.len() as u64))
                .peekable();
            let mut modules = self.module_reservations.iter().copied().peekable();
            let mut sparse = self.wave48_sparse.iter().copied().peekable();
            let mut reservations = self
                .virtual_reservations
                .iter()
                .map(|r| (r.base, r.end))
                .peekable();
            fn advance(
                intervals: &mut std::iter::Peekable<impl Iterator<Item = (u64, u64)>>,
                mut base: u64,
                size: u64,
                alignment: u64,
            ) -> Result<u64, MemoryError> {
                while let Some(&(start, end)) = intervals.peek() {
                    if base.checked_add(size).ok_or(MemoryError::Overflow)? <= start {
                        break;
                    }
                    if base < end {
                        base = end
                            .checked_next_multiple_of(alignment)
                            .ok_or(MemoryError::Overflow)?;
                    }
                    intervals.next();
                }
                Ok(base)
            }
            loop {
                base = advance(&mut regions, base, size, alignment)?;
                let after_regions = base;
                base = advance(&mut modules, base, size, alignment)?;
                base = advance(&mut sparse, base, size, alignment)?;
                base = advance(&mut reservations, base, size, alignment)?;
                if base == after_regions {
                    return if base.checked_add(size).ok_or(MemoryError::Overflow)? <= upper {
                        Ok(base)
                    } else {
                        Err(MemoryError::AllocationFailed)
                    };
                }
            }
        }
        // Stream the same four base-sorted sources `occupied_intervals`
        // merges, coalescing overlapping and adjacent intervals on the
        // fly, and run the cursor walk over each completed interval as
        // soon as it is known. This avoids allocating the union Vec and
        // stops merging once a free span lies ahead of the next interval.
        let (mut region_index, mut module_index, mut wave48_index, mut virtual_index) =
            (0, 0, 0, 0);
        let mut merged: Option<(u64, u64)> = None;
        loop {
            // Next smallest start among the stream heads; ties keep the
            // earlier stream's head, as in `occupied_intervals`.
            let mut next: Option<(u64, u64)> = None;
            let mut advance = 0u8;
            if let Some(region) = self.regions.get(region_index) {
                let candidate = (region.base, region.base + region.data.len() as u64);
                if next.is_none_or(|current| candidate.0 < current.0) {
                    next = Some(candidate);
                    advance = 0;
                }
            }
            if let Some(&candidate) = self.module_reservations.get(module_index)
                && next.is_none_or(|current| candidate.0 < current.0)
            {
                next = Some(candidate);
                advance = 1;
            }
            if let Some(&candidate) = self.wave48_sparse.get(wave48_index)
                && next.is_none_or(|current| candidate.0 < current.0)
            {
                next = Some(candidate);
                advance = 2;
            }
            if let Some(reservation) = self.virtual_reservations.get(virtual_index) {
                let candidate = (reservation.base, reservation.end);
                if next.is_none_or(|current| candidate.0 < current.0) {
                    next = Some(candidate);
                    advance = 3;
                }
            }
            if let Some((start, end)) = next {
                match advance {
                    0 => region_index += 1,
                    1 => module_index += 1,
                    2 => wave48_index += 1,
                    _ => virtual_index += 1,
                }
                if let Some((_, last_end)) = merged.as_mut()
                    && start <= *last_end
                {
                    *last_end = (*last_end).max(end);
                    continue;
                }
            }
            // Streams exhausted, or `next` starts past the merged
            // interval: flush the completed interval through the walk.
            if let Some((interval_base, interval_end)) = merged.take() {
                let end = base.checked_add(size).ok_or(MemoryError::Overflow)?;
                if end <= interval_base {
                    break;
                }
                if base < interval_end {
                    base = interval_end
                        .checked_next_multiple_of(alignment)
                        .ok_or(MemoryError::Overflow)?;
                }
            }
            match next {
                Some(interval) => merged = Some(interval),
                None => break,
            }
        }
        let end = base.checked_add(size).ok_or(MemoryError::Overflow)?;
        if end > upper {
            return Err(MemoryError::AllocationFailed);
        }
        Ok(base)
    }

    pub(crate) fn resize_heap_allocation(
        &mut self,
        heap: u64,
        base: u64,
        size: usize,
        in_place_only: bool,
    ) -> Result<u64, MemoryError> {
        let index = self
            .regions
            .iter()
            .position(|region| {
                region.base == base && region.allocation == AllocationKind::Heap(heap)
            })
            .ok_or(MemoryError::UnmappedAddress(base))?;
        let previous = self.regions[index].data.len();
        let commit = heap_commit(size);
        // Demand-backed (sparse) heap block: `dense_mut` below would
        // panic on it, and its length is not part of the dense byte
        // total the budget check subtracts from. Shrinking inside the
        // committed span only re-records the exact size (the slack
        // stays mapped, as on the dense path); growing allocates a
        // replacement block first, copies the live span across in
        // bounded chunks, then releases the old block, so a failed
        // growth leaves the original allocation untouched.
        if matches!(self.regions[index].data, RegionData::Wave49 { .. }) {
            if commit <= previous {
                self.heap_exact_bytes.insert((heap, base), size);
                return Ok(base);
            }
            if in_place_only {
                return Err(MemoryError::AllocationFailed);
            }
            let destination =
                self.map_heap_allocation_aligned(heap, size, ALLOCATION_GRANULARITY)?;
            let copy_len = previous.min(commit);
            let mut done = 0usize;
            let mut chunk = [0u8; 65536];
            let copy_result = (|| {
                while done < copy_len {
                    let n = (copy_len - done).min(chunk.len());
                    self.read_bytes(base + done as u64, &mut chunk[..n])?;
                    self.write_bytes(destination + done as u64, &chunk[..n])?;
                    done += n;
                }
                Ok::<(), MemoryError>(())
            })();
            if copy_result.is_err() {
                self.release_heap_allocation(heap, destination);
                return Err(copy_result.unwrap_err());
            }
            self.release_heap_allocation(heap, base);
            return Ok(destination);
        }
        let other_bytes = self.dynamic_bytes(AllocationKind::Heap(heap)) - previous;
        if commit > MAX_DYNAMIC_BYTES - other_bytes {
            return Err(MemoryError::AllocationFailed);
        }

        if commit == previous {
            // Growth or shrink inside the same committed page needs no memory
            // operation at all: the slack stays committed, exactly as the
            // Windows heap keeps the arena page committed. Only the exact
            // requested size tracked for the heap APIs changes.
            self.heap_exact_bytes.insert((heap, base), size);
            return Ok(base);
        }

        let region_boundary = self
            .regions
            .get(index + 1)
            .map_or(u64::MAX, |next| next.base);
        let reservation_boundary = self
            .module_reservations
            .iter()
            .copied()
            .chain(self.wave48_sparse.iter().copied())
            .chain(self.virtual_reservations.iter().map(|r| (r.base, r.end)))
            .filter_map(|(reservation_base, reservation_end)| {
                if reservation_base <= base && base < reservation_end {
                    Some(base)
                } else {
                    (reservation_base > base).then_some(reservation_base)
                }
            })
            .min()
            .unwrap_or(u64::MAX);
        let boundary = region_boundary.min(reservation_boundary);
        let destination = if (commit as u64) <= boundary - base {
            base
        } else if in_place_only {
            return Err(MemoryError::AllocationFailed);
        } else {
            self.find_dynamic_base(commit)?
        };

        {
            let region = &mut self.regions[index];
            region
                .data
                .resize_dense(commit)
                .map_err(|_| MemoryError::AllocationFailed)?;
        }
        if destination != base {
            // Move the resized region to its new base, keeping the table
            // sorted by base (the insertion point mirrors `insert_region`)
            // instead of re-sorting the whole table.
            let mut region = self.regions.remove(index);
            region.base = destination;
            let position = self
                .regions
                .partition_point(|region| region.base <= destination);
            self.regions.insert(position, region);
        }
        self.heap_exact_bytes.remove(&(heap, base));
        self.heap_exact_bytes.insert((heap, destination), size);
        Ok(destination)
    }
}

#[cfg(test)]
mod xmem_budget_tests {
    use super::*;

    #[test]
    fn xmem_working_set_bytes_partitions_without_double_counting() {
        let mut memory = GuestMemory::new();
        assert_eq!(memory.xmem_working_set_bytes(), (0, 0));
        let heap = memory.map_heap_allocation(PROCESS_HEAP, 0x1000).unwrap();
        let virtual_base = memory
            .map_virtual_allocation(0, 0x2000, MemoryPermissions::READ_WRITE)
            .unwrap();
        let xmem_base = memory
            .map_xmem_allocation(0, 0x3000, MemoryPermissions::READ_WRITE)
            .unwrap();
        assert_eq!(memory.xmem_working_set_bytes(), (0x3000, 0x3000));
        assert!(memory.release_xmem_allocation(xmem_base));
        assert_eq!(memory.xmem_working_set_bytes(), (0x3000, 0));
        assert!(memory.release_heap_allocation(PROCESS_HEAP, heap));
        assert!(memory.release_virtual_allocation(virtual_base));
        assert_eq!(memory.xmem_working_set_bytes(), (0, 0));
    }

    #[test]
    fn xmem_aligned_allocation_honours_requested_alignment() {
        let mut memory = GuestMemory::new();
        let base = memory
            .map_xmem_allocation_aligned(0x1000, MemoryPermissions::READ_WRITE, 0x10_0000)
            .unwrap();
        assert_eq!(base % 0x10_0000, 0);
        assert_eq!(memory.xmem_working_set_bytes(), (0, 0x1000));
        assert!(memory.release_xmem_allocation(base));
        assert_eq!(memory.xmem_working_set_bytes(), (0, 0));
    }

    fn region_data(memory: &GuestMemory, base: u64) -> &RegionData {
        &memory
            .regions
            .iter()
            .find(|region| region.base == base)
            .expect("live region")
            .data
    }

    #[test]
    fn dense_resize_keeps_cached_length_exact() {
        // The cached length must follow the only dense resize site. A stale
        // cache would end the region early: the new tail would not resolve.
        let mut memory = GuestMemory::new();
        let base = memory.map_heap_allocation(PROCESS_HEAP, 0x1000).unwrap();
        let RegionData::Dense(bytes) = region_data(&memory, base) else {
            panic!("small heap block is dense");
        };
        assert_eq!((bytes.len(), bytes.guard().len()), (0x1000, 0x1000));

        memory.write_u32(base, 0xdead_beef).unwrap();
        let grown = memory
            .resize_heap_allocation(PROCESS_HEAP, base, 0x3000, true)
            .unwrap();
        assert_eq!(grown, base);
        let RegionData::Dense(bytes) = region_data(&memory, grown) else {
            panic!("resized heap block is dense");
        };
        assert_eq!((bytes.len(), bytes.guard().len()), (0x3000, 0x3000));

        // The whole grown span resolves through the ordinary lookup.
        assert_eq!(memory.read_u32(grown + 0x2ffc), Ok(0));
        memory.write_u32(grown + 0x2ffc, 0x1234_5678).unwrap();
        assert_eq!(memory.read_u32(grown + 0x2ffc), Ok(0x1234_5678));
        assert_eq!(memory.read_u32(grown), Ok(0xdead_beef));

        // Shrinking keeps the cache exact too.
        let shrunk = memory
            .resize_heap_allocation(PROCESS_HEAP, grown, 0x1000, true)
            .unwrap();
        assert_eq!(shrunk, grown);
        let RegionData::Dense(bytes) = region_data(&memory, shrunk) else {
            panic!("shrunk heap block is dense");
        };
        assert_eq!((bytes.len(), bytes.guard().len()), (0x1000, 0x1000));
        assert_eq!(memory.read_u32(shrunk), Ok(0xdead_beef));
    }

    #[test]
    fn xmem_dense_path_ignores_sparse_resident_cap() {
        // Dense bytes are already host-backed under the dynamic budget, so a
        // zero Wave50 resident allowance must not gate dense writes.
        let mut memory = GuestMemory::new();
        memory.wave50_limits = Some(Wave50Budget {
            logical: 4096,
            resident: 0,
        });
        let base = memory
            .map_xmem_allocation(0, 0x1000, MemoryPermissions::READ_WRITE)
            .unwrap();
        assert!(matches!(region_data(&memory, base), RegionData::Dense(_)));
        memory.write_u8(base, 0x5a).unwrap();
        assert_eq!(memory.read_u8(base), Ok(0x5a));
    }

    #[test]
    fn xmem_overflow_falls_back_to_sparse_without_exceeding_wave50_pools() {
        // Fill the shared Virtual/XMem dense budget exactly, then confirm
        // further XMem allocations succeed demand-backed while Virtual
        // allocations still fail, sparse logical use stops at the Wave50
        // logical cap, and first-write materialization stops atomically at
        // the resident cap (one 4 KiB page here).
        let budget = clxviii_dynamic_budget(AllocationKind::Xmem);
        let mut memory = GuestMemory::new();
        memory.wave50_limits = Some(Wave50Budget {
            logical: 0x3000,
            resident: W49_PAGE as u64,
        });
        // Fill the dense budget in <=4MiB chunks (allocations above
        // the dense-direct threshold route sparse by design).
        let mut dense_bases = Vec::new();
        let mut remaining = budget as u64;
        while remaining > 0 {
            let chunk = remaining.min(4 << 20) as usize;
            let base = memory
                .map_xmem_allocation(0, chunk, MemoryPermissions::READ_WRITE)
                .unwrap();
            dense_bases.push(base);
            remaining -= chunk as u64;
        }
        assert!(matches!(
            region_data(&memory, dense_bases[0]),
            RegionData::Dense(_)
        ));

        let sparse1 = memory
            .map_xmem_allocation(0, 0x2000, MemoryPermissions::READ_WRITE)
            .unwrap();
        assert!(matches!(
            region_data(&memory, sparse1),
            RegionData::Wave49 { .. }
        ));
        assert_eq!(memory.read_u8(sparse1 + 0x1fff), Ok(0));
        memory.write_u8(sparse1, 0x5a).unwrap();
        // Second page would exceed the one-page resident allowance: the
        // write fails whole, the untouched page still reads zero, and the
        // materialized page keeps its bytes.
        assert!(memory.write_u8(sparse1 + 4096, 0xa5).is_err());
        assert_eq!(memory.read_u8(sparse1 + 4096), Ok(0));
        assert_eq!(memory.read_u8(sparse1), Ok(0x5a));

        let sparse2 = memory
            .map_xmem_allocation_aligned(0x1000, MemoryPermissions::READ_WRITE, 0x10_0000)
            .unwrap();
        assert_eq!(sparse2 % 0x10_0000, 0);
        assert!(matches!(
            region_data(&memory, sparse2),
            RegionData::Wave49 { .. }
        ));
        // Logical sparse use accounts against the shared Wave50 pool;
        // resident use is only the one materialized page. Dense fill bytes
        // are not logical-pool bytes.
        assert_eq!(memory.wave50_xmem_usage(), (0x3000, W49_PAGE as u64));
        assert_eq!(memory.xmem_working_set_bytes(), (0, budget as u64 + 0x3000));

        // Logical pool full: the next overflow allocation is refused.
        assert!(
            memory
                .map_xmem_allocation(0, 0x1000, MemoryPermissions::READ_WRITE)
                .is_err()
        );
        // Virtual has no sparse overflow path and still fails at the dense
        // budget; a zero-size XMem marker still succeeds through dense.
        assert!(
            memory
                .map_virtual_allocation(0, 0x1000, MemoryPermissions::READ_WRITE)
                .is_err()
        );
        assert!(
            memory
                .map_xmem_allocation(0, 0, MemoryPermissions::READ_WRITE)
                .is_ok()
        );

        // Releasing sparse2 frees logical room; a caller-requested base is
        // honoured on the sparse path exactly as on the dense path.
        assert!(memory.release_xmem_allocation(sparse2));
        const REQUESTED: u64 = 0x0000_0005_0000_0000;
        let requested = memory
            .map_xmem_allocation(REQUESTED, 0x1000, MemoryPermissions::READ_WRITE)
            .unwrap();
        assert_eq!(requested, REQUESTED);
        assert!(matches!(
            region_data(&memory, requested),
            RegionData::Wave49 { .. }
        ));

        // Release is by exact XMem base and drops logical + resident use.
        assert!(memory.release_xmem_allocation(sparse1));
        assert!(!memory.release_xmem_allocation(sparse1));
        assert!(memory.read_u8(sparse1).is_err());
        assert_eq!(memory.wave50_xmem_usage(), (0x1000, 0));
        for base in dense_bases {
            assert!(memory.release_xmem_allocation(base));
        }
    }

    #[test]
    fn descriptor_backing_small_stays_dense_and_large_is_sparse_hostcom() {
        let mut memory = GuestMemory::new();
        memory.wave50_limits = Some(Wave50Budget {
            logical: 64 * 1024 * 1024,
            resident: 16 * 1024 * 1024,
        });

        // Small backing keeps the exact dense COM-object path.
        let small = memory.map_descriptor_backing_allocation(0x1000).unwrap();
        assert!(matches!(region_data(&memory, small), RegionData::Dense(_)));
        assert_eq!(
            memory.heap_allocation_size(PROCESS_HEAP, small),
            Some(0x1000)
        );
        assert!(memory.release_heap_allocation(PROCESS_HEAP, small));
        assert!(!memory.release_heap_allocation(PROCESS_HEAP, small));

        // Large backing (>4 MiB commit) is one demand-backed HostCom
        // region: no host bytes up front, exact size recorded under
        // PROCESS_HEAP, far bytes read zero, and the heap release path
        // frees it by exact base exactly once (dropping the logical
        // charge).
        let size = 0x500123usize;
        let commit = heap_commit(size);
        let large = memory.map_descriptor_backing_allocation(size).unwrap();
        assert!(matches!(
            region_data(&memory, large),
            RegionData::Wave49 { .. }
        ));
        assert_eq!(memory.dynamic_bytes(AllocationKind::HostCom), 0);
        assert_eq!(memory.heap_allocation_size(PROCESS_HEAP, large), Some(size));
        assert_eq!(memory.wave50_xmem_usage().0, commit as u64);
        assert_eq!(memory.read_u8(large + commit as u64 - 1), Ok(0));
        memory.write_u8(large + commit as u64 - 1, 0xa5).unwrap();
        assert_eq!(memory.read_u8(large + commit as u64 - 1), Ok(0xa5));
        // Sparse regions have no dense fast path.
        assert!(memory.dense_read_span(large, 8).is_none());
        assert!(memory.release_heap_allocation(PROCESS_HEAP, large));
        assert!(!memory.release_heap_allocation(PROCESS_HEAP, large));
        assert_eq!(memory.heap_allocation_size(PROCESS_HEAP, large), None);
        assert_eq!(memory.wave50_xmem_usage(), (0, 0));
    }

    #[test]
    fn descriptor_heap_range_small_stays_dense_and_large_is_sparse() {
        let mut memory = GuestMemory::new();
        memory.wave50_limits = Some(Wave50Budget {
            logical: 64 * 1024 * 1024,
            resident: 16 * 1024 * 1024,
        });

        // Small synthetic/token range: dense, dense fast path applies.
        memory
            .map_descriptor_heap_range(0x5000_0000_0000, 0x2000, MemoryPermissions::READ_WRITE)
            .unwrap();
        assert!(matches!(
            region_data(&memory, 0x5000_0000_0000),
            RegionData::Dense(_)
        ));
        assert!(memory.dense_read_span(0x5000_0000_0000, 8).is_some());
        // The writable span names the guest word's own host address, so a
        // word-keyed wait can target it; a store through it is visible to
        // the guest memory API.
        let (host, guest_base, _) = memory.dense_write_span(0x5000_0000_0000, 8).unwrap();
        assert_eq!(guest_base, 0x5000_0000_0000);
        // SAFETY: the span was proved dense, writable and inside the region,
        // and nothing mutates the memory while the pointer is used.
        unsafe { *host = 0x5a };
        assert_eq!(memory.read_u8(0x5000_0000_0000), Ok(0x5a));

        // Large range: demand-backed, far slot writable/readable, no
        // dense fast path, allocation identity stays at the exact base.
        let base = 0x6000_0000_0000u64;
        let size = 0x500000usize;
        memory
            .map_descriptor_heap_range(base, size, MemoryPermissions::READ_WRITE)
            .unwrap();
        assert!(matches!(
            region_data(&memory, base),
            RegionData::Wave49 { .. }
        ));
        assert!(memory.dense_read_span(base, 8).is_none());
        assert_eq!(memory.read_u8(base + size as u64 - 1), Ok(0));
        memory.write_u8(base + size as u64 - 1, 0x5a).unwrap();
        assert_eq!(memory.read_u8(base + size as u64 - 1), Ok(0x5a));
        let info = memory.committed_region_info(base).unwrap();
        assert_eq!(info.base, base);
        assert_eq!(info.allocation_base, base);
        assert_eq!(info.end, base + size as u64);
    }

    #[test]
    fn heap_large_block_is_sparse_exact_sized_and_resizable() {
        let mut memory = GuestMemory::new();
        memory.wave50_limits = Some(Wave50Budget {
            logical: 512 * 1024 * 1024,
            resident: 64 * 1024 * 1024,
        });
        // A 32 MiB heap block (one 3840x2160-class plane set) routes
        // demand-backed sparse instead of charging the 64 MiB dense
        // heap budget, keeps its exact requested size, reads zero
        // where untouched, and round-trips a written tail span.
        let size = 0x200_0000usize;
        let base = memory.map_heap_allocation(PROCESS_HEAP, size).unwrap();
        assert_eq!(base % ALLOCATION_GRANULARITY, 0);
        assert!(matches!(
            region_data(&memory, base),
            RegionData::Wave49 { .. }
        ));
        assert_eq!(memory.dynamic_bytes(AllocationKind::Heap(PROCESS_HEAP)), 0);
        assert_eq!(memory.heap_allocation_size(PROCESS_HEAP, base), Some(size));
        assert_eq!(memory.read_u64(base), Ok(0));
        memory
            .write_u64(base + size as u64 - 8, 0x1122_3344_5566_7788)
            .unwrap();
        assert_eq!(
            memory.read_u64(base + size as u64 - 8),
            Ok(0x1122_3344_5566_7788)
        );
        // The dense budget is not charged: a second large block fits.
        let second = memory.map_heap_allocation(PROCESS_HEAP, size).unwrap();
        assert_ne!(second, base);
        // Shrink inside the committed span keeps the base and records
        // the new exact size.
        assert_eq!(
            memory
                .resize_heap_allocation(PROCESS_HEAP, base, 0x1000, false)
                .unwrap(),
            base
        );
        assert_eq!(
            memory.heap_allocation_size(PROCESS_HEAP, base),
            Some(0x1000)
        );
        // Growth past the span allocates anew and copies the live
        // bytes, including the previously written tail.
        let grown = memory
            .resize_heap_allocation(PROCESS_HEAP, base, size + 0x1000, false)
            .unwrap();
        assert_ne!(grown, base);
        assert_eq!(grown % ALLOCATION_GRANULARITY, 0);
        assert_eq!(
            memory.read_u64(grown + size as u64 - 8),
            Ok(0x1122_3344_5566_7788)
        );
        assert_eq!(
            memory.heap_allocation_size(PROCESS_HEAP, grown),
            Some(size + 0x1000)
        );
        // In-place-only growth of a sparse block fails closed and
        // leaves the block live.
        assert!(
            memory
                .resize_heap_allocation(PROCESS_HEAP, grown, size + 0x2000, true)
                .is_err()
        );
        assert!(memory.release_heap_allocation(PROCESS_HEAP, grown));
        assert!(!memory.release_heap_allocation(PROCESS_HEAP, grown));
        assert!(memory.release_heap_allocation(PROCESS_HEAP, second));
        assert_eq!(memory.wave50_xmem_usage(), (0, 0));
    }

    #[test]
    fn occupied_intervals_merges_sorted_streams_on_unsorted_by_end_fixtures() {
        let mut memory = GuestMemory::new();
        // Long region followed by an empty marker at the same base: the
        // region stream is base-sorted but its ends go long -> short.
        memory
            .map_region(0x1_0000, 0x3000, MemoryPermissions::READ_WRITE)
            .unwrap();
        memory
            .map_region(0x1_0000, 0, MemoryPermissions::READ_WRITE)
            .unwrap();
        // Adjacent region, a reservation overlapping its tail and
        // extending past the disjoint region, and an isolated empty
        // marker (kept as its own empty interval, as before).
        memory
            .map_region(0x1_3000, 0x1000, MemoryPermissions::READ_WRITE)
            .unwrap();
        memory
            .map_region(0x2_0000, 0x1000, MemoryPermissions::READ_WRITE)
            .unwrap();
        memory
            .reserve_module_image_span(0x1_3800, 0x2_0800)
            .unwrap();
        memory
            .map_region(0x2_8000, 0, MemoryPermissions::READ_WRITE)
            .unwrap();
        memory
            .map_region(0x3_0000, 0x1000, MemoryPermissions::READ_WRITE)
            .unwrap();
        assert_eq!(
            memory.occupied_intervals(),
            vec![
                (0x1_0000, 0x2_1000),
                (0x2_8000, 0x2_8000),
                (0x3_0000, 0x3_1000),
            ]
        );
    }

    #[test]
    fn insert_region_neighbour_check_matches_full_scan_cases() {
        const BASE: u64 = 0x0000_0003_0000_0000;
        // Equal-base group with descending ends: a 0x2000 mapping and an
        // empty heap marker at the same base grown to one 4 KiB commit.
        // The immediate predecessor (the heap marker) ends before
        // BASE+0x1800, but the mapping behind it still covers that
        // address, so the insertion must be refused.
        let mut memory = GuestMemory::new();
        memory
            .map_region_with_data(
                BASE,
                0x2000,
                MemoryPermissions::READ_EXECUTE,
                &[0x90; 0x2000],
            )
            .unwrap();
        let empty = memory.map_heap_allocation(PROCESS_HEAP, 0).unwrap();
        assert_eq!(empty, BASE);
        assert_eq!(
            memory.resize_heap_allocation(PROCESS_HEAP, empty, 0x10, true),
            Ok(BASE)
        );
        assert_eq!(
            memory.map_region(BASE + 0x1800, 0x100, MemoryPermissions::READ_WRITE),
            Err(MemoryError::OverlappingRegion {
                base: BASE + 0x1800,
                size: 0x100,
            })
        );
        // Adjacent to the longest group member's end is free.
        assert!(
            memory
                .map_region(BASE + 0x2000, 0x100, MemoryPermissions::READ_WRITE)
                .is_ok()
        );

        // An empty successor strictly inside the new span still blocks
        // it, while ending exactly at the empty marker is adjacent.
        let mut memory = GuestMemory::new();
        memory
            .map_region(BASE + 0x1000, 0, MemoryPermissions::READ_WRITE)
            .unwrap();
        assert!(
            memory
                .map_region(BASE, 0x2000, MemoryPermissions::READ_WRITE)
                .is_err()
        );
        let mut memory = GuestMemory::new();
        memory
            .map_region(BASE + 0x1000, 0, MemoryPermissions::READ_WRITE)
            .unwrap();
        assert!(
            memory
                .map_region(BASE, 0x1000, MemoryPermissions::READ_WRITE)
                .is_ok()
        );

        // An empty insertion at a live region's base is allowed; an
        // empty insertion strictly inside it is not.
        let mut memory = GuestMemory::new();
        memory
            .map_region(BASE, 0x1000, MemoryPermissions::READ_WRITE)
            .unwrap();
        assert!(
            memory
                .map_region(BASE, 0, MemoryPermissions::READ_WRITE)
                .is_ok()
        );
        assert!(
            memory
                .map_region(BASE + 0x800, 0, MemoryPermissions::READ_WRITE)
                .is_err()
        );
    }
}
