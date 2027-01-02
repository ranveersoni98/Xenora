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

/// Whether an interpreter VA watch (`XENORA_WATCH_VA`) can possibly be
/// armed, latched once per process. `watch_interp_access` records only
/// when the calling thread's watch PC is set, and that PC is set only
/// when the VA ranges parsed non-empty (`dbt_parts/runtime.rs`
/// `watch_instruction`), which requires the env var to be present. With
/// the var absent the callee is therefore a guaranteed no-op, so hot
/// access paths may skip the call (and its thread-local PC read)
/// entirely; with the var present — valid or not — callers still call
/// through unchanged. The latch mirrors the watch state's own
/// process-wide `OnceLock`: watches are configured from the environment
/// at process start, never mutated mid-run.
fn interp_va_watch_possible() -> bool {
    static POSSIBLE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *POSSIBLE.get_or_init(|| std::env::var_os("XENORA_WATCH_VA").is_some())
}

/// Permission kind a piece walk requires, decoded once from the last word
/// of the `required` string.
#[derive(Clone, Copy)]
enum Want {
    Read,
    Write,
    Execute,
}

fn want_for(required: Option<&'static str>) -> Option<Want> {
    match required {
        None => None,
        Some(text) if text.ends_with("read") => Some(Want::Read),
        Some(text) if text.ends_with("write") => Some(Want::Write),
        Some(_) => Some(Want::Execute),
    }
}

fn permission_granted(region: &MappedRegion, want: Want) -> bool {
    match want {
        Want::Read => region.permissions.read,
        Want::Write => region.permissions.write,
        Want::Execute => region.permissions.execute,
    }
}

