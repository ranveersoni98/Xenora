/// Pieces of a resolved span, held on the stack for the overwhelmingly
/// common spans that touch at most [`RESOLVED_PIECES_INLINE`] regions and
/// spilling to a heap vector only beyond that. Replaces the per-access
/// `Vec` the resolver built on every read, write and validation.
enum ResolvedPieces {
    Inline {
        buf: [(usize, usize, usize); RESOLVED_PIECES_INLINE],
        len: usize,
    },
    Heap(Vec<(usize, usize, usize)>),
}

const RESOLVED_PIECES_INLINE: usize = 8;

impl ResolvedPieces {
    fn new() -> Self {
        Self::Inline {
            buf: [(0, 0, 0); RESOLVED_PIECES_INLINE],
            len: 0,
        }
    }

    fn push(&mut self, piece: (usize, usize, usize)) {
        match self {
            Self::Inline { buf, len } if *len < buf.len() => {
                buf[*len] = piece;
                *len += 1;
            }
            Self::Inline { buf, len } => {
                let mut pieces = Vec::with_capacity(*len + 1);
                pieces.extend_from_slice(&buf[..*len]);
                pieces.push(piece);
                *self = Self::Heap(pieces);
            }
            Self::Heap(pieces) => pieces.push(piece),
        }
    }

    fn as_slice(&self) -> &[(usize, usize, usize)] {
        match self {
            Self::Inline { buf, len } => &buf[..*len],
            Self::Heap(pieces) => pieces,
        }
    }

}

