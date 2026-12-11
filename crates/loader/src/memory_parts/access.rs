impl GuestMemory {
    /// The first region, in table order, that ends after `address`: where
    /// every data access and the resolver start (#102). It is the region a
    /// scan from the front would find. The first [`FRONT_SCAN`] regions are checked in order, as
    /// that scan would; past them, the region is located by binary search.
    ///
    /// The table is sorted by base, and no region's base lies strictly
    /// inside another region. Every way the table changes keeps that true:
    /// `insert_region` refuses an overlap, which includes a base strictly
    /// inside a non-empty region; a dynamic base is placed outside every
    /// region, and only an empty allocation may share a base; a block grows
    /// in place only up to the base of the next region in the table; and
    /// removal keeps the order. Mappings may still overlap, but only when
    /// they share a base, which is what an empty heap block grown in place
    /// over the mapping at its base does.
    ///
    /// Let `b` be the largest base at or below `address`. A region with a
    /// smaller base cannot reach past `address`: it would then contain `b`.
    /// So the region found is the first of those based at `b` that ends
    /// after `address`, if there is one, or else the next region in the
    /// table, which starts above `address`.
    #[inline]
    fn first_ending_after(&self, address: u64) -> Option<(usize, &MappedRegion)> {
        let regions = &self.regions;
        let front = regions.len().min(FRONT_SCAN);
        let found = regions[..front]
            .iter()
            .enumerate()
            .find(|(_, region)| region.base + region.data.len() as u64 > address);
        if found.is_some() || regions.len() <= FRONT_SCAN {
            // Found, or the scan has seen every region.
            return found;
        }
        let index = self.search_ending_after(address)?;
        Some((index, &regions[index]))
    }

    /// [`Self::first_ending_after`] past the front of the table, kept out of
    /// line so that the front scan inlines into every access.
    #[inline(never)]
    fn search_ending_after(&self, address: u64) -> Option<usize> {
        let regions = &self.regions;
        let ends_after = |region: &MappedRegion| region.base + region.data.len() as u64 > address;
        let above = regions.partition_point(|region| region.base <= address);
        if let Some(last) = above.checked_sub(1) {
            // The regions based at `b` end at `above`; they are usually one.
            let base = regions[last].base;
            let mut group = last;
            while group > 0 && regions[group - 1].base == base {
                group -= 1;
            }
            if let Some(offset) = regions[group..above].iter().position(ends_after) {
                return Some(group + offset);
            }
        }
        (above < regions.len()).then_some(above)
    }

    pub(crate) fn check_write(&self, address: u64, size: usize) -> Result<(), MemoryError> {
        self.resolve(address, size, Some("write")).map(|_| ())
    }

    /// Resolve `[address, address + len)` to `(region index, offset, length)` pieces.
    ///
    /// An access may span adjacent regions, as it would span adjacent pages, but every
    /// byte must be mapped and every region must grant `required` (`None` bypasses
    /// permission checks for the loader). The whole range is checked before any byte
    /// is copied, so a failed access never partially reads or writes.
    ///
    /// A failed access reports the lowest address it may not touch, which is the
    /// start of the access only when its first byte fails. An access that begins in
    /// a mapped page and runs into an unmapped or forbidden one therefore reports
    /// the first byte of that page, as an x86 page fault reports the linear address
    /// that could not be translated or accessed.
    fn resolve(
        &self,
        address: u64,
        len: usize,
        required: Option<&'static str>,
    ) -> Result<Vec<(usize, usize, usize)>, MemoryError> {
        let end = address
            .checked_add(len as u64)
            .ok_or(MemoryError::Overflow)?;
        if len == 0 {
            return if self.regions.iter().any(|r| r.contains(address, 0)) {
                Ok(Vec::new())
            } else {
                Err(MemoryError::UnmappedAddress(address))
            };
        }
        let mut pieces = Vec::new();
        let mut cursor = address;
        // Every region before this one ends at or before `address`, so the
        // loop below would skip it.
        let start = self
            .first_ending_after(address)
            .map_or(self.regions.len(), |(index, _)| index);
        for (index, region) in self.regions.iter().enumerate().skip(start) {
            let region_end = region.base + region.data.len() as u64;
            if region_end <= cursor {
                continue;
            }
            if region.base > cursor {
                break;
            }
            if region.guard && required.is_some() {
                return Err(MemoryError::PermissionViolation {
                    address: cursor,
                    required: "guard",
                });
            }
            // The permission kind is the last word of the required string:
            // callers pass either the bare kind or a descriptive spelling
            // like "condition write", which keeps the failure evidence
            // precise without losing the permission check itself.
            let permitted = match required {
                None => true,
                Some(text) if text.ends_with("read") => region.permissions.read,
                Some(text) if text.ends_with("write") => region.permissions.write,
                Some(_) => region.permissions.execute,
            };
            if let (false, Some(required)) = (permitted, required) {
                return Err(MemoryError::PermissionViolation {
                    address: cursor,
                    required,
                });
            }
            let take = (end.min(region_end) - cursor) as usize;
            pieces.push((index, (cursor - region.base) as usize, take));
            cursor += take as u64;
            if cursor == end {
                return Ok(pieces);
            }
        }
        Err(MemoryError::UnmappedAddress(cursor))
    }

    fn read_checked(
        &self,
        address: u64,
        dst: &mut [u8],
        required: Option<&'static str>,
    ) -> Result<(), MemoryError> {
        let mut done = 0;
        for (index, offset, take) in self.resolve(address, dst.len(), required)? {
            self.regions[index]
                .data
                .read(offset, &mut dst[done..done + take]);
            done += take;
        }
        Ok(())
    }

    fn write_checked(
        &mut self,
        address: u64,
        src: &[u8],
        required: Option<&'static str>,
    ) -> Result<(), MemoryError> {
        let pieces = self.resolve(address, src.len(), required)?;
        let mut done = 0;
        let mut new_pages = 0u64;
        for &(index, offset, take) in &pieces {
            new_pages = new_pages
                .checked_add(
                    self.regions[index]
                        .data
                        .wave50_new_pages(offset, &src[done..done + take]),
                )
                .ok_or(MemoryError::Overflow)?;
            done += take;
        }
        self.wave50_check_new_pages(new_pages)?;
        done = 0;
        for (index, offset, take) in pieces {
            self.regions[index]
                .data
                .write(offset, &src[done..done + take]);
            done += take;
        }
        Ok(())
    }

    /// True only for a nonempty writable span entirely backed by sparse
    /// committed memory. Ordinary mappings keep the CRT transfer policy.
    pub(crate) fn is_sparse_fill_span(&self, address: u64, len: u64) -> bool {
        let Ok(len) = usize::try_from(len) else {
            return false;
        };
        len != 0
            && self
                .resolve(address, len, Some("write"))
                .is_ok_and(|pieces| {
                    !pieces.is_empty()
                        && pieces.iter().all(|&(index, _, _)| {
                            self.regions[index].allocation == AllocationKind::Wave49Committed
                        })
                })
    }

    /// Fill guest memory without allocating a temporary buffer of guest-selected size.
    /// Validate every destination byte and preflight new sparse backing before
    /// modifying anything, including when the fill crosses region boundaries.
    pub(crate) fn wave51_fill_bytes(
        &mut self,
        address: u64,
        len: u64,
        byte: u8,
    ) -> Result<(), MemoryError> {
        if len == 0 {
            return Ok(());
        }
        let len = usize::try_from(len).map_err(|_| MemoryError::Overflow)?;
        let pieces = match self.resolve(address, len, Some("write")) {
            Ok(pieces) => pieces,
            Err(error) => {
                if let MemoryError::UnmappedAddress(at) = error {
                    self.write_fault = Some(at);
                }
                return Err(error);
            }
        };
        let mut needed = 0u64;
        for &(index, offset, take) in &pieces {
            needed = needed
                .checked_add(
                    self.regions[index]
                        .data
                        .wave51_fill_new_pages(offset, take, byte),
                )
                .ok_or(MemoryError::Overflow)?;
        }
        self.wave50_check_new_pages(needed)?;
        for (index, offset, take) in pieces {
            self.regions[index].data.wave51_fill(offset, take, byte);
        }
        Ok(())
    }

    /// Write raw bytes into guest memory at the specified address, checking permissions.
    pub fn write_bytes(&mut self, address: u64, src: &[u8]) -> Result<(), MemoryError> {
        if let Some((index, range)) = self.contiguous_region(address, src.len())
            && self.regions[index].permissions.write
            && !self.regions[index].guard
        {
            let new_pages = self.regions[index].data.wave50_new_pages(range.start, src);
            self.wave50_check_new_pages(new_pages)?;
            self.regions[index].data.write(range.start, src);
            return Ok(());
        }
        let result = self.write_checked(address, src, Some("write"));
        if let Err(MemoryError::UnmappedAddress(at)) = result {
            self.write_fault = Some(at);
        }
        result
    }

    /// Return whether the complete span is writable without mutating it.
    pub(crate) fn can_write(&self, address: u64, len: usize) -> bool {
        self.resolve(address, len, Some("write")).is_ok()
    }

    /// Return whether the complete span is readable without mutating it.
    pub(crate) fn can_read(&self, address: u64, len: usize) -> bool {
        self.resolve(address, len, Some("read")).is_ok()
    }

    /// Validate a complete guest span without mutating it, preserving the
    /// exact unmapped, permission or overflow error from the shared resolver.
    pub(crate) fn validate_access(
        &self,
        address: u64,
        len: usize,
        required: &'static str,
    ) -> Result<(), MemoryError> {
        self.resolve(address, len, Some(required)).map(|_| ())
    }

    /// Read raw bytes from guest memory at the specified address, checking permissions.
    pub fn read_bytes(&self, address: u64, dst: &mut [u8]) -> Result<(), MemoryError> {
        if let Some((index, range)) = self.contiguous_region(address, dst.len())
            && self.regions[index].permissions.read
            && !self.regions[index].guard
        {
            self.regions[index].data.read(range.start, dst);
            return Ok(());
        }
        self.read_checked(address, dst, Some("read"))
    }

    // Only the first eligible mapping may supply the whole span. Otherwise
    // the checked resolver must preserve split-access and overlap priority.
    fn contiguous_region(&self, address: u64, len: usize) -> Option<(usize, Range<usize>)> {
        let (index, region) = self.first_ending_after(address)?;
        let offset = usize::try_from(address.checked_sub(region.base)?).ok()?;
        let end = offset.checked_add(len)?;
        (end <= region.data.len()).then_some((index, offset..end))
    }

    /// Read an instruction byte from guest memory, verifying execute permission.
    pub fn fetch_instruction_byte(&self, address: u64) -> Result<u8, MemoryError> {
        address.checked_add(1).ok_or(MemoryError::Overflow)?;
        // Instruction fetch keeps the scan from the front (#102). Every form
        // of the search tried here made the translator's decoding 7-10 %
        // slower in `dbt_bench`, where the table has three regions; a
        // program's code is usually in its image, near the front.
        let region = self
            .regions
            .iter()
            .find(|region| region.base + region.data.len() as u64 > address)
            .filter(|region| region.base <= address)
            .ok_or(MemoryError::UnmappedAddress(address))?;
        if region.guard {
            return Err(MemoryError::PermissionViolation {
                address,
                required: "guard",
            });
        }
        if !region.permissions.execute {
            return Err(MemoryError::PermissionViolation {
                address,
                required: "execute",
            });
        }
        let mut byte = [0u8; 1];
        region
            .data
            .read((address - region.base) as usize, &mut byte);
        Ok(byte[0])
    }

    /// Read a 64-bit integer (little endian) from guest memory.
    pub fn read_u64(&self, address: u64) -> Result<u64, MemoryError> {
        let mut buf = [0u8; 8];
        self.read_bytes(address, &mut buf)?;
        Ok(u64::from_le_bytes(buf))
    }

    /// Read a 64-bit integer ignoring region read permissions (e.g. loader/relocation phase).
    pub fn read_u64_bypass(&self, address: u64) -> Result<u64, MemoryError> {
        let mut buf = [0u8; 8];
        self.read_checked(address, &mut buf, None)?;
        Ok(u64::from_le_bytes(buf))
    }

    /// Write a 64-bit integer (little endian) to guest memory.
    pub fn write_u64(&mut self, address: u64, value: u64) -> Result<(), MemoryError> {
        self.write_bytes(address, &value.to_le_bytes())
    }

    /// Write a 64-bit integer ignoring region write permissions (e.g. loader/relocation phase).
    pub fn write_u64_bypass(&mut self, address: u64, value: u64) -> Result<(), MemoryError> {
        self.write_checked(address, &value.to_le_bytes(), None)
    }

    /// Read a 32-bit integer (little endian) from guest memory.
    pub fn read_u32(&self, address: u64) -> Result<u32, MemoryError> {
        let mut buf = [0u8; 4];
        self.read_bytes(address, &mut buf)?;
        Ok(u32::from_le_bytes(buf))
    }

    /// Write a 32-bit integer (little endian) to guest memory.
    pub fn write_u32(&mut self, address: u64, value: u32) -> Result<(), MemoryError> {
        self.write_bytes(address, &value.to_le_bytes())
    }

    /// Write a 32-bit integer ignoring region write permissions (e.g. loader/relocation phase).
    pub fn write_u32_bypass(&mut self, address: u64, value: u32) -> Result<(), MemoryError> {
        self.write_checked(address, &value.to_le_bytes(), None)
    }

    /// Read a single byte from guest memory.
    pub fn read_u8(&self, address: u64) -> Result<u8, MemoryError> {
        let mut buf = [0u8; 1];
        self.read_bytes(address, &mut buf)?;
        Ok(buf[0])
    }

    /// Write a single byte to guest memory.
    pub fn write_u8(&mut self, address: u64, value: u8) -> Result<(), MemoryError> {
        self.write_bytes(address, &[value])
    }

    /// Read a 16-bit little-endian integer from guest memory.
    pub fn read_u16(&self, address: u64) -> Result<u16, MemoryError> {
        let mut buf = [0u8; 2];
        self.read_bytes(address, &mut buf)?;
        Ok(u16::from_le_bytes(buf))
    }

    /// Write a 16-bit little-endian integer to guest memory.
    pub fn write_u16(&mut self, address: u64, value: u16) -> Result<(), MemoryError> {
        self.write_bytes(address, &value.to_le_bytes())
    }

    pub(crate) fn guest_read_bytes(
        &mut self,
        address: u64,
        dst: &mut [u8],
    ) -> Result<(), MemoryError> {
        match self.read_bytes(address, dst) {
            Err(MemoryError::PermissionViolation {
                address: fault,
                required: "guard",
            }) => {
                self.consume_guard_page(fault);
                Err(MemoryError::PermissionViolation {
                    address: fault,
                    required: "guard",
                })
            }
            other => other,
        }
    }

    pub(crate) fn guest_write_bytes(
        &mut self,
        address: u64,
        src: &[u8],
    ) -> Result<(), MemoryError> {
        match self.write_bytes(address, src) {
            Err(MemoryError::PermissionViolation {
                address: fault,
                required: "guard",
            }) => {
                self.consume_guard_page(fault);
                Err(MemoryError::PermissionViolation {
                    address: fault,
                    required: "guard",
                })
            }
            other => other,
        }
    }

    pub(crate) fn guest_read_u8(&mut self, address: u64) -> Result<u8, MemoryError> {
        let mut buf = [0u8; 1];
        self.guest_read_bytes(address, &mut buf)?;
        Ok(buf[0])
    }

    pub(crate) fn guest_read_u16(&mut self, address: u64) -> Result<u16, MemoryError> {
        let mut buf = [0u8; 2];
        self.guest_read_bytes(address, &mut buf)?;
        Ok(u16::from_le_bytes(buf))
    }

    pub(crate) fn guest_read_u32(&mut self, address: u64) -> Result<u32, MemoryError> {
        let mut buf = [0u8; 4];
        self.guest_read_bytes(address, &mut buf)?;
        Ok(u32::from_le_bytes(buf))
    }

    pub(crate) fn guest_read_u64(&mut self, address: u64) -> Result<u64, MemoryError> {
        let mut buf = [0u8; 8];
        self.guest_read_bytes(address, &mut buf)?;
        Ok(u64::from_le_bytes(buf))
    }

    pub(crate) fn guest_write_u8(&mut self, address: u64, value: u8) -> Result<(), MemoryError> {
        self.guest_write_bytes(address, &[value])
    }

    pub(crate) fn guest_write_u16(&mut self, address: u64, value: u16) -> Result<(), MemoryError> {
        self.guest_write_bytes(address, &value.to_le_bytes())
    }

    pub(crate) fn guest_write_u32(&mut self, address: u64, value: u32) -> Result<(), MemoryError> {
        self.guest_write_bytes(address, &value.to_le_bytes())
    }

    pub(crate) fn guest_write_u64(&mut self, address: u64, value: u64) -> Result<(), MemoryError> {
        self.guest_write_bytes(address, &value.to_le_bytes())
    }

    /// Clear the one-shot `PAGE_GUARD` marker on the 4 KiB page containing
    /// `fault_address`, splitting a multi-page guarded region if necessary.
    pub(crate) fn consume_guard_page(&mut self, fault_address: u64) -> bool {
        let page_start = fault_address & !(SPARSE_PAGE_SIZE as u64 - 1);
        let page_end = page_start + SPARSE_PAGE_SIZE as u64;
        let Some(index) = self.regions.iter().position(|region| {
            region.guard
                && region.base <= fault_address
                && fault_address < region.base + region.data.len() as u64
        }) else {
            return false;
        };
        let region_end = self.regions[index].base + self.regions[index].data.len() as u64;
        if self.regions[index].base >= page_start && region_end <= page_end {
            self.regions[index].guard = false;
            return true;
        }
        let region = self.regions.remove(index);
        let base = region.base;
        let allocation = region.allocation;
        let allocation_base = region.allocation_base;
        let allocation_protect = region.allocation_protect;
        let permissions = region.permissions;
        let RegionData::Dense(data) = region.data else {
            self.regions.insert(index, region);
            return false;
        };
        let middle_start = page_start.max(base);
        let middle_end = page_end.min(region_end);
        let mut pieces = Vec::with_capacity(3);
        let mut push_piece = |piece_base: u64, offset: usize, len: usize, piece_guard: bool| {
            if len != 0 {
                pieces.push(MappedRegion {
                    base: piece_base,
                    data: RegionData::Dense(data[offset..offset + len].to_vec()),
                    permissions,
                    guard: piece_guard,
                    allocation,
                    allocation_base,
                    allocation_protect,
                });
            }
        };
        let prefix_len = (middle_start - base) as usize;
        push_piece(base, 0, prefix_len, true);
        let middle_len = (middle_end - middle_start) as usize;
        push_piece(middle_start, prefix_len, middle_len, false);
        let suffix_len = (region_end - middle_end) as usize;
        push_piece(middle_end, prefix_len + middle_len, suffix_len, true);
        self.regions.splice(index..index, pieces);
        true
    }

    /// Host base pointer and guest span of the single dense region that
    /// wholly contains `[address, address + size)`, when that region is
    /// readable and not a guard region; `None` otherwise (including spans
    /// straddling into a following region). The pointer borrows the region's
    /// storage: callers must not mutate this `GuestMemory` in a way that
    /// moves dense bytes while using it. The DBT probe upholds that by
    /// caching the span only for the current block epoch.
    pub(crate) fn dense_read_span(&self, address: u64, size: u64) -> Option<(*const u8, u64, u64)> {
        let end = address.checked_add(size)?;
        let (_, region) = self.first_ending_after(address)?;
        let region_end = region.base + region.data.len() as u64;
        if region.guard || !region.permissions.read || address < region.base || end > region_end {
            return None;
        }
        let RegionData::Dense(bytes) = &region.data else {
            return None;
        };
        Some((bytes.as_ptr(), region.base, region_end))
    }
}
