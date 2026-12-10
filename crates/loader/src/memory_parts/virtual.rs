impl GuestMemory {
    pub(crate) fn virtual_reserve(
        &mut self,
        requested: u64,
        size: u64,
        allocation_protect: u32,
        requirements: Option<(u64, u64, u64)>,
    ) -> Result<u64, VirtualError> {
        const PAGE: u64 = SPARSE_PAGE_SIZE as u64;
        if size == 0 {
            return Err(VirtualError::InvalidParameter);
        }
        if self.virtual_reservations.len() >= MAX_VIRTUAL_RESERVATIONS {
            return Err(VirtualError::OutOfMemory);
        }
        let (base, end) = if let Some((lowest, highest, alignment)) = requirements {
            if requested != 0 {
                return Err(VirtualError::InvalidParameter);
            }
            let span = size
                .checked_next_multiple_of(PAGE)
                .ok_or(VirtualError::InvalidParameter)?;
            let lower = USER_MIN_ADDRESS.max(lowest);
            let upper = if highest == 0 {
                USER_MAX_END
            } else {
                highest
                    .checked_add(1)
                    .ok_or(VirtualError::InvalidParameter)?
                    .min(USER_MAX_END)
            };
            let align = if alignment == 0 {
                ALLOCATION_GRANULARITY
            } else {
                alignment
            };
            if lower >= upper {
                return Err(VirtualError::OutOfMemory);
            }
            let base = self
                .find_free_span(span, lower, upper, align)
                .map_err(|_| VirtualError::OutOfMemory)?;
            (base, base + span)
        } else if requested == 0 {
            let span = size
                .checked_next_multiple_of(PAGE)
                .ok_or(VirtualError::InvalidParameter)?;
            let base = self
                .find_free_span(
                    span,
                    0x0000_0003_0000_0000,
                    USER_MAX_END,
                    ALLOCATION_GRANULARITY,
                )
                .map_err(|_| VirtualError::OutOfMemory)?;
            (base, base + span)
        } else {
            let base = requested & !(ALLOCATION_GRANULARITY - 1);
            if base < USER_MIN_ADDRESS {
                return Err(VirtualError::InvalidAddress);
            }
            let end = requested
                .checked_add(size)
                .and_then(|e| e.checked_next_multiple_of(PAGE))
                .ok_or(VirtualError::InvalidParameter)?;
            if end > USER_MAX_END
                || self.first_region_overlap(base, end).is_some()
                || self.reservation_overlaps(base, end)
            {
                return Err(VirtualError::InvalidAddress);
            }
            (base, end)
        };
        let pos = self
            .virtual_reservations
            .partition_point(|entry| entry.base < base);
        self.virtual_reservations.insert(
            pos,
            VirtualReservation {
                base,
                end,
                allocation_protect,
            },
        );
        Ok(base)
    }

    pub(crate) fn virtual_commit(
        &mut self,
        requested: u64,
        size: u64,
        permissions: MemoryPermissions,
        guard: bool,
    ) -> Result<u64, VirtualError> {
        const PAGE: u64 = SPARSE_PAGE_SIZE as u64;
        if size == 0 {
            return Err(VirtualError::InvalidParameter);
        }
        if requested == 0 {
            return Err(VirtualError::InvalidAddress);
        }
        let start = requested & !(PAGE - 1);
        let end = requested
            .checked_add(size)
            .and_then(|e| e.checked_next_multiple_of(PAGE))
            .ok_or(VirtualError::InvalidParameter)?;
        let Some(reservation) = self
            .virtual_reservations
            .iter()
            .copied()
            .find(|r| r.base <= start && end <= r.end)
        else {
            return Err(VirtualError::InvalidAddress);
        };
        let mut gaps: Vec<(u64, u64)> = Vec::new();
        let mut cursor = start;
        for region in &self.regions {
            let region_end = region.base + region.data.len() as u64;
            if region.data.is_empty() || region_end <= cursor {
                continue;
            }
            if region.base >= end {
                break;
            }
            if region.allocation != AllocationKind::Virtual
                || region.allocation_base != reservation.base
            {
                return Err(VirtualError::InvalidAddress);
            }
            if region.base > cursor {
                gaps.push((cursor, region.base.min(end)));
            }
            cursor = cursor.max(region_end.min(end));
            if cursor == end {
                break;
            }
        }
        if cursor < end {
            gaps.push((cursor, end));
        }

        let new_bytes: u64 = gaps.iter().map(|&(a, b)| b - a).sum();
        let remaining = clxviii_dynamic_budget(AllocationKind::Virtual)
            .saturating_sub(self.dynamic_bytes(AllocationKind::Virtual)) as u64;
        if new_bytes > remaining {
            return Err(VirtualError::OutOfMemory);
        }

        let mut pending: Vec<(u64, Vec<u8>)> = Vec::with_capacity(gaps.len());
        for (gap_start, gap_end) in gaps {
            let len =
                usize::try_from(gap_end - gap_start).map_err(|_| VirtualError::OutOfMemory)?;
            let mut bytes = Vec::new();
            bytes
                .try_reserve_exact(len)
                .map_err(|_| VirtualError::OutOfMemory)?;
            bytes.resize(len, 0);
            pending.push((gap_start, bytes));
        }

        // Update protection on already-committed pages in [start, end) without
        // touching their bytes, splitting only when partially covered.
        if pending.len() != 1 || pending[0].0 != start || pending[0].1.len() as u64 != end - start {
            let regions = std::mem::take(&mut self.regions);
            let mut rebuilt = Vec::with_capacity(regions.len() + 2);
            for mut region in regions {
                let region_end = region.base + region.data.len() as u64;
                if region.data.is_empty()
                    || region.allocation != AllocationKind::Virtual
                    || region.allocation_base != reservation.base
                    || end <= region.base
                    || region_end <= start
                {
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
                let old_permissions = region.permissions;
                let old_guard = region.guard;
                let RegionData::Dense(data) = region.data else {
                    unreachable!("virtual allocations are dense");
                };
                let mut push_piece =
                    |piece_base: u64, offset: usize, len: usize, p: MemoryPermissions, g: bool| {
                        if len != 0 {
                            rebuilt.push(MappedRegion {
                                base: piece_base,
                                data: RegionData::Dense(data[offset..offset + len].to_vec()),
                                permissions: p,
                                guard: g,
                                allocation: AllocationKind::Virtual,
                                allocation_base: reservation.base,
                                allocation_protect: reservation.allocation_protect,
                            });
                        }
                    };
                let prefix_len = (middle_start - base) as usize;
                push_piece(base, 0, prefix_len, old_permissions, old_guard);
                let middle_len = (middle_end - middle_start) as usize;
                push_piece(middle_start, prefix_len, middle_len, permissions, guard);
                let suffix_len = (region_end - middle_end) as usize;
                push_piece(
                    middle_end,
                    prefix_len + middle_len,
                    suffix_len,
                    old_permissions,
                    old_guard,
                );
            }
            self.regions = rebuilt;
        }

        for (gap_start, bytes) in pending {
            let pos = self.regions.partition_point(|r| r.base <= gap_start);
            self.regions.insert(
                pos,
                MappedRegion {
                    base: gap_start,
                    data: RegionData::Dense(bytes),
                    permissions,
                    guard,
                    allocation: AllocationKind::Virtual,
                    allocation_base: reservation.base,
                    allocation_protect: reservation.allocation_protect,
                },
            );
        }
        Ok(start)
    }

    pub(crate) fn virtual_reserve_and_commit(
        &mut self,
        requested: u64,
        size: u64,
        allocation_protect: u32,
        permissions: MemoryPermissions,
        guard: bool,
        requirements: Option<(u64, u64, u64)>,
    ) -> Result<u64, VirtualError> {
        const PAGE: u64 = SPARSE_PAGE_SIZE as u64;
        if size == 0 {
            return Err(VirtualError::InvalidParameter);
        }
        let span = if requested == 0 {
            size.checked_next_multiple_of(PAGE)
                .ok_or(VirtualError::InvalidParameter)?
        } else {
            let base = requested & !(ALLOCATION_GRANULARITY - 1);
            let end = requested
                .checked_add(size)
                .and_then(|e| e.checked_next_multiple_of(PAGE))
                .ok_or(VirtualError::InvalidParameter)?;
            end - base
        };
        let remaining = clxviii_dynamic_budget(AllocationKind::Virtual)
            .saturating_sub(self.dynamic_bytes(AllocationKind::Virtual)) as u64;
        if span > remaining {
            return Err(VirtualError::OutOfMemory);
        }
        let base = self.virtual_reserve(requested, size, allocation_protect, requirements)?;
        let end = self
            .virtual_reservations
            .iter()
            .find(|r| r.base == base)
            .expect("inserted reservation")
            .end;
        if let Err(err) = self.virtual_commit(base, end - base, permissions, guard) {
            self.virtual_reservations.retain(|r| r.base != base);
            return Err(err);
        }
        Ok(base)
    }

    pub(crate) fn virtual_decommit(&mut self, address: u64, size: u64) -> Result<(), VirtualError> {
        const PAGE: u64 = SPARSE_PAGE_SIZE as u64;
        let (reservation_base, start, end) = if size == 0 {
            let Some(r) = self
                .virtual_reservations
                .iter()
                .find(|r| r.base == address)
                .copied()
            else {
                return Err(VirtualError::InvalidAddress);
            };
            (r.base, r.base, r.end)
        } else {
            let start = address & !(PAGE - 1);
            let end = address
                .checked_add(size)
                .and_then(|e| e.checked_next_multiple_of(PAGE))
                .ok_or(VirtualError::InvalidParameter)?;
            let Some(r) = self
                .virtual_reservations
                .iter()
                .find(|r| r.base <= start && end <= r.end)
                .copied()
            else {
                return Err(VirtualError::InvalidAddress);
            };
            (r.base, start, end)
        };

        let regions = std::mem::take(&mut self.regions);
        let mut rebuilt = Vec::with_capacity(regions.len() + 1);
        for region in regions {
            let region_end = region.base + region.data.len() as u64;
            if region.data.is_empty()
                || region.allocation != AllocationKind::Virtual
                || region.allocation_base != reservation_base
                || end <= region.base
                || region_end <= start
            {
                rebuilt.push(region);
                continue;
            }
            if start <= region.base && region_end <= end {
                continue;
            }
            let base = region.base;
            let permissions = region.permissions;
            let guard = region.guard;
            let allocation_protect = region.allocation_protect;
            let RegionData::Dense(data) = region.data else {
                unreachable!("virtual allocations are dense");
            };
            if base < start {
                let len = (start - base) as usize;
                rebuilt.push(MappedRegion {
                    base,
                    data: RegionData::Dense(data[..len].to_vec()),
                    permissions,
                    guard,
                    allocation: AllocationKind::Virtual,
                    allocation_base: reservation_base,
                    allocation_protect,
                });
            }
            if end < region_end {
                let offset = (end - base) as usize;
                rebuilt.push(MappedRegion {
                    base: end,
                    data: RegionData::Dense(data[offset..].to_vec()),
                    permissions,
                    guard,
                    allocation: AllocationKind::Virtual,
                    allocation_base: reservation_base,
                    allocation_protect,
                });
            }
        }
        self.regions = rebuilt;
        Ok(())
    }

    pub(crate) fn virtual_release(&mut self, address: u64, size: u64) -> Result<(), VirtualError> {
        if size != 0 {
            return Err(VirtualError::InvalidParameter);
        }
        let Some(pos) = self
            .virtual_reservations
            .iter()
            .position(|r| r.base == address)
        else {
            return Err(VirtualError::InvalidAddress);
        };
        self.virtual_reservations.remove(pos);
        self.regions.retain(|region| {
            !(region.allocation == AllocationKind::Virtual && region.allocation_base == address)
        });
        Ok(())
    }

    pub(crate) fn query_memory(&self, address: u64) -> Option<MemoryQueryInfo> {
        const PAGE: u64 = SPARSE_PAGE_SIZE as u64;
        const MEM_COMMIT: u32 = 0x1000;
        const MEM_RESERVE: u32 = 0x2000;
        const MEM_FREE: u32 = 0x10000;
        const MEM_PRIVATE: u32 = 0x2_0000;
        const MEM_MAPPED: u32 = 0x4_0000;
        const MEM_IMAGE: u32 = 0x0100_0000;

        let page = address & !(PAGE - 1);
        if page >= USER_MAX_END {
            return None;
        }
        let protect_bits = |permissions: MemoryPermissions, guard: bool| -> u32 {
            let base = match (permissions.read, permissions.write, permissions.execute) {
                (false, false, false) => 0x01,
                (true, false, false) => 0x02,
                (true, true, false) => 0x04,
                (true, false, true) => 0x20,
                (true, true, true) => 0x40,
                _ => 0,
            };
            if guard { base | 0x100 } else { base }
        };

        if let Some((index, first)) = self.first_ending_after(page)
            && first.base <= page
            && !first.data.is_empty()
        {
            let identity = self.allocation_identity(first);
            let mut end = first.base + first.data.len() as u64;
            for next in &self.regions[index + 1..] {
                if next.data.is_empty() {
                    continue;
                }
                if next.base != end
                    || next.allocation != first.allocation
                    || self.allocation_identity(next) != identity
                    || next.permissions != first.permissions
                    || next.guard != first.guard
                {
                    break;
                }
                end += next.data.len() as u64;
            }
            let protect = protect_bits(first.permissions, first.guard);
            let is_image = self.image_allocation_base(first).is_some();
            let kind = if is_image {
                MEM_IMAGE
            } else if first.allocation == AllocationKind::MappedView {
                MEM_MAPPED
            } else {
                MEM_PRIVATE
            };
            let (allocation_base, allocation_protect) = match first.allocation {
                AllocationKind::Virtual => self
                    .virtual_reservations
                    .iter()
                    .find(|r| r.base == identity)
                    .map_or((identity, protect), |r| (r.base, r.allocation_protect)),
                AllocationKind::MappedView => (first.allocation_base, first.allocation_protect),
                _ => (identity, protect),
            };
            return Some(MemoryQueryInfo {
                base: page,
                allocation_base,
                allocation_protect,
                region_size: end - page,
                state: MEM_COMMIT,
                protect,
                kind,
            });
        }

        if let Some(reservation) = self
            .virtual_reservations
            .iter()
            .find(|r| r.base <= page && page < r.end)
        {
            let next_committed = self
                .regions
                .iter()
                .filter(|r| !r.data.is_empty() && r.base > page && r.base < reservation.end)
                .map(|r| r.base)
                .min()
                .unwrap_or(reservation.end);
            return Some(MemoryQueryInfo {
                base: page,
                allocation_base: reservation.base,
                allocation_protect: reservation.allocation_protect,
                region_size: next_committed - page,
                state: MEM_RESERVE,
                protect: 0,
                kind: MEM_PRIVATE,
            });
        }

        if let Some(&(res_base, res_end)) = self
            .module_reservations
            .iter()
            .chain(self.wave48_sparse.iter())
            .find(|&&(b, e)| b <= page && page < e)
        {
            let next_committed = self
                .regions
                .iter()
                .filter(|r| !r.data.is_empty() && r.base > page && r.base < res_end)
                .map(|r| r.base)
                .min()
                .unwrap_or(res_end);
            return Some(MemoryQueryInfo {
                base: page,
                allocation_base: res_base,
                allocation_protect: 0x01,
                region_size: next_committed - page,
                state: MEM_RESERVE,
                protect: 0,
                kind: MEM_PRIVATE,
            });
        }

        let mut next_occupied = USER_MAX_END;
        for region in &self.regions {
            if !region.data.is_empty() && region.base > page {
                next_occupied = next_occupied.min(region.base);
                break;
            }
        }
        for &(res_base, _) in self
            .module_reservations
            .iter()
            .chain(self.wave48_sparse.iter())
        {
            if res_base > page {
                next_occupied = next_occupied.min(res_base);
            }
        }
        for r in &self.virtual_reservations {
            if r.base > page {
                next_occupied = next_occupied.min(r.base);
            }
        }
        Some(MemoryQueryInfo {
            base: page,
            allocation_base: 0,
            allocation_protect: 0,
            region_size: next_occupied - page,
            state: MEM_FREE,
            protect: 0x01,
            kind: 0,
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn map_view(
        &mut self,
        placed: u64,
        logical_len: usize,
        section_offset: u64,
        backing: Arc<Mutex<SparsePageStorage>>,
        permissions: MemoryPermissions,
        allocation_protect: u32,
        copy_on_write: bool,
    ) -> Result<u64, MemoryError> {
        let mapped_len = logical_len
            .max(1)
            .checked_next_multiple_of(SPARSE_PAGE_SIZE)
            .ok_or(MemoryError::Overflow)?;
        let base = if placed != 0 {
            if !placed.is_multiple_of(ALLOCATION_GRANULARITY) || placed < USER_MIN_ADDRESS {
                return Err(MemoryError::AllocationFailed);
            }
            let end = placed
                .checked_add(mapped_len as u64)
                .ok_or(MemoryError::Overflow)?;
            if end > USER_MAX_END {
                return Err(MemoryError::AllocationFailed);
            }
            if self.first_region_overlap(placed, end).is_some()
                || self.reservation_overlaps(placed, end)
            {
                return Err(MemoryError::OverlappingRegion {
                    base: placed,
                    size: mapped_len as u64,
                });
            }
            placed
        } else {
            self.find_free_span(
                mapped_len as u64,
                0x0000_0003_0000_0000,
                USER_MAX_END,
                ALLOCATION_GRANULARITY,
            )?
        };
        let pos = self.regions.partition_point(|r| r.base <= base);
        self.regions.insert(
            pos,
            MappedRegion {
                base,
                data: RegionData::MappedView {
                    logical_len,
                    mapped_len,
                    section_offset,
                    backing,
                    private_pages: copy_on_write.then(BTreeMap::new),
                },
                permissions,
                guard: false,
                allocation: AllocationKind::MappedView,
                allocation_base: base,
                allocation_protect,
            },
        );
        Ok(base)
    }

    pub(crate) fn unmap_view(&mut self, base: u64) -> bool {
        let before = self.regions.len();
        self.regions.retain(|region| {
            !(region.base == base && region.allocation == AllocationKind::MappedView)
        });
        self.regions.len() != before
    }

    pub(crate) fn view_logical_len(&self, base: u64) -> Option<usize> {
        self.regions.iter().find_map(|region| {
            if region.base == base
                && region.allocation == AllocationKind::MappedView
                && let RegionData::MappedView { logical_len, .. } = &region.data
            {
                return Some(*logical_len);
            }
            None
        })
    }
}