impl GuestMemory {
    /// The first region, in table order, that ends after `address`: where
    /// every data access and the resolver start (#102). It is the region a
    /// scan from the front would find. The first [`FRONT_SCAN`] regions are checked in order, as
    /// that scan would. Later regions use a checked hint before binary search.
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
        // Repeated heap and stack accesses often revisit the same page.
        // Relaxed ordering suffices because no mapping or data is published
        // through the hint. Only the first region at a given base can be
        // accepted here, preserving table order even for overlapping peers.
        use std::sync::atomic::Ordering::Relaxed;
        let page = (address >> 12) as usize;
        let hint = &self.region_hints.0[(page ^ (page >> 4)) & 15];
        let index = hint.load(Relaxed);
        if let Some(region) = regions.get(index)
            && region.base <= address
            && ends_after(region)
            && (index == 0 || regions[index - 1].base < region.base)
        {
            return Some(index);
        }
        let above = regions.partition_point(|region| region.base <= address);
        if let Some(last) = above.checked_sub(1) {
            // The regions based at `b` end at `above`; they are usually one.
            let base = regions[last].base;
            let mut group = last;
            while group > 0 && regions[group - 1].base == base {
                group -= 1;
            }
            if let Some(offset) = regions[group..above].iter().position(ends_after) {
                if offset == 0 {
                    hint.store(group, Relaxed);
                }
                return Some(group + offset);
            }
        }
        (above < regions.len()).then_some(above)
    }

    pub(crate) fn check_write(&self, address: u64, size: usize) -> Result<(), MemoryError> {
        self.resolve_validated(address, size, Some("write"))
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
    ///
    /// Two guest addresses for one span are not translated here by address
    /// arithmetic. They are two regions whose backing is the same store
    /// (`RegionData::PhoenixPhysical` views of one token, or shared
    /// `RegionData::MappedView` section backing), so resolving either
    /// address lands on the same bytes. The mapping that creates the
    /// second region is what makes the alias exist; an address with no
    /// such region faults instead of being rebased by a window delta.
    ///
    /// Walk the pieces of `[address, address + len)` in resolver order,
    /// invoking `on_piece(index, offset, take)` for each. This is the sole
    /// implementation of the resolution and fault rules documented on
    /// [`Self::resolve`]: validation-only callers pass a no-op visitor and
    /// materialize nothing, while copying callers collect the pieces into
    /// [`ResolvedPieces`] so the whole span is still checked before any
    /// byte is copied.
    fn walk_pieces<F>(
        &self,
        address: u64,
        len: usize,
        required: Option<&'static str>,
        mut on_piece: F,
    ) -> Result<(), MemoryError>
    where
        F: FnMut(usize, usize, usize),
    {
        let end = address
            .checked_add(len as u64)
            .ok_or(MemoryError::Overflow)?;
        if len == 0 {
            return if self.regions.iter().any(|r| r.contains(address, 0)) {
                Ok(())
            } else {
                Err(MemoryError::UnmappedAddress(address))
            };
        }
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
            on_piece(index, (cursor - region.base) as usize, take);
            cursor += take as u64;
            if cursor == end {
                return Ok(());
            }
        }
        Err(MemoryError::UnmappedAddress(cursor))
    }

    /// [`Self::walk_pieces`] collecting into a heap piece list. Retained
    /// for the callers outside this file (heap protection ranges and the
    /// resolver-equivalence test) whose `Vec` result type is part of
    /// their contract; the hot access paths below use
    /// [`Self::resolve_stacked`] instead.
    fn resolve(
        &self,
        address: u64,
        len: usize,
        required: Option<&'static str>,
    ) -> Result<Vec<(usize, usize, usize)>, MemoryError> {
        let mut pieces = Vec::new();
        self.walk_pieces(address, len, required, |index, offset, take| {
            pieces.push((index, offset, take));
        })?;
        Ok(pieces)
    }

    /// [`Self::walk_pieces`] collecting into a stack-backed piece list:
    /// no heap allocation unless the span crosses more than
    /// [`RESOLVED_PIECES_INLINE`] regions.
    fn resolve_stacked(
        &self,
        address: u64,
        len: usize,
        required: Option<&'static str>,
    ) -> Result<ResolvedPieces, MemoryError> {
        let mut pieces = ResolvedPieces::new();
        self.walk_pieces(address, len, required, |index, offset, take| {
            pieces.push((index, offset, take));
        })?;
        Ok(pieces)
    }

    /// Validate a span with the resolver's exact rules and faults without
    /// materializing its piece list.
    fn resolve_validated(
        &self,
        address: u64,
        len: usize,
        required: Option<&'static str>,
    ) -> Result<(), MemoryError> {
        self.walk_pieces(address, len, required, |_, _, _| {})
    }

    fn read_checked(
        &self,
        address: u64,
        dst: &mut [u8],
        required: Option<&'static str>,
    ) -> Result<(), MemoryError> {
        let pieces = self.resolve_stacked(address, dst.len(), required)?;
        let mut done = 0;
        for &(index, offset, take) in pieces.as_slice() {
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
        let pieces = self.resolve_stacked(address, src.len(), required)?;
        let mut done = 0;
        let mut new_pages = 0u64;
        for &(index, offset, take) in pieces.as_slice() {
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
        for &(index, offset, take) in pieces.as_slice() {
            self.regions[index]
                .data
                .write(offset, &src[done..done + take]);
            done += take;
        }
        crate::graphics::note_cpu_store(self, address, src.len());
        Ok(())
    }

    /// True only for a nonempty writable span entirely backed by sparse
    /// committed memory. Ordinary mappings keep the CRT transfer policy.
    pub(crate) fn is_sparse_fill_span(&self, address: u64, len: u64) -> bool {
        let Ok(len) = usize::try_from(len) else {
            return false;
        };
        if len == 0 {
            return false;
        }
        // Materialize nothing: stream the pieces, requiring a nonempty
        // writable span (a successful nonzero walk always visits at
        // least one piece) whose every region is sparse committed.
        let mut seen = false;
        let mut all_sparse = true;
        self.walk_pieces(address, len, Some("write"), |index, _, _| {
            seen = true;
            all_sparse &= self.regions[index].allocation == AllocationKind::Wave49Committed;
        })
        .is_ok()
            && seen
            && all_sparse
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
        let pieces = match self.resolve_stacked(address, len, Some("write")) {
            Ok(pieces) => pieces,
            Err(error) => {
                if let MemoryError::UnmappedAddress(at) = error {
                    self.write_fault = Some(at);
                }
                return Err(error);
            }
        };
        let mut needed = 0u64;
        for &(index, offset, take) in pieces.as_slice() {
            needed = needed
                .checked_add(
                    self.regions[index]
                        .data
                        .wave51_fill_new_pages(offset, take, byte),
                )
                .ok_or(MemoryError::Overflow)?;
        }
        self.wave50_check_new_pages(needed)?;
        for &(index, offset, take) in pieces.as_slice() {
            self.regions[index].data.wave51_fill(offset, take, byte);
        }
        crate::graphics::note_cpu_store(self, address, len);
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
            crate::graphics::note_cpu_store(self, address, src.len());
            crate::dbt::watch_interp_access("store", address, src);
            return Ok(());
        }
        let result = self.write_checked(address, src, Some("write"));
        if let Err(MemoryError::UnmappedAddress(at)) = result {
            self.write_fault = Some(at);
        }
        if result.is_ok() {
            crate::dbt::watch_interp_access("store", address, src);
        }
        result
    }

    /// Return whether the complete span is writable without mutating it.
    pub(crate) fn can_write(&self, address: u64, len: usize) -> bool {
        self.resolve_validated(address, len, Some("write")).is_ok()
    }

    /// Return whether the complete span is readable without mutating it.
    pub(crate) fn can_read(&self, address: u64, len: usize) -> bool {
        self.resolve_validated(address, len, Some("read")).is_ok()
    }

    /// Validate a complete guest span without mutating it, preserving the
    /// exact unmapped, permission or overflow error from the shared resolver.
    pub(crate) fn validate_access(
        &self,
        address: u64,
        len: usize,
        required: &'static str,
    ) -> Result<(), MemoryError> {
        self.resolve_validated(address, len, Some(required))
    }

    /// Read raw bytes from guest memory at the specified address, checking permissions.
    pub fn read_bytes(&self, address: u64, dst: &mut [u8]) -> Result<(), MemoryError> {
        if let Some((index, range)) = self.contiguous_region(address, dst.len())
            && self.regions[index].permissions.read
            && !self.regions[index].guard
        {
            self.regions[index].data.read(range.start, dst);
        } else {
            self.read_checked(address, dst, Some("read"))?;
        }
        crate::dbt::watch_interp_access("load", address, dst);
        Ok(())
    }

    /// Compare dense code directly in its validated mapping. Sparse and
    /// shared mappings use their storage-specific read rules. None requires
    /// bytewise instruction fetch for permissions or a split span.
    pub(crate) fn contiguous_code_matches<const MAX: usize>(
        &self,
        address: u64,
        expected: &[u8],
    ) -> Option<bool> {
        if expected.is_empty() || expected.len() > MAX {
            return None;
        }
        address.checked_add(expected.len() as u64)?;
        let (index, range) = self.contiguous_region(address, expected.len())?;
        let region = &self.regions[index];
        if region.guard || !region.permissions.execute || !region.permissions.read {
            return None;
        }
        if let RegionData::Dense(bytes) = &region.data {
            return Some(&bytes[range] == expected);
        }
        let mut scratch = [0; MAX];
        let dst = &mut scratch[..expected.len()];
        region.data.read(range.start, dst);
        Some(dst == expected)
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

    /// Remaining bytes of the dense region [`Self::fetch_instruction_byte`]
    /// would select at `address`, when at least one whole maximum-length
    /// instruction fits: the 15 bytes a decode may fetch (see
    /// [`crate::x86_decode::MAX_INSTRUCTION_LEN`]) are then all in the slice,
    /// so a slice-indexing fetch closure observes exactly the bytes the
    /// per-byte fetch would return. Every other shape — no region, a guard
    /// or non-executable region, non-dense backing, or fewer bytes left
    /// before the region ends (an instruction may then continue into a
    /// following region) — returns `None` and the caller fetches bytewise
    /// through [`Self::fetch_instruction_byte`], preserving its region
    /// selection and faults exactly.
    pub(crate) fn instruction_bytes(&self, address: u64) -> Option<&[u8]> {
        address.checked_add(1)?;
        let region = self
            .regions
            .iter()
            .find(|region| region.base + region.data.len() as u64 > address)
            .filter(|region| region.base <= address)?;
        if region.guard || !region.permissions.execute {
            return None;
        }
        let RegionData::Dense(bytes) = &region.data else {
            return None;
        };
        let start = (address - region.base) as usize;
        if bytes.len().checked_sub(start)? < crate::x86_decode::MAX_INSTRUCTION_LEN {
            return None;
        }
        Some(&bytes[start..])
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
        // Dense readable span: copy straight from its backing, as the
        // `read_bytes` fast path then `RegionData::read` would. Any other
        // shape falls through to that path unchanged (guard consumption,
        // split spans and faults included).
        if !dst.is_empty()
            && let Some((host_base, guest_base, _)) =
                self.dense_read_span(address, dst.len() as u64)
        {
            // SAFETY: dense_read_span proved the span lies inside the
            // region's dense allocation.
            let src = unsafe {
                std::slice::from_raw_parts(
                    host_base.add((address - guest_base) as usize),
                    dst.len(),
                )
            };
            dst.copy_from_slice(src);
            crate::dbt::watch_interp_access("load", address, dst);
            return Ok(());
        }
        // Slow transfers and extended-state accesses are traced in read_bytes/write_bytes.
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
        // Dense writable span: copy in place, as the `write_bytes` fast
        // path would (its new-page preflight is zero for dense backing).
        // Any other shape falls through to that path unchanged.
        if !src.is_empty()
            && let Some((index, range)) = self.contiguous_region(address, src.len())
        {
            let region = &mut self.regions[index];
            if region.permissions.write && !region.guard
                && let RegionData::Dense(bytes) = &mut region.data
            {
                bytes[range].copy_from_slice(src);
                crate::graphics::note_cpu_store(self, address, src.len());
                crate::dbt::watch_interp_access("store", address, src);
                return Ok(());
            }
        }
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

#[cfg(test)]
mod alias_tests {
    use super::{GuestMemory, MemoryPermissions, SparsePageStorage, Wave50Budget};
    use std::sync::{Arc, Mutex};

    const PAGE: u64 = 65536;
    const SCRATCH: u64 = 0x100000;

    /// One physical span under two guest addresses: `gpu_va` is the
    /// placed mapping installed by `cxxvii_map_physical_pages`; `cpu_va`
    /// is a second mapping of the same three tokens installed by scatter
    /// map. The alias identity is the shared token backing, not the
    /// numeric distance between the bases.
    fn aliased_memory() -> (GuestMemory, u64, u64) {
        let mut memory = GuestMemory::new();
        memory.wave48_configure_gpu_va(4).unwrap();
        memory.wave50_limits = Some(Wave50Budget {
            logical: 64 * 1024 * 1024,
            resident: 16 * 1024 * 1024,
        });
        memory
            .map_region(SCRATCH, 4096, MemoryPermissions::READ_WRITE)
            .unwrap();
        memory.write_u64(SCRATCH, 3).unwrap();
        assert_eq!(
            memory.cxiv_allocate_pages(0x280, SCRATCH, SCRATCH + 0x100),
            Ok(3)
        );
        let tokens: Vec<u64> = (0..3u64)
            .map(|i| memory.read_u64(SCRATCH + 0x100 + i * 8).unwrap())
            .collect();

        let gpu_va = memory.cxxvi_reserve_placeholder(3 * PAGE).unwrap();
        memory
            .cxxvi_replace_placeholder(gpu_va, 3 * PAGE, 0x1004)
            .unwrap();
        assert_eq!(
            memory.cxxvii_map_physical_pages(gpu_va, 3, SCRATCH + 0x100),
            Ok(gpu_va)
        );

        let cpu_va = memory.wave48_reserve_gpu_va(0, 3 * PAGE).unwrap();
        for (i, &token) in tokens.iter().enumerate() {
            memory
                .write_u64(
                    SCRATCH + 0x200 + i as u64 * 8,
                    cpu_va + i as u64 * PAGE,
                )
                .unwrap();
            memory
                .write_u64(SCRATCH + 0x300 + i as u64 * 8, token)
                .unwrap();
        }
        assert_ne!(cpu_va, gpu_va);
        assert_eq!(
            memory.phoenix_scatter_map(SCRATCH + 0x200, 3, SCRATCH + 0x300),
            Ok(())
        );
        (memory, gpu_va, cpu_va)
    }

    #[test]
    fn alias_physical_guest_accesses_cohere_between_windows() {
        let (mut memory, gpu_va, cpu_va) = aliased_memory();

        // Sized guest accesses through the CPU window, read back at the
        // GPU VA a guest-backed texture descriptor names.
        memory.guest_write_u8(cpu_va, 0xa1).unwrap();
        memory.guest_write_u16(cpu_va + 8, 0xb2c3).unwrap();
        memory.guest_write_u32(cpu_va + 16, 0xd4e5_f607).unwrap();
        memory
            .guest_write_u64(cpu_va + 24, 0x8899_aabb_ccdd_eeff)
            .unwrap();
        assert_eq!(memory.guest_read_u8(gpu_va).unwrap(), 0xa1);
        assert_eq!(memory.guest_read_u16(gpu_va + 8).unwrap(), 0xb2c3);
        assert_eq!(memory.guest_read_u32(gpu_va + 16).unwrap(), 0xd4e5_f607);
        assert_eq!(
            memory.guest_read_u64(gpu_va + 24).unwrap(),
            0x8899_aabb_ccdd_eeff
        );
        let mut at_gpu = [0u8; 32];
        memory.read_bytes(gpu_va, &mut at_gpu).unwrap();
        assert_eq!(at_gpu[0], 0xa1);
        assert_eq!(
            u16::from_le_bytes(at_gpu[8..10].try_into().unwrap()),
            0xb2c3
        );

        // And the other direction: a write at the GPU VA is a CPU read.
        memory
            .guest_write_u64(gpu_va + 32, 0x0123_4567_89ab_cdef)
            .unwrap();
        assert_eq!(
            memory.read_u64(cpu_va + 32).unwrap(),
            0x0123_4567_89ab_cdef
        );

        // An unaligned span crossing the 64 KiB view seam, through both
        // the contiguous fast path and the checked resolver.
        let mut block = [0u8; 32];
        for (i, byte) in block.iter_mut().enumerate() {
            *byte = (i + 1) as u8;
        }
        memory.write_bytes(cpu_va + PAGE - 16, &block).unwrap();
        let mut observed = [0u8; 32];
        memory
            .read_bytes(gpu_va + PAGE - 16, &mut observed)
            .unwrap();
        assert_eq!(observed, block);
        memory
            .write_u64_bypass(cpu_va + PAGE - 4, 0xfeed_face_cafe_f00d)
            .unwrap();
        assert_eq!(
            memory.read_u64_bypass(gpu_va + PAGE - 4).unwrap(),
            0xfeed_face_cafe_f00d
        );

        // Sparse fill through one window is visible through the other.
        assert!(memory.is_sparse_fill_span(cpu_va, PAGE));
        memory
            .wave51_fill_bytes(cpu_va + 2 * PAGE, PAGE, 0x5a)
            .unwrap();
        assert_eq!(memory.read_u8(gpu_va + 2 * PAGE).unwrap(), 0x5a);
        assert_eq!(memory.read_u8(gpu_va + 3 * PAGE - 1).unwrap(), 0x5a);
        memory
            .wave51_fill_bytes(gpu_va + 2 * PAGE, PAGE, 0)
            .unwrap();
        assert_eq!(memory.read_u8(cpu_va + 2 * PAGE + 99).unwrap(), 0);

        // Both windows validate as live physical spans. Placed physical
        // backing is admitted that way, not as sparse committed backing.
        assert!(memory.can_read(cpu_va, (3 * PAGE) as usize));
        assert!(memory.can_write(gpu_va, (3 * PAGE) as usize));
        assert!(memory
            .validate_access(cpu_va, (3 * PAGE) as usize, "write")
            .is_ok());
        assert!(memory.cxxviii_is_physical_span(cpu_va, 3 * PAGE));
        assert!(memory.cxxviii_is_physical_span(gpu_va, 3 * PAGE));
        assert_eq!(memory.clxxvii_sparse_backing(cpu_va, PAGE), None);
        assert_eq!(memory.clxxvii_sparse_backing(gpu_va, PAGE), None);
    }

    #[test]
    fn alias_missing_window_and_past_end_do_not_invent_a_mapping() {
        let (mut memory, gpu_va, cpu_va) = aliased_memory();
        memory
            .write_u64(gpu_va, 0x1122_3344_5566_7788)
            .unwrap();

        // 0x600000000 below the GPU VA is where a decoder window sits
        // relative to the texture on the console in larp's trace.
        // Xenora never established a region there, so access faults
        // there: aliasing comes from a second mapping of the same
        // backing, not from rebasing by a window delta.
        let missing = gpu_va - 0x6_0000_0000;
        assert!(memory.read_u64(missing).is_err());
        assert!(memory.write_u64(missing, 0xdead).is_err());
        assert!(memory.guest_write_u64(missing, 0xdead).is_err());
        assert_eq!(
            memory.read_u64(gpu_va).unwrap(),
            0x1122_3344_5566_7788
        );
        assert_eq!(
            memory.read_u64(cpu_va).unwrap(),
            0x1122_3344_5566_7788
        );

        // A span that runs past a window's end fails whole, leaving
        // the bytes before the end untouched at both windows.
        let sentinel = 0xaabb_ccdd_eeff_0011u64;
        memory.write_u64(cpu_va + 3 * PAGE - 8, sentinel).unwrap();
        assert!(!memory.can_write(cpu_va + 3 * PAGE - 1, 2));
        assert!(memory
            .write_bytes(cpu_va + 3 * PAGE - 4, &[0xff; 8])
            .is_err());
        assert_eq!(memory.read_u64(cpu_va + 3 * PAGE - 8).unwrap(), sentinel);
        assert_eq!(memory.read_u64(gpu_va + 3 * PAGE - 8).unwrap(), sentinel);
    }

    #[test]
    fn alias_sparse_committed_span_is_single_va_not_physical() {
        let mut memory = GuestMemory::new();
        memory.wave48_configure_gpu_va(4).unwrap();
        memory.wave50_limits = Some(Wave50Budget {
            logical: 64 * 1024 * 1024,
            resident: 16 * 1024 * 1024,
        });
        let base = memory.wave49_commit_gpu_va(PAGE).unwrap();
        memory
            .guest_write_u64(base + 8, 0x0123_4567_89ab_cdef)
            .unwrap();
        assert_eq!(
            memory.read_u64(base + 8).unwrap(),
            0x0123_4567_89ab_cdef
        );
        // Committed sparse backing is the disjoint provenance: one VA,
        // admitted by `clxxvii_sparse_backing`, not a physical span and
        // not a second window onto shared token backing.
        assert!(!memory.cxxviii_is_physical_span(base, PAGE));
        assert_eq!(
            memory.clxxvii_sparse_backing(base, PAGE),
            Some((base, PAGE))
        );
        assert!(memory.is_sparse_fill_span(base, PAGE));
    }

    #[test]
    fn alias_mapped_view_shared_views_cohere_through_guest_access() {
        let mut backing = SparsePageStorage::default();
        backing.set_len(8192);
        let backing = Arc::new(Mutex::new(backing));
        let mut memory = GuestMemory::new();
        let view_a = memory
            .map_view(
                0x20_0000,
                8192,
                0,
                Arc::clone(&backing),
                MemoryPermissions::READ_WRITE,
                4,
                false,
            )
            .unwrap();
        let view_b = memory
            .map_view(
                0x40_0000,
                8192,
                0,
                Arc::clone(&backing),
                MemoryPermissions::READ_WRITE,
                4,
                false,
            )
            .unwrap();
        memory.guest_write_u32(view_a + 16, 0xcafe_babe).unwrap();
        assert_eq!(memory.guest_read_u32(view_b + 16).unwrap(), 0xcafe_babe);
        memory.guest_write_u8(view_b + 20, 0x77).unwrap();
        assert_eq!(memory.read_u8(view_a + 20).unwrap(), 0x77);
    }
}
