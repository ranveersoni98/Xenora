// Draw-time descriptor re-mirror scratch, reused across draws.
//
// The checked-slot set for a bound heap depends only on the heap id, the
// sorted table-base indices bound into it and the heap length -- never on
// the descriptor records themselves. A plain-store record update therefore
// re-mirrors over the *same* set; rebuilding and re-sorting it every draw
// was pure waste. The caches below are per thread (the re-mirror runs on the
// thread executing the draw) and are keyed by the context identity plus the
// inputs above, so a stale entry can only miss, never be reused wrongly.
// Decoded table bases are additionally invalidated by `range_table_version`,
// which advances on every descriptor-heap create/destroy.

/// Slots checked at a heap head and at each bound-table base.
const REMIRROR_HEAD_SLOTS: usize = 16;
/// Hard cap on slots checked per heap per call.
const REMIRROR_MAX_CHECKED_SLOTS: usize = 256;
/// Tables one bindings set can hold (matches `TableBindings::tables`).
const REMIRROR_MAX_TABLES: usize = 64;
/// Candidate slots before dedup/cap: the head range plus one window per
/// bound table.
const REMIRROR_MAX_CANDIDATE_SLOTS: usize = REMIRROR_HEAD_SLOTS * (REMIRROR_MAX_TABLES + 1);
/// Checked-slot entries kept. At most two heaps are bound per call; the
/// extra entries keep alternating heaps from thrashing.
const REMIRROR_CHECKED_CACHE_SLOTS: usize = 4;
/// Decoded table-base entries kept.
const REMIRROR_DECODE_CACHE_SLOTS: usize = 64;

/// Cached checked-slot set for one bound heap, with the inputs it depends
/// on so a changed bindings set misses instead of reusing a stale set.
#[derive(Clone, Copy)]
struct RemirrorCheckedSlots {
    heap_id: u32,
    heap_len: usize,
    base_count: usize,
    bases: [usize; REMIRROR_MAX_TABLES],
    checked: [usize; REMIRROR_MAX_CHECKED_SLOTS],
    checked_count: usize,
}

impl RemirrorCheckedSlots {
    const EMPTY: Self = Self {
        heap_id: 0,
        heap_len: 0,
        base_count: 0,
        bases: [0; REMIRROR_MAX_TABLES],
        checked: [0; REMIRROR_MAX_CHECKED_SLOTS],
        checked_count: 0,
    };

    fn matches(&self, heap_id: u32, heap_len: usize, bases: &[usize]) -> bool {
        self.heap_id == heap_id
            && self.heap_len == heap_len
            && bases.len() <= self.bases.len()
            && self.base_count == bases.len()
            && self.bases[..bases.len()].iter().eq(bases.iter())
    }
}

/// One memoized GPU-handle decode: the table base addresses only heap slots,
/// so the decode result is stable until the heap set changes.
#[derive(Clone, Copy)]
struct RemirrorDecodedBase {
    gpu_handle: u64,
    decoded: Option<(u32, usize)>,
}

/// Per-thread memo for one re-mirror thread. Bounded fixed arrays: no
/// allocation on the per-draw path.
struct RemirrorThreadCache {
    identity: u64,
    heap_version: u64,
    decoded: [Option<RemirrorDecodedBase>; REMIRROR_DECODE_CACHE_SLOTS],
    decoded_next: usize,
    checked: [Option<RemirrorCheckedSlots>; REMIRROR_CHECKED_CACHE_SLOTS],
    checked_next: usize,
}

impl RemirrorThreadCache {
    const fn new() -> Self {
        Self {
            identity: 0,
            heap_version: 0,
            decoded: [None; REMIRROR_DECODE_CACHE_SLOTS],
            decoded_next: 0,
            checked: [None; REMIRROR_CHECKED_CACHE_SLOTS],
            checked_next: 0,
        }
    }

    /// Bind the memo to one context and heap-set version. A different
    /// context starts clean; a changed heap set (create/destroy) drops the
    /// decoded bases, which may now name different heaps.
    fn enter(&mut self, identity: u64, heap_version: u64) {
        if self.identity != identity {
            *self = Self::new();
            self.identity = identity;
        }
        if self.heap_version != heap_version {
            self.decoded = [None; REMIRROR_DECODE_CACHE_SLOTS];
            self.decoded_next = 0;
            self.heap_version = heap_version;
        }
    }

    /// Decode `gpu_handle` once per heap-set version. A miss is cached
    /// round-robin; a negative result is cached too, since an invalid
    /// handle stays invalid until the heap set changes.
    fn decode_base(
        &mut self,
        gpu_handle: u64,
        decode: impl FnOnce(u64) -> Option<(u32, usize)>,
    ) -> Option<(u32, usize)> {
        if let Some(entry) = self
            .decoded
            .iter()
            .flatten()
            .find(|entry| entry.gpu_handle == gpu_handle)
        {
            return entry.decoded;
        }
        #[cfg(test)]
        REMIRROR_DECODES.with(|decodes| decodes.set(decodes.get() + 1));
        let decoded = decode(gpu_handle);
        let slot = self.decoded_next % REMIRROR_DECODE_CACHE_SLOTS;
        self.decoded_next = slot + 1;
        self.decoded[slot] = Some(RemirrorDecodedBase {
            gpu_handle,
            decoded,
        });
        decoded
    }

    /// The sorted, deduplicated, capped slot set for `heap_id`, written into
    /// the prefix of `out` (which must hold at least
    /// `REMIRROR_MAX_CANDIDATE_SLOTS`). Reuses the previous set when the
    /// inputs are unchanged instead of rebuilding and re-sorting it.
    fn checked_slots(
        &mut self,
        heap_id: u32,
        heap_len: usize,
        bases: &[usize],
        out: &mut [std::mem::MaybeUninit<usize>],
    ) -> usize {
        if let Some(entry) = self
            .checked
            .iter()
            .flatten()
            .find(|entry| entry.matches(heap_id, heap_len, bases))
        {
            for (dst, src) in out.iter_mut().zip(&entry.checked[..entry.checked_count]) {
                dst.write(*src);
            }
            return entry.checked_count;
        }
        let mut count = 0usize;
        for slot in 0..heap_len.min(REMIRROR_HEAD_SLOTS) {
            out[count].write(slot);
            count += 1;
        }
        for &base in bases {
            let end = base.saturating_add(REMIRROR_HEAD_SLOTS).min(heap_len);
            for slot in base.min(heap_len)..end {
                out[count].write(slot);
                count += 1;
            }
        }
        // Only `count` elements were written; reading exactly that prefix as
        // `usize` is sound because `MaybeUninit<usize>` has the same layout
        // and every element of the prefix is initialized.
        let checked =
            unsafe { std::slice::from_raw_parts_mut(out.as_mut_ptr() as *mut usize, count) };
        checked.sort_unstable();
        let mut write = 0usize;
        for read in 0..checked.len() {
            let value = checked[read];
            if write == 0 || value != checked[write - 1] {
                checked[write] = value;
                write += 1;
            }
        }
        let capped = write.min(REMIRROR_MAX_CHECKED_SLOTS);
        #[cfg(test)]
        REMIRROR_SORTS.with(|sorts| sorts.set(sorts.get() + 1));
        let slot = self.checked_next % REMIRROR_CHECKED_CACHE_SLOTS;
        self.checked_next = slot + 1;
        let mut entry = RemirrorCheckedSlots::EMPTY;
        entry.heap_id = heap_id;
        entry.heap_len = heap_len;
        entry.base_count = bases.len();
        entry.bases[..bases.len()].copy_from_slice(bases);
        entry.checked[..capped].copy_from_slice(&checked[..capped]);
        entry.checked_count = capped;
        self.checked[slot] = Some(entry);
        capped
    }
}

thread_local! {
    static REMIRROR_CACHE: std::cell::RefCell<RemirrorThreadCache> =
        std::cell::RefCell::new(RemirrorThreadCache::new());
}