#[cfg(test)]
thread_local! {
    /// Test-only count of first-region resolutions, so the access tests can
    /// assert one resolve per probe.
    static FIRST_ENDING_AFTER_CALLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static EXACT_SEARCH_CALLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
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
        #[cfg(test)]
        FIRST_ENDING_AFTER_CALLS.with(|calls| calls.set(calls.get() + 1));
        let regions = &self.regions;
        // A distinct following base bounds every region in the prefix.
        // Skip all four length loads for higher addresses. Equal bases
        // across the boundary still need the ordered scan for precedence.
        if regions.len() <= FRONT_SCAN
            || address < regions[FRONT_SCAN].base
            || regions[FRONT_SCAN - 1].base >= regions[FRONT_SCAN].base
        {
            let front = regions.len().min(FRONT_SCAN);
            let found = regions[..front]
                .iter()
                .enumerate()
                .find(|(_, region)| region.base + region.data.len() as u64 > address);
            if found.is_some() || regions.len() <= FRONT_SCAN {
                return found;
            }
        }
        let index = self.search_ending_after(address)?;
        Some((index, &regions[index]))
    }

    /// Keep the common page hit next to the front scan. Misses still
    /// branch to the out-of-line window check and exact search.
    #[inline(always)]
    fn search_ending_after(&self, address: u64) -> Option<usize> {
        if radix_enabled() {
            return self.radix_search(address);
        }
        if let Some(index) = self.region_hit(address) {
            return Some(index);
        }
        self.refill_region_hit(address)
    }

    // Streaming through a large mapping used to repeat a binary search
    // at each 4 KiB boundary. Check the wider hint only on page misses.
    #[inline(never)]
    fn refill_region_hit(&self, address: u64) -> Option<usize> {
        let window = &self.region_hits.0[REGION_HIT_SLOTS + Self::region_hit_slot(address >> 4)];
        if let Some(index) = self.checked_region_hit(address, window.load(Ordering::Relaxed)) {
            self.store_region_hit(address, index);
            return Some(index);
        }
        // A forward stream often crosses many 64 KiB windows in one
        // mapping. Revalidate the preceding window's index at the new
        // address, including peer precedence, before searching the table.
        let previous = address.checked_sub(0x1_0000).and_then(|prior| {
            let slot = REGION_HIT_SLOTS + Self::region_hit_slot(prior >> 4);
            self.checked_region_hit(address, self.region_hits.0[slot].load(Ordering::Relaxed))
        });
        let index = previous.or_else(|| self.exact_ending_after(address))?;
        if self.regions[index].base <= address {
            self.store_region_hit(address, index);
            window.store(index, Ordering::Relaxed);
        }
        Some(index)
    }

    // No cached candidates here. Front scan has already failed on this address.
    fn exact_ending_after(&self, address: u64) -> Option<usize> {
        #[cfg(test)]
        EXACT_SEARCH_CALLS.with(|calls| calls.set(calls.get() + 1));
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
                let index = group + offset;
                return Some(index);
            }
        }
        (above < regions.len()).then_some(above)
    }

    /// The slot a guest page's resolutions are cached in. Only a hash:
    /// two pages sharing a slot evict each other, and validation decides.
    fn region_hit_slot(address: u64) -> usize {
        let page = (address >> 12) as usize;
        // Dynamic allocations start on 64 KiB boundaries. Mix their
        // allocation numbers, including high bits so that equal offsets
        // in widely spaced allocations do not all evict one another.
        let allocation = page >> 4;
        let folded = allocation ^ (allocation >> 16);
        (page ^ folded ^ (folded >> 8)) & (REGION_HIT_SLOTS - 1)
    }

    /// As in the radix cache, a stale index is usable only if the live
    /// region spans the address and wins both group precedence checks.
    #[inline]
    fn region_hit(&self, address: u64) -> Option<usize> {
        let slot = &self.region_hits.0[Self::region_hit_slot(address)];
        self.checked_region_hit(address, slot.load(Ordering::Relaxed))
    }

    #[inline]
    fn checked_region_hit(&self, address: u64, index: usize) -> Option<usize> {
        let region = self.regions.get(index)?;
        if address < region.base || address - region.base >= region.data.len() as u64 {
            return None;
        }
        self.validate_candidate(address, index)
    }

    #[inline(always)]
    fn validate_candidate(&self, address: u64, index: usize) -> Option<usize> {
        let regions = &self.regions;
        let base = regions[index].base;
        if let Some(next) = regions.get(index + 1)
            && next.base <= address
        {
            // A distinct successor already wins, even if it ends in a gap.
            if next.base > base {
                return None;
            }
            return self.validate_peers(address, index, base);
        }
        if index > 0 && regions[index - 1].base == base {
            return self.validate_peers(address, index, base);
        }
        Some(index)
    }

    // Keep the variable-length walks out of the inlined page and window probes.
    #[inline(never)]
    fn validate_peers(&self, address: u64, index: usize, base: u64) -> Option<usize> {
        let regions = &self.regions;
        // First spanning region of the same-base group: an earlier peer
        // that also spans would be the search's answer instead.
        let mut peer = index;
        while peer > 0 && regions[peer - 1].base == base {
            peer -= 1;
            if regions[peer].base + regions[peer].data.len() as u64 > address {
                return None;
            }
        }
        // Highest-base group: a successor based higher, at or below the
        // address, pre-empts this candidate whether or not it spans.
        let mut next = index + 1;
        while let Some(successor) = regions.get(next) {
            if successor.base > address {
                break;
            }
            if successor.base > base {
                return None;
            }
            next += 1;
        }
        Some(index)
    }

    /// Cache a resolved spanning region for its page. Only called with a
    /// search result or revalidated hint, so the stored index was the highest-base
    /// group's first spanning region at store time; later hits still
    /// revalidate against the live table (see `region_hit`).
    fn store_region_hit(&self, address: u64, index: usize) {
        self.region_hits.0[Self::region_hit_slot(address)].store(index, Ordering::Relaxed);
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
            // Fast accept only: a member of the highest-base group at or
            // below `address` whose end reaches `address` satisfies
            // `contains(address, 0)` exactly (base <= address <= end),
            // so the linear scan below would accept too. Any other
            // shape falls through to that scan unchanged, keeping the
            // zero-length rule (including the inclusive region end)
            // bit-for-bit the resolver's.
            let above = self
                .regions
                .partition_point(|region| region.base <= address);
            if above > 0 {
                let base = self.regions[above - 1].base;
                let mut group = above - 1;
                while group > 0 && self.regions[group - 1].base == base {
                    group -= 1;
                }
                if self.regions[group..above]
                    .iter()
                    .any(|region| address <= region.base + region.data.len() as u64)
                {
                    return Ok(());
                }
            }
            return if self.regions.iter().any(|r| r.contains(address, 0)) {
                Ok(())
            } else {
                Err(MemoryError::UnmappedAddress(address))
            };
        }
        // Decode the permission kind once for the whole walk; the string
        // itself stays the error evidence in the violation below.
        let want = want_for(required);
        // Every region before this one ends at or before `address`, so the
        // loop below would skip it.
        let start = self
            .first_ending_after(address)
            .map_or(self.regions.len(), |(index, _)| index);
        self.walk_pieces_from(start, address, end, want, required, on_piece)
    }

    /// [`Self::walk_pieces`]' region loop from an already-resolved first
    /// region index: callers that had to resolve the first region anyway do
    /// not search for it a second time.
    fn walk_pieces_from<F>(
        &self,
        start: usize,
        address: u64,
        end: u64,
        want: Option<Want>,
        required: Option<&'static str>,
        mut on_piece: F,
    ) -> Result<(), MemoryError>
    where
        F: FnMut(usize, usize, usize),
    {
        let mut cursor = address;
        for (skip, region) in self.regions[start..].iter().enumerate() {
            let index = start + skip;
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
            // precise without losing the permission check itself. Decoded
            // once per walk (see `want` above), not once per piece.
            let permitted = match want {
                None => true,
                Some(want) => permission_granted(region, want),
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

    /// Whether `[address, address + len)` is fully mapped and grants `want`,
    /// resolving the first region once: the single-region answer when the
    /// span lies inside it, otherwise the ordinary resolver walk started
    /// from that same region instead of searching for it again. Permission,
    /// guard and fault rules are exactly the walk's.
    fn span_permitted(&self, address: u64, len: usize, want: Want, required: &'static str) -> bool {
        if len == 0 {
            return self
                .walk_pieces(address, len, Some(required), |_, _, _| {})
                .is_ok();
        }
        let Some(end) = address.checked_add(len as u64) else {
            return false;
        };
        let Some((index, region)) = self.first_ending_after(address) else {
            return false;
        };
        // Fast accept: the whole span inside the first ending-after region
        // with the permission and no guard is exactly the walk's first (and
        // only) piece, so the walk would succeed.
        let fits = address
            .checked_sub(region.base)
            .and_then(|offset| usize::try_from(offset).ok())
            .and_then(|offset| offset.checked_add(len))
            .is_some_and(|offset_end| offset_end <= region.data.len());
        if fits && !region.guard && permission_granted(region, want) {
            return true;
        }
        self.walk_pieces_from(index, address, end, Some(want), Some(required), |_, _, _| {})
            .is_ok()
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
        // A single region needs no heap-allocated list of write plans.
        // Keep the sparse budget check before touching any backing bytes.
        if let &[(index, offset, take)] = pieces.as_slice() {
            debug_assert_eq!(take, src.len());
            let plan = self.regions[index].data.plan_write(offset, src);
            self.wave50_check_new_pages(plan.needed_pages)?;
            self.regions[index].data.write_planned(offset, src, &plan);
            crate::graphics::note_cpu_store(self, address, src.len());
            return Ok(());
        }
        // One planning pass per piece, all before the budget charge
        // and any mutation: a refused charge leaves every byte as it
        // was, exactly as the old preflight scan did.
        let mut plans: Vec<RegionWritePlan> = Vec::with_capacity(pieces.as_slice().len());
        let mut new_pages = 0u64;
        let mut done = 0;
        for &(index, offset, take) in pieces.as_slice() {
            let plan = self.regions[index]
                .data
                .plan_write(offset, &src[done..done + take]);
            new_pages = new_pages
                .checked_add(plan.needed_pages)
                .ok_or(MemoryError::Overflow)?;
            plans.push(plan);
            done += take;
        }
        self.wave50_check_new_pages(new_pages)?;
        done = 0;
        for (&(index, offset, take), plan) in pieces.as_slice().iter().zip(plans.iter()) {
            self.regions[index]
                .data
                .write_planned(offset, &src[done..done + take], plan);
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
        // Preserve the resolver's inclusive end and unmapped fault rules.
        // An empty write has no backing to mutate or observers to wake.
        if src.is_empty() {
            let result = self.resolve_validated(address, 0, Some("write"));
            if let Err(MemoryError::UnmappedAddress(at)) = result {
                self.write_fault = Some(at);
            }
            return result;
        }
        if let Some((index, range)) = self.contiguous_region(address, src.len())
            && self.regions[index].permissions.write
            && !self.regions[index].guard
        {
            // Dense backing needs no write plan: `plan_write`'s dense arm
            // always reports zero new pages (so the budget check passes
            // trivially) and `write_planned`'s dense arm is exactly this
            // copy, as `guest_write_bytes` already fast-paths. Every
            // other backing keeps the planned path unchanged.
            if matches!(self.regions[index].data, RegionData::Dense(_)) {
                if let RegionData::Dense(bytes) = &mut self.regions[index].data {
                    bytes.get_mut()[range].copy_from_slice(src);
                }
            } else {
                let plan = self.regions[index].data.plan_write(range.start, src);
                self.wave50_check_new_pages(plan.needed_pages)?;
                self.regions[index]
                    .data
                    .write_planned(range.start, src, &plan);
            }
            crate::graphics::note_cpu_store(self, address, src.len());
            crate::host_threads::note_guest_store(address, src.len() as u64);
            if interp_va_watch_possible() {
                crate::dbt::watch_interp_access("store", address, src);
            }
            return Ok(());
        }
        let result = self.write_checked(address, src, Some("write"));
        if let Err(MemoryError::UnmappedAddress(at)) = result {
            self.write_fault = Some(at);
        }
        if result.is_ok() {
            crate::host_threads::note_guest_store(address, src.len() as u64);
            if interp_va_watch_possible() {
                crate::dbt::watch_interp_access("store", address, src);
            }
        }
        result
    }

    /// Return whether the complete span is writable without mutating it.
    /// One resolution per call: the probe's fast answer when the span lies
    /// in the first ending-after region, otherwise the resolver walk from
    /// that same region (see [`Self::span_permitted`]).
    pub(crate) fn can_write(&self, address: u64, len: usize) -> bool {
        self.span_permitted(address, len, Want::Write, "write")
    }

    /// Return whether the complete span is readable without mutating it.
    /// One resolution per call, like [`Self::can_write`].
    pub(crate) fn can_read(&self, address: u64, len: usize) -> bool {
        self.span_permitted(address, len, Want::Read, "read")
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
        if interp_va_watch_possible() {
            crate::dbt::watch_interp_access("load", address, dst);
        }
        Ok(())
    }

    /// Bounded verification while a translation cache shard is read-locked.
    /// Never initialize a cold byte pointer or acquire a second lock here.
    pub(crate) fn hot_image_code_matches(&self, address: u64, expected: &[u8]) -> Option<bool> {
        if expected.is_empty() || expected.len() > 128 {
            return None;
        }
        address.checked_add(expected.len() as u64)?;
        let hint = &self.region_hits.0[CODE_REGION_HINT];
        let index = self.checked_region_hit(address, hint.load(Ordering::Relaxed));
        let (index, range) = if let Some(index) = index {
            let start = (address - self.regions[index].base) as usize;
            let end = start.checked_add(expected.len())?;
            if end > self.regions[index].data.len() {
                return None;
            }
            (index, start..end)
        } else {
            let span = self.contiguous_region(address, expected.len())?;
            hint.store(span.0, Ordering::Relaxed);
            span
        };
        let region = &self.regions[index];
        if region.guard || !region.permissions.execute || !region.permissions.read
            || region.permissions.write || region.allocation != AllocationKind::ImageOrStatic
        {
            return None;
        }
        let RegionData::Dense(bytes) = &region.data else {
            return None;
        };
        let base = bytes.code_base.load(Ordering::Acquire);
        if base.is_null() {
            return None;
        }
        // SAFETY: same read-only mapping and lifetime as immutable_code_matches.
        // The pointer is published only after checking the allocation length.
        let live = unsafe { std::slice::from_raw_parts(base, bytes.len) };
        Some(live[range] == *expected)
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
            if !region.permissions.write && region.allocation == AllocationKind::ImageOrStatic {
                // SAFETY: as in instruction_bytes, shared stores and exclusive
                // byte windows require write permission. Mapping changes and
                // loader patches require exclusive access to GuestMemory.
                return Some(unsafe { bytes.immutable_code_matches(range, expected) });
            }
            return Some(bytes.equals(range, expected));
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
        // Same first-ending-after selection as the old front scan, now via
        // the hinted/binary search so fetch stays O(log n) once the region
        // table grows past the front window at boot scale.
        let region = self
            .first_ending_after(address)
            .map(|(_, region)| region)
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
    ///
    /// A writable region also returns `None`. The returned span is used after
    /// [`DenseRegion::span`]'s read guard is dropped, so it is only sound while
    /// no one can mutate the bytes: a concurrent [`SharedMemory`] slice writes
    /// a dense region under its write lock, which an unlocked raw read
    /// bypasses, so writable code must take the bytewise path whose
    /// [`DenseRegion::read`] holds the read lock for each copy.
    pub(crate) fn instruction_bytes(&self, address: u64) -> Option<(*const u8, usize)> {
        address.checked_add(1)?;
        let region = self
            .first_ending_after(address)
            .map(|(_, region)| region)
            .filter(|region| region.base <= address)?;
        if region.guard || !region.permissions.execute || region.permissions.write {
            return None;
        }
        let RegionData::Dense(bytes) = &region.data else {
            return None;
        };
        let start = (address - region.base) as usize;
        let (code, len) = bytes.span(start)?;
        if len < crate::x86_decode::MAX_INSTRUCTION_LEN {
            return None;
        }
        Some((code, len))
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
            if interp_va_watch_possible() {
                crate::dbt::watch_interp_access("load", address, dst);
            }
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
            if region.permissions.write
                && !region.guard
                && let RegionData::Dense(bytes) = &mut region.data
            {
                bytes.get_mut()[range].copy_from_slice(src);
                crate::graphics::note_cpu_store(self, address, src.len());
                crate::host_threads::note_guest_store(address, src.len() as u64);
                if interp_va_watch_possible() {
                    crate::dbt::watch_interp_access("store", address, src);
                }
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
        if radix_enabled() {
            RADIX.with(|table| table.borrow_mut().clear());
        }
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
                    data: RegionData::Dense(DenseRegion::new(
                        data.slice_to_vec(offset..offset + len),
                    )),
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

    /// One resolution of the single dense region containing `[address,
    /// address + size)`, with the read permission (and, for `write`, the
    /// write permission) required on that same region.
    fn dense_span_with(
        &self,
        address: u64,
        size: u64,
        write: bool,
    ) -> Option<(*const u8, u64, u64)> {
        let end = address.checked_add(size)?;
        let (_, region) = self.first_ending_after(address)?;
        let region_end = region.base + region.data.len() as u64;
        if region.guard
            || !region.permissions.read
            || (write && !region.permissions.write)
            || address < region.base
            || end > region_end
        {
            return None;
        }
        let RegionData::Dense(bytes) = &region.data else {
            return None;
        };
        Some((bytes.as_ptr(), region.base, region_end))
    }

    /// Host base pointer and guest span of the single dense region that
    /// wholly contains `[address, address + size)`, when that region is
    /// readable and not a guard region; `None` otherwise (including spans
    /// straddling into a following region). The pointer borrows the region's
    /// storage: callers must not mutate this `GuestMemory` in a way that
    /// moves dense bytes while using it. The DBT probe upholds that by
    /// caching the span only for the current block epoch.
    pub(crate) fn dense_read_span(&self, address: u64, size: u64) -> Option<(*const u8, u64, u64)> {
        self.dense_span_with(address, size, false)
    }

    /// [`Self::dense_read_span`] additionally proven writable: readable,
    /// writable and not a guard region, resolved once. Exactly the pair
    /// `dense_read_span` then `can_write` used to check, since a successful
    /// read span already lies wholly inside one region. The mutable pointer
    /// is what lets a guest synchronization word be waited on directly
    /// (Mach ULW in `host_threads`), since the wait must name the guest
    /// word's own host address rather than a copy.
    pub(crate) fn dense_write_span(
        &self,
        address: u64,
        size: u64,
    ) -> Option<(*mut u8, u64, u64)> {
        let (host, guest_base, region_end) = self.dense_span_with(address, size, true)?;
        Some((host.cast_mut(), guest_base, region_end))
    }

    /// Wrap the single dense region containing `[address, address + size)`
    /// as a shared `MTLBuffer` once (cached in the region) and run `read`
    /// with it, passing the offset of `address` inside the buffer. Returns
    /// `Ok(None)` when the span is not wholly inside one dense region, when
    /// the region has no page-aligned interior, or when the requested span
    /// does not fit the wrapped window; `read` is then never called and the
    /// caller copies as before. A Metal failure is returned so the caller
    /// can decide whether to fall back.
    ///
    /// The buffer is reused by every later call for the same region, and
    /// its keeper keeps the guest bytes alive until the last wrapper drops,
    /// so a command may outlive the region or the `GuestMemory` itself.
    pub(crate) fn with_dense_uma<R>(
        &self,
        address: u64,
        size: u64,
        compute: &xenora_metal::NativeCompute,
        read: impl FnOnce(&xenora_metal::UmaSharedBuffer, usize) -> R,
    ) -> Result<Option<R>, xenora_metal::MetalError> {
        let Some(end) = address.checked_add(size) else {
            return Ok(None);
        };
        if size == 0 {
            return Ok(None);
        }
        let Some((_, region)) = self.first_ending_after(address) else {
            return Ok(None);
        };
        let region_end = region.base + region.data.len() as u64;
        if region.guard || address < region.base || end > region_end {
            return Ok(None);
        }
        let RegionData::Dense(bytes) = &region.data else {
            return Ok(None);
        };
        let offset = (address - region.base) as usize;
        let Ok(size) = usize::try_from(size) else {
            return Ok(None);
        };
        bytes.with_uma(compute, |buffer, wrapped_at| {
            let start = offset.checked_sub(wrapped_at)?;
            let end = start.checked_add(size)?;
            (end <= buffer.logical_bytes()).then(|| read(buffer, start))
        })
    }

    /// A stable host address for the 4-byte guest word at `address`, for
    /// cross-thread synchronization (Mach ULW waits, TSO stores) while the
    /// word is reserved. `None` unless the word is aligned and lies in one
    /// writable dense region.
    ///
    /// The returned [`GuestWord`] exists precisely so the word can be
    /// touched atomically from more than one host thread: the guest
    /// executor must not access the word through `GuestMemory` while a
    /// `GuestWord` for it is alive (the executor's token protocol keeps a
    /// slice and its waiters apart in time). The region's storage is a
    /// fixed allocation for the region's lifetime, so the address does not
    /// move while the region stays mapped.
    pub(crate) fn guest_word(&self, address: u64) -> Option<GuestWord> {
        if address % 4 != 0 {
            return None;
        }
        let (host, guest_base, _) = self.dense_write_span(address, 4)?;
        // The span names the region base; the word is at its offset.
        let host = host.wrapping_add(usize::try_from(address - guest_base).ok()?);
        Some(GuestWord {
            host: host.cast(),
            address,
        })
    }

}

/// A reserved 4-byte guest word with a stable host address, obtained
/// from [`GuestMemory::guest_word`] and accessed only atomically.
pub(crate) struct GuestWord {
    host: *mut u32,
    address: u64,
}

// SAFETY: while the reservation exists the guest executor does not touch
// the word through GuestMemory, and every access goes through atomics, so
// sharing the reservation (or its atomic view) across host threads is not
// a data race.
unsafe impl Send for GuestWord {}
unsafe impl Sync for GuestWord {}

impl GuestWord {
    pub(crate) fn address(&self) -> u64 {
        self.address
    }

    /// The word as an atomic, for TSO stores/loads and Mach ULW waits.
    pub(crate) fn atomic(&self) -> &std::sync::atomic::AtomicU32 {
        // SAFETY: the pointer is a live, aligned 4-byte word in guest
        // memory for as long as the reservation exists.
        unsafe { &*self.host.cast::<std::sync::atomic::AtomicU32>() }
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
                .write_u64(SCRATCH + 0x200 + i as u64 * 8, cpu_va + i as u64 * PAGE)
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
    fn shared_vector_reads_follow_physical_aliases_across_page_and_view_edges() {
        let (mut memory, gpu, cpu) = aliased_memory();
        let pattern = std::array::from_fn::<_, 32, _>(|i| i as u8 + 1);
        for offset in [17, 4096 - 32, 8192 - 13, PAGE - 7] {
            memory.write_bytes(cpu + offset, &pattern).unwrap();
        }
        let before = memory.wave50_xmem_usage();
        let shared = super::SharedMemory::new(&memory);
        let mut dst = [0xff; 32];
        for offset in [17, 4096 - 32, 8192 - 13, PAGE - 7] {
            shared.read_bytes(gpu + offset, &mut dst).unwrap();
            assert_eq!(dst, pattern);
        }
        shared.read_bytes(gpu + 2 * PAGE + 5, &mut dst).unwrap();
        assert_eq!(dst, [0; 32]);
        assert_eq!(memory.wave50_xmem_usage(), before);
    }

    #[test]
    fn shared_physical_cross_page_store_preflights_under_one_alias_lock() {
        let (mut memory, gpu, cpu) = aliased_memory();
        memory.write_bytes(cpu + 4095, &[1, 2]).unwrap();
        let before = memory.wave50_xmem_usage();
        let shared = super::SharedMemory::new(&memory);
        // Clearing the second page's only byte would reclaim it.
        assert!(shared.write_bytes(gpu + 4095, &[3, 0]).is_err());
        assert_eq!(memory.read_u16(cpu + 4095), Ok(0x0201));
        shared.write_bytes(gpu + 4095, &[3, 4]).unwrap();
        assert_eq!(memory.read_u16(cpu + 4095), Ok(0x0403));
        assert_eq!(memory.wave50_xmem_usage(), before);
    }

    #[test]
    fn shared_physical_stores_preserve_residency_and_aliases() {
        let (mut memory, gpu, cpu) = aliased_memory();
        memory.write_bytes(cpu, &[1, 2]).unwrap();
        let before = memory.wave50_xmem_usage();
        let shared = super::SharedMemory::new(&memory);
        shared.write_bytes(cpu, &[0]).unwrap();
        shared.write_bytes(gpu + 1, &[3]).unwrap();
        assert_eq!(memory.read_u16(cpu).unwrap(), 0x300);
        assert!(shared.write_bytes(cpu + 1, &[0]).is_err());
        assert!(shared.write_bytes(cpu + PAGE, &[1]).is_err());
        shared.write_bytes(cpu + PAGE, &[0]).unwrap();
        assert!(shared.write_bytes(cpu + 4095, &[7, 8]).is_err());
        assert_eq!(memory.read_u16(gpu + 4095).unwrap(), 0);
        assert_eq!(memory.read_u16(gpu).unwrap(), 0x300);
        assert_eq!(memory.wave50_xmem_usage(), before);
    }

    #[test]
    fn shared_zero_stores_keep_distant_alias_data_and_refuse_last_byte_reclamation() {
        let (mut memory, gpu, cpu) = aliased_memory();
        memory.write_bytes(cpu + 4095, &[1]).unwrap();
        let before = memory.wave50_xmem_usage();
        let shared = super::SharedMemory::new(&memory);
        for width in [1, 2, 4, 8, 16, 32, 33] {
            shared.write_bytes(cpu + 3, &[7; 33][..width]).unwrap();
            shared.write_bytes(gpu + 3, &[0; 33][..width]).unwrap();
            shared.write_bytes(cpu + 3, &[0; 33][..width]).unwrap();
            let mut bytes = [1; 33];
            memory.read_bytes(gpu + 3, &mut bytes).unwrap();
            assert_eq!(bytes, [0; 33]);
        }
        assert!(shared.write_bytes(gpu + 4095, &[0]).is_err());
        assert_eq!(memory.guest_read_u8(cpu + 4095), Ok(1));
        assert_eq!(memory.wave50_xmem_usage(), before);
    }

    #[test]
    fn physical_zero_write_preserves_unaligned_neighbors_and_aliases() {
        let (mut memory, gpu, cpu) = aliased_memory();
        let mut bytes = vec![0; PAGE as usize];
        for offset in [0, 1, PAGE, PAGE + 1] {
            memory.guest_write_u8(cpu + offset, 77).unwrap();
        }
        memory.write_bytes(cpu + 1, &bytes).unwrap();
        for (offset, value) in [(0, 77), (1, 0), (PAGE, 0), (PAGE + 1, 77)] {
            assert_eq!(memory.guest_read_u8(gpu + offset).unwrap(), value);
        }
        bytes[PAGE as usize - 1] = 42;
        memory.write_bytes(cpu + 1, &bytes).unwrap();
        assert_eq!(memory.guest_read_u8(gpu + PAGE).unwrap(), 42);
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
        assert_eq!(memory.read_u64(cpu_va + 32).unwrap(), 0x0123_4567_89ab_cdef);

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
        assert!(
            memory
                .validate_access(cpu_va, (3 * PAGE) as usize, "write")
                .is_ok()
        );
        assert!(memory.cxxviii_is_physical_span(cpu_va, 3 * PAGE));
        assert!(memory.cxxviii_is_physical_span(gpu_va, 3 * PAGE));
        assert_eq!(memory.clxxvii_sparse_backing(cpu_va, PAGE), None);
        assert_eq!(memory.clxxvii_sparse_backing(gpu_va, PAGE), None);
    }

    #[test]
    fn alias_missing_window_and_past_end_do_not_invent_a_mapping() {
        let (mut memory, gpu_va, cpu_va) = aliased_memory();
        memory.write_u64(gpu_va, 0x1122_3344_5566_7788).unwrap();

        // 0x600000000 below the GPU VA is where a decoder window sits
        // relative to the texture on the console in larp's trace.
        // Xenora never established a region there, so access faults
        // there: aliasing comes from a second mapping of the same
        // backing, not from rebasing by a window delta.
        let missing = gpu_va - 0x6_0000_0000;
        assert!(memory.read_u64(missing).is_err());
        assert!(memory.write_u64(missing, 0xdead).is_err());
        assert!(memory.guest_write_u64(missing, 0xdead).is_err());
        assert_eq!(memory.read_u64(gpu_va).unwrap(), 0x1122_3344_5566_7788);
        assert_eq!(memory.read_u64(cpu_va).unwrap(), 0x1122_3344_5566_7788);

        // A span that runs past a window's end fails whole, leaving
        // the bytes before the end untouched at both windows.
        let sentinel = 0xaabb_ccdd_eeff_0011u64;
        memory.write_u64(cpu_va + 3 * PAGE - 8, sentinel).unwrap();
        assert!(!memory.can_write(cpu_va + 3 * PAGE - 1, 2));
        assert!(
            memory
                .write_bytes(cpu_va + 3 * PAGE - 4, &[0xff; 8])
                .is_err()
        );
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
        assert_eq!(memory.read_u64(base + 8).unwrap(), 0x0123_4567_89ab_cdef);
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

    /// The `can_read`/`can_write` single-region shortcut must agree with
    /// the resolver on every shape it does not shortcut: permissions,
    /// guard pages, cross-region spans, zero-length spans at a region
    /// end, unmapped tails and address overflow.
    #[test]
    fn can_access_matches_resolver_on_all_shapes() {
        let mut memory = GuestMemory::new();
        // RW then RO, adjacent: spans crossing the seam take the resolver.
        memory
            .map_region(0x10_0000, 0x1000, MemoryPermissions::READ_WRITE)
            .unwrap();
        memory
            .map_region(0x10_1000, 0x1000, MemoryPermissions::READ_ONLY)
            .unwrap();
        let wo = MemoryPermissions {
            read: false,
            write: true,
            execute: false,
        };
        memory.map_region(0x20_0000, 0x1000, wo).unwrap();
        memory
            .map_region(0x30_0000, 0x1000, MemoryPermissions::READ_WRITE)
            .unwrap();
        memory.regions.last_mut().unwrap().guard = true;

        // Inside one region (the shortcut's shape).
        assert!(memory.can_read(0x10_0100, 8));
        assert!(memory.can_write(0x10_0100, 8));
        assert!(memory.can_read(0x10_1000, 8));
        assert!(!memory.can_write(0x10_1000, 8));
        assert!(!memory.can_read(0x20_0000, 8));
        assert!(memory.can_write(0x20_0000, 8));
        // Guard page: neither, exactly as the resolver's guard fault.
        assert!(!memory.can_read(0x30_0000, 8));
        assert!(!memory.can_write(0x30_0000, 8));
        // Crossing into the read-only neighbour, and past the end.
        assert!(!memory.can_write(0x10_0ff8, 16));
        assert!(memory.can_read(0x10_0ff8, 16));
        assert!(!memory.can_read(0x10_1ff8, 16));
        assert!(!memory.can_write(0x40_0000, 8));
        // Zero-length spans keep the resolver's containment rule at a
        // region end, permission notwithstanding.
        assert!(memory.can_read(0x10_2000, 0));
        assert!(memory.can_write(0x10_2000, 0));
        assert!(!memory.can_read(0x40_0000, 0));
        // Overflow is not accessible.
        assert!(!memory.can_write(u64::MAX - 1, 2));
        assert!(!memory.can_read(u64::MAX - 1, 2));
    }
}

#[cfg(test)]
mod guest_word_tests {
    use super::{GuestMemory, MemoryPermissions};
    use std::sync::Arc;
    use std::sync::atomic::Ordering;
    use std::time::Duration;

    #[test]
    fn guest_word_is_waitable_from_another_host_thread() {
        let mut memory = GuestMemory::new();
        memory
            .map_region_with_data(0x4000, 0x100, MemoryPermissions::READ_WRITE, &[0u8; 0x100])
            .unwrap();
        let word = Arc::new(
            memory
                .guest_word(0x4010)
                .expect("aligned word in a dense region"),
        );
        assert_eq!(word.address(), 0x4010);
        assert!(memory.guest_word(0x4012).is_none(), "unaligned word");
        let waiter = {
            let word = Arc::clone(&word);
            std::thread::spawn(move || {
                crate::host_threads::wait_on_u32(word.atomic(), 0, Some(Duration::from_secs(5)))
            })
        };
        std::thread::sleep(Duration::from_millis(20));
        // A TSO-front store plus an explicit wake: the kernel compares the
        // guest word under its own lock, so the waiter cannot miss it.
        word.atomic().store(7, Ordering::SeqCst);
        crate::host_threads::wake_u32(word.atomic(), false);
        assert!(waiter.join().unwrap());
        let mut buf = [0u8; 0x20];
        memory.read_bytes(0x4000, &mut buf).unwrap();
        let hostview =
            unsafe { std::slice::from_raw_parts(word.atomic() as *const _ as *const u8, 4) };
        assert_eq!(
            word.atomic().load(Ordering::SeqCst),
            7,
            "atomic view sees the store"
        );
        assert_eq!(memory.read_u32(0x4010), Ok(7), "guest read sees the store");
    }
}

// Access-only adaptation of xenora-fastmem's 40-bit two-level page layout.
// A thread may switch address spaces without notification. Store indices
// only, never backing pointers or permission decisions. Every hint must
// prove its priority against the current table, including after index reuse.
type RadixLeaf = Box<[u32; 4096]>;

#[derive(Default)]
struct RadixHints {
    root: Vec<Option<RadixLeaf>>,
    allocated: usize,
}

impl RadixHints {
    fn clear(&mut self) {
        self.root.clear();
        self.allocated = 0;
    }
}

thread_local! {
    static RADIX: std::cell::RefCell<RadixHints> = std::cell::RefCell::default();
    #[cfg(test)]
    static RADIX_HITS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn radix_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| {
        std::env::var_os("XENORA_FASTMEM").as_deref() == Some(std::ffi::OsStr::new("1"))
    })
}

impl GuestMemory {
    #[inline(never)]
    fn radix_search(&self, address: u64) -> Option<usize> {
        if address >= 1 << 40 {
            return self.exact_ending_after(address);
        }
        RADIX.with(|cell| {
            let mut table = cell.borrow_mut();
            let root = (address >> 24) as usize;
            let slot = ((address >> 12) & 4095) as usize;
            if let Some(Some(leaf)) = table.root.get_mut(root)
                && leaf[slot] != 0
            {
                let index = (leaf[slot] - 1) as usize;
                if let Some(region) = self.regions.get(index)
                    && region.base <= address
                    && address - region.base < region.data.len() as u64
                    && self.validate_candidate(address, index).is_some()
                {
                    debug_assert_eq!(Some(index), self.exact_ending_after(address));
                    #[cfg(test)]
                    RADIX_HITS.with(|hits| hits.set(hits.get() + 1));
                    return Some(index);
                }
                // Lazy invalidation covers structural edits outside this file.
                leaf[slot] = 0;
            }
            let index = self.exact_ending_after(address)?;
            if self.regions[index].base <= address && index < u32::MAX as usize {
                if table.root.is_empty() {
                    table.root.resize_with(1 << 16, || None);
                }
                if table.root[root].is_none() && table.allocated < 512 {
                    table.root[root] = Some(Box::new([0; 4096]));
                    table.allocated += 1;
                }
                if let Some(leaf) = &mut table.root[root] {
                    leaf[slot] = index as u32 + 1;
                }
            }
            Some(index)
        })
    }
}

#[cfg(test)]
#[test]
fn radix_mutating_loader_oracle() {
    let mut memory = GuestMemory::new();
    let image = 0x100000;
    memory
        .map_region(image, 12288, MemoryPermissions::READ_WRITE)
        .unwrap();
    memory
        .protect_committed_range_with_guard(
            image,
            image + 12288,
            MemoryPermissions::READ_WRITE,
            true,
        )
        .unwrap();
    assert_eq!(memory.radix_search(image + 8192), Some(0));
    assert!(memory.consume_guard_page(image + 4096));
    assert_eq!(memory.radix_search(image + 8192), Some(2));
    let mut seed = 719321_u64;
    let mut random = || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed
    };
    let mut live = Vec::new();
    let before = RADIX_HITS.with(|h| h.get());
    for _ in 0..1024 {
        if live.len() < 12 || (live.len() < 48 && random() % 3 == 0) {
            live.push(memory.map_heap_allocation(PROCESS_HEAP, 8192).unwrap());
        } else {
            let i = random() as usize % live.len();
            match random() % 3 {
                0 => assert!(memory.release_heap_allocation(PROCESS_HEAP, live.swap_remove(i))),
                1 => {
                    live[i] = memory
                        .resize_heap_allocation(
                            PROCESS_HEAP,
                            live[i],
                            if random() & 1 == 0 { 4096 } else { 8192 },
                            false,
                        )
                        .unwrap()
                }
                _ => {
                    let p = if random() & 1 == 0 {
                        MemoryPermissions::READ_ONLY
                    } else {
                        MemoryPermissions::READ_WRITE
                    };
                    memory
                        .protect_committed_range(image + 4096, image + 8192, p)
                        .unwrap();
                    assert_eq!(memory.write_u64(image + 4096, 1).is_ok(), p.write);
                }
            }
        }
        for &base in &live {
            let address = base + random() % 8192;
            let expected = memory
                .regions
                .iter()
                .position(|r| r.base + r.data.len() as u64 > address);
            for _ in 0..2 {
                assert_eq!(memory.radix_search(address), expected);
            }
        }
    }
    assert!(RADIX_HITS.with(|h| h.get()) > before);
}

#[cfg(test)]
mod guest_word_concurrency_tests {
    use super::{GuestMemory, MemoryPermissions};
    use std::sync::Arc;
    use std::sync::atomic::Ordering;

    /// Two host threads run the store-buffering litmus on *guest* memory:
    /// each stores its own guest word and then loads the other's with a
    /// TSO StoreLoad fence between. The forbidden outcome (both loads
    /// read 0) must never occur, proving guest words are shared, atomic
    /// and ordered across host threads - the foundation the concurrent
    /// executor needs.
    #[test]
    fn guest_words_are_shared_across_host_threads_under_tso() {
        let mut memory = GuestMemory::new();
        memory
            .map_region_with_data(0x4000, 0x100, MemoryPermissions::READ_WRITE, &[0u8; 0x100])
            .unwrap();
        let x = Arc::new(memory.guest_word(0x4000).expect("word x"));
        let y = Arc::new(memory.guest_word(0x4008).expect("word y"));
        for _ in 0..500 {
            x.atomic().store(0, Ordering::SeqCst);
            y.atomic().store(0, Ordering::SeqCst);
            let (x1, y1) = (Arc::clone(&x), Arc::clone(&y));
            let first = std::thread::spawn(move || {
                x1.atomic().store(1, Ordering::Release);
                crate::tso::TsoWord::fence();
                y1.atomic().load(Ordering::Acquire)
            });
            let (x2, y2) = (Arc::clone(&x), Arc::clone(&y));
            let second = std::thread::spawn(move || {
                y2.atomic().store(1, Ordering::Release);
                crate::tso::TsoWord::fence();
                x2.atomic().load(Ordering::Acquire)
            });
            let (a, b) = (first.join().unwrap(), second.join().unwrap());
            assert!(
                !(a == 0 && b == 0),
                "both loads read 0: StoreLoad reordered on guest memory"
            );
        }
    }
}

/// Cache locks, never their contents. Between blocks in the same slice the
/// dispatcher must invalidate these entries after any exclusive window.
#[derive(Default)]
pub(crate) struct SharedPageHint {
    entries: [Option<SharedMapping>; 4],
    next: usize,
    // Keep evicted resident locks under the same permit and reset as entries.
    sparse: [Option<SharedMapping>; 16],
}

#[derive(Clone, Copy)]
struct SharedMapping {
    base: u64,
    end: u64,
    writable: bool,
    backing: SharedBacking,
}

#[derive(Clone, Copy)]
enum SharedBacking {
    Page(std::ptr::NonNull<ResidentPage>),
    Dense(std::ptr::NonNull<DenseRegion>),
}

impl SharedPageHint {
    fn insert(&mut self, mapping: SharedMapping) {
        if let Some(old) = self.entries[self.next].replace(mapping)
            && matches!(old.backing, SharedBacking::Page(_))
            && old.base.is_multiple_of(W49_PAGE as u64)
        {
            let slot = self.sparse_slot(old.base);
            self.sparse[slot] = Some(old);
        }
        self.next = (self.next + 1) % self.entries.len();
    }

    fn sparse_slot(&self, address: u64) -> usize {
        let page = address as usize / W49_PAGE;
        (page ^ (page >> 4)) % self.sparse.len()
    }

    #[inline]
    fn find(&self, address: u64, len: usize) -> Option<(&SharedMapping, usize)> {
        // Compute the exclusive end once for all four slots. Even an empty
        // probe must start inside the mapping, never at its endpoint.
        let end = address.checked_add(len.max(1) as u64)?;
        for entry in &self.entries {
            // Slots fill in order and are never individually cleared.
            let mapping = entry.as_ref()?;
            if address >= mapping.base && end <= mapping.end {
                return Some((mapping, (address - mapping.base) as usize));
            }
        }
        // Only aligned pages enter this table, so any in-page address
        // selects the same slot. Check both bounds even on a hash collision.
        let mapping = self.sparse[self.sparse_slot(address)].as_ref()?;
        if address >= mapping.base && end <= mapping.end {
            return Some((mapping, (address - mapping.base) as usize));
        }
        None
    }

    /// # Safety
    /// Every entry must belong to the same memory and still be pinned by
    /// the current permit, with no exclusive window since insertion.
    #[inline]
    pub(crate) unsafe fn read(&self, address: u64, dst: &mut [u8]) -> bool {
        let Some((mapping, start)) = self.find(address, dst.len()) else {
            return false;
        };
        let range = start..start + dst.len();
        match mapping.backing {
            SharedBacking::Page(page) => {
                // SAFETY: page insertion and removal require an exclusive window.
                let guard = unsafe { page.as_ref() }.0.read().unwrap();
                copy_page_bytes(dst, &guard[range]);
            }
            SharedBacking::Dense(dense) => {
                // SAFETY: the permit pins the region, length and permissions.
                unsafe { dense.as_ref() }.read(range, dst);
            }
        }
        true
    }
}

/// A shared view of guest memory for concurrent guest threads.
///
/// Reads use each backing's own synchronization. Writes use the dense
/// region lock or an individual sparse or physical page lock when residency
/// cannot change. Other writes require the exclusive path.
///
/// The region table must not change while this handle is in use.
#[derive(Clone, Copy)]
pub(crate) struct SharedMemory<'a> {
    memory: &'a GuestMemory,
}

/// Shared-memory view passed to the interpreter fallback semantics from a
/// shared slice, so fallback instructions execute without a global exclusive
/// window. Writes that need backing changes (or guard-page consumption) are
/// refused with a typed error; the caller then retries under an exclusive
/// window.
pub(crate) struct SharedExecMemory<'a> {
    shared: SharedMemory<'a>,
    hint: &'a mut SharedPageHint,
}

impl<'a> SharedExecMemory<'a> {
    /// # Safety
    /// The current shared permit must pin `memory` and every mapping in
    /// `hint` for the lifetime of this interpreter invocation.
    pub(crate) unsafe fn new(memory: &'a GuestMemory, hint: &'a mut SharedPageHint) -> Self {
        Self {
            shared: SharedMemory::new(memory),
            hint,
        }
    }
}

impl crate::x86_exec::ExecMemory for SharedExecMemory<'_> {
    fn guest_read_bytes(&mut self, address: u64, dst: &mut [u8]) -> Result<(), MemoryError> {
        if !matches!(dst.len(), 1 | 2 | 4 | 8 | 16 | 32) {
            return self.shared.read_bytes(address, dst);
        }
        // SAFETY: the constructor requires a single pinned mapping table.
        if unsafe { self.hint.read(address, dst) } {
            return Ok(());
        }
        // Populate dense mappings even when the first operation is a load.
        self.shared.read_with_page_hint::<true>(address, dst, Some(self.hint)).map(|_| ())
    }

    fn guest_write_bytes(&mut self, address: u64, src: &[u8]) -> Result<(), MemoryError> {
        // SAFETY: the same permit covers both fallback and native probes.
        unsafe { self.shared.write_scalar_with_hint(self.hint, address, src) }
    }

    fn guest_xchg(
        &mut self,
        address: u64,
        new: &[u8],
        old: &mut [u8],
    ) -> Result<(), MemoryError> {
        let len = new.len();
        debug_assert_eq!(len, old.len());
        self.shared.atomic_rmw(address, len, |bytes| {
            old.copy_from_slice(bytes);
            bytes.copy_from_slice(new);
            ((), true)
        })
    }

    fn can_write(&self, address: u64, len: usize) -> bool {
        self.shared.can_write(address, len)
    }

    fn read_time_stamp_counter(&mut self) -> Option<u64> {
        Some(self.shared.memory.read_time_stamp_counter())
    }

    fn as_guest_memory_mut(&mut self) -> Option<&mut GuestMemory> {
        None
    }
}

enum SharedSpan<'a> {
    Dense(&'a DenseRegion, usize, usize),
    Single(usize, usize),
    Walk(usize, u64),
    Empty,
}

impl<'a> SharedMemory<'a> {
    pub(crate) fn new(memory: &'a GuestMemory) -> Self {
        Self { memory }
    }

    pub(crate) fn validate_copy(&self, source: u64, dest: u64, len: usize) -> Result<(), MemoryError> {
        self.memory.validate_access(source, len, "read")?;
        self.memory.validate_access(dest, len, "write")
    }

    /// A single-region hit uses the same first region as the checked walk. For
    /// split or faulting spans resume at that index so the fallback
    /// never repeats the lookup. Empty accesses retain the endpoint rules.
    #[inline]
    fn shared_span(
        &self,
        address: u64,
        len: usize,
        required: &'static str,
    ) -> Result<SharedSpan<'_>, MemoryError> {
        if len == 0 {
            self.memory.resolve_validated(address, 0, Some(required))?;
            #[cfg(debug_assertions)]
            self.oracle(address, 0, &[]);
            Ok(SharedSpan::Empty)
        } else {
            let end = address
                .checked_add(len as u64)
                .ok_or(MemoryError::Overflow)?;
            let (index, region) = self
                .memory
                .first_ending_after(address)
                .ok_or(MemoryError::UnmappedAddress(address))?;
            let want = want_for(Some(required));
            if region.base <= address
                && end <= region.base + region.data.len() as u64
                && !region.guard
                && want.is_some_and(|kind| permission_granted(region, kind))
            {
                let offset = (address - region.base) as usize;
                #[cfg(debug_assertions)]
                self.oracle(address, len, &[(index, offset, len)]);
                return Ok(match &region.data {
                    RegionData::Dense(bytes) => SharedSpan::Dense(bytes, offset, index),
                    _ => SharedSpan::Single(index, offset),
                });
            }
            Ok(SharedSpan::Walk(index, end))
        }
    }

    // Keep the eight-piece buffer out of the common span result. Resume
    // from the already resolved index and validate before touching bytes.
    #[cold]
    fn shared_walk(
        &self,
        index: usize,
        address: u64,
        end: u64,
        required: &'static str,
    ) -> Result<ResolvedPieces, MemoryError> {
        let mut pieces = ResolvedPieces::new();
        self.memory.walk_pieces_from(
            index,
            address,
            end,
            want_for(Some(required)),
            Some(required),
            |i, offset, take| pieces.push((i, offset, take)),
        )?;
        #[cfg(debug_assertions)]
        self.oracle(address, (end - address) as usize, pieces.as_slice());
        Ok(pieces)
    }

    /// Read `dst.len()` bytes at `address`, taking each touched region's own
    /// shared read lock in address order. Safe to call from several host
    /// threads at once; the whole span is resolved (and faults exactly like
    /// the exclusive path) before any byte is copied.
    pub(crate) fn read_bytes(&self, address: u64, dst: &mut [u8]) -> Result<(), MemoryError> {
        self.read_with_image_span::<false>(address, dst).map(|_| ())
    }

    /// A shared block permit pins the mapping table. Only expose a span for
    /// an unambiguous read-only image region: guest stores require write
    /// permission and loader patches or protection changes require exclusion.
    #[inline]
    pub(crate) fn read_with_image_span<const CACHE: bool>(
        &self,
        address: u64,
        dst: &mut [u8],
    ) -> Result<Option<(*const u8, u64, u64)>, MemoryError> {
        self.read_with_page_hint::<CACHE>(address, dst, None)
    }

    #[inline]
    pub(crate) fn read_with_page_hint<const CACHE: bool>(
        &self,
        address: u64,
        dst: &mut [u8],
        hint: Option<&mut SharedPageHint>,
    ) -> Result<Option<(*const u8, u64, u64)>, MemoryError> {
        let pieces = match self.shared_span(address, dst.len(), "read")? {
            SharedSpan::Single(index, offset) => {
                let regions = &self.memory.regions;
                let region = &regions[index];
                let within = offset % W49_PAGE;
                if let Some(hint) = hint
                    && let RegionData::Wave49 { pages, len } = &region.data
                    && dst.len() <= W49_PAGE - within
                    && *len - (offset - within) >= W49_PAGE
                    && (index == 0 || regions[index - 1].base < region.base)
                    && regions.get(index + 1).is_none_or(|next| next.base >= region.base + *len as u64)
                {
                    if let Some(page) = pages.get(&(offset / W49_PAGE)) {
                        let base = address - within as u64;
                        hint.insert(SharedMapping {
                            base,
                            end: base + W49_PAGE as u64,
                            writable: region.permissions.write,
                            backing: SharedBacking::Page(std::ptr::NonNull::from(page)),
                        });
                        let guard = page.0.read().unwrap();
                        copy_page_bytes(dst, &guard[within..within + dst.len()]);
                    } else {
                        dst.fill(0);
                    }
                    return Ok(None);
                }
                region.data.read(offset, dst);
                return Ok(None);
            }
            SharedSpan::Dense(bytes, offset, index) => {
                if CACHE {
                    let regions = &self.memory.regions;
                    let region = &regions[index];
                    let base = region.base;
                    let end = base + bytes.len() as u64;
                    let unique = (index == 0 || regions[index - 1].base < base)
                        && regions.get(index + 1).is_none_or(|next| next.base >= end);
                    if unique && !region.permissions.write
                        && region.allocation == AllocationKind::ImageOrStatic
                    {
                        // The same read-only image proof used for the inline
                        // mirror covers this first load. Reuse the allocation
                        // already published by instruction verification.
                        let ptr = bytes.code_base.load(Ordering::Acquire);
                        if !ptr.is_null() {
                            // SAFETY: the shared permit excludes remapping, and
                            // shared writers cannot modify a read-only image.
                            // The checked span is inside the published length.
                            let live = unsafe { std::slice::from_raw_parts(ptr, bytes.len()) };
                            dst.copy_from_slice(&live[offset..offset + dst.len()]);
                            return Ok(Some((ptr, base, end)));
                        }
                        let guard = bytes.guard();
                        dst.copy_from_slice(&guard[offset..offset + dst.len()]);
                        return Ok(Some((guard.as_ptr(), base, end)));
                    }
                    if unique && let Some(hint) = hint {
                        hint.insert(SharedMapping {
                            base,
                            end,
                            writable: region.permissions.write,
                            backing: SharedBacking::Dense(std::ptr::NonNull::from(bytes)),
                        });
                    }
                }
                bytes.read(offset..offset + dst.len(), dst);
                return Ok(None);
            }
            SharedSpan::Walk(index, end) => self.shared_walk(index, address, end, "read")?,
            SharedSpan::Empty => return Ok(None),
        };
        let mut done = 0;
        for &(index, offset, take) in pieces.as_slice() {
            self.memory.regions[index]
                .data
                .read(offset, &mut dst[done..done + take]);
            done += take;
        }
        Ok(None)
    }

    /// Resolve the entire span before taking the backing's write lock.
    /// Unsupported spans are refused before mutation. Reports the store to the
    /// counted guest-write scope and the interpreter watch exactly as
    /// [`GuestMemory::write_bytes`] does.
    pub(crate) fn write_bytes(&self, address: u64, src: &[u8]) -> Result<(), MemoryError> {
        self.write_resolved(address, src, None)
    }

    fn write_resolved(
        &self,
        address: u64,
        src: &[u8],
        hint: Option<&mut SharedPageHint>,
    ) -> Result<(), MemoryError> {
        match self.shared_span(address, src.len(), "write")? {
            SharedSpan::Dense(bytes, offset, index) => {
                bytes.write(offset..offset + src.len(), src);
                if let Some(hint) = hint {
                    let regions = &self.memory.regions;
                    let region = &regions[index];
                    let base = region.base;
                    let end = base + bytes.len() as u64;
                    // Loads trust a hit to grant read access. A successful
                    // write alone cannot establish that permission.
                    if region.permissions.read
                        && (index == 0 || regions[index - 1].base < base)
                        && regions.get(index + 1).is_none_or(|next| next.base >= end)
                    {
                        hint.insert(SharedMapping {
                            base,
                            end,
                            writable: true,
                            backing: SharedBacking::Dense(std::ptr::NonNull::from(bytes)),
                        });
                    }
                }
            }
            SharedSpan::Single(index, offset) => {
                self.write_shared_single(address, src, index, offset, hint)?;
            }
            SharedSpan::Walk(index, end) => {
                let pieces = self.shared_walk(index, address, end, "write")?;
                self.write_shared_pieces(address, src, pieces.as_slice())?;
            }
            // shared_span already checked the address. No store to report.
            SharedSpan::Empty => return Ok(()),
        }
        self.report_store(address, src);
        Ok(())
    }

    /// # Safety
    /// `hint` must come from this memory with no intervening exclusive
    /// window. The current permit must pin all readable, unambiguous spans.
    #[inline]
    pub(crate) unsafe fn write_scalar_with_hint(
        &self,
        hint: &mut SharedPageHint,
        address: u64,
        src: &[u8],
    ) -> Result<(), MemoryError> {
        if !matches!(src.len(), 1 | 2 | 4 | 8 | 16 | 32) {
            return self.write_bytes(address, src);
        }
        let Some((mapping, start)) = hint.find(address, src.len()) else {
            return self.write_resolved(address, src, Some(hint));
        };
        let range = start..start + src.len();
        match mapping.backing {
            SharedBacking::Dense(dense) if mapping.writable => {
                // SAFETY: the permit pins both the region and its permissions.
                unsafe { dense.as_ref() }.write(range, src);
            }
            SharedBacking::Page(page) if mapping.writable && Self::sparse_stores_enabled() => {
                // SAFETY: the permit pins the page lock. These widths cannot
                // reclaim a full page; detach shared snapshots under that lock.
                let mut bytes = unsafe { page.as_ref() }.0.write().unwrap();
                copy_page_bytes(&mut Arc::make_mut(&mut *bytes)[range], src);
            }
            _ => return self.write_bytes(address, src),
        }
        self.report_store(address, src);
        Ok(())
    }

    fn report_store(&self, address: u64, src: &[u8]) {
        crate::graphics::note_cpu_store(self.memory, address, src.len());
        crate::host_threads::note_guest_store(address, src.len() as u64);
        if interp_va_watch_possible() {
            crate::dbt::watch_interp_access("store", address, src);
        }
    }

    /// Fill a guest span under per-region/page locks without a bounce buffer.
    /// Dense spans, zero fills of absent or resident sparse pages, and fills of
    /// already-resident sparse pages need no exclusive window. Any operation
    /// that would allocate or reclaim a page is refused whole before mutation
    /// so the dispatcher retries under an exclusive window.
    pub(crate) fn fill_bytes(&self, address: u64, byte: u8, len: usize) -> Result<(), MemoryError> {
        match self.shared_span(address, len, "write")? {
            SharedSpan::Dense(bytes, offset, _) => bytes.fill(offset..offset + len, byte),
            SharedSpan::Single(index, offset) => {
                self.fill_shared_pieces(address, byte, &[(index, offset, len)])?;
            }
            SharedSpan::Walk(index, end) => {
                let pieces = self.shared_walk(index, address, end, "write")?;
                self.fill_shared_pieces(address, byte, pieces.as_slice())?;
            }
            SharedSpan::Empty => return Ok(()),
        }
        crate::graphics::note_cpu_store(self.memory, address, len);
        crate::host_threads::note_guest_store(address, len as u64);
        if interp_va_watch_possible() {
            let bytes = vec![byte; len];
            crate::dbt::watch_interp_access("store", address, &bytes);
        }
        Ok(())
    }

    // Compare stores and fills independently using the same binary.
    fn shared_store_enabled(name: &'static str, setting: &'static std::sync::OnceLock<bool>) -> bool {
        *setting.get_or_init(|| std::env::var(name).as_deref() != Ok("0"))
    }

    fn fill_shared_pieces(
        &self,
        address: u64,
        byte: u8,
        pieces: &[(usize, usize, usize)],
    ) -> Result<(), MemoryError> {
        static FILLS: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        let refuse = || MemoryError::PermissionViolation {
            address,
            required: "dense-shared",
        };
        // Check every non-dense piece before writing anything: allocation and
        // reclamation are the exclusive window's job, not a partial shared
        // mutation followed by a retry.
        for &(index, offset, take) in pieces {
            let data = &self.memory.regions[index].data;
            match data {
                RegionData::Dense(_) => {}
                RegionData::Wave49 { .. }
                    if !Self::shared_store_enabled("XENORA_SHARED_SPARSE_FILLS", &FILLS) =>
                {
                    return Err(refuse());
                }
                RegionData::Wave49 { pages, .. } => {
                    let end = offset.checked_add(take).ok_or(MemoryError::Overflow)?;
                    if take == 0 {
                        continue;
                    }
                    let first = offset / W49_PAGE;
                    let last = (end - 1) / W49_PAGE;
                    if byte != 0
                        && pages.range(first..=last).count() != last - first + 1
                    {
                        return Err(refuse());
                    }
                    for (&key, page) in pages.range(first..=last) {
                        let start = key * W49_PAGE;
                        let lo = offset.saturating_sub(start);
                        let hi = (end - start).min(W49_PAGE);
                        if byte == 0 {
                            let bytes = page.0.read().unwrap_or_else(|e| e.into_inner());
                            let remains = page_has_data(&bytes[..lo])
                                || page_has_data(&bytes[hi..]);
                            if !remains {
                                if lo == 0 && hi == W49_PAGE && !page_has_data(&bytes[..]) {
                                    continue;
                                }
                                return Err(refuse());
                            }
                        }
                    }
                }
                _ => return Err(refuse()),
            }
        }
        for &(index, offset, take) in pieces {
            if take == 0 {
                continue;
            }
            let region = &self.memory.regions[index];
            match &region.data {
                RegionData::Dense(bytes) => bytes.fill(offset..offset + take, byte),
                RegionData::Wave49 { pages, .. } => {
                    let end = offset + take;
                    let first = offset / W49_PAGE;
                    let last = (end - 1) / W49_PAGE;
                    for (&key, page) in pages.range(first..=last) {
                        let start = key * W49_PAGE;
                        let lo = offset.saturating_sub(start);
                        let hi = (end - start).min(W49_PAGE);
                        let mut bytes = page.0.write().unwrap_or_else(|e| e.into_inner());
                        // The preflight above already refused every fill
                        // that would empty a page; an already-zero full
                        // page is a no-op that keeps its resident slot.
                        if byte == 0
                            && lo == 0
                            && hi == W49_PAGE
                            && !page_has_data(&bytes[..])
                        {
                            continue;
                        }
                        Arc::make_mut(&mut *bytes)[lo..hi].fill(byte);
                    }
                }
                _ => unreachable!("checked non-dense backings above"),
            }
        }
        Ok(())
    }

    fn sparse_stores_enabled() -> bool {
        static SPARSE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        Self::shared_store_enabled("XENORA_SHARED_SPARSE_STORES", &SPARSE)
    }

    // Keep single-page vector stores out of the two-pass chunk walker.
    // shared_span has already checked the entire nonempty destination.
    #[inline]
    fn write_shared_single(
        &self,
        address: u64,
        src: &[u8],
        index: usize,
        offset: usize,
        hint: Option<&mut SharedPageHint>,
    ) -> Result<(), MemoryError> {
        let within = offset % W49_PAGE;
        let take = src.len();
        if take <= W49_PAGE - within
            && let RegionData::Wave49 { pages, len } = &self.memory.regions[index].data
            && Self::sparse_stores_enabled()
        {
            match pages.get(&(offset / W49_PAGE)) {
                Some(page) if take < W49_PAGE || page_has_data(src) => {
                    let mut bytes = page.0.write().unwrap();
                    copy_page_bytes(&mut Arc::make_mut(&mut *bytes)[within..within + take], src);
                    drop(bytes);
                    let regions = &self.memory.regions;
                    let region = &regions[index];
                    if let Some(hint) = hint
                        && region.permissions.read
                        && *len - (offset - within) >= W49_PAGE
                        && (index == 0 || regions[index - 1].base < region.base)
                        && regions.get(index + 1).is_none_or(|next| next.base >= region.base + *len as u64)
                    {
                        let base = address - within as u64;
                        hint.insert(SharedMapping {
                            base,
                            end: base + W49_PAGE as u64,
                            writable: true,
                            backing: SharedBacking::Page(std::ptr::NonNull::from(page)),
                        });
                    }
                    return Ok(());
                }
                None if !page_has_data(src) => return Ok(()),
                _ => {
                    return Err(MemoryError::PermissionViolation {
                        address,
                        required: "dense-shared",
                    });
                }
            }
        }
        self.write_shared_pieces(address, src, &[(index, offset, take)])
    }

    fn write_shared_pieces(
        &self,
        address: u64,
        src: &[u8],
        pieces: &[(usize, usize, usize)],
    ) -> Result<(), MemoryError> {
        static PHYSICAL: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        // Split the immutable bounce buffer at destination page boundaries.
        // Both passes see identical chunks, including unaligned endpoints.
        let chunks = |within: usize| {
            let first = (W49_PAGE - within).min(src.len());
            std::iter::once((within, &src[..first]))
                .chain(src[first..].chunks(W49_PAGE).map(|part| (0, part)))
                .enumerate()
        };
        // Partial zero writes on private pages preserve residency. A full
        // zero page must still be reclaimed under exclusive access.
        if let &[(index, offset, take)] = pieces
            && let RegionData::Wave49 { pages, .. } = &self.memory.regions[index].data
            && Self::sparse_stores_enabled()
            && take > 0
        {
            let within = offset % W49_PAGE;
            if take > W49_PAGE - within {
                // The permit pins page membership. No page contents are
                // needed to decide whether a private write changes residency.
                let first = offset / W49_PAGE;
                for (i, (_, part)) in chunks(within) {
                    let present = pages.contains_key(&(first + i));
                    if (!present || part.len() == W49_PAGE) && present != page_has_data(part) {
                        return Err(MemoryError::PermissionViolation {
                            address,
                            required: "dense-shared",
                        });
                    }
                }
                for (i, (lo, part)) in chunks(within) {
                    if let Some(page) = pages.get(&(first + i)) {
                        let mut bytes = page.0.write().unwrap();
                        copy_page_bytes(&mut Arc::make_mut(&mut *bytes)[lo..lo + part.len()], part);
                    }
                }
                return Ok(());
            }
        }
        // All aliases use the same mutex. Keep allocation and last-byte
        // reclamation exclusive so the resident budget cannot change here.
        if let &[(index, offset, take)] = pieces
            && let RegionData::PhoenixPhysical { views } = &self.memory.regions[index].data
            && Self::shared_store_enabled("XENORA_SHARED_PHYSICAL_STORES", &PHYSICAL)
            && take > 0
            && take <= PHOENIX_PHYSICAL_PAGE - offset % PHOENIX_PHYSICAL_PAGE
        {
            let view = &views[offset / PHOENIX_PHYSICAL_PAGE];
            let pos = view.offset + (offset % PHOENIX_PHYSICAL_PAGE) as u64;
            let within = (pos % W49_PAGE as u64) as usize;
            if take > W49_PAGE - within {
                // One contiguous view cannot revisit a backing page. Hold
                // its mutex across both passes so aliases cannot invalidate
                // the last-live-byte check between validation and mutation.
                let mut store = view.store.lock().expect("physical backing");
                let first = pos / W49_PAGE as u64;
                for (i, (lo, part)) in chunks(within) {
                    let stable = match store.pages.get(&(first + i as u64)) {
                        None => !page_has_data(part),
                        Some(page) => page_has_data(part)
                            || page_has_data(&page[..lo])
                            || page_has_data(&page[lo + part.len()..]),
                    };
                    if !stable {
                        return Err(MemoryError::PermissionViolation {
                            address,
                            required: "dense-shared",
                        });
                    }
                }
                for (i, (lo, part)) in chunks(within) {
                    if let Some(page) = store.pages.get_mut(&(first + i as u64)) {
                        copy_page_bytes(&mut page[lo..lo + part.len()], part);
                    }
                }
                return Ok(());
            } else {
                let nonzero = page_has_data(src);
                let mut store = view.store.lock().expect("physical backing");
                let key = pos / W49_PAGE as u64;
                match store.pages.get_mut(&key) {
                    None if !nonzero => return Ok(()),
                    // Resident physical pages contain data. If the destination
                    // is already zero, none of it can be the last live byte.
                    Some(page) if !nonzero && !page_has_data(&page[within..within + take]) => {
                        return Ok(());
                    }
                    Some(page)
                        if nonzero
                            || page_has_data(&page[..within])
                            || page_has_data(&page[within + take..]) =>
                    {
                        copy_page_bytes(&mut page[within..within + take], src);
                        return Ok(());
                    }
                    _ => {}
                }
            }
        }
        if pieces
            .iter()
            .any(|&(index, _, _)| !matches!(self.memory.regions[index].data, RegionData::Dense(_)))
        {
            return Err(MemoryError::PermissionViolation {
                address,
                required: "dense-shared",
            });
        }
        let mut done = 0;
        for &(index, offset, take) in pieces {
            let RegionData::Dense(bytes) = &self.memory.regions[index].data else {
                unreachable!("checked dense above")
            };
            bytes.write(offset..offset + take, &src[done..done + take]);
            done += take;
        }
        Ok(())
    }

    /// Atomic read-modify-write over one dense region or resident private
    /// page: resolve the span with write permission, take its write lock, let
    /// `update` read and rewrite the bytes in place, and report the store to
    /// the same hooks as [`Self::write_bytes`]. `update` returns the
    /// caller's result and whether it changed the bytes. A span that cannot
    /// be served under one lock without changing residency is
    /// refused whole with `dense-shared`, so the dispatcher retries the
    /// instruction under an exclusive window instead of tearing the update.
    pub(crate) fn atomic_rmw<R>(
        &self,
        address: u64,
        len: usize,
        update: impl FnOnce(&mut [u8]) -> (R, bool),
    ) -> Result<R, MemoryError> {
        if len > 16 {
            return Err(MemoryError::PermissionViolation {
                address,
                required: "dense-shared",
            });
        }
        let pieces = self
            .memory
            .resolve_stacked(address, len, Some("write"))?;
        #[cfg(debug_assertions)]
        self.oracle(address, len, pieces.as_slice());
        let &[(index, offset, take)] = pieces.as_slice() else {
            return Err(MemoryError::PermissionViolation {
                address,
                required: "dense-shared",
            });
        };
        if take != len {
            return Err(MemoryError::PermissionViolation {
                address,
                required: "dense-shared",
            });
        }
        let refuse = || MemoryError::PermissionViolation {
            address,
            required: "dense-shared",
        };
        let mut stored = [0u8; 16];
        let apply = |slice: &mut [u8]| {
            let (result, wrote) = update(slice);
            if wrote {
                stored[..take].copy_from_slice(slice);
            }
            (result, wrote)
        };
        let (result, wrote) = match &self.memory.regions[index].data {
            RegionData::Dense(bytes) => {
                bytes.with_exclusive(|vec| apply(&mut vec[offset..offset + take]))
            }
            RegionData::Wave49 { pages, .. }
                if take > 0
                    && take <= W49_PAGE - offset % W49_PAGE
                    && Self::sparse_stores_enabled() =>
            {
                // A partial private-page write never reclaims the page, even
                // when it clears the last byte. Detach snapshots under the
                // same lock as ordinary shared stores before updating.
                let page = pages.get(&(offset / W49_PAGE)).ok_or_else(refuse)?;
                let within = offset % W49_PAGE;
                let mut bytes = page.0.write().unwrap();
                apply(&mut Arc::make_mut(&mut *bytes)[within..within + take])
            }
            _ => return Err(refuse()),
        };
        if wrote {
            crate::graphics::note_cpu_store(self.memory, address, take);
            crate::host_threads::note_guest_store(address, take as u64);
            if interp_va_watch_possible() {
                crate::dbt::watch_interp_access("store", address, &stored[..take]);
            }
        }
        Ok(result)
    }

    /// Little-endian 32-bit shared read.
    pub(crate) fn read_u32(&self, address: u64) -> Result<u32, MemoryError> {
        let mut buf = [0u8; 4];
        self.read_bytes(address, &mut buf)?;
        Ok(u32::from_le_bytes(buf))
    }

    /// Little-endian 32-bit shared write.
    pub(crate) fn write_u32(&self, address: u64, value: u32) -> Result<(), MemoryError> {
        self.write_bytes(address, &value.to_le_bytes())
    }

    /// Little-endian 64-bit shared read.
    pub(crate) fn read_u64(&self, address: u64) -> Result<u64, MemoryError> {
        let mut buf = [0u8; 8];
        self.read_bytes(address, &mut buf)?;
        Ok(u64::from_le_bytes(buf))
    }

    /// Little-endian 64-bit shared write.
    pub(crate) fn write_u64(&self, address: u64, value: u64) -> Result<(), MemoryError> {
        self.write_bytes(address, &value.to_le_bytes())
    }

    /// Whether the complete span is writable. The region table and its
    /// permission bits are immutable while a shared permit is held, so the
    /// exclusive handle's check is safe to read from a shared slice.
    pub(crate) fn can_write(&self, address: u64, len: usize) -> bool {
        self.memory.can_write(address, len)
    }

    /// Debug-only replay oracle: the span the shared path just resolved must
    /// be exactly what an independent walk over the *exact* region search
    /// (no probe cache, no radix hint) finds. A cached or hinted resolution
    /// that disagrees with the live table is a bug this panics on.
    #[cfg(debug_assertions)]
    fn oracle(&self, address: u64, len: usize, pieces: &[(usize, usize, usize)]) {
        let exact = exact_pieces(self.memory, address, len);
        assert_eq!(
            pieces,
            exact.as_slice(),
            "shared access at {address:#x}+{len} resolved {pieces:?} but the exact region search finds {exact:?}"
        );
    }
}

/// Independent piece walk for the debug oracle: resolves `[address, address +
/// len)` against [`GuestMemory::exact_ending_after`] only, applying the same
/// piece rules as the resolver (a region must start at or below the cursor and
/// end after it; the span advances to the region end). Panics if the exact
/// search cannot span a byte the shared path claimed, so a disagreement is
/// always reported, never silently skipped.
#[cfg(debug_assertions)]
fn exact_pieces(memory: &GuestMemory, address: u64, len: usize) -> Vec<(usize, usize, usize)> {
    let end = address
        .checked_add(len as u64)
        .expect("oracle span overflow");
    let mut pieces = Vec::new();
    let mut cursor = address;
    while cursor < end {
        let index = memory
            .exact_ending_after(cursor)
            .unwrap_or_else(|| panic!("exact region search lost {cursor:#x}"));
        let region = &memory.regions[index];
        assert!(
            region.base <= cursor,
            "exact region search returned a region starting at {:#x} for {cursor:#x}",
            region.base
        );
        let region_end = region.base + region.data.len() as u64;
        assert!(
            cursor < region_end,
            "exact region search returned a region ending at {region_end:#x} for {cursor:#x}"
        );
        let take = (end.min(region_end) - cursor) as usize;
        pieces.push((index, (cursor - region.base) as usize, take));
        cursor += take as u64;
    }
    pieces
}

#[cfg(test)]
mod shared_memory_tests {
    use super::{GuestMemory, MemoryPermissions, SharedMemory};

    #[test]
    fn shared_fallback_read_first_reuses_dense_mapping_for_scalar_and_vector_access() {
        use crate::x86_exec::ExecMemory;
        let mut memory = GuestMemory::new();
        memory.map_region(0x1000, 64, MemoryPermissions::READ_WRITE).unwrap();
        memory.write_u64(0x1000, 42).unwrap();
        let mut hint = super::SharedPageHint::default();
        // SAFETY: the same memory stays borrowed for the entire test.
        let mut exec = unsafe { super::SharedExecMemory::new(&memory, &mut hint) };
        super::FIRST_ENDING_AFTER_CALLS.with(|calls| {
            calls.set(0);
            let mut head = [0; 8];
            exec.guest_read_bytes(0x1000, &mut head).unwrap();
            assert_eq!(u64::from_le_bytes(head), 42);
            for len in [1, 2, 4, 8, 16, 32] {
                let mut got = [0; 32];
                exec.guest_write_bytes(0x1011, &[len as u8; 32][..len]).unwrap();
                exec.guest_read_bytes(0x1011, &mut got[..len]).unwrap();
                assert_eq!(&got[..len], &[len as u8; 32][..len]);
            }
            assert_eq!(calls.get(), 1);
            assert!(exec.guest_read_bytes(0x103c, &mut head).is_err());
            assert!(exec.guest_write_bytes(0x103f, &[1, 2]).is_err());
        });
    }

    #[test]
    fn shared_vector_fallback_reuses_mapping_across_invocations() {
        use crate::x86_exec::ExecMemory;
        let mut memory = GuestMemory::new();
        memory.map_region(0x1000, 64, MemoryPermissions::READ_WRITE).unwrap();
        let mut hint = super::SharedPageHint::default();
        super::FIRST_ENDING_AFTER_CALLS.with(|calls| {
            calls.set(0);
            // SAFETY: neither invocation changes the mapping table.
            unsafe { super::SharedExecMemory::new(&memory, &mut hint) }
                .guest_write_bytes(0x1020, &[5; 32]).unwrap();
            // SAFETY: the same shared borrow still pins the dense mapping.
            let mut next = unsafe { super::SharedExecMemory::new(&memory, &mut hint) };
            let mut bytes = [0; 16];
            next.guest_read_bytes(0x1030, &mut bytes).unwrap();
            assert_eq!(bytes, [5; 16]);
            assert_eq!(calls.get(), 1);
            assert!(next.guest_write_bytes(0x1030, &[7; 32]).is_err());
            next.guest_read_bytes(0x1030, &mut bytes).unwrap();
            assert_eq!(bytes, [5; 16]);
        });
    }

    #[test]
    fn shared_vector_hint_reuses_page_and_refuses_partial_allocation() {
        let mut memory = GuestMemory::new();
        memory.wave48_configure_gpu_va(4).unwrap();
        let base = memory.wave49_commit_gpu_va(2 * 1024 * 1024).unwrap();
        memory.write_u64(base, 1).unwrap();
        let snapshot = memory.clone();
        let shared = SharedMemory::new(&memory);
        let mut hint = super::SharedPageHint::default();
        super::FIRST_ENDING_AFTER_CALLS.with(|calls| {
            calls.set(0);
            // SAFETY: the shared borrow pins the same page lock for both stores.
            unsafe {
                shared.write_scalar_with_hint(&mut hint, base + 1, &[2; 16]).unwrap();
                shared.write_scalar_with_hint(&mut hint, base + 4064, &[3; 32]).unwrap();
            }
            assert_eq!(calls.get(), 1);
        });
        // SAFETY: the mapping table is still pinned. The second page is absent.
        let result = unsafe { shared.write_scalar_with_hint(&mut hint, base + 4080, &[4; 32]) };
        assert_eq!(
            result,
            Err(super::MemoryError::PermissionViolation {
                address: base + 4080,
                required: "dense-shared",
            })
        );
        let mut bytes = [0; 32];
        memory.read_bytes(base + 4064, &mut bytes).unwrap();
        assert_eq!(bytes, [3; 32]);
        assert_eq!(memory.read_u64(base + 1), Ok(u64::from_le_bytes([2; 8])));
        assert_eq!(snapshot.read_u64(base), Ok(1));
        assert_eq!(snapshot.read_u64(base + 4080), Ok(0));
    }

    #[test]
    fn shared_vector_store_refuses_guarded_tail_before_copy() {
        let mut memory = GuestMemory::new();
        memory.map_region(0x1000, 16, MemoryPermissions::READ_WRITE).unwrap();
        memory.map_region(0x1010, 16, MemoryPermissions::READ_WRITE).unwrap();
        memory.regions[1].guard = true;
        let shared = SharedMemory::new(&memory);
        assert_eq!(
            shared.write_bytes(0x1000, &[7; 32]),
            Err(super::MemoryError::PermissionViolation {
                address: 0x1010,
                required: "guard",
            })
        );
        assert_eq!(memory.read_u64(0x1000), Ok(0));
        assert!(memory.regions[1].guard);
    }

    #[test]
    fn scalar_hint_checks_both_bounds_in_every_slot_before_copying() {
        let mut memory = GuestMemory::new();
        let bases = [0x1000, 0x2000, 0x3000, 0x4000];
        for base in bases {
            memory.map_region(base, 17, MemoryPermissions::READ_WRITE).unwrap();
            memory.write_u64(base + 9, base).unwrap();
        }
        let shared = SharedMemory::new(&memory);
        let mut hint = super::SharedPageHint::default();
        for base in bases {
            shared.read_with_page_hint::<true>(base, &mut [0], Some(&mut hint)).unwrap();
        }
        for base in bases {
            let mut bytes = [0; 8];
            // SAFETY: all four mappings remain pinned by the same shared borrow.
            assert!(unsafe { hint.read(base + 9, &mut bytes) });
            assert_eq!(bytes, base.to_le_bytes());
            for address in [base - 1, base + 10, u64::MAX - 3] {
                // SAFETY: the mapping table is unchanged throughout the test.
                assert!(!unsafe { hint.read(address, &mut bytes) });
                assert_eq!(bytes, base.to_le_bytes());
            }
            assert!(hint.find(base + 16, 0).is_some());
            assert!(hint.find(base + 17, 0).is_none());
        }
    }

    #[test]
    fn first_store_reuses_resident_page_without_sharing_snapshot_writes() {
        let mut memory = GuestMemory::new();
        memory.wave48_configure_gpu_va(4).unwrap();
        let base = memory.wave49_commit_gpu_va(2 * 1024 * 1024).unwrap();
        memory.write_u64(base, 1).unwrap();
        let snapshot = memory.clone();
        let shared = SharedMemory::new(&memory);
        let mut hint = super::SharedPageHint::default();
        super::FIRST_ENDING_AFTER_CALLS.with(|calls| {
            calls.set(0);
            for offset in 0..128u64 {
                // SAFETY: the shared borrow pins the resident page lock.
                unsafe { shared.write_scalar_with_hint(&mut hint, base + offset, &[7]) }.unwrap();
            }
            assert_eq!(calls.get(), 1);
        });
        assert_eq!(snapshot.read_u64(base), Ok(1));
        assert_eq!(memory.read_u64(base), Ok(u64::from_le_bytes([7; 8])));
        assert!(hint.find(base + 4092, 8).is_none());
    }

    #[test]
    fn first_store_seeds_only_readable_dense_mappings() {
        let mut memory = GuestMemory::new();
        let mut write_only = MemoryPermissions::READ_WRITE;
        write_only.read = false;
        memory.map_region(0x1000, 128, MemoryPermissions::READ_WRITE).unwrap();
        memory.map_region(0x2000, 128, write_only).unwrap();
        let shared = SharedMemory::new(&memory);
        let mut hint = super::SharedPageHint::default();
        super::FIRST_ENDING_AFTER_CALLS.with(|calls| {
            calls.set(0);
            for offset in 0..128u64 {
                // SAFETY: one unchanged mapping table for this entire test.
                unsafe { shared.write_scalar_with_hint(&mut hint, 0x1000 + offset, &[offset as u8]) }
                    .unwrap();
            }
            assert_eq!(calls.get(), 1);
        });
        let mut byte = [0];
        // SAFETY: the same shared borrow pins both regions.
        unsafe {
            assert!(hint.read(0x107f, &mut byte));
            assert_eq!(byte, [127]);
            shared.write_scalar_with_hint(&mut hint, 0x2000, &[1]).unwrap();
            assert!(!hint.read(0x2000, &mut byte));
        }
        assert!(shared.read_bytes(0x2000, &mut byte).is_err());
        assert_eq!(byte, [127]);
    }

    #[test]
    fn scalar_store_hint_checks_permissions_edges_and_snapshot_isolation() {
        let mut memory = GuestMemory::new();
        memory.map_region(0x1000, 128, MemoryPermissions::READ_WRITE).unwrap();
        memory.map_region(0x2000, 128, MemoryPermissions::READ_EXECUTE).unwrap();
        memory.wave48_configure_gpu_va(4).unwrap();
        let base = memory.wave49_commit_gpu_va(2 * 1024 * 1024).unwrap();
        memory.write_u64(base, 1).unwrap();
        let snapshot = memory.clone();
        let shared = SharedMemory::new(&memory);
        let mut hint = super::SharedPageHint::default();
        for address in [base, 0x1000] {
            shared.read_with_page_hint::<true>(address, &mut [0; 8], Some(&mut hint)).unwrap();
        }
        super::FIRST_ENDING_AFTER_CALLS.with(|calls| {
            calls.set(0);
            for address in [base, 0x1000] {
                // SAFETY: the test retains the same immutable mapping table.
                unsafe { shared.write_scalar_with_hint(&mut hint, address, &42u64.to_le_bytes()) }.unwrap();
            }
            assert_eq!(calls.get(), 0);
        });
        assert_eq!(memory.read_u64(base), Ok(42));
        assert_eq!(snapshot.read_u64(base), Ok(1));
        assert_eq!(memory.read_u64(0x1000), Ok(42));
        shared.read_with_page_hint::<true>(0x2000, &mut [0; 8], Some(&mut hint)).unwrap();
        for address in [0x2000, 0x107f, base + 4095] {
            // SAFETY: same immutable mapping table as above.
            assert!(unsafe { shared.write_scalar_with_hint(&mut hint, address, &[1, 2]) }.is_err());
            assert_eq!(memory.read_u8(address), Ok(0));
        }
    }

    #[test]
    fn sparse_evictions_reuse_pinned_locks_and_reset_with_permit() {
        let mut memory = GuestMemory::new();
        memory.wave48_configure_gpu_va(4).unwrap();
        let base = memory.wave49_commit_gpu_va(2 * 1024 * 1024).unwrap();
        let page = super::W49_PAGE as u64;
        for i in 0..8 {
            memory.write_u8(base + i * page, 1).unwrap();
        }
        let shared = SharedMemory::new(&memory);
        let mut hint = super::SharedPageHint::default();
        for i in 0..8 {
            shared
                .write_resolved(base + i * page, &[2], Some(&mut hint))
                .unwrap();
        }
        let snapshot = memory.clone();
        assert!(hint.find(base + page - 1, 2).is_none());
        assert!(hint.find(base + 0x100 * page, 1).is_none());
        super::FIRST_ENDING_AFTER_CALLS.with(|calls| {
            calls.set(0);
            let mut exec = super::SharedExecMemory {
                shared,
                hint: &mut hint,
            };
            for i in 0..8 {
                let at = base + i * page + 7;
                crate::x86_exec::ExecMemory::guest_write_bytes(&mut exec, at, &[3]).unwrap();
            }
            assert_eq!(calls.get(), 0);
        });
        assert_eq!(memory.read_u8(base + 7), Ok(3));
        assert_eq!(snapshot.read_u8(base + 7), Ok(0));
        hint = super::SharedPageHint::default();
        assert!(hint.find(base, 1).is_none());
    }

    #[test]
    fn alternating_dense_and_sparse_scalars_search_once_per_mapping() {
        let mut memory = GuestMemory::new();
        for address in [0x1000, 0x2000, 0x3000] {
            memory.map_region(address, 128, MemoryPermissions::READ_WRITE).unwrap();
        }
        memory.wave48_configure_gpu_va(4).unwrap();
        let base = memory.wave49_commit_gpu_va(2 * 1024 * 1024).unwrap();
        let addresses = [0x1000, base, 0x2000, base + super::W49_PAGE as u64];
        for address in addresses {
            memory.write_u64(address, address).unwrap();
        }
        let snapshot = memory.clone();
        let shared = SharedMemory::new(&memory);
        let mut hint = super::SharedPageHint::default();
        let mut bytes = [0; 8];
        super::FIRST_ENDING_AFTER_CALLS.with(|calls| {
            calls.set(0);
            for round in 0..32 {
                for address in addresses {
                    // SAFETY: all entries share this unchanged mapping table.
                    if !unsafe { hint.read(address, &mut bytes) } {
                        shared.read_with_page_hint::<true>(address, &mut bytes, Some(&mut hint)).unwrap();
                    }
                    assert_eq!(u64::from_le_bytes(bytes), address + round);
                    let next = (address + round + 1).to_le_bytes();
                    // SAFETY: same immutable mapping table throughout.
                    unsafe { shared.write_scalar_with_hint(&mut hint, address, &next) }.unwrap();
                }
                assert_eq!(calls.get(), addresses.len());
            }
            shared.read_with_page_hint::<true>(0x3000, &mut bytes, Some(&mut hint)).unwrap();
            calls.set(0);
            // SAFETY: the same permit covers replacement and fallback.
            unsafe { shared.write_scalar_with_hint(&mut hint, 0x1000, &[7]) }.unwrap();
            assert_eq!(calls.get(), 1);
        });
        assert_eq!(memory.read_u8(0x1000), Ok(7));
        for address in addresses {
            assert_eq!(snapshot.read_u64(address), Ok(address));
        }
    }

    #[test]
    fn dense_and_sparse_reads_reuse_locked_mappings_in_one_permit() {
        let mut memory = GuestMemory::new();
        memory.map_region(0x1000, 128, MemoryPermissions::READ_WRITE).unwrap();
        memory.wave48_configure_gpu_va(4).unwrap();
        let base = memory.wave49_commit_gpu_va(2 * 1024 * 1024).unwrap();
        memory.write_u64(base, 1).unwrap();
        let shared = SharedMemory::new(&memory);
        let mut hint = super::SharedPageHint::default();
        let mut bytes = [0; 8];
        for address in [base, 0x1000] {
            shared.read_with_page_hint::<true>(address, &mut bytes, Some(&mut hint)).unwrap();
            shared.write_bytes(address + 8, &address.to_le_bytes()).unwrap();
        }
        super::FIRST_ENDING_AFTER_CALLS.with(|calls| {
            calls.set(0);
            for address in [base, 0x1000].into_iter().cycle().take(128) {
                // SAFETY: the test holds an unchanged mapping table throughout.
                assert!(unsafe { hint.read(address + 8, &mut bytes) });
                assert_eq!(bytes, address.to_le_bytes());
            }
            assert_eq!(calls.get(), 0);
        });
        for address in [0xfff, 0x1079, base - 1, base + 4090] {
            // SAFETY: same immutable mapping table as above.
            assert!(!unsafe { hint.read(address, &mut bytes) });
        }
    }

    #[test]
    fn shared_dense_hit_and_split_fault_each_search_once() {
        use super::FIRST_ENDING_AFTER_CALLS;
        let mut memory = GuestMemory::new();
        memory
            .map_region_with_data(0x1000, 4, MemoryPermissions::READ_WRITE, &[1, 2, 3, 4])
            .unwrap();
        let shared = SharedMemory::new(&memory);
        let mut bytes = [0; 4];
        FIRST_ENDING_AFTER_CALLS.with(|calls| {
            calls.set(0);
            shared.write_bytes(0x1002, &[5, 6]).unwrap();
            assert_eq!(calls.replace(0), 1);
            assert!(shared.write_bytes(0x1003, &[7, 8]).is_err());
            assert_eq!(calls.replace(0), 1);
            shared.read_bytes(0x1000, &mut bytes).unwrap();
            assert_eq!(calls.get(), 1);
        });
        assert_eq!(bytes, [1, 2, 5, 6]);
    }

    #[test]
    fn shared_reads_run_from_two_host_threads() {
        let payload: Vec<u8> = (0..0x100).map(|i| (i * 7 + 1) as u8).collect();
        let mut memory = GuestMemory::new();
        memory
            .map_region_with_data(
                0x8000,
                payload.len(),
                MemoryPermissions::READ_WRITE,
                &payload,
            )
            .unwrap();
        let shared = SharedMemory::new(&memory);
        std::thread::scope(|scope| {
            for offset in [0u64, 0x80] {
                let shared = shared;
                let expected = &payload[offset as usize..offset as usize + 0x40];
                scope.spawn(move || {
                    let mut buf = [0u8; 0x40];
                    shared.read_bytes(0x8000 + offset, &mut buf).unwrap();
                    assert_eq!(&buf, expected);
                });
            }
        });
    }

    /// The decoder's raw instruction span outlives its region read guard, so
    /// it must not be handed out for a region a shared slice can write through
    /// the region's write lock. Writable executable code falls back to the
    /// locked per-byte fetch; read-only executable code keeps the span.
    #[test]
    fn shared_writer_never_shares_a_region_with_an_unlocked_instruction_span() {
        let mut memory = GuestMemory::new();
        memory
            .map_region_with_data(
                0x8000,
                0x20,
                MemoryPermissions::READ_WRITE_EXECUTE,
                &[0x90; 0x20],
            )
            .unwrap();
        memory
            .map_region_with_data(0x9000, 0x20, MemoryPermissions::READ_EXECUTE, &[0x90; 0x20])
            .unwrap();
        let shared = SharedMemory::new(&memory);
        // The shared handle writes the first region under its lock; the
        // unlocked span would read the same bytes without that lock.
        shared.write_bytes(0x8000, &[0xcc; 8]).unwrap();
        assert_eq!(shared.read_u32(0x8000).unwrap(), 0xcccc_cccc);
        assert!(
            memory.instruction_bytes(0x8000).is_none(),
            "a raw instruction span over writable backing races a shared writer"
        );
        // The read-only region cannot be written through the shared handle,
        // so its span stays sound and the fast decode path keeps it.
        assert!(shared.write_bytes(0x9000, &[0xcc]).is_err());
        assert!(memory.instruction_bytes(0x9000).is_some());
    }

    /// Two host threads write disjoint halves of one dense region while both
    /// also read the other half back: the per-region lock serializes them and
    /// every access still resolves exactly (the debug oracle inside checks
    /// each one against the exact search).
    #[test]
    fn shared_writes_and_reads_run_from_two_host_threads() {
        let mut memory = GuestMemory::new();
        memory
            .map_region(0x4000, 0x1000, MemoryPermissions::READ_WRITE)
            .unwrap();
        let shared = SharedMemory::new(&memory);
        std::thread::scope(|scope| {
            for half in 0..2u64 {
                scope.spawn(move || {
                    let base = 0x4000 + half * 0x800;
                    for i in 0..0x100u64 {
                        let value = (half << 32) | i;
                        shared.write_u64(base + i * 8, value).unwrap();
                    }
                    for i in 0..0x100u64 {
                        let value = (half << 32) | i;
                        assert_eq!(shared.read_u64(base + i * 8).unwrap(), value);
                    }
                });
            }
        });
        for i in 0..0x100u64 {
            assert_eq!(memory.read_u64(0x4000 + i * 8).unwrap(), i);
            assert_eq!(memory.read_u64(0x4800 + i * 8).unwrap(), (1 << 32) | i);
        }
    }

    /// A checked span may cross adjacent regions: both pieces are read (and
    /// written) under their own region locks, in address order.
    #[test]
    fn shared_access_spans_two_dense_regions() {
        let mut memory = GuestMemory::new();
        memory
            .map_region_with_data(
                0x1000,
                8,
                MemoryPermissions::READ_WRITE,
                &[1, 2, 3, 4, 5, 6, 7, 8],
            )
            .unwrap();
        memory
            .map_region_with_data(
                0x1008,
                8,
                MemoryPermissions::READ_WRITE,
                &[11, 12, 13, 14, 15, 16, 17, 18],
            )
            .unwrap();
        let shared = SharedMemory::new(&memory);
        let mut buf = [0u8; 10];
        shared.read_bytes(0x1004, &mut buf).unwrap();
        assert_eq!(buf, [5, 6, 7, 8, 11, 12, 13, 14, 15, 16]);
        shared.write_bytes(0x1004, &[9; 10]).unwrap();
        assert_eq!(
            memory.read_u64(0x1000).unwrap(),
            u64::from_le_bytes([1, 2, 3, 4, 9, 9, 9, 9])
        );
        assert_eq!(
            memory.read_u64(0x1008).unwrap(),
            u64::from_le_bytes([9, 9, 9, 9, 9, 9, 17, 18])
        );
    }

    /// A read-only span is refused before any byte is written, and a
    /// zero-length write at an unmapped address still faults like the
    /// resolver does.
    #[test]
    fn shared_write_checks_permissions_first() {
        let mut memory = GuestMemory::new();
        memory
            .map_region_with_data(0x3000, 4, MemoryPermissions::READ_ONLY, &[0xaa; 4])
            .unwrap();
        let shared = SharedMemory::new(&memory);
        assert!(shared.write_bytes(0x3002, &[1, 2]).is_err());
        assert_eq!(memory.read_u32(0x3000).unwrap(), 0xaaaa_aaaa);
        assert!(shared.write_bytes(0x9000, &[]).is_err());
        assert!(shared.fill_bytes(0x9000, 1, 0).is_err());
        assert_eq!(shared.write_bytes(0x3004, &[]), Ok(()));
        assert_eq!(shared.fill_bytes(0x3004, 1, 0), Ok(()));
        assert_eq!(memory.read_u32(0x3000).unwrap(), 0xaaaa_aaaa);
    }

    /// The shared read agrees with the exclusive read on a multi-region layout
    /// for every offset and width, and a shared write is visible exclusively.
    #[test]
    fn shared_and_exclusive_agree_across_span_offsets() {
        let mut memory = GuestMemory::new();
        for i in 0..4u64 {
            let payload: Vec<u8> = (0..0x40).map(|j| (i * 0x40 + j) as u8).collect();
            memory
                .map_region_with_data(
                    0x10_0000 + i * 0x40,
                    0x40,
                    MemoryPermissions::READ_WRITE,
                    &payload,
                )
                .unwrap();
        }
        let shared = SharedMemory::new(&memory);
        for offset in 0..(4 * 0x40 - 8) as u64 {
            for width in [1usize, 2, 4, 8] {
                let mut a = vec![0u8; width];
                let mut b = vec![0u8; width];
                shared.read_bytes(0x10_0000 + offset, &mut a).unwrap();
                memory.read_bytes(0x10_0000 + offset, &mut b).unwrap();
                assert_eq!(a, b, "offset={offset} width={width}");
            }
        }
        shared
            .write_u64(0x10_0000 + 0x30, 0x1122_3344_5566_7788)
            .unwrap();
        let mut observed = [0u8; 8];
        memory.read_bytes(0x10_0000 + 0x30, &mut observed).unwrap();
        assert_eq!(observed, 0x1122_3344_5566_7788u64.to_le_bytes());
        // The shared read sees the shared write across the region boundary.
        assert_eq!(shared.read_u32(0x10_0000 + 0x34).unwrap(), 0x1122_3344);
    }

    /// Cost measurement, not a correctness assertion: with
    /// `XENORA_SHARED_MEMORY_BENCH=1` it times one aligned 8-byte write plus
    /// read pair on the exclusive path and through the shared handle, and
    /// prints ns/pair so the per-region lock cost is reportable. Measured in a
    /// release build (`cargo test --release -p xenora-loader --lib
    /// shared_access_cost -- --nocapture`), where the debug oracle is off.
    #[test]
    fn shared_access_cost_report() {
        if std::env::var_os("XENORA_SHARED_MEMORY_BENCH").is_none() {
            return;
        }
        use std::hint::black_box;
        use std::time::Instant;
        const ITERS: u64 = 2_000_000;
        let mut memory = GuestMemory::new();
        memory
            .map_region(0x80_0000, 0x1000, MemoryPermissions::READ_WRITE)
            .unwrap();

        let start = Instant::now();
        for i in 0..ITERS {
            let address = 0x80_0000 + (i % 0x800);
            memory.write_u64(address, i).unwrap();
            black_box(memory.read_u64(address).unwrap());
        }
        let exclusive = start.elapsed();

        let shared = SharedMemory::new(&memory);
        let start = Instant::now();
        for i in 0..ITERS {
            let address = 0x80_0000 + (i % 0x800);
            shared.write_u64(address, i).unwrap();
            black_box(shared.read_u64(address).unwrap());
        }
        let shared_time = start.elapsed();

        let per = |elapsed: std::time::Duration| elapsed.as_nanos() as f64 / ITERS as f64;
        eprintln!(
            "[shared-memory-cost] exclusive={:.1} ns/pair shared={:.1} ns/pair ratio={:.2}x ({ITERS} write+read pairs)",
            per(exclusive),
            per(shared_time),
            per(shared_time) / per(exclusive)
        );
    }
}

/// Memory handle for one guest thread's slice: exclusive (the default
/// single-executor path) or shared (the concurrent executor, per-region
/// locks). It exposes the byte accessors the DBT needs, so `run_slice` can
/// take one type in both modes.
pub(crate) enum GuestAccess<'a> {
    Exclusive(&'a mut GuestMemory),
    Shared(SharedMemory<'a>),
}

impl GuestAccess<'_> {
    /// Read bytes; works in both modes (`GuestMemory` reads take `&self`).
    pub(crate) fn read_bytes(&self, address: u64, dst: &mut [u8]) -> Result<(), MemoryError> {
        match self {
            Self::Exclusive(memory) => memory.read_bytes(address, dst),
            Self::Shared(memory) => memory.read_bytes(address, dst),
        }
    }

    /// Write bytes; the exclusive path is unchanged, the shared path takes
    /// the region lock.
    pub(crate) fn write_bytes(
        &mut self,
        address: u64,
        src: &[u8],
    ) -> Result<(), MemoryError> {
        match self {
            Self::Exclusive(memory) => memory.write_bytes(address, src),
            Self::Shared(memory) => memory.write_bytes(address, src),
        }
    }

    pub(crate) fn read_u64(&self, address: u64) -> Result<u64, MemoryError> {
        let mut buf = [0u8; 8];
        self.read_bytes(address, &mut buf)?;
        Ok(u64::from_le_bytes(buf))
    }

    pub(crate) fn write_u64(
        &mut self,
        address: u64,
        value: u64,
    ) -> Result<(), MemoryError> {
        self.write_bytes(address, &value.to_le_bytes())
    }

    /// The exclusive memory, when this handle owns it (the default path).
    pub(crate) fn exclusive(&mut self) -> Option<&mut GuestMemory> {
        match self {
            Self::Exclusive(memory) => Some(memory),
            Self::Shared(_) => None,
        }
    }
}

#[cfg(test)]
mod guest_access_tests {
    use super::{GuestAccess, GuestMemory, MemoryPermissions, SharedMemory};

    #[test]
    fn both_handles_read_and_write_the_same_bytes() {
        let mut memory = GuestMemory::new();
        memory
            .map_region_with_data(0x4000, 0x100, MemoryPermissions::READ_WRITE, &[0u8; 0x100])
            .unwrap();
        // Exclusive handle: unchanged path.
        {
            let mut access = GuestAccess::Exclusive(&mut memory);
            access.write_u64(0x4010, 0x1122_3344_5566_7788).unwrap();
            assert_eq!(access.read_u64(0x4010).unwrap(), 0x1122_3344_5566_7788);
        }
        // Shared handle: same bytes through the region lock.
        {
            let mut access = GuestAccess::Shared(SharedMemory::new(&memory));
            access.write_u64(0x4020, 0x99AA_BBCC_DDEE_FF00).unwrap();
            assert_eq!(access.read_u64(0x4020).unwrap(), 0x99AA_BBCC_DDEE_FF00);
        }
        assert_eq!(memory.read_u64(0x4010).unwrap(), 0x1122_3344_5566_7788);
        assert_eq!(memory.read_u64(0x4020).unwrap(), 0x99AA_BBCC_DDEE_FF00);
    }
}