#[cfg(test)]
thread_local! {
    static REMIRROR_SORTS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static REMIRROR_DECODES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
fn remirror_sort_count() -> usize {
    REMIRROR_SORTS.with(|sorts| sorts.get())
}

#[cfg(test)]
fn remirror_decode_count() -> usize {
    REMIRROR_DECODES.with(|decodes| decodes.get())
}

impl GraphicsContext {
    /// Source resource a filled descriptor views, if any. Null, sampler and
    /// address-backed descriptors own no resource handle.
    fn descriptor_view_resource(descriptor: Descriptor) -> Option<GraphicsHandle> {
        match descriptor {
            Descriptor::Srv { resource, .. }
            | Descriptor::Cbv { resource, .. }
            | Descriptor::Uav { resource, .. }
            | Descriptor::RawBufferSrv { resource, .. }
            | Descriptor::RawBufferUav { resource, .. }
            | Descriptor::TypedBufferUav { resource, .. }
            | Descriptor::R16UintBufferSrv { resource, .. }
            | Descriptor::R32UintBufferSrv { resource, .. }
            | Descriptor::TypedBufferSrv { resource, .. }
            | Descriptor::R8UintBufferSrv { resource, .. }
            | Descriptor::StructuredBufferSrv { resource, .. }
            | Descriptor::LargeTextureSrv { resource, .. }
            | Descriptor::SharedExponentSrv { resource }
            | Descriptor::R32Float1DView { resource, .. }
            | Descriptor::Rg16FloatVolumeView { resource, .. }
            | Descriptor::PhoenixV17MsaaSrv { resource, .. } => Some(resource),
            _ => None,
        }
    }

    /// Exclusive byte end of a buffer-form view's span within its
    /// resource, when the variant proves one; `None` for texture/null
    /// views, whose span this check does not second-guess. Overflow
    /// saturates to `u64::MAX` so an unrepresentable end reads as
    /// spanning past any real backing instead of wrapping in-bounds.
    /// Element sizes and semantics mirror the creation-side validators
    /// in recording.rs (raw/R32 4-byte elements, R16 2, R8 1, structured
    /// `first`/`count` in elements of `stride` bytes, UAV
    /// `element_count * stride_bytes` from offset 0).
    fn descriptor_view_byte_end(descriptor: Descriptor) -> Option<u64> {
        fn end(offset: u64, bytes: u64) -> u64 {
            offset.checked_add(bytes).unwrap_or(u64::MAX)
        }
        fn scaled(count: u32, unit: u64) -> u64 {
            u64::from(count).checked_mul(unit).unwrap_or(u64::MAX)
        }
        match descriptor {
            Descriptor::Cbv { offset, size, .. } => Some(end(offset, u64::from(size))),
            Descriptor::TypedBufferUav { format, offset, count, .. } =>
                Some(end(offset, scaled(count, typed_buffer_element_bytes(format)?))),
            Descriptor::RawBufferSrv {
                _offset,
                _element_count,
                ..
            }
            | Descriptor::RawBufferUav {
                _offset,
                _element_count,
                ..
            }
            | Descriptor::R32UintBufferSrv {
                _offset,
                _element_count,
                ..
            } => Some(end(_offset, scaled(_element_count, 4))),
            Descriptor::TypedBufferSrv { format, _offset, _element_count, .. } =>
                Some(end(_offset, scaled(_element_count, typed_buffer_element_bytes(format)?))),
            Descriptor::R16UintBufferSrv {
                _offset,
                _element_count,
                ..
            } => Some(end(_offset, scaled(_element_count, 2))),
            Descriptor::R8UintBufferSrv {
                _offset,
                _element_count,
                ..
            } => Some(end(_offset, scaled(_element_count, 1))),
            Descriptor::StructuredBufferSrv {
                first,
                count,
                stride,
                ..
            } => Some(end(
                first.checked_mul(u64::from(stride)).unwrap_or(u64::MAX),
                scaled(count, u64::from(stride)),
            )),
            Descriptor::Uav {
                _element_count,
                _stride_bytes,
                ..
            } => Some(scaled(_element_count, u64::from(_stride_bytes))),
            _ => None,
        }
    }

    fn descriptor_resource_live(&self, resource: GraphicsHandle) -> bool {
        // Handles carry a monotonic id at a fixed generation (creation.rs),
        // so map membership is the generation check: a destroyed resource's
        // id is never recycled for a new resource in this context.
        self.resources.contains_key(&resource) || self.phoenix_v16_msaa.contains_key(&resource)
    }

    /// Distinct resources remembered as live by one
    /// `check_table_descriptors_live` call. A fixed stack bound, not a
    /// growing cache: past it, later slots simply probe again.
    const DESCRIPTOR_LIVE_CACHE_SLOTS: usize = 32;

    /// Liveness of `resource`, reusing positives already proven live
    /// during this check. A table can name the same resource from many
    /// slots (repeated SRV/CBV views), and `descriptor_resource_live`
    /// hash-probes one or two maps per call; proving a handle once per
    /// check instead of once per slot is the batching the reference
    /// host applies when it resolves a whole table's views under one
    /// lock acquisition (`views_for_records` / `CheckedTables` in
    /// The Rust reference port) rather than per record. Sound here because the
    /// check runs under `&self` with no callback or mutation between
    /// slots, so a handle live at its first slot is live at every
    /// later slot of the same call. Only positives are cached: a dead
    /// handle fails the check at its first slot, so a cached negative
    /// would never be read and must not outlive the call. A full
    /// cache caches nothing further (correctness over hit rate); the
    /// scratch is a stack array, so the check still allocates nothing.
    fn descriptor_resource_live_cached(
        resource: GraphicsHandle,
        cache: &mut [Option<GraphicsHandle>],
        mut is_live: impl FnMut(GraphicsHandle) -> bool,
    ) -> bool {
        if cache.contains(&Some(resource)) {
            return true;
        }
        if !is_live(resource) {
            return false;
        }
        if let Some(slot) = cache.iter_mut().find(|entry| entry.is_none()) {
            *slot = Some(resource);
        }
        true
    }

    /// Entries in the per-check span-capacity memo (see
    /// `descriptor_span_capacity_cached`).
    const DESCRIPTOR_SPAN_CACHE_SLOTS: usize = 8;

    /// Proven capacity of `resource`, reusing positives already proven
    /// during this check. The previous single-entry memo thrashed on
    /// alternating resources (A,B,A,B re-probed every slot): an
    /// 8-entry associative memo — first-empty insertion, then a
    /// round-robin overwrite once full — keeps the working set of a
    /// table's distinct buffers resident while staying a fixed stack
    /// array. Only positives are cached, matching the live cache
    /// above: an absent/MSAA-only resource probes again on its next
    /// sighting instead of caching a guess. Sound for the same reason
    /// as the live cache: the check runs under `&self` with no
    /// mutation between slots.
    fn descriptor_span_capacity_cached(
        cache: &mut [Option<(GraphicsHandle, u64)>],
        next: &mut usize,
        resource: GraphicsHandle,
        capacity_of: impl FnOnce(GraphicsHandle) -> Option<u64>,
    ) -> Option<u64> {
        if let Some(&(_, capacity)) = cache
            .iter()
            .flatten()
            .find(|(cached, _)| *cached == resource)
        {
            return Some(capacity);
        }
        let capacity = capacity_of(resource)?;
        if cache.is_empty() {
            return Some(capacity);
        }
        let slot = match cache.iter().position(|entry| entry.is_none()) {
            Some(slot) => slot,
            None => {
                let slot = *next % cache.len();
                *next = slot + 1;
                slot
            }
        };
        cache[slot] = Some((resource, capacity));
        Some(capacity)
    }

    /// Fail closed when any filled descriptor named by a root table views a
    /// resource that no longer exists (larp F16/#4810: staged views outliving
    /// their textures), or when a buffer-form view's span runs past its
    /// resource's proven capacity — the spanning-view shape behind the
    /// The GDK reference #278/#254 page faults (a view crossing its backing's end
    /// must fault here on the CPU, not as a GPU address fault downstream;
    /// cf. #258/#295 making spanning lazy sections resident before use).
    /// Empty and null slots pass; their contents are still
    /// read at the draw. APPEND offsets resolve in declaration order,
    /// matching `validate_table_capacity`. Resources proven live are
    /// remembered for the rest of this call only (see
    /// `descriptor_resource_live_cached`), so a handle repeated across
    /// slots/ranges is hash-probed once, not once per slot.
    fn check_table_descriptors_live(
        &self,
        heap: &DescriptorHeap,
        ranges: &[Rts0Range],
        base_index: usize,
    ) -> Result<(), GraphicsError> {
        let mut live_cache = [None; Self::DESCRIPTOR_LIVE_CACHE_SLOTS];
        // Small associative memo for span-checked resources' proven
        // capacities (see the spanning-view check below): repeated views
        // of one resource across slots reuse it instead of re-probing.
        let mut span_cache = [None; Self::DESCRIPTOR_SPAN_CACHE_SLOTS];
        let mut span_cache_next = 0usize;
        let heap_len = heap.slots.len();
        let mut cursor = 0u32;
        for range in ranges {
            let start = if range.offset == DESCRIPTOR_RANGE_OFFSET_APPEND {
                cursor
            } else {
                range.offset
            };
            let end = start
                .checked_add(range.count)
                .ok_or(GraphicsError::InvalidDescriptor)?;
            cursor = end;
            let first = base_index
                .checked_add(start as usize)
                .ok_or(GraphicsError::InvalidDescriptor)?;
            let last = first
                .checked_add(range.count as usize)
                .ok_or(GraphicsError::InvalidDescriptor)?;
            for slot in first..last {
                if slot >= heap_len {
                    // A named slot past the heap end is a broken table, not
                    // an empty descriptor: fail closed and name the heap,
                    // slot and heap length instead of silently dropping it.
                    return Err(GraphicsError::BackendError(format!(
                        "[descriptor-table] heap={} slot={slot} is past heap length {heap_len}",
                        heap.handle.id
                    )));
                }
                let Some(descriptor) = heap.slots.get(slot) else {
                    // A sparse heap reserves indices without materializing
                    // empty slots; an in-range miss has nothing to check.
                    continue;
                };
                if matches!(
                    descriptor,
                    Descriptor::Rgba16Float33VolumeUav { .. }
                        | Descriptor::SparseTypedTextureSrv {
                            _dimension: 4,
                            _format: 10,
                            _width: 33,
                            _height: 33,
                            _depth: 33,
                            ..
                        }
                ) {
                    return Err(GraphicsError::Unsupported("RGBA16F volume execution"));
                }
                if matches!(descriptor, Descriptor::R32Float1DView { .. }) {
                    return Err(GraphicsError::Unsupported("R32F Texture1D execution"));
                }
                if matches!(descriptor, Descriptor::Rg16FloatVolumeView { .. }) {
                    return Err(GraphicsError::Unsupported("RG16F volume execution"));
                }
                let Some(resource) = Self::descriptor_view_resource(descriptor) else {
                    continue;
                };
                if !Self::descriptor_resource_live_cached(resource, &mut live_cache, |candidate| {
                    self.descriptor_resource_live(candidate)
                }) {
                    eprintln!(
                        "[descriptor-lifetime] stale view heap={} slot={slot} resource={resource:?}",
                        heap.handle.id
                    );
                    return Err(GraphicsError::ResourceLifetimeViolation);
                }
                // Spanning-view guard: a live resource is not enough —
                // the view's own byte span must fit the backing creation
                // proved (`desc.width` for buffers, as the recording.rs
                // validators bound), the bytes present (`data.len()`),
                // or the logical shadow capacity (`shadow_len`). The
                // shadow term is load-bearing for guest-backed textures:
                // `bind_proven_guest_backing` drops the shadow bytes
                // (`data` empty) while keeping the proven span in
                // `shadow_len`, so a texture raw view over such backing
                // (created with no span check of its own) would otherwise
                // measure capacity 0 and fault every legit in-span view.
                // Only the larger proven bound is used, and only for
                // generic-map resources: MSAA-registry views carry no
                // capacity here and are not guessed at.
                if let Some(view_end) = Self::descriptor_view_byte_end(descriptor) {
                    let capacity = Self::descriptor_span_capacity_cached(
                        &mut span_cache,
                        &mut span_cache_next,
                        resource,
                        |candidate| {
                            self.resources.get(&candidate).map(|res| {
                                let declared = if res.desc.dimension == ResourceDimension::Buffer {
                                    res.desc.width
                                } else {
                                    0
                                };
                                (res.data.len() as u64).max(declared).max(res.shadow_len)
                            })
                        },
                    );
                    if let Some(capacity) = capacity
                        && view_end > capacity
                    {
                        if let Some(n) = submit_sync_log_sample(&DESCRIPTOR_SPAN_LOG_COUNT) {
                            eprintln!(
                                "[descriptor-span] count={n} heap={} slot={slot} resource={resource:?} view_end={view_end} capacity={capacity}",
                                heap.handle.id
                            );
                        }
                        return Err(GraphicsError::ResourceLifetimeViolation);
                    }
                }
            }
        }
        Ok(())
    }

    /// Record `(heap_id, slot)` as a holder of guest `record` bytes in
    /// the reverse mirror index. Re-inserting the same slot under the
    /// same bytes (a re-learn) is a no-op, so candidates never duplicate.
    fn mirror_index_insert(
        index: &mut HashMap<[u8; 32], Vec<(u32, usize)>>,
        record: &[u8; 32],
        heap_id: u32,
        slot: usize,
    ) {
        let candidates = index.entry(*record).or_default();
        if !candidates.contains(&(heap_id, slot)) {
            candidates.push((heap_id, slot));
        }
    }

    /// Drop `(heap_id, slot)` from `record`'s candidate list in the
    /// reverse mirror index, removing the key when its last candidate
    /// goes. Records are only ever forgotten under the exact bytes the
    /// slot held, so other slots sharing those bytes keep their entry.
    fn mirror_index_forget(
        index: &mut HashMap<[u8; 32], Vec<(u32, usize)>>,
        record: &[u8; 32],
        heap_id: u32,
        slot: usize,
    ) {
        let now_empty = match index.get_mut(record) {
            Some(candidates) => {
                candidates.retain(|&candidate| candidate != (heap_id, slot));
                candidates.is_empty()
            }
            None => false,
        };
        if now_empty {
            index.remove(record);
        }
    }

    /// Re-mirror bound descriptor-heap guest records before a draw or
    /// dispatch resolves them.
    ///
    /// Console guests copy view records into their heaps with plain
    /// stores that no device call reports (the NVM native-host finding).
    /// Xenora's host slot mirror (`DescriptorHeap::slots`) only advances
    /// on `Create*View` / `CopyDescriptors`, so a plain-store update
    /// between binds would otherwise resolve stale (or, for a slot
    /// never device-written, empty) descriptors at the draw. The bound
    /// heaps' guest records are therefore re-read here, at draw/dispatch
    /// resolution, and compared with the per-slot records the mirror
    /// last observed (`mirror_records`):
    ///
    /// - unchanged: host slot stands (the common case; one 32-byte read
    ///   per checked slot);
    /// - first observation: the live record is learned against the
    ///   slot's current host descriptor;
    /// - changed and resolved: the heap's `revision` and
    ///   `guest_write_epoch` advance (invalidating revision/epoch-keyed
    ///   caches and syncing `bindings.table_revisions`), the mirror
    ///   record is replaced,
    ///   and the slot is re-resolved by verbatim copy: when the new
    ///   bytes exactly match a mirrored record of another slot (in
    ///   this heap or any other) whose guest bytes still read back
    ///   equal, this slot adopts that slot's host descriptor — the
    ///   memcpy semantics the title relies on, with no guest record
    ///   format assumed. The source is
    ///   found through `descriptor_mirror_index` (guest bytes ->
    ///   `(heap, slot)` candidates), maintained at every mirror
    ///   insert/remove site, so resolution is one hash lookup plus
    ///   verification of the identical-record candidates rather than a
    ///   scan of every heap's mirrored slots. A changed record matching
    ///   no mirrored source keeps its host descriptor (only the
    ///   invalidation lands): decoding title-constructed hardware
    ///   records needs a format decoder Xenora does not have in-tree,
    ///   which stays a documented research task, not a silent guess.
    ///   An unresolved change does not advance revision/epoch: the
    ///   host slot is unchanged, so a per-draw bump would only churn
    ///   caches that re-resolve the identical stale slot, and the
    ///   unsettled mirror record would re-report the same change at
    ///   every draw. Resolution is still retried at the next draw.
    ///
    /// Cost is bounded: per bound heap, the first 16 slots plus the
    /// first 16 slots of every bound table into that heap, deduplicated
    /// and capped at 256 slots per heap per call, one 32-byte guest read
    /// each. The checked-slot set depends only on the heap id, the sorted
    /// table-base indices and the heap length, never on the records, so it
    /// is memoized per thread and reused by an identical draw; table-base
    /// decodes are memoized by GPU handle until the heap set changes
    /// (`range_table_version`). The candidate scratch is
    /// `MaybeUninit`: only the written prefix is ever read, so a draw no
    /// longer zeroes the full array. Both scratch and memo entries are
    /// fixed-size arrays, so this per-draw path allocates nothing;
    /// hoisting the memo into the per-list exec state instead would need a
    /// proof that bindings cannot mutate mid-list, which this change
    /// deliberately does not claim. Heaps whose guest range is unmapped
    /// (synthetic ranges the service did not map) are skipped — host slots
    /// stay authoritative there. All-zero records are unwritten slots and
    /// are neither learned nor adopted from.
    fn remirror_bound_descriptor_tables(
        &mut self,
        bindings: &mut TableBindings,
        memory: &GuestMemory,
    ) {
        /// Mirrored slots retained per heap; beyond this, new slots are
        /// change-checked against nothing (first-observation learn is
        /// skipped) rather than growing the map without bound.
        const MAX_MIRRORED_SLOTS: usize = 4096;

        let bound_heaps: [Option<u32>; 2] = [bindings.srv_heap, bindings.sampler_heap];
        // Bound table bases per heap: (parameter, heap_id, base_index).
        // `bindings.tables` is a fixed [Option; 64], so the decoded bases fit
        // a stack array of the same size; only the written prefix is read.
        // Decoding is memoized by GPU handle (see `RemirrorThreadCache`): a
        // handle addresses a fixed heap slot until the heap set changes.
        let mut table_bases: [std::mem::MaybeUninit<(usize, u32, usize)>; REMIRROR_MAX_TABLES] =
            [std::mem::MaybeUninit::uninit(); REMIRROR_MAX_TABLES];
        let mut table_base_count = 0usize;
        let identity = self.identity;
        let heap_version = self.range_table_version();
        REMIRROR_CACHE.with_borrow_mut(|cache| {
            cache.enter(identity, heap_version);
            for (parameter, base) in bindings.tables.iter().enumerate() {
                let Some(base) = base else { continue };
                if let Some((heap_id, index)) = cache.decode_base(base.0, |handle| {
                    self.decode_gpu_descriptor_handle(handle)
                        .map(|(heap, index)| (heap.id, index as usize))
                }) {
                    table_bases[table_base_count].write((parameter, heap_id, index));
                    table_base_count += 1;
                }
            }
        });
        // Only the first `table_base_count` entries were written above.
        let table_bases = unsafe {
            std::slice::from_raw_parts(
                table_bases.as_ptr() as *const (usize, u32, usize),
                table_base_count,
            )
        };

        for heap_id in bound_heaps.into_iter().flatten() {
            let Some(heap) = self.descriptor_heaps.get(&heap_id) else {
                continue;
            };
            let heap_len = heap.slots.len();
            let guest_base = heap.effective_cpu_base();
            // Sorted table-base indices bound into this heap. The checked-slot
            // set depends only on these, the heap id and the heap length, so
            // an identical draw reuses the cached set instead of rebuilding
            // and re-sorting it (see `RemirrorThreadCache::checked_slots`).
            let mut table_base_indices: [usize; REMIRROR_MAX_TABLES] = [0; REMIRROR_MAX_TABLES];
            let mut table_base_index_count = 0usize;
            for &(_, table_heap, base_index) in table_bases {
                if table_heap == heap_id {
                    table_base_indices[table_base_index_count] = base_index;
                    table_base_index_count += 1;
                }
            }
            table_base_indices[..table_base_index_count].sort_unstable();
            // Candidate slots, written only as far as used: the head range
            // plus at most REMIRROR_HEAD_SLOTS per bound table, so the count
            // is fixed before dedup/cap. The uninitialized tail is never read.
            let mut candidates =
                [std::mem::MaybeUninit::uninit(); REMIRROR_MAX_CANDIDATE_SLOTS];
            let checked_count = REMIRROR_CACHE.with_borrow_mut(|cache| {
                cache.checked_slots(
                    heap_id,
                    heap_len,
                    &table_base_indices[..table_base_index_count],
                    &mut candidates,
                )
            });
            // Only the first `checked_count` candidates were written.
            let checked_slice = unsafe {
                std::slice::from_raw_parts(candidates.as_ptr() as *const usize, checked_count)
            };

            let mut heap_changed = false;
            for &slot in checked_slice {
                let Some(address) =
                    guest_base.checked_add(slot as u64 * u64::from(DESCRIPTOR_HANDLE_INCREMENT))
                else {
                    continue;
                };
                let mut record = [0u8; 32];
                if memory.read_bytes(address, &mut record).is_err() {
                    // Unmapped guest range (synthetic heap the service
                    // never mapped): host slots stay authoritative.
                    continue;
                }
                if record.iter().all(|byte| *byte == 0) {
                    // A bound-table base slot that is host-empty and reads
                    // all-zero is the splash failure shape (wr102): the
                    // guest record copy never landed, or landed at a VA
                    // this read does not model. Trace the VA and its
                    // allocation owner so the next run can tell a missing
                    // record write from a wrong-VA read. No adoption is
                    // attempted: zero bytes name no source slot.
                    if std::env::var_os("XENORA_SLOT86_TRACE").is_some()
                        && table_bases
                            .iter()
                            .any(|&(_, th, bi)| th == heap_id && slot == bi)
                        && self
                            .descriptor_heaps
                            .get(&heap_id)
                            .is_some_and(|h| h.slots.get(slot).is_none())
                    {
                        static ZERO_RECORD_TRACE: std::sync::atomic::AtomicUsize =
                            std::sync::atomic::AtomicUsize::new(0);
                        if ZERO_RECORD_TRACE
                            .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
                            < 32
                        {
                            eprintln!(
                                "[PHOENIX-V44-RECORD-ZERO] heap={heap_id} slot={slot} va={address:#x} regions={:?}",
                                memory.overlapping_region_summaries(
                                    address,
                                    address + 32,
                                )
                            );
                        }
                    }
                    continue;
                }
                let mirrored = self
                    .descriptor_heaps
                    .get(&heap_id)
                    .and_then(|heap| heap.mirror_records.get(&slot))
                    .copied();
                match mirrored {
                    None => {
                        // First observation: learn live bytes against the
                        // slot's current host descriptor.
                        // PHOENIX_V44_GUEST_RECORD_PARSE: a guest-store-only
                        // descriptor (Xbox heap span, no device write) leaves
                        // the host slot empty, and learn-only would never
                        // fill it. Parse console CBV records (dword3 ==
                        // CONSTANT_DWORD3 0x2403C; address in dwords 0-1,
                        // 16-byte records in dword2) into a host CBV so the
                        // draw resolves the live slot. Unrecognized records
                        // keep the learn-only behavior below.
                        // Verbatim-copy adoption first (the wr104 shape: a
                        // shim-pattern record copied from a seeded source
                        // slot parses as neither CBV nor SRV, but exactly
                        // matches a source whose live guest bytes still
                        // read back equal — `descriptor_copy_source`
                        // verifies both, so no aliasing is invented).
                        // Tag-parse fills second for records no source
                        // slot lends (guest-store-only descriptors).
                        let host_empty = self
                            .descriptor_heaps
                            .get(&heap_id)
                            .is_some_and(|h| h.slots.get(slot).is_none());
                        let mut resolved = false;
                        if host_empty
                            && let Some(descriptor) =
                                self.descriptor_copy_source(&record, heap_id, slot, memory)
                        {
                            if std::env::var_os("XENORA_SLOT86_TRACE").is_some() {
                                static COPY_FILL_TRACE: std::sync::atomic::AtomicUsize =
                                    std::sync::atomic::AtomicUsize::new(0);
                                if COPY_FILL_TRACE
                                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
                                    < 64
                                {
                                    eprintln!(
                                        "[PHOENIX-V44-RECORD-FILLED] branch=first-copy heap={heap_id} slot={slot} kind={descriptor:?}"
                                    );
                                }
                            }
                            if let Some(heap) = self.descriptor_heaps.get_mut(&heap_id) {
                                let _ = heap.slots.set(slot, Some(descriptor));
                                heap.revision = heap.revision.saturating_add(1);
                                heap.guest_write_epoch =
                                    heap.guest_write_epoch.saturating_add(1);
                            }
                            heap_changed = true;
                            resolved = true;
                        }
                        if !resolved
                            && self.phoenix_try_fill_guest_record(
                                heap_id,
                                slot,
                                &record,
                                table_bases
                                    .iter()
                                    .any(|&(_, th, bi)| th == heap_id && slot == bi),
                                "first",
                            )
                        {
                            heap_changed = true;
                            resolved = true;
                        }
                        if std::env::var_os("XENORA_SLOT86_TRACE").is_some()
                            && self
                                .descriptor_heaps
                                .get(&heap_id)
                                .is_some_and(|h| h.slots.get(slot).is_none())
                            && table_bases
                                .iter()
                                .any(|&(_, th, bi)| th == heap_id && slot == bi)
                        {
                            static RECORD_TRACE: std::sync::atomic::AtomicUsize =
                                std::sync::atomic::AtomicUsize::new(0);
                            if RECORD_TRACE.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
                                < 32
                            {
                                eprintln!(
                                    "[PHOENIX-V44-RECORD] heap={heap_id} slot={slot} record={record:02x?}"
                                );
                            }
                        }
                        // Learn against the slot's host descriptor, or
                        // settle a record this pass resolved. A host-empty
                        // record neither adoption nor parse resolved stays
                        // unlearned: the next draw re-enters first
                        // observation and retries (a source slot may be
                        // seeded, or the backing resource created, by
                        // then) instead of settling on the unchanged-retry
                        // path alone.
                        if (!host_empty || resolved)
                            && let Some(heap) = self.descriptor_heaps.get_mut(&heap_id)
                            && (heap.mirror_records.len() < MAX_MIRRORED_SLOTS
                                || heap.mirror_records.contains_key(&slot))
                        {
                            heap.mirror_records.insert(slot, record);
                            Self::mirror_index_insert(
                                &mut self.descriptor_mirror_index,
                                &record,
                                heap_id,
                                slot,
                            );
                        }
                    }
                    Some(previous) if previous == record => {
                        // Unchanged since learn, but the host slot may
                        // still be empty: the record was learned before
                        // its backing resource existed, so the first-
                        // observation parse failed then. Retry the fill.
                        if self.phoenix_try_fill_guest_record(
                            heap_id,
                            slot,
                            &record,
                            table_bases
                                .iter()
                                .any(|&(_, th, bi)| th == heap_id && slot == bi),
                            "unchanged",
                        ) {
                            heap_changed = true;
                        }
                    }
                    Some(previous) => {
                        // Changed by a plain store no device call reported.
                        // Re-resolve by verbatim copy from a mirrored
                        // source slot whose guest bytes still match.
                        let adopted = self
                            .descriptor_copy_source(&record, heap_id, slot, memory)
                            .or_else(|| self.phoenix_guest_record_cbv(&record, heap_id))
                            .or_else(|| {
                                if self.descriptor_heaps.get(&heap_id).is_some_and(|h| {
                                    h.heap_type != DescriptorHeapType::Sampler
                                }) {
                                    self.phoenix_guest_record_srv(&record, heap_id).or_else(
                                        || {
                                            self.phoenix_guest_record_buffer_srv(
                                                &record, heap_id,
                                            )
                                        },
                                    )
                                } else {
                                    None
                                }
                            });
                        if adopted.is_none() {
                            // Unresolved change: do not settle the new
                            // bytes as the mirror record. The previous
                            // mirror entry (and its index entry) stays, so
                            // the next draw re-enters this branch and
                            // retries resolution even if the bytes are
                            // unchanged since — a source slot may be
                            // seeded, or the backing resource created, by
                            // then. The stale host slot is kept (never
                            // cleared on failure); only the invalidation
                            // below lands, via revision/epoch.
                            Self::phoenix_trace_unparsed(
                                heap_id,
                                slot,
                                &record,
                                "changed",
                                table_bases
                                    .iter()
                                    .any(|&(_, th, bi)| th == heap_id && slot == bi),
                            );
                        }
                        let heap = self
                            .descriptor_heaps
                            .get_mut(&heap_id)
                            .expect("heap checked above still lives");
                        if let Some(descriptor) = adopted {
                            heap.mirror_records.insert(slot, record);
                            // The slot's bytes changed under the old index
                            // entry: forget the previous record, index the
                            // new. Only a resolved record settles.
                            Self::mirror_index_forget(
                                &mut self.descriptor_mirror_index,
                                &previous,
                                heap_id,
                                slot,
                            );
                            Self::mirror_index_insert(
                                &mut self.descriptor_mirror_index,
                                &record,
                                heap_id,
                                slot,
                            );
                            let _ = heap.slots.set(slot, Some(descriptor));
                            heap.revision = heap.revision.saturating_add(1);
                            heap.guest_write_epoch = heap.guest_write_epoch.saturating_add(1);
                            heap_changed = true;
                        }
                        // Unresolved (`adopted.is_none()`): the mirror
                        // record is deliberately not settled (above), so
                        // the same guest bytes re-enter this branch at
                        // every draw. The host slot did not change, so
                        // revision/epoch must not advance here: per-draw
                        // bumps only forced `table_revisions` re-syncs
                        // and cache re-validation that re-resolve the
                        // identical stale host descriptor. Resolution
                        // above still runs every draw, so a source
                        // seeded later with these same bytes adopts on
                        // a later draw exactly as before.
                    }
                }
            }
            if heap_changed {
                let revision = self
                    .descriptor_heaps
                    .get(&heap_id)
                    .map_or(0, |heap| heap.revision);
                for &(parameter, table_heap, _) in table_bases {
                    if table_heap == heap_id {
                        bindings.table_revisions[parameter] = Some(revision);
                    }
                }
                if let Some(n) = submit_sync_log_sample(&DESCRIPTOR_REMIRROR_LOG_COUNT) {
                    eprintln!(
                        "[descriptor-remirror] count={n} heap={heap_id} guest records changed by plain stores; re-mirrored at draw/dispatch (revision={revision})"
                    );
                }
            }
        }
    }
}
#[cfg(test)]
mod root_binding_tests {
    use super::*;

    #[test]
    fn volume_lut_requires_full_backing_and_cannot_execute() {
        let mut g = GraphicsContext::new();
        let device = g.create_device().unwrap();
        let heap = g.create_com_descriptor_heap_at(device, 0, 2, true, Some(0x20_000)).unwrap();
        let mut memory = crate::memory::GuestMemory::new();
        memory.wave48_configure_gpu_va(3).unwrap();
        let base = memory.wave48_reserve_gpu_va(0, 5 * 65536).unwrap();
        let dest = CpuDescriptorHandle(0x20_000);
        g.record_lut_uav(device, &memory, base, 32, 1, dest).unwrap();
        assert!(g.record_lut_uav(device, &memory, base + 65536, 0, 1, dest).is_err());
        assert!(matches!(g.descriptor_heaps[&heap.id].slots.get(0),
            Some(Descriptor::Rgba16Float33VolumeUav { _first_w: 32, _w_size: 1, .. })));
        g.phoenix_v9_create_typed_texture_srv(
            device, &memory, base, 287496, 33, 33, 33, 10, 4, CpuDescriptorHandle(0x20_020),
        ).unwrap();
        for (slot, kind) in [(0, 1), (1, 0)] {
            let range = Rts0Range { kind, count: 1, register: 0, space: 0, flags: 0, offset: 0 };
            assert!(matches!(
                g.check_table_descriptors_live(&g.descriptor_heaps[&heap.id], &[range], slot),
                Err(GraphicsError::Unsupported("RGBA16F volume execution"))
            ));
        }
        assert!(memory.read_u8(base).is_err());
    }

    fn root_table_and_constants_model(constant_count: u32) -> Rts0RootSignature {
        Rts0RootSignature {
            version: 2,
            flags: 0,
            static_samplers: vec![],
            parameters: vec![
                Rts0Parameter {
                    visibility: 5,
                    binding: Binding::Table(vec![Rts0Range {
                        kind: 0,
                        count: 2,
                        register: 0,
                        space: 0,
                        flags: 0,
                        offset: DESCRIPTOR_RANGE_OFFSET_APPEND,
                    }]),
                },
                Rts0Parameter {
                    visibility: 5,
                    binding: Binding::Constants {
                        register: 5,
                        space: 0,
                        count: constant_count,
                    },
                },
            ],
        }
    }

    #[test]
    fn repeated_table_validation_matches_fresh_scans_across_aliases_and_faults() {
        let mut g = GraphicsContext::new();
        let device = g.create_device().unwrap();
        let heap = g
            .create_com_descriptor_heap_at(device, 0, 4, true, Some(0x20_000))
            .unwrap();
        let gpu = g.gpu_descriptor_handle_for_heap_start(heap).unwrap();
        let root_signature = g
            .create_com_root_signature_model(device, root_table_and_constants_model(4))
            .unwrap();
        let allocator = g
            .create_command_allocator(device, CommandListType::Direct)
            .unwrap();
        let list = g
            .create_command_list(device, allocator, CommandListType::Direct)
            .unwrap();
        let queue = g
            .create_command_queue(device, CommandListType::Direct)
            .unwrap();
        let memory = GuestMemory::new();
        let mut ctx = PhoenixV36ExecCtx {
            queue,
            list,
            device,
            list_type: CommandListType::Direct,
            memory_access: PhoenixV27Memory::ReadOnly(&memory),
            backend_renderer: None,
            textured_renderer: None,
            backend_id: GraphicsBackendId::SoftwareReference,
            rdna2_backend: None,
            rdna2_geometry_backend: None,
            rdna2_pipelines_snapshot: g.rdna2_pipelines_snapshot_arc(),
        };
        let bind = |base| GraphicsCommand::SetGraphicsRootDescriptorTable {
            root_parameter_index: 0,
            base,
        };
        let commands = &mut g.command_lists.get_mut(&list).unwrap().commands;
        commands.push(GraphicsCommand::SetDescriptorHeaps { heaps: vec![heap] });
        commands.push(GraphicsCommand::SetGraphicsRootSignature { root_signature });
        for _ in 0..16 {
            commands.push(bind(GpuDescriptorHandle(0x20_000)));
            commands.push(bind(gpu));
        }
        commands.push(GraphicsCommand::SetPrimitiveTopology { topology: 4 });
        commands.push(bind(gpu));
        commands.push(bind(GpuDescriptorHandle(0x20_001)));
        let count = commands.len();
        let mut cached = PhoenixV36ExecState::new();
        let mut fresh = PhoenixV36ExecState::new();
        let mut reuse = TableValidation::default();
        let mut baseline = TableValidation::default();
        for i in 0..count {
            baseline.last = None;
            let expected =
                g.phoenix_v36_apply_command_at(&mut ctx, &mut fresh, list, i, &mut baseline);
            let actual =
                g.phoenix_v36_apply_command_at(&mut ctx, &mut cached, list, i, &mut reuse);
            assert_eq!(actual, expected);
            if i == count - 1 {
                assert_eq!(actual, Err(GraphicsError::InvalidDescriptor));
            } else {
                assert_eq!(actual, Ok(true));
            }
            assert_eq!(cached.bindings.tables, fresh.bindings.tables);
            assert_eq!(cached.bindings.table_revisions, fresh.bindings.table_revisions);
        }
        assert_eq!((baseline.scans, reuse.scans), (33, 2));

        // A resumed step retains bindings but gets fresh validation scratch.
        let slot = g.cpu_descriptor_handle_for_heap_start(heap).unwrap();
        g.write_descriptor(
            slot,
            DescriptorHeapType::CbvSrvUav,
            Descriptor::RawBufferSrv {
                resource: heap,
                _offset: 0,
                _element_count: 1,
            },
            Some(device),
        )
        .unwrap();
        for state in [&mut fresh, &mut cached] {
            let mut resumed = TableValidation::default();
            assert_eq!(
                g.phoenix_v36_apply_command_at(&mut ctx, state, list, 2, &mut resumed),
                Err(GraphicsError::ResourceLifetimeViolation)
            );
            assert!(resumed.last.is_none());
        }
    }

    /// A console heap at a guest address can be named by a root table in
    /// the guest-address form (`cpu_base + slot * increment`, the raw value
    /// the console `ListSetRootTable` slot forwards) and in Xenora's minted
    /// GPU form; both decode to the same canonical GPU handle the draw
    /// resolves. Unaligned and foreign values fail closed.
    #[test]
    fn root_table_base_decodes_console_cpu_and_gpu_forms() {
        let mut g = GraphicsContext::new();
        let device = g.create_device().unwrap();
        let heap = g
            .create_com_descriptor_heap_at(device, 0, 4, true, Some(0x20_000))
            .unwrap();
        let gpu_start = g.gpu_descriptor_handle_for_heap_start(heap).unwrap();
        assert_eq!(
            g.decode_root_table_base(0x20_000 + 32),
            Some((heap.id, 1, GpuDescriptorHandle(gpu_start.0 + 32)))
        );
        assert_eq!(
            g.decode_root_table_base(gpu_start.0 + 64),
            Some((heap.id, 2, GpuDescriptorHandle(gpu_start.0 + 64)))
        );
        assert_eq!(g.decode_root_table_base(0x20_000 + 16), None);
        // One past the last slot and an address in no heap fail closed.
        assert_eq!(g.decode_root_table_base(0x20_000 + 4 * 32), None);
        assert_eq!(g.decode_root_table_base(0x60_000), None);
    }

    #[test]
    fn pooled_root_lookup_reuses_decode_until_heap_destruction() {
        let mut g = GraphicsContext::new();
        let device = g.create_device().unwrap();
        let heap = g.create_com_descriptor_heap(device, 0, 4, true).unwrap();
        let base = g.gpu_descriptor_handle_for_heap_start(heap).unwrap();
        let before = remirror_decode_count();
        for _ in 0..3 {
            assert_eq!(g.decode_root_table_base(base.0), Some((heap.id, 0, base)));
        }
        assert_eq!(remirror_decode_count() - before, 1);
        g.destroy_descriptor_heap(heap).unwrap();
        assert_eq!(g.decode_root_table_base(base.0), None);
        assert_eq!(remirror_decode_count() - before, 2);
    }

    /// End to end through the root-bind arms: a console-form table base is
    /// stored in canonical GPU form, re-setting an equal-layout root
    /// signature object keeps the table and constants, and a signature
    /// with a different layout still clears them.
    #[test]
    fn root_table_console_base_and_equal_signature_keep_bindings() {
        let mut g = GraphicsContext::new();
        let device = g.create_device().unwrap();
        let heap = g
            .create_com_descriptor_heap_at(device, 0, 4, true, Some(0x20_000))
            .unwrap();
        let gpu_start = g.gpu_descriptor_handle_for_heap_start(heap).unwrap();
        let model = root_table_and_constants_model(4);
        let root_a = g
            .create_com_root_signature_model(device, model.clone())
            .unwrap();
        let root_b = g.create_com_root_signature_model(device, model).unwrap();
        let root_c = g
            .create_com_root_signature_model(device, root_table_and_constants_model(8))
            .unwrap();
        assert_ne!(root_a, root_b);
        let allocator = g
            .create_command_allocator(device, CommandListType::Direct)
            .unwrap();
        let list = g
            .create_command_list(device, allocator, CommandListType::Direct)
            .unwrap();
        let queue = g
            .create_command_queue(device, CommandListType::Direct)
            .unwrap();
        let snapshot = g.rdna2_pipelines_snapshot_arc();
        let memory = GuestMemory::new();
        let mut ctx = PhoenixV36ExecCtx {
            queue,
            list,
            device,
            list_type: CommandListType::Direct,
            memory_access: PhoenixV27Memory::ReadOnly(&memory),
            backend_renderer: None,
            textured_renderer: None,
            backend_id: GraphicsBackendId::SoftwareReference,
            rdna2_backend: None,
            rdna2_geometry_backend: None,
            rdna2_pipelines_snapshot: snapshot,
        };
        let mut st = PhoenixV36ExecState::new();
        let heaps = GraphicsCommand::SetDescriptorHeaps { heaps: vec![heap] };
        let sig_a = GraphicsCommand::SetGraphicsRootSignature {
            root_signature: root_a,
        };
        let table = GraphicsCommand::SetGraphicsRootDescriptorTable {
            root_parameter_index: 0,
            base: GpuDescriptorHandle(0x20_000),
        };
        let constants = GraphicsCommand::SetGraphicsRoot32BitConstants {
            root_parameter_index: 1,
            dest_offset: 0,
            values: vec![1, 2],
        };
        let sig_b = GraphicsCommand::SetGraphicsRootSignature {
            root_signature: root_b,
        };
        let sig_c = GraphicsCommand::SetGraphicsRootSignature {
            root_signature: root_c,
        };
        for cmd in [&heaps, &sig_a, &table, &constants] {
            assert!(
                g.phoenix_v36_apply_command(&mut ctx, &mut st, cmd, 0)
                    .unwrap()
            );
        }
        // Console-form base normalized to the canonical GPU handle.
        assert_eq!(
            st.bindings.tables[0],
            Some(GpuDescriptorHandle(gpu_start.0))
        );
        assert_eq!(st.bindings.root_constants[&1], vec![1, 2, 0, 0]);
        // Equal layout under a new signature object: bindings survive.
        assert!(
            g.phoenix_v36_apply_command(&mut ctx, &mut st, &sig_b, 0)
                .unwrap()
        );
        assert_eq!(
            st.bindings.tables[0],
            Some(GpuDescriptorHandle(gpu_start.0))
        );
        assert_eq!(st.bindings.root_constants[&1], vec![1, 2, 0, 0]);
        // Different layout: bindings are invalidated as before.
        assert!(
            g.phoenix_v36_apply_command(&mut ctx, &mut st, &sig_c, 0)
                .unwrap()
        );
        assert_eq!(st.bindings.tables[0], None);
        assert!(st.bindings.root_constants.is_empty());
    }

    /// A title copying a view record into a bound heap with plain guest
    /// stores (no device call) must see the copied descriptor at the
    /// next draw resolution: the draw/dispatch re-mirror re-reads the
    /// bound heap's guest records, notices the change against its
    /// mirror, and re-resolves the slot from the mirrored source record
    /// it was copied from.
    #[test]
    fn plain_store_descriptor_update_remirrors_at_draw_resolution() {
        use crate::memory::MemoryPermissions;
        let mut g = GraphicsContext::new();
        let device = g.create_device().unwrap();
        let mut texture = |g: &mut GraphicsContext| {
            g.create_committed_resource(
                device,
                ResourceDesc {
                    dimension: ResourceDimension::Texture2D,
                    width: 64,
                    height: 64,
                    depth_or_array_size: 1,
                    mip_levels: 1,
                    format_rgba8: true,
                },
                ResourceStates::COMMON,
                None,
            )
            .unwrap()
        };
        let tex_a = texture(&mut g);
        let tex_b = texture(&mut g);
        let src = g
            .create_com_descriptor_heap_at(device, 0, 4, true, Some(0x20_000))
            .unwrap();
        let dst = g
            .create_com_descriptor_heap_at(device, 0, 4, true, Some(0x21_000))
            .unwrap();
        let mut memory = GuestMemory::new();
        memory
            .map_region(0x20_000, 0x2000, MemoryPermissions::READ_WRITE)
            .unwrap();
        let srv = ShaderResourceViewDesc {
            format: 28,
            view_dimension: SrvDimension::Texture2D,
            most_detailed_mip: 0,
            mip_levels: 1,
        };
        // Source heap slot 0: device-created SRV(tex_a); its guest record
        // holds the title's record bytes.
        let record = [0xa5u8; 32];
        memory.write_bytes(0x20_000, &record).unwrap();
        g.create_shader_resource_view(
            tex_a,
            &srv,
            g.cpu_descriptor_handle_for_heap_start(src).unwrap(),
        )
        .unwrap();
        // Destination heap slot 0: device-created SRV(tex_b) (stale), with
        // distinct stale guest bytes.
        memory.write_bytes(0x21_000, &[0x5au8; 32]).unwrap();
        g.create_shader_resource_view(
            tex_b,
            &srv,
            g.cpu_descriptor_handle_for_heap_start(dst).unwrap(),
        )
        .unwrap();

        let mut bindings_for = |g: &GraphicsContext, heap: GraphicsHandle| {
            let mut bindings = TableBindings::default();
            bindings.srv_heap = Some(heap.id);
            bindings.tables[0] = Some(g.gpu_descriptor_handle_for_heap_start(heap).unwrap());
            bindings.table_revisions[0] = Some(g.descriptor_heap_revision(heap).unwrap());
            bindings
        };
        // First draw-resolution pass learns each slot's guest record
        // against its host descriptor; nothing changes yet.
        let mut src_bindings = bindings_for(&g, src);
        g.remirror_bound_descriptor_tables(&mut src_bindings, &memory);
        let mut dst_bindings = bindings_for(&g, dst);
        g.remirror_bound_descriptor_tables(&mut dst_bindings, &memory);
        let resolved_before = g
            .resolve_binding(
                &dst_bindings,
                RequiredBinding::Table {
                    parameter: 0,
                    descriptor_offset: 0,
                },
                Some(dst.id),
            )
            .unwrap();
        assert!(
            matches!(resolved_before, Descriptor::Srv { resource, .. } if resource == tex_b),
            "precondition: dst resolves its stale SRV before the plain-store copy: {resolved_before:?}"
        );

        // The title copies the source record into the bound heap with a
        // plain store — no device call, no revision advance.
        memory.write_bytes(0x21_000, &record).unwrap();

        // Next draw resolution re-mirrors and picks the copy up.
        g.remirror_bound_descriptor_tables(&mut dst_bindings, &memory);
        let resolved_after = g
            .resolve_binding(
                &dst_bindings,
                RequiredBinding::Table {
                    parameter: 0,
                    descriptor_offset: 0,
                },
                Some(dst.id),
            )
            .unwrap();
        assert!(
            matches!(resolved_after, Descriptor::Srv { resource, .. } if resource == tex_a),
            "plain-stored record must resolve the copied SRV at draw: {resolved_after:?}"
        );
        // The change advanced the destination heap's epoch and revision
        // exactly once (device create + re-mirror), and the binding's
        // recorded table revision synced to the re-mirrored revision.
        assert_eq!(g.descriptor_heap_guest_epoch(dst), Some(1));
        assert_eq!(g.descriptor_heap_revision(dst).unwrap(), 2);
        assert_eq!(dst_bindings.table_revisions[0], Some(2));
        // The source heap was only learned from, never changed.
        assert_eq!(g.descriptor_heap_guest_epoch(src), Some(0));
    }

    /// A repeated identical draw reuses the checked-slot set and the decoded
    /// table base instead of rebuilding them, while a plain-store record
    /// update still re-mirrors: the set depends only on the heap, base
    /// indices and heap length, never on the records, so record changes must
    /// not force a rebuild but must still be seen.
    #[test]
    fn repeated_identical_draw_reuses_checked_slots_and_plain_store_remirrors() {
        use crate::memory::MemoryPermissions;
        let mut g = GraphicsContext::new();
        let device = g.create_device().unwrap();
        let mut texture = |g: &mut GraphicsContext| {
            g.create_committed_resource(
                device,
                ResourceDesc {
                    dimension: ResourceDimension::Texture2D,
                    width: 64,
                    height: 64,
                    depth_or_array_size: 1,
                    mip_levels: 1,
                    format_rgba8: true,
                },
                ResourceStates::COMMON,
                None,
            )
            .unwrap()
        };
        let tex_a = texture(&mut g);
        let tex_b = texture(&mut g);
        let heap = g
            .create_com_descriptor_heap_at(device, 0, 4, true, Some(0x20_000))
            .unwrap();
        let mut memory = GuestMemory::new();
        memory
            .map_region(0x20_000, 0x2000, MemoryPermissions::READ_WRITE)
            .unwrap();
        let srv = ShaderResourceViewDesc {
            format: 28,
            view_dimension: SrvDimension::Texture2D,
            most_detailed_mip: 0,
            mip_levels: 1,
        };
        let slot0 = g.cpu_descriptor_handle_for_heap_start(heap).unwrap();
        let slot1 = CpuDescriptorHandle(slot0.0 + 32);
        let record_a = [0xa5u8; 32];
        memory.write_bytes(0x20_000, &record_a).unwrap();
        g.create_shader_resource_view(tex_a, &srv, slot0).unwrap();
        memory.write_bytes(0x20_020, &[0x5au8; 32]).unwrap();
        g.create_shader_resource_view(tex_b, &srv, slot1)
            .unwrap();

        let mut bindings = TableBindings::default();
        bindings.srv_heap = Some(heap.id);
        bindings.tables[0] = Some(g.gpu_descriptor_handle_for_heap_start(heap).unwrap());
        bindings.table_revisions[0] = Some(g.descriptor_heap_revision(heap).unwrap());

        // First draw builds (and sorts) the set and decodes the base.
        g.remirror_bound_descriptor_tables(&mut bindings, &memory);
        let sorts = remirror_sort_count();
        let decodes = remirror_decode_count();
        // The identical draw reuses both memos.
        g.remirror_bound_descriptor_tables(&mut bindings, &memory);
        assert_eq!(
            remirror_sort_count(),
            sorts,
            "identical draw must not re-sort the checked-slot set"
        );
        assert_eq!(
            remirror_decode_count(),
            decodes,
            "identical draw must not re-decode the table base"
        );

        // A plain store changes a record with no device call: the checked
        // set is unchanged (no rebuild) but the slot must still re-mirror.
        let revision_before = g.descriptor_heap_revision(heap).unwrap();
        let epoch_before = g.descriptor_heap_guest_epoch(heap);
        memory.write_bytes(0x20_020, &record_a).unwrap();
        g.remirror_bound_descriptor_tables(&mut bindings, &memory);
        assert_eq!(
            remirror_sort_count(),
            sorts,
            "a record change must not rebuild the checked-slot set"
        );
        assert_eq!(remirror_decode_count(), decodes);
        assert!(
            g.descriptor_heap_revision(heap).unwrap() > revision_before,
            "plain-store update must advance the heap revision"
        );
        assert_eq!(
            g.descriptor_heap_guest_epoch(heap),
            epoch_before.map(|epoch| epoch + 1),
            "plain-store update must advance the heap epoch"
        );
        let resolved = g
            .resolve_binding(
                &bindings,
                RequiredBinding::Table {
                    parameter: 0,
                    descriptor_offset: 1,
                },
                Some(heap.id),
            )
            .unwrap();
        assert!(
            matches!(resolved, Descriptor::Srv { resource, .. } if resource == tex_a),
            "plain-store copy must still resolve the copied SRV: {resolved:?}"
        );
    }

    /// An unresolved plain-store change (bytes matching no mirrored
    /// source and parsing as no console record) must not churn the
    /// heap revision/epoch on every draw: the mirror record is not
    /// settled, so the same bytes re-enter the changed branch each
    /// draw, but the host slot is unchanged and resolution is still
    /// retried each draw — a source seeded later with the same bytes
    /// adopts, with exactly one revision advance at adoption.
    #[test]
    fn unresolved_plain_store_change_does_not_churn_revision() {
        use crate::memory::MemoryPermissions;
        let mut g = GraphicsContext::new();
        let device = g.create_device().unwrap();
        let mut texture = |g: &mut GraphicsContext| {
            g.create_committed_resource(
                device,
                ResourceDesc {
                    dimension: ResourceDimension::Texture2D,
                    width: 64,
                    height: 64,
                    depth_or_array_size: 1,
                    mip_levels: 1,
                    format_rgba8: true,
                },
                ResourceStates::COMMON,
                None,
            )
            .unwrap()
        };
        let tex_a = texture(&mut g);
        let tex_b = texture(&mut g);
        let src = g
            .create_com_descriptor_heap_at(device, 0, 4, true, Some(0x20_000))
            .unwrap();
        let dst = g
            .create_com_descriptor_heap_at(device, 0, 4, true, Some(0x21_000))
            .unwrap();
        let mut memory = GuestMemory::new();
        memory
            .map_region(0x20_000, 0x1000, MemoryPermissions::READ_WRITE)
            .unwrap();
        memory
            .map_region(0x21_000, 0x2000, MemoryPermissions::READ_WRITE)
            .unwrap();
        let srv = ShaderResourceViewDesc {
            format: 28,
            view_dimension: SrvDimension::Texture2D,
            most_detailed_mip: 0,
            mip_levels: 1,
        };
        // Destination slot 0: device-created SRV(tex_b) over stale
        // guest bytes, learned against its host descriptor on the
        // first pass.
        memory.write_bytes(0x21_000, &[0x5au8; 32]).unwrap();
        g.create_shader_resource_view(
            tex_b,
            &srv,
            g.cpu_descriptor_handle_for_heap_start(dst).unwrap(),
        )
        .unwrap();
        let mut bindings_for = |g: &GraphicsContext, heap: GraphicsHandle| {
            let mut bindings = TableBindings::default();
            bindings.srv_heap = Some(heap.id);
            bindings.tables[0] = Some(g.gpu_descriptor_handle_for_heap_start(heap).unwrap());
            bindings.table_revisions[0] = Some(g.descriptor_heap_revision(heap).unwrap());
            bindings
        };
        let mut dst_bindings = bindings_for(&g, dst);
        g.remirror_bound_descriptor_tables(&mut dst_bindings, &memory);
        let revision_after_learn = g.descriptor_heap_revision(dst).unwrap();
        let epoch_after_learn = g.descriptor_heap_guest_epoch(dst);
        // Plain-store bytes no mirrored source holds and that parse as
        // neither CBV (dword3 != 0x2403C) nor SRV/buffer-SRV: repeated
        // draws retry resolution but must not advance revision/epoch.
        let junk = [0x6bu8; 32];
        memory.write_bytes(0x21_000, &junk).unwrap();
        for _ in 0..3 {
            g.remirror_bound_descriptor_tables(&mut dst_bindings, &memory);
        }
        assert_eq!(
            g.descriptor_heap_revision(dst).unwrap(),
            revision_after_learn,
            "unresolved change must not churn revision per draw"
        );
        assert_eq!(g.descriptor_heap_guest_epoch(dst), epoch_after_learn);
        let resolved = g
            .resolve_binding(
                &dst_bindings,
                RequiredBinding::Table {
                    parameter: 0,
                    descriptor_offset: 0,
                },
                Some(dst.id),
            )
            .unwrap();
        assert!(
            matches!(resolved, Descriptor::Srv { resource, .. } if resource == tex_b),
            "stale host slot stands while unresolved: {resolved:?}"
        );
        // Seed a source holding the SAME bytes (correctness guard: the
        // retry above must not have skipped resolution permanently).
        memory.write_bytes(0x20_000, &junk).unwrap();
        g.create_shader_resource_view(
            tex_a,
            &srv,
            g.cpu_descriptor_handle_for_heap_start(src).unwrap(),
        )
        .unwrap();
        let mut src_bindings = bindings_for(&g, src);
        g.remirror_bound_descriptor_tables(&mut src_bindings, &memory);
        g.remirror_bound_descriptor_tables(&mut dst_bindings, &memory);
        let resolved = g
            .resolve_binding(
                &dst_bindings,
                RequiredBinding::Table {
                    parameter: 0,
                    descriptor_offset: 0,
                },
                Some(dst.id),
            )
            .unwrap();
        assert!(
            matches!(resolved, Descriptor::Srv { resource, .. } if resource == tex_a),
            "same-bytes retry must adopt once a source exists: {resolved:?}"
        );
        assert_eq!(
            g.descriptor_heap_revision(dst).unwrap(),
            revision_after_learn + 1
        );
        assert_eq!(
            g.descriptor_heap_guest_epoch(dst),
            epoch_after_learn.map(|epoch| epoch + 1)
        );
        // Settled: further draws advance nothing again.
        g.remirror_bound_descriptor_tables(&mut dst_bindings, &memory);
        assert_eq!(
            g.descriptor_heap_revision(dst).unwrap(),
            revision_after_learn + 1
        );
    }

    /// A plain-store copy of a record *within* one heap must resolve too:
    /// building a bound table by copying a record from another slot
    /// of the same shader-visible heap is the common shape, and the
    /// copy-source lookup must not exclude the destination heap —
    /// only the changed slot itself. (The cross-heap shape is covered
    /// by `plain_store_descriptor_update_remirrors_at_draw_resolution`.)
    #[test]
    fn plain_store_descriptor_copy_within_same_heap_remirrors_at_draw() {
        use crate::memory::MemoryPermissions;
        let mut g = GraphicsContext::new();
        let device = g.create_device().unwrap();
        let mut texture = |g: &mut GraphicsContext| {
            g.create_committed_resource(
                device,
                ResourceDesc {
                    dimension: ResourceDimension::Texture2D,
                    width: 64,
                    height: 64,
                    depth_or_array_size: 1,
                    mip_levels: 1,
                    format_rgba8: true,
                },
                ResourceStates::COMMON,
                None,
            )
            .unwrap()
        };
        let tex_a = texture(&mut g);
        let tex_b = texture(&mut g);
        let heap = g
            .create_com_descriptor_heap_at(device, 0, 4, true, Some(0x20_000))
            .unwrap();
        let mut memory = GuestMemory::new();
        memory
            .map_region(0x20_000, 0x2000, MemoryPermissions::READ_WRITE)
            .unwrap();
        let srv = ShaderResourceViewDesc {
            format: 28,
            view_dimension: SrvDimension::Texture2D,
            most_detailed_mip: 0,
            mip_levels: 1,
        };
        let slot0 = g.cpu_descriptor_handle_for_heap_start(heap).unwrap();
        let slot1 = CpuDescriptorHandle(slot0.0 + 32);
        // Slot 0: SRV(tex_a) with record A; slot 1: SRV(tex_b) stale.
        let record_a = [0xa5u8; 32];
        memory.write_bytes(0x20_000, &record_a).unwrap();
        g.create_shader_resource_view(tex_a, &srv, slot0).unwrap();
        memory.write_bytes(0x20_020, &[0x5au8; 32]).unwrap();
        g.create_shader_resource_view(tex_b, &srv, slot1).unwrap();

        let mut bindings = TableBindings::default();
        bindings.srv_heap = Some(heap.id);
        bindings.tables[0] = Some(g.gpu_descriptor_handle_for_heap_start(heap).unwrap());
        bindings.table_revisions[0] = Some(g.descriptor_heap_revision(heap).unwrap());
        let resolve = |g: &GraphicsContext, bindings: &TableBindings, offset: u32| {
            g.resolve_binding(
                bindings,
                RequiredBinding::Table {
                    parameter: 0,
                    descriptor_offset: offset,
                },
                Some(heap.id),
            )
            .unwrap()
        };
        // First pass learns both slots' guest records; nothing changes.
        g.remirror_bound_descriptor_tables(&mut bindings, &memory);
        assert!(
            matches!(resolve(&g, &bindings, 1), Descriptor::Srv { resource, .. } if resource == tex_b),
            "precondition: slot 1 resolves its stale SRV before the copy"
        );

        // Plain-store copy of slot 0's record into slot 1 of the same
        // heap — no device call.
        memory.write_bytes(0x20_020, &record_a).unwrap();
        g.remirror_bound_descriptor_tables(&mut bindings, &memory);

        assert!(
            matches!(resolve(&g, &bindings, 1), Descriptor::Srv { resource, .. } if resource == tex_a),
            "intra-heap plain-store copy must resolve the copied SRV at draw"
        );
        assert!(
            matches!(resolve(&g, &bindings, 0), Descriptor::Srv { resource, .. } if resource == tex_a),
            "the source slot must be untouched"
        );
        // Two device creates + one re-mirror change.
        assert_eq!(g.descriptor_heap_revision(heap).unwrap(), 3);
        assert_eq!(g.descriptor_heap_guest_epoch(heap), Some(1));
        assert_eq!(bindings.table_revisions[0], Some(3));
    }

    /// First observation of a bound slot must try verbatim-copy adoption
    /// before tag-parse: a shim-pattern record (neither console CBV nor
    /// SRV shape) copied from a seeded source slot resolves at the first
    /// draw that binds it, with the source's live bytes verified equal.
    /// (wr104 shape: record at the bound slot is a verbatim copy of a
    /// source slot's guest bytes and parses as nothing.)
    #[test]
    fn first_observation_verbatim_copy_adopts_seeded_source() {
        use crate::memory::MemoryPermissions;
        let mut g = GraphicsContext::new();
        let device = g.create_device().unwrap();
        let tex_a = g
            .create_committed_resource(
                device,
                ResourceDesc {
                    dimension: ResourceDimension::Texture2D,
                    width: 64,
                    height: 64,
                    depth_or_array_size: 1,
                    mip_levels: 1,
                    format_rgba8: true,
                },
                ResourceStates::COMMON,
                None,
            )
            .unwrap();
        let src = g
            .create_com_descriptor_heap_at(device, 0, 4, true, Some(0x20_000))
            .unwrap();
        let dst = g
            .create_com_descriptor_heap_at(device, 0, 4, true, Some(0x21_000))
            .unwrap();
        let mut memory = GuestMemory::new();
        memory
            .map_region(0x20_000, 0x2000, MemoryPermissions::READ_WRITE)
            .unwrap();
        let srv = ShaderResourceViewDesc {
            format: 28,
            view_dimension: SrvDimension::Texture2D,
            most_detailed_mip: 0,
            mip_levels: 1,
        };
        // Unparseable shim-pattern record: word3 is not the CBV tag and
        // the packed SRV type field is not 9, so only verbatim adoption
        // can resolve a copy of it.
        let record = [0xa5u8; 32];
        memory.write_bytes(0x20_000, &record).unwrap();
        g.create_shader_resource_view(
            tex_a,
            &srv,
            g.cpu_descriptor_handle_for_heap_start(src).unwrap(),
        )
        .unwrap();
        // Destination slot 0: host-empty, guest bytes already the copy.
        memory.write_bytes(0x21_000, &record).unwrap();
        assert!(
            g.descriptor_heaps
                .get(&dst.id)
                .is_some_and(|h| h.slots.get(0).is_none()),
            "precondition: dst slot 0 starts host-empty"
        );
        let bindings_for = |g: &GraphicsContext, heap: GraphicsHandle| {
            let mut bindings = TableBindings::default();
            bindings.srv_heap = Some(heap.id);
            bindings.tables[0] = Some(g.gpu_descriptor_handle_for_heap_start(heap).unwrap());
            bindings.table_revisions[0] = Some(g.descriptor_heap_revision(heap).unwrap());
            bindings
        };
        // Learn/seed the source slot against its host descriptor.
        let mut src_bindings = bindings_for(&g, src);
        g.remirror_bound_descriptor_tables(&mut src_bindings, &memory);
        // First observation at the destination adopts the seeded source.
        let mut dst_bindings = bindings_for(&g, dst);
        g.remirror_bound_descriptor_tables(&mut dst_bindings, &memory);
        let resolved = g
            .resolve_binding(
                &dst_bindings,
                RequiredBinding::Table {
                    parameter: 0,
                    descriptor_offset: 0,
                },
                Some(dst.id),
            )
            .unwrap();
        assert!(
            matches!(resolved, Descriptor::Srv { resource, .. } if resource == tex_a),
            "first-observation verbatim copy must adopt the seeded source: {resolved:?}"
        );
        assert_eq!(g.descriptor_heap_revision(dst).unwrap(), 1);
        assert_eq!(g.descriptor_heap_guest_epoch(dst), Some(1));
    }

    /// An unresolved changed record must not settle: the previous mirror
    /// record stays, the stale host slot is kept (never cleared), and the
    /// next draw retries resolution even though the guest bytes are
    /// unchanged since the failed pass — succeeding once a seeded source
    /// for those exact bytes exists.
    #[test]
    fn unresolved_changed_record_retries_next_draw() {
        use crate::memory::MemoryPermissions;
        let mut g = GraphicsContext::new();
        let device = g.create_device().unwrap();
        let mut texture = |g: &mut GraphicsContext| {
            g.create_committed_resource(
                device,
                ResourceDesc {
                    dimension: ResourceDimension::Texture2D,
                    width: 64,
                    height: 64,
                    depth_or_array_size: 1,
                    mip_levels: 1,
                    format_rgba8: true,
                },
                ResourceStates::COMMON,
                None,
            )
            .unwrap()
        };
        let tex_a = texture(&mut g);
        let tex_b = texture(&mut g);
        let dst = g
            .create_com_descriptor_heap_at(device, 0, 4, true, Some(0x21_000))
            .unwrap();
        let mut memory = GuestMemory::new();
        memory
            .map_region(0x20_000, 0x2000, MemoryPermissions::READ_WRITE)
            .unwrap();
        let srv = ShaderResourceViewDesc {
            format: 28,
            view_dimension: SrvDimension::Texture2D,
            most_detailed_mip: 0,
            mip_levels: 1,
        };
        let record_a = [0x5au8; 32];
        let record_b = [0xa5u8; 32];
        memory.write_bytes(0x21_000, &record_a).unwrap();
        g.create_shader_resource_view(
            tex_b,
            &srv,
            g.cpu_descriptor_handle_for_heap_start(dst).unwrap(),
        )
        .unwrap();
        let bindings_for = |g: &GraphicsContext, heap: GraphicsHandle| {
            let mut bindings = TableBindings::default();
            bindings.srv_heap = Some(heap.id);
            bindings.tables[0] = Some(g.gpu_descriptor_handle_for_heap_start(heap).unwrap());
            bindings.table_revisions[0] = Some(g.descriptor_heap_revision(heap).unwrap());
            bindings
        };
        let resolve_dst = |g: &GraphicsContext, bindings: &TableBindings| {
            g.resolve_binding(
                bindings,
                RequiredBinding::Table {
                    parameter: 0,
                    descriptor_offset: 0,
                },
                Some(dst.id),
            )
            .unwrap()
        };
        let mut dst_bindings = bindings_for(&g, dst);
        g.remirror_bound_descriptor_tables(&mut dst_bindings, &memory);
        assert_eq!(
            g.descriptor_heaps
                .get(&dst.id)
                .and_then(|h| h.mirror_records.get(&0)),
            Some(&record_a),
            "precondition: record A learned"
        );

        // Plain-store an unresolvable record B (no source, no parse).
        memory.write_bytes(0x21_000, &record_b).unwrap();
        g.remirror_bound_descriptor_tables(&mut dst_bindings, &memory);
        assert_eq!(
            g.descriptor_heaps
                .get(&dst.id)
                .and_then(|h| h.mirror_records.get(&0)),
            Some(&record_a),
            "unresolved change must not settle: previous mirror record stays"
        );
        assert!(
            matches!(resolve_dst(&g, &dst_bindings), Descriptor::Srv { resource, .. } if resource == tex_b),
            "stale host slot is kept on resolution failure"
        );
        // Unresolved changes do not advance revision (host slot is
        // unchanged); only the initial learn bumped it (0 -> 1).
        assert_eq!(g.descriptor_heap_revision(dst).unwrap(), 1);

        // Seed record B at a source slot (device create + learn pass).
        let src = g
            .create_com_descriptor_heap_at(device, 0, 4, true, Some(0x20_000))
            .unwrap();
        memory.write_bytes(0x20_000, &record_b).unwrap();
        g.create_shader_resource_view(tex_a, &srv, CpuDescriptorHandle(0x20_000))
            .unwrap();
        let mut src_bindings = bindings_for(&g, src);
        g.remirror_bound_descriptor_tables(&mut src_bindings, &memory);

        // Bytes unchanged since the failed pass: retry must re-enter the
        // changed branch (previous mirror A != B) and now adopt.
        g.remirror_bound_descriptor_tables(&mut dst_bindings, &memory);
        assert!(
            matches!(resolve_dst(&g, &dst_bindings), Descriptor::Srv { resource, .. } if resource == tex_a),
            "retry on the next draw must adopt once a seeded source exists"
        );
        assert_eq!(
            g.descriptor_heaps
                .get(&dst.id)
                .and_then(|h| h.mirror_records.get(&0)),
            Some(&record_b),
            "successful resolution settles record B"
        );
        assert_eq!(g.descriptor_heap_revision(dst).unwrap(), 2);
        // Settled: a further pass over unchanged bytes changes nothing.
        g.remirror_bound_descriptor_tables(&mut dst_bindings, &memory);
        assert_eq!(g.descriptor_heap_revision(dst).unwrap(), 2);
    }

    #[test]
    fn typed_buffer_srv_formats_keep_identity_and_bounds() {
        let mut g = GraphicsContext::new();
        let device = g.create_device().unwrap();
        let buf = g.create_committed_resource(
            device,
            ResourceDesc {
                dimension: ResourceDimension::Buffer,
                width: 48,
                height: 1,
                depth_or_array_size: 1,
                mip_levels: 1,
                format_rgba8: false,
            },
            ResourceStates::COMMON,
            Some(0x310000),
        ).unwrap();
        let heap = g.create_com_descriptor_heap_at(device, 0, 4, true, Some(0x20_000)).unwrap();
        let dest = CpuDescriptorHandle(0x20_000);
        for (bytes, formats) in [
            (16u64, &[2u32, 3, 4][..]),
            (12, &[6, 7, 8]),
            (8, &[10, 11, 12, 13, 14, 16, 17, 18]),
            (4, &[24, 25, 26, 28, 30, 31, 32, 34, 35, 36, 37, 38, 41, 42, 43]),
            (2, &[49, 50, 51, 52, 54, 56, 57, 58, 59]),
            (1, &[61, 62, 63, 64]),
        ] {
            for &format in formats {
                let offset = 48 - bytes;
                g.create_typed_buffer_shader_resource_view(buf, format, offset, 1, dest).unwrap();
                let (_, record) = g.descriptor_guest_record(dest).unwrap();
                assert_eq!(record[6], bytes as u8);
                assert_eq!(&record[8..12], &(offset as u32).to_le_bytes());
                let parsed = g.phoenix_guest_record_buffer_srv(&record, heap.id).unwrap();
                let actual = match parsed {
                    Descriptor::TypedBufferSrv { format, .. } => format,
                    Descriptor::R32UintBufferSrv { .. } => 42,
                    Descriptor::R16UintBufferSrv { .. } => 57,
                    Descriptor::R8UintBufferSrv { .. } => 62,
                    _ => panic!("unexpected descriptor {parsed:?}"),
                };
                assert_eq!(actual, format);
                for (start, count) in [(offset, 2), (offset, 0), (u64::MAX, 1)] {
                    assert!(g.create_typed_buffer_shader_resource_view(
                        buf, format, start, count, dest,
                    ).is_err());
                }
                assert_eq!(g.descriptor_guest_record(dest).unwrap().1, record);
                let first = offset / bytes;
                g.create_typed_buffer_uav(buf, format, first, 1, dest).unwrap();
                for (start, count) in [(first, 2), (0, 0), (u64::MAX, 1), (1 << 32, 1)] {
                    assert!(g.create_typed_buffer_uav(buf, format, start, count, dest).is_err());
                }
                assert!(matches!(
                    g.descriptor_heaps.get(&heap.id).unwrap().slots.get(0),
                    Some(Descriptor::TypedBufferUav {
                        resource, format: f, offset: o, count: 1,
                    }) if resource == buf && f == format && o == offset
                ));
            }
        }
        for format in [0, 1, 9, 27, 29, 39, 40, 55, 71, u32::MAX] {
            assert!(g.create_typed_buffer_uav(buf, format, 0, 1, dest).is_err());
            assert!(g.create_typed_buffer_shader_resource_view(buf, format, 0, 1, dest).is_err());
        }
    }

    /// Xenora-private buffer-SRV record parsing (wr107 shape): literal
    /// bytes packed by hand per the agreed encoder spec — deliberately
    /// NOT built by calling any encoder, so a packing change on either
    /// side fails here. Positive raw record resolves by backing
    /// identity; wrong tag and truncated extent fail closed; the CBV
    /// and texture-SRV parsers must reject the same bytes (no collision
    /// in the CBV → SRV → buffer-SRV try order).
    #[test]
    fn guest_record_buffer_srv_parses_private_raw_and_typed_records() {
        let mut g = GraphicsContext::new();
        let device = g.create_device().unwrap();
        let buf = g
            .create_committed_resource(
                device,
                ResourceDesc {
                    dimension: ResourceDimension::Buffer,
                    width: 0x10_0000,
                    height: 1,
                    depth_or_array_size: 1,
                    mip_levels: 1,
                    format_rgba8: false,
                },
                ResourceStates::COMMON,
                Some(0x1d1d_310000),
            )
            .unwrap();
        let heap = g
            .create_com_descriptor_heap_at(device, 0, 4, true, Some(0x20_000))
            .unwrap();
        let mut rgba = [0u8; 32];
        rgba[..20].copy_from_slice(&[
            0, 0, 0x31, 0x1d, 0x1d, 0, 16, 0, 0xf0, 0xff, 0x0f, 0,
            0x31, 0x45, 0x47, 0x58, 1, 0, 0, 0,
        ]);
        assert!(matches!(
            g.phoenix_guest_record_buffer_srv(&rgba, heap.id),
            Some(Descriptor::TypedBufferSrv {
                format: 2,
                resource, _offset: 0xffff0, _element_count: 1,
            }) if resource == buf
        ));
        rgba[16] = 2;
        assert!(g.phoenix_guest_record_buffer_srv(&rgba, heap.id).is_none());
        rgba[16] = 1;
        rgba[6] = 4;
        assert!(g.phoenix_guest_record_buffer_srv(&rgba, heap.id).is_none());
        // Raw: backing base 0x1d1d310000, stride 4, offset 0x5de20,
        // code 0, 32 elements, flags raw. Literal packing mirrors
        // `encode_xenora_buffer_srv_record` in handles.rs (tag added,
        // not ORed: dword3 = 0x58424531 for code 0).
        let raw_record: [u8; 32] = [
            0x00, 0x00, 0x31, 0x1d, // dword0: addr low 0x1d310000
            0x1d, 0x00, 0x04, 0x00, // dword1: addr hi 0x1d | stride 4<<16
            0x20, 0xde, 0x05, 0x00, // dword2: offset 0x5de20
            0x31, 0x45, 0x42, 0x58, // dword3: 0x58424531 + 0<<16
            0x80, 0x00, 0x00, 0x00, // dword4: 128-byte extent (= 32 elements)
            0x01, 0x00, 0x00, 0x00, // dword5: raw flag
            0x00, 0x00, 0x00, 0x00, // dword6
            0x00, 0x00, 0x00, 0x00, // dword7
        ];
        assert!(g.phoenix_guest_record_cbv(&raw_record, heap.id).is_none());
        assert!(g.phoenix_guest_record_srv(&raw_record, heap.id).is_none());
        assert!(
            matches!(
                g.phoenix_guest_record_buffer_srv(&raw_record, heap.id),
                Some(Descriptor::RawBufferSrv {
                    resource,
                    _offset: 0x5de20,
                    _element_count: 32,
                }) if resource == buf
            ),
            "raw private record must parse to RawBufferSrv(buf, 0x5de20, 32)"
        );
        // End to end through the try-fill that remirror branches call.
        assert!(g.phoenix_try_fill_guest_record(heap.id, 0, &raw_record, false, "first"));
        assert!(matches!(
            g.descriptor_heaps.get(&heap.id).and_then(|h| h.slots.get(0)),
            Some(Descriptor::RawBufferSrv {
                resource,
                _offset: 0x5de20,
                _element_count: 32,
            }) if resource == buf
        ));

        // Typed R8: code 3 (dword3 = 0x58424531 + 3<<16 = 0x58454531),
        // flags 0, count 64 elements at offset 0x100, stride 1.
        let r8_record: [u8; 32] = [
            0x00, 0x00, 0x31, 0x1d, 0x1d, 0x00, 0x01, 0x00, 0x00, 0x01, 0x00, 0x00, 0x31, 0x45,
            0x45, 0x58, 0x40, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x00, 0x00, 0x00,
        ];
        assert!(matches!(
            g.phoenix_guest_record_buffer_srv(&r8_record, heap.id),
            Some(Descriptor::R8UintBufferSrv {
                resource,
                _offset: 0x100,
                _element_count: 64,
            }) if resource == buf
        ));

        // Structured code 4: the landed encoder refuses it
        // (`format_code > R8`), so the parser refuses it too.
        let structured_record: [u8; 32] = [
            0x00, 0x00, 0x31, 0x1d, 0x1d, 0x00, 0x20, 0x00, 0x10, 0x00, 0x00, 0x00, 0x31, 0x45,
            0x46, 0x58, 0x07, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x00, 0x00, 0x00,
        ];
        assert!(g
            .phoenix_guest_record_buffer_srv(&structured_record, heap.id)
            .is_none());

        // Wrong tag (low16 0x4532) fails closed.
        let mut bad_tag = raw_record;
        bad_tag[12] = 0x32;
        assert!(g.phoenix_guest_record_buffer_srv(&bad_tag, heap.id).is_none());

        // Truncated extent: offset 0xffff0 + 128 bytes exceeds the
        // 0x100000-wide backing resource.
        let mut truncated = raw_record;
        truncated[8..12].copy_from_slice(&0xffff0u32.to_le_bytes());
        assert!(g
            .phoenix_guest_record_buffer_srv(&truncated, heap.id)
            .is_none());
    }

    /// One table check probes each distinct live resource once, however
    /// many slots repeat it; dead handles are never cached, and a full
    /// cache falls back to probing (correct, just uncached) instead of
    /// growing or evicting. The probe is a counting stand-in for the
    /// two map lookups in `descriptor_resource_live`, so the counts
    /// are the evidence for the dedup, not a mock of the check itself
    /// (the real maps are exercised by the root-table tests above).
    #[test]
    fn descriptor_live_check_probes_each_resource_once_per_table_check() {
        use std::cell::Cell;
        let handle = |id: u32| GraphicsHandle {
            id,
            generation: 1,
        };
        let (live, other, dead) = (handle(41), handle(42), handle(43));
        let probes = Cell::new(0u32);
        let mut cache = [None; GraphicsContext::DESCRIPTOR_LIVE_CACHE_SLOTS];
        let mut check = |cache: &mut [Option<GraphicsHandle>], resource: GraphicsHandle| {
            GraphicsContext::descriptor_resource_live_cached(resource, cache, |candidate| {
                probes.set(probes.get() + 1);
                candidate != dead
            })
        };
        // Repeated views of one live resource: one probe, then hits.
        assert!(check(&mut cache, live));
        assert!(check(&mut cache, live));
        assert!(check(&mut cache, live));
        assert_eq!(probes.get(), 1, "repeat slots must reuse the proof");
        // A distinct live resource probes once and is then cached too.
        assert!(check(&mut cache, other));
        assert!(check(&mut cache, other));
        assert_eq!(probes.get(), 2);
        // Dead handles fail and are not cached: every sighting probes.
        assert!(!check(&mut cache, dead));
        assert!(!check(&mut cache, dead));
        assert_eq!(probes.get(), 4);
        // Fill the remaining slots, then an uncached distinct resource
        // probes on every sighting while cached ones still hit.
        for id in 100..100 + (GraphicsContext::DESCRIPTOR_LIVE_CACHE_SLOTS as u32 - 2) {
            assert!(check(&mut cache, handle(id)));
        }
        let probes_when_full = probes.get();
        let overflow = handle(999);
        assert!(check(&mut cache, overflow));
        assert!(check(&mut cache, overflow));
        assert_eq!(probes.get(), probes_when_full + 2);
        assert!(check(&mut cache, live));
        assert_eq!(probes.get(), probes_when_full + 2);
    }

    /// Spanning-view guard (the GDK reference #278/#258): a buffer view whose
    /// span runs past its live resource's capacity fails the table check
    /// on the CPU, while an in-span view and a texture SRV (whose span
    /// this check does not second-guess) still pass. The view is written
    /// directly, bypassing creation-side validation, as a plain-store
    /// adopted descriptor can arrive.
    #[test]
    fn descriptor_table_check_rejects_view_spanning_past_backing() {
        let mut g = GraphicsContext::new();
        let device = g.create_device().unwrap();
        let buffer = g
            .create_committed_resource(
                device,
                ResourceDesc {
                    dimension: ResourceDimension::Buffer,
                    width: 64,
                    height: 1,
                    depth_or_array_size: 1,
                    mip_levels: 1,
                    format_rgba8: false,
                },
                ResourceStates::COMMON,
                None,
            )
            .unwrap();
        let heap = g
            .create_com_descriptor_heap_at(device, 0, 4, true, Some(0x20_000))
            .unwrap();
        let slot0 = g.cpu_descriptor_handle_for_heap_start(heap).unwrap();
        let ranges = [Rts0Range {
            kind: 0,
            count: 1,
            register: 0,
            space: 0,
            flags: 0,
            offset: 0,
        }];
        let write = |g: &mut GraphicsContext, descriptor: Descriptor| {
            g.write_descriptor(
                slot0,
                DescriptorHeapType::CbvSrvUav,
                descriptor,
                Some(device),
            )
            .unwrap();
        };
        // In-span: offset 32 + 8 elements * 4 bytes == capacity 64.
        write(
            &mut g,
            Descriptor::RawBufferSrv {
                resource: buffer,
                _offset: 32,
                _element_count: 8,
            },
        );
        assert!(
            g.check_table_descriptors_live(&g.descriptor_heaps[&heap.id], &ranges, 0)
                .is_ok()
        );
        // Spanning: one element past the end.
        write(
            &mut g,
            Descriptor::RawBufferSrv {
                resource: buffer,
                _offset: 32,
                _element_count: 9,
            },
        );
        assert_eq!(
            g.check_table_descriptors_live(&g.descriptor_heaps[&heap.id], &ranges, 0),
            Err(GraphicsError::ResourceLifetimeViolation)
        );
        // Overflow must not wrap in-bounds.
        write(
            &mut g,
            Descriptor::Cbv {
                resource: buffer,
                offset: u64::MAX - 8,
                size: 256,
            },
        );
        assert_eq!(
            g.check_table_descriptors_live(&g.descriptor_heaps[&heap.id], &ranges, 0),
            Err(GraphicsError::ResourceLifetimeViolation)
        );
        // Texture SRVs carry no buffer span for this guard to judge.
        write(
            &mut g,
            Descriptor::Srv {
                resource: buffer,
                format: TextureFormat::Rgba8Unorm,
                level: 0,
            },
        );
        assert!(
            g.check_table_descriptors_live(&g.descriptor_heaps[&heap.id], &ranges, 0)
                .is_ok()
        );
        // Guest-backed texture: binding proven backing drops the shadow
        // bytes (`data` empty, `shadow_len` kept). A raw view spanning
        // exactly the proven span must pass on `shadow_len` capacity,
        // and one element past it must still fail — capacity must not
        // collapse to 0, nor become unbounded.
        let texture = g
            .create_committed_resource(
                device,
                ResourceDesc {
                    dimension: ResourceDimension::Texture2D,
                    width: 8,
                    height: 2,
                    depth_or_array_size: 1,
                    mip_levels: 1,
                    format_rgba8: false,
                },
                ResourceStates::COMMON,
                None,
            )
            .unwrap();
        g.bind_proven_guest_backing(texture, 0x10_000, 4096).unwrap();
        assert_eq!(g.resources[&texture].data.len(), 0);
        assert_eq!(g.resources[&texture].shadow_len, 64);
        write(
            &mut g,
            Descriptor::RawBufferSrv {
                resource: texture,
                _offset: 32,
                _element_count: 8,
            },
        );
        assert!(
            g.check_table_descriptors_live(&g.descriptor_heaps[&heap.id], &ranges, 0)
                .is_ok(),
            "in-span view over dropped-shadow backing must pass on shadow_len"
        );
        write(
            &mut g,
            Descriptor::RawBufferSrv {
                resource: texture,
                _offset: 32,
                _element_count: 9,
            },
        );
        assert_eq!(
            g.check_table_descriptors_live(&g.descriptor_heaps[&heap.id], &ranges, 0),
            Err(GraphicsError::ResourceLifetimeViolation)
        );
    }

    /// A table range that names a slot past the heap end fails closed with
    /// the heap, slot and heap length in the error instead of silently
    /// skipping the missing slot. In-range slots, including empty ones,
    /// keep their previous pass behaviour.
    #[test]
    fn descriptor_table_check_rejects_named_slot_past_heap_end() {
        let mut g = GraphicsContext::new();
        let device = g.create_device().unwrap();
        let heap = g
            .create_com_descriptor_heap_at(device, 0, 4, true, Some(0x20_000))
            .unwrap();
        let range = |offset: u32, count: u32| Rts0Range {
            kind: 0,
            count,
            register: 0,
            space: 0,
            flags: 0,
            offset,
        };
        // Every slot of the heap is in range, so the check still passes.
        assert!(
            g.check_table_descriptors_live(&g.descriptor_heaps[&heap.id], &[range(0, 4)], 0)
                .is_ok()
        );
        // A range starting inside but ending one past the heap must not
        // silently skip slot 4.
        let err = g
            .check_table_descriptors_live(&g.descriptor_heaps[&heap.id], &[range(3, 2)], 0)
            .unwrap_err();
        assert_eq!(
            err,
            GraphicsError::BackendError(format!(
                "[descriptor-table] heap={} slot=4 is past heap length 4",
                heap.id
            ))
        );
        // A base already past the end is named the same way.
        let err = g
            .check_table_descriptors_live(&g.descriptor_heaps[&heap.id], &[range(0, 1)], 4)
            .unwrap_err();
        assert_eq!(
            err,
            GraphicsError::BackendError(format!(
                "[descriptor-table] heap={} slot=4 is past heap length 4",
                heap.id
            ))
        );
    }

    /// The span-capacity memo keeps alternating resources resident: the
    /// former single-entry memo re-probed on every A,B,A,B alternation,
    /// the 8-entry memo probes once per distinct resource. Once full,
    /// insertion overwrites in round-robin order (the first-filled slot
    /// goes first), and absent resources are never cached.
    #[test]
    fn descriptor_span_capacity_cache_reuses_alternating_resources() {
        use std::cell::Cell;
        let handle = |id: u32| GraphicsHandle {
            id,
            generation: 1,
        };
        let probes = Cell::new(0u32);
        let mut cached = |cache: &mut [Option<(GraphicsHandle, u64)>],
                          next: &mut usize,
                          resource: GraphicsHandle| {
            GraphicsContext::descriptor_span_capacity_cached(cache, next, resource, |candidate| {
                probes.set(probes.get() + 1);
                (candidate.id != 999).then_some(u64::from(candidate.id) * 10)
            })
        };
        let mut cache = [None; GraphicsContext::DESCRIPTOR_SPAN_CACHE_SLOTS];
        let mut next = 0usize;
        for resource in [handle(1), handle(2), handle(1), handle(2), handle(1)] {
            assert_eq!(
                cached(&mut cache, &mut next, resource),
                Some(u64::from(resource.id) * 10)
            );
        }
        assert_eq!(probes.get(), 2, "alternating resources must not re-probe");
        // Absent resources return None and are not cached.
        assert_eq!(cached(&mut cache, &mut next, handle(999)), None);
        assert_eq!(cached(&mut cache, &mut next, handle(999)), None);
        assert_eq!(probes.get(), 4);
        // Fill the remaining slots, then one more distinct resource
        // overwrites the first-filled slot in round-robin order.
        for id in 3..3 + (GraphicsContext::DESCRIPTOR_SPAN_CACHE_SLOTS as u32 - 2) {
            assert!(cached(&mut cache, &mut next, handle(id)).is_some());
        }
        let probes_when_full = probes.get();
        assert!(cached(&mut cache, &mut next, handle(500)).is_some());
        assert_eq!(probes.get(), probes_when_full + 1);
        // handle(1) was first-filled and is evicted; handle(2) survives.
        // Check the survivor first: re-inserting handle(1) overwrites the
        // next round-robin slot (handle(2)), which then re-probes too.
        assert!(cached(&mut cache, &mut next, handle(2)).is_some());
        assert_eq!(probes.get(), probes_when_full + 1);
        assert!(cached(&mut cache, &mut next, handle(1)).is_some());
        assert_eq!(probes.get(), probes_when_full + 2);
    }

    /// `descriptor_view_resource` covers every resource-bearing variant,
    /// and the sparse admission-only variants correctly report none:
    /// they carry a guest address/byte span, no `GraphicsHandle`, so
    /// there is no resource whose liveness the table check could probe
    /// (inventing one would misattribute). Their rejection stays with
    /// the downstream binder that faults them by name.
    #[test]
    fn descriptor_view_resource_sparse_variants_have_no_resource() {
        let resource = GraphicsHandle {
            id: 9,
            generation: 1,
        };
        assert_eq!(
            GraphicsContext::descriptor_view_resource(Descriptor::Srv {
                resource,
                format: TextureFormat::Rgba8Unorm,
                level: 0,
            }),
            Some(resource)
        );
        assert_eq!(
            GraphicsContext::descriptor_view_resource(Descriptor::PhoenixV17MsaaSrv {
                resource,
                format: 28,
            }),
            Some(resource)
        );
        assert_eq!(
            GraphicsContext::descriptor_view_resource(Descriptor::SparseTextureSrv {
                _address: 0x1_0000,
                _bytes: 4096,
                _format: 28,
                _dimension: 0,
                _width: 64,
                _height: 64,
            }),
            None
        );
        assert_eq!(
            GraphicsContext::descriptor_view_resource(Descriptor::SparseTypedTextureSrv {
                _format: 28,
                _dimension: 0,
                _address: 0x1_0000,
                _bytes: 4096,
                _width: 64,
                _height: 64,
                _depth: 1,
            }),
            None
        );
        assert_eq!(
            GraphicsContext::descriptor_view_resource(Descriptor::NullSrv {
                dimension: SrvDimension::Texture2D,
                format: 28,
            }),
            None
        );
    }

    /// The sampled-log gate emits exactly the first occurrence and
    /// every 120th thereafter, counting every occurrence in between.
    #[test]
    fn submit_sync_log_sample_emits_first_and_every_120th() {
        let counter: &'static std::sync::atomic::AtomicU64 =
            Box::leak(Box::new(std::sync::atomic::AtomicU64::new(0)));
        assert_eq!(submit_sync_log_sample(counter), Some(1));
        for expected in 2..120u64 {
            assert_eq!(submit_sync_log_sample(counter), None, "n={expected}");
        }
        assert_eq!(submit_sync_log_sample(counter), Some(120));
        assert_eq!(submit_sync_log_sample(counter), None);
    }

    /// Wrap detection fires only on a decrease: rising or equal indices
    /// are progression, a 215 -> 0 step in a 216-cycle is a wrap.
    #[test]
    fn table_bind_wrap_detected_only_on_decrease() {
        assert!(!table_bind_wrap_detected(0, 0));
        assert!(!table_bind_wrap_detected(10, 11));
        assert!(!table_bind_wrap_detected(10, 10));
        assert!(table_bind_wrap_detected(215, 0));
        assert!(table_bind_wrap_detected(1, 0));

        let mut prev = 0usize;
        let mut wraps = 0usize;
        for i in 0..(216 * 3) {
            let cur = i % 216;
            if table_bind_wrap_detected(prev, cur) {
                wraps += 1;
            }
            prev = cur;
        }
        assert_eq!(wraps, 2);
    }

    /// The display-clear toggle is a process singleton: repeated reads
    /// return the cached value instead of re-locking the environment.
    #[test]
    fn display_clear_flag_is_a_stable_singleton_read() {
        assert_eq!(
            phoenix_v36_4_display_clear_enabled(),
            phoenix_v36_4_display_clear_enabled()
        );
    }
}
