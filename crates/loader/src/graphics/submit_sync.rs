/// Compute dispatches dropped at execution because no compute program
/// exists to run them (see `phoenix_v36_apply_dispatch`). Process-wide,
/// like larp's `DROPPED` counter in `State::dispatch`: the drop is
/// counted here and logged per dispatch, never silent.
static DROPPED_COMPUTE_DISPATCHES: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

/// Sum of the requested group counts of those dropped dispatches,
/// saturating at `u64::MAX`.
static DROPPED_COMPUTE_GROUPS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Dropped dispatches *attributable to the guest `XboxBvhBuilder.dll`
/// builder compute*, counted separately from the generic compute drops
/// above, with the reason recorded in the `[compute-dispatch-dropped]`
/// line (`bvh_builder_origin=...`).
///
/// Precisely why the generic counted-drop arm in
/// `phoenix_v36_apply_dispatch` does **not** increment these today: no
/// dispatch reaching that arm carries builder provenance to attribute.
/// `GraphicsCommand::Dispatch` records only `(pipeline, groups)` and
/// `Rdna2PipelineEntry` has no stage or origin field, so a builder
/// dispatch would be indistinguishable from any other dropped compute
/// dispatch (e.g. a temporal-resolve dispatch) at execution — counting
/// it here would misattribute every generic drop to the BVH builder.
/// Two further facts keep the true value at zero in the current
/// architecture: `XboxBvhBuilder.dll` is host-provided (the CLI runner
/// lists it in `host_provided_module`, so it is never auto-packaged as
/// a guest module), and its host service methods in
/// `bvh_fixture_bridge` record no `Dispatch` command at all (the
/// fixture path builds a CPU `XBVH` blob; the CLXIX opaque-constructor
/// path stores a builder sidecar and its build-family methods reject
/// that object before any dispatch exists) — while the guest
/// `ListDispatch` entry point still faults unrecorded
/// (`[dispatch-unrecorded]` in `register_objects.rs`) instead of
/// calling `cmd_dispatch`. A reading of 0 therefore means "no
/// builder-originated dispatch reached execution", not "builder work
/// ran". The only correct increment site is a future provenance tag
/// recorded with the dispatch at record time (`cmd_dispatch` in
/// `recording.rs`); until that exists these counters stay 0 by
/// construction and the drop log line says so per dispatch.
static DROPPED_BVH_BUILDER_DISPATCHES: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

/// Sum of the requested group counts of those builder-attributable
/// dropped dispatches, saturating at `u64::MAX`.
static DROPPED_BVH_BUILDER_GROUPS: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

/// Per-tag occurrence counters for the formerly ungated per-command
/// `eprintln!` diagnostics in this file. Each site counts every
/// occurrence (the counter is the evidence record) but emits its line
/// only for the first occurrence and every 120th thereafter — the
/// sampling shape the presentation frame-evidence line already uses
/// (`seq == 1 || seq % 120 == 0` in presentation.rs) — so a hot draw
/// loop no longer pays for formatting and writing a line per command.
static DSV_BIND_LOG_COUNT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static V30_WAIT_LOG_COUNT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static V30_WRITE_LOG_COUNT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static MRT_DRAW_DROP_LOG_COUNT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static DRAW_DROP_LOG_COUNT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static RAW_CLEAR_LOG_COUNT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static DESCRIPTOR_SPAN_LOG_COUNT: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);
static EMPTY_LIST_LOG_COUNT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static HELD_SUBMISSION_LOG_COUNT: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

/// Advance `counter` and return `Some(n)` when the caller should emit
/// its sampled log line (first occurrence and every 120th), else `None`.
fn submit_sync_log_sample(counter: &'static std::sync::atomic::AtomicU64) -> Option<u64> {
    let n = counter.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
    (n == 1 || n % 120 == 0).then_some(n)
}

/// Whether the V36.4 display-clear scope is enabled by the launch-time
/// `XENORA_PHOENIX_V36_4_DISPLAY_CLEAR=1` toggle, read once per process.
/// A per-command `var_os` locks the process environment and allocates on
/// every clear — the same hot-path cost the `XENORA_CMD_CENSUS` singleton
/// in `phoenix_v36_apply_command_at` already removes. The toggle is a
/// launch-time diagnostic switch, so caching its first read changes no
/// steady-state behaviour.
fn phoenix_v36_4_display_clear_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| {
        std::env::var_os("XENORA_PHOENIX_V36_4_DISPLAY_CLEAR").is_some_and(|v| v == "1")
    })
}

impl GraphicsContext {
    /// How many recorded compute dispatches execution has counted-dropped
    /// so far in this process (no compute executor exists yet; see
    /// `phoenix_v36_apply_dispatch`).
    #[allow(dead_code)] // reporting/test API; no production caller yet
    pub(crate) fn dropped_compute_dispatch_count() -> u64 {
        DROPPED_COMPUTE_DISPATCHES.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Total requested groups across those counted-dropped dispatches,
    /// saturating at `u64::MAX`.
    #[allow(dead_code)] // reporting/test API; no production caller yet
    pub(crate) fn dropped_compute_group_count() -> u64 {
        DROPPED_COMPUTE_GROUPS.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// How many *builder-attributable* dispatches execution has
    /// counted-dropped separately from the generic compute drops.
    /// Zero by construction until a dispatch can carry builder
    /// provenance at record time (see `DROPPED_BVH_BUILDER_DISPATCHES`):
    /// the generic arm must not increment this, or every dropped
    /// compute dispatch would be misreported as BVH-builder work.
    #[allow(dead_code)] // reporting/test API; no production caller yet
    pub(crate) fn dropped_bvh_builder_dispatch_count() -> u64 {
        DROPPED_BVH_BUILDER_DISPATCHES.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Total requested groups across those builder-attributable
    /// dropped dispatches, saturating at `u64::MAX`.
    #[allow(dead_code)] // reporting/test API; no production caller yet
    pub(crate) fn dropped_bvh_builder_group_count() -> u64 {
        DROPPED_BVH_BUILDER_GROUPS.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Source resource a filled descriptor views, if any. Null, sampler and
    /// address-backed descriptors own no resource handle.
    fn descriptor_view_resource(descriptor: Descriptor) -> Option<GraphicsHandle> {
        match descriptor {
            Descriptor::Srv { resource, .. }
            | Descriptor::Cbv { resource, .. }
            | Descriptor::Uav { resource, .. }
            | Descriptor::RawBufferSrv { resource, .. }
            | Descriptor::RawBufferUav { resource, .. }
            | Descriptor::R16UintBufferSrv { resource, .. }
            | Descriptor::R32UintBufferSrv { resource, .. }
            | Descriptor::R8UintBufferSrv { resource, .. }
            | Descriptor::StructuredBufferSrv { resource, .. }
            | Descriptor::LargeTextureSrv { resource, .. }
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
    /// the Rust reference port) rather than per record. Sound here because the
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
    /// the GDK reference #278/#254 page faults (a view crossing its backing's end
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
                let Some(descriptor) = heap.slots.get(slot) else {
                    continue;
                };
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
    /// - changed: the heap's `revision` and `guest_write_epoch`
    ///   advance (invalidating revision/epoch-keyed caches and syncing
    ///   `bindings.table_revisions`), the mirror record is replaced,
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
    ///
    /// Cost is bounded: per bound heap, the first 16 slots plus the
    /// first 16 slots of every bound table into that heap, deduplicated
    /// and capped at 256 slots per heap per call, one 32-byte guest read
    /// each. The table-base and checked-slot scratch are fixed stack
    /// arrays (64 tables, at most 16 + 64*16 candidates), so this
    /// per-draw path allocates nothing; hoisting that scratch into the
    /// per-list exec state instead would need a proof that bindings
    /// cannot mutate mid-list, which this change deliberately does not
    /// claim. Heaps whose guest range is unmapped (synthetic ranges the
    /// service did not map) are skipped — host slots stay authoritative
    /// there. All-zero records are unwritten slots and are neither
    /// learned nor adopted from.
    fn remirror_bound_descriptor_tables(
        &mut self,
        bindings: &mut TableBindings,
        memory: &GuestMemory,
    ) {
        /// Slots checked at a heap head and at each bound-table base.
        const HEAD_SLOTS: usize = 16;
        /// Hard cap on slots checked per heap per call.
        const MAX_CHECKED_SLOTS: usize = 256;
        /// Mirrored slots retained per heap; beyond this, new slots are
        /// change-checked against nothing (first-observation learn is
        /// skipped) rather than growing the map without bound.
        const MAX_MIRRORED_SLOTS: usize = 4096;

        let bound_heaps: [Option<u32>; 2] = [bindings.srv_heap, bindings.sampler_heap];
        // Bound table bases per heap, decoded once: (parameter, heap_id,
        // base_index). `bindings.tables` is a fixed [Option; 64], so the
        // decoded bases fit a stack array of the same size; entries past
        // `table_base_count` are unused padding.
        let mut table_bases: [(usize, u32, usize); 64] = [(0, 0, 0); 64];
        let mut table_base_count = 0usize;
        for (parameter, base) in bindings.tables.iter().enumerate() {
            let Some(base) = base else { continue };
            if let Some((handle, index)) = self.decode_gpu_descriptor_handle(base.0) {
                table_bases[table_base_count] = (parameter, handle.id, index as usize);
                table_base_count += 1;
            }
        }
        let table_bases = &table_bases[..table_base_count];

        for heap_id in bound_heaps.into_iter().flatten() {
            let Some(heap) = self.descriptor_heaps.get(&heap_id) else {
                continue;
            };
            let heap_len = heap.slots.len();
            let guest_base = heap.effective_cpu_base();
            // Slots to check (deduped below), on the stack: the head
            // range plus at most HEAD_SLOTS per bound table (at most 64
            // tables), so the candidate count is fixed at
            // HEAD_SLOTS * 65 before dedup/cap.
            const MAX_CANDIDATE_SLOTS: usize = HEAD_SLOTS * 65;
            let mut checked: [usize; MAX_CANDIDATE_SLOTS] = [0; MAX_CANDIDATE_SLOTS];
            let mut checked_count = heap_len.min(HEAD_SLOTS);
            for (offset, slot) in checked[..checked_count].iter_mut().enumerate() {
                *slot = offset;
            }
            for &(_, table_heap, base_index) in table_bases {
                if table_heap == heap_id {
                    let end = base_index.saturating_add(HEAD_SLOTS).min(heap_len);
                    for slot in base_index.min(heap_len)..end {
                        checked[checked_count] = slot;
                        checked_count += 1;
                    }
                }
            }
            let checked_slice = &mut checked[..checked_count];
            checked_slice.sort_unstable();
            let mut write = 0usize;
            for read in 0..checked_slice.len() {
                let value = checked_slice[read];
                if write == 0 || value != checked_slice[write - 1] {
                    checked_slice[write] = value;
                    write += 1;
                }
            }
            let checked_slice = &checked_slice[..write.min(MAX_CHECKED_SLOTS)];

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
                        if let Some(heap) = self.descriptor_heaps.get_mut(&heap_id)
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
                    Some(previous) if previous == record => {}
                    Some(previous) => {
                        // Changed by a plain store no device call reported.
                        // Re-resolve by verbatim copy from a mirrored
                        // source slot whose guest bytes still match.
                        let adopted = self.descriptor_copy_source(&record, heap_id, slot, memory);
                        let heap = self
                            .descriptor_heaps
                            .get_mut(&heap_id)
                            .expect("heap checked above still lives");
                        heap.mirror_records.insert(slot, record);
                        // The slot's bytes changed under the old index
                        // entry: forget the previous record, index the new.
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
                        heap.revision = heap.revision.saturating_add(1);
                        heap.guest_write_epoch = heap.guest_write_epoch.saturating_add(1);
                        if let Some(descriptor) = adopted {
                            let _ = heap.slots.set(slot, Some(descriptor));
                        }
                        heap_changed = true;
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
                eprintln!(
                    "[descriptor-remirror] heap={heap_id} guest records changed by plain stores; re-mirrored at draw/dispatch (revision={revision})"
                );
            }
        }
    }

    /// The host descriptor of a mirrored slot whose current guest
    /// record still exactly equals `record`, if any. The changed slot
    /// itself (`exclude_heap`, `exclude_slot`) is the only candidate
    /// excluded — a copy from another slot of the same heap is the
    /// common plain-store shape (a title building its bound table by
    /// copying records within its shader-visible heap), so same-heap
    /// sources are candidates like any other heap's.
    ///
    /// Resolution is one reverse-index hash lookup
    /// (`descriptor_mirror_index`): only slots whose mirrored bytes are
    /// exactly `record` are candidates, instead of scanning every heap's
    /// mirrored slots (up to the 4096-per-heap cap each) and re-reading
    /// guest memory per byte-match. Each candidate is still verified
    /// before adopting — its heap must still mirror `record` at that
    /// slot, and the live guest bytes must still read back equal — so a
    /// stale candidate whose guest record changed by a plain store
    /// since it was learned cannot lend its descriptor. Verification
    /// work is bounded by the number of slots holding these exact bytes
    /// (the duplicate set), never by the total mirror population. The
    /// changed slot cannot be its own source in any case (its new
    /// bytes are indexed only after this lookup), but excluding it
    /// explicitly keeps that invariant local, mirroring the reference
    /// model's per-slot key check at publish time.
    fn descriptor_copy_source(
        &self,
        record: &[u8; 32],
        exclude_heap: u32,
        exclude_slot: usize,
        memory: &GuestMemory,
    ) -> Option<Descriptor> {
        let candidates = self.descriptor_mirror_index.get(record)?;
        for &(heap_id, slot) in candidates {
            if heap_id == exclude_heap && slot == exclude_slot {
                continue;
            }
            let Some(source) = self.descriptor_heaps.get(&heap_id) else {
                continue;
            };
            if source.mirror_records.get(&slot) != Some(record) {
                continue;
            }
            let Some(descriptor) = source.slots.get(slot) else {
                continue;
            };
            let base = source.effective_cpu_base();
            let Some(address) =
                base.checked_add(slot as u64 * u64::from(DESCRIPTOR_HANDLE_INCREMENT))
            else {
                continue;
            };
            let mut current = [0u8; 32];
            if memory.read_bytes(address, &mut current).is_ok() && &current == record {
                return Some(descriptor);
            }
        }
        None
    }

    /// Decode a root-table base in either handle space a guest can hold,
    /// returning the heap id, slot index and the canonical GPU-space handle
    /// draw-time resolution (`resolve_table`) expects.
    ///
    /// Xenora's minted GPU handles carry `GPU_DESCRIPTOR_SPACE` over
    /// `heap_id << 32`, but a console heap created at a guest address
    /// (`create_com_descriptor_heap_at` with `cpu_base`) is addressed by
    /// that guest base plus `slot * increment` — the shape the console
    /// `ListSetRootTable` slot passes through raw, and the shape larp's
    /// heap model uses (`start + index * step`, range-checked against the
    /// heap end). The CPU-space decode already bounds-checks against the
    /// heap's slots, and heap creation refuses ranges that would alias the
    /// synthetic space, so the two forms cannot name different live heaps.
    /// Normalizing here keeps a console-form bind resolvable at the draw
    /// without touching the draw-time decoder.
    fn decode_root_table_base(&self, value: u64) -> Option<(u32, usize, GpuDescriptorHandle)> {
        // Shared-pool GPU handles carry only the shared slot index; resolve
        // them through the live heap ranges first (the stateless decode
        // below cannot map them back to an owning heap).
        if let Some((handle, index)) = self.decode_gpu_descriptor_handle(value) {
            return Some((handle.id, index as usize, GpuDescriptorHandle(value)));
        }
        let (heap_id, index) = match Self::decode_descriptor_handle(value, true) {
            Some(decoded) => decoded,
            None => {
                let (handle, index) = self.decode_cpu_descriptor_handle(value)?;
                // Only explicitly addressed console heaps accept CPU-space
                // bases. A synthetic CPU descriptor is never a GPU table.
                self.descriptor_heaps.get(&handle.id)?.cpu_base?;
                (handle.id, index as usize)
            }
        };
        let offset = u64::try_from(index)
            .ok()?
            .checked_mul(u64::from(DESCRIPTOR_HANDLE_INCREMENT))?;
        if offset > u32::MAX as u64 {
            return None;
        }
        Some((
            heap_id,
            index,
            GpuDescriptorHandle(GPU_DESCRIPTOR_SPACE | u64::from(heap_id) << 32 | offset),
        ))
    }

    /// Whether a recorded command names a resource.
    fn command_references_resource(command: &GraphicsCommand, resource: GraphicsHandle) -> bool {
        match command {
            GraphicsCommand::PhoenixV368DepthTarget { depth } => *depth == Some(resource),
            GraphicsCommand::PhoenixV368Resolve { dst, src } => {
                *dst == resource || *src == resource
            }
            GraphicsCommand::SetProvisionedDxilTarget { target } => *target == resource,
            GraphicsCommand::ResourceBarrier {
                resource: named, ..
            } => *named == resource,
            GraphicsCommand::UavBarrier {
                resource: Some(named),
            } => *named == resource,
            GraphicsCommand::SetRenderTargets {
                color_target,
                additional,
                ..
            } => color_target == &Some(resource) || additional.contains(&Some(resource)),
            GraphicsCommand::ClearRenderTarget { target, .. }
            | GraphicsCommand::PhoenixV18AttachmentClear { target, .. }
            | GraphicsCommand::PhoenixV366ColorClear { target, .. } => *target == resource,
            GraphicsCommand::SetVertexBuffer {
                resource: named, ..
            } => *named == resource,
            GraphicsCommand::SetIndexBuffer {
                resource: named, ..
            } => *named == resource,
            GraphicsCommand::CopyBufferRegion { dst, src, .. } => {
                *dst == resource || *src == resource
            }
            GraphicsCommand::CopyResource { dst, src } => *dst == resource || *src == resource,
            GraphicsCommand::CopyBufferToTextureMip { dst, src, .. } => {
                *dst == resource || *src == resource
            }
            _ => false,
        }
    }

    /// Append every resource a recorded command names.
    fn collect_command_resources(command: &GraphicsCommand, out: &mut Vec<GraphicsHandle>) {
        let mut push = |handle: GraphicsHandle| out.push(handle);
        match command {
            GraphicsCommand::PhoenixV368DepthTarget { depth: Some(h) } => push(*h),
            GraphicsCommand::PhoenixV368Resolve { dst, src } => {
                push(*dst);
                push(*src);
            }
            GraphicsCommand::SetProvisionedDxilTarget { target } => push(*target),
            GraphicsCommand::ResourceBarrier { resource, .. } => push(*resource),
            GraphicsCommand::UavBarrier {
                resource: Some(resource),
            } => push(*resource),
            GraphicsCommand::SetRenderTargets {
                color_target: Some(target),
                additional,
                ..
            } => {
                push(*target);
                out.extend(additional.iter().flatten().copied());
            }
            GraphicsCommand::ClearRenderTarget { target, .. }
            | GraphicsCommand::PhoenixV18AttachmentClear { target, .. }
            | GraphicsCommand::PhoenixV366ColorClear { target, .. } => push(*target),
            GraphicsCommand::SetVertexBuffer { resource, .. } => push(*resource),
            GraphicsCommand::SetIndexBuffer { resource, .. } => push(*resource),
            GraphicsCommand::CopyBufferRegion { dst, src, .. } => {
                push(*dst);
                push(*src);
            }
            GraphicsCommand::CopyResource { dst, src }
            | GraphicsCommand::CopyBufferToTextureMip { dst, src, .. } => {
                push(*dst);
                push(*src);
            }
            _ => {}
        }
    }

    /// Execute command list on command queue using the configured backend.
    pub fn execute_command_list(
        &mut self,
        queue: GraphicsHandle,
        list: GraphicsHandle,
        memory: &GuestMemory,
    ) -> Result<ExecutionOutcome, GraphicsError> {
        let backend_closure = self.backend.clone();
        let backend_id = self.backend_id;
        let renderer_ref: Option<&BackendRenderer<'_>> = match &backend_closure {
            Some(arc) => {
                let r: &BackendRenderer<'_> = arc.as_ref();
                Some(r)
            }
            None => None,
        };
        self.execute_command_list_internal(
            queue,
            list,
            PhoenixV27Memory::ReadOnly(memory),
            renderer_ref,
            backend_id,
        )
    }

    /// Execute command list strictly using native Metal. Fails with `GraphicsError::NativeMetalRequired`
    /// if a native Metal backend is not attached.
    pub fn execute_command_list_native_metal(
        &mut self,
        queue: GraphicsHandle,
        list: GraphicsHandle,
        memory: &GuestMemory,
        metal_renderer: &BackendRenderer<'_>,
    ) -> Result<ExecutionOutcome, GraphicsError> {
        self.execute_command_list_internal(
            queue,
            list,
            PhoenixV27Memory::ReadOnly(memory),
            Some(metal_renderer),
            GraphicsBackendId::MetalNative,
        )
    }

    // PHOENIX XII: batch submission preflight. No GPU or guest-memory mutation.
    fn preflight_command_submission(
        &self,
        queue: GraphicsHandle,
        list: GraphicsHandle,
    ) -> Result<(), GraphicsError> {
        self.preflight_command_submission_with_in_flight(queue, list, None)
    }

    /// Snapshot of every list currently in flight on any queue, taken
    /// once per batch submission. Steady state this is empty (the
    /// synchronous executor retires an entry on success; only a failed
    /// submission stays in flight until its list is reset), so building
    /// it is one pass over the queues instead of one all-queues scan per
    /// list per preflight pass.
    fn in_flight_list_snapshot(&self) -> std::collections::HashSet<GraphicsHandle> {
        let capacity = self
            .queues
            .values()
            .fold(0usize, |total, queue| total.saturating_add(queue.in_flight.len()));
        let mut snapshot = std::collections::HashSet::with_capacity(capacity);
        for queue in self.queues.values() {
            for submission in &queue.in_flight {
                snapshot.insert(submission.list);
            }
        }
        snapshot
    }

    /// `preflight_command_submission` with the in-flight membership test
    /// answered from `in_flight` when a caller supplies a snapshot taken
    /// at the start of the same batch. Every other check (queue/list
    /// lookup, device, list type, recording state, empty-list sample)
    /// still runs against live state on every call, so a snapshot only
    /// replaces the repeated all-queues scan, never a validation. With
    /// `None` the membership test is the original all-queues scan.
    /// A supplied snapshot is sound only for the batch that took it:
    /// `execute_command_lists` rejects duplicates up front and aborts on
    /// the first execution failure, so between the snapshot and a later
    /// list's preflight the only in-flight mutations are earlier lists
    /// of the same batch, which are never the list being checked.
    fn preflight_command_submission_with_in_flight(
        &self,
        queue: GraphicsHandle,
        list: GraphicsHandle,
        in_flight: Option<&std::collections::HashSet<GraphicsHandle>>,
    ) -> Result<(), GraphicsError> {
        let queue = self
            .queues
            .get(&queue)
            .ok_or(GraphicsError::InvalidQueueHandle)?;
        let cmd = self
            .command_lists
            .get(&list)
            .ok_or(GraphicsError::InvalidCommandListHandle)?;
        if queue.device != cmd.device {
            return Err(GraphicsError::Unsupported(
                "command list belongs to another device",
            ));
        }
        if queue.list_type != cmd.list_type || cmd.list_type == CommandListType::Bundle {
            return Err(GraphicsError::Unsupported(
                "command list type incompatible with queue",
            ));
        }
        if cmd.is_recording {
            return Err(GraphicsError::CommandListNotRecording);
        }
        if cmd.commands.is_empty() {
            // A closed list the title opened but recorded nothing into is a
            // no-op submission, not an error (upstream titles submit empty
            // lists routinely). The recording-state check above still
            // rejects lists that are not closed.
            if let Some(n) = submit_sync_log_sample(&EMPTY_LIST_LOG_COUNT) {
                eprintln!(
                    "[PHOENIX-EMPTY-LIST] count={n} list={:#x} closed empty list submitted as no-op",
                    list.to_u64()
                );
            }
        }
        let already_in_flight = match in_flight {
            Some(snapshot) => snapshot.contains(&list),
            None => self
                .queues
                .values()
                .any(|q| q.in_flight.iter().any(|s| s.list == list)),
        };
        if already_in_flight {
            return Err(GraphicsError::SubmissionFailed);
        }
        Ok(())
    }

    /// Synchronous bounded batch. Validate the whole list array before any work.
    /// Backend errors can occur after earlier lists have completed; do not roll
    /// back or replay completed work. Duplicate lists are outside this subset.
    pub fn execute_command_lists(
        &mut self,
        queue: GraphicsHandle,
        lists: &[GraphicsHandle],
        memory: &GuestMemory,
    ) -> Result<(), GraphicsError> {
        if lists.len() > MAX_SUBMISSION_LISTS {
            return Err(GraphicsError::Unsupported(
                "more than 4096 command lists per submission",
            ));
        }
        if !self.queues.contains_key(&queue) {
            return Err(GraphicsError::InvalidQueueHandle);
        }
        // One in-flight snapshot for the whole batch: the preflight pass
        // below and the per-list preflight inside execution then answer
        // membership in O(1) instead of rescanning every queue's
        // in-flight vec for every list, twice (batch pass + execution).
        let in_flight_snapshot = self.in_flight_list_snapshot();
        for (index, &list) in lists.iter().enumerate() {
            self.preflight_command_submission_with_in_flight(
                queue,
                list,
                Some(&in_flight_snapshot),
            )?;
            if lists[..index].contains(&list) {
                return Err(GraphicsError::Unsupported(
                    "duplicate list in synchronous batch",
                ));
            }
        }
        // Resolve the backend once for the batch (previously re-cloned
        // per list via `execute_command_list`, whose ReadOnly-memory
        // wrapper this reproduces) and thread the same snapshot into
        // each list's execution preflight.
        let backend_closure = self.backend.clone();
        let backend_id = self.backend_id;
        let renderer_ref: Option<&BackendRenderer<'_>> = match &backend_closure {
            Some(arc) => {
                let renderer: &BackendRenderer<'_> = arc.as_ref();
                Some(renderer)
            }
            None => None,
        };
        for &list in lists {
            self.execute_command_list_internal_with_in_flight(
                queue,
                list,
                PhoenixV27Memory::ReadOnly(memory),
                renderer_ref,
                backend_id,
                Some(&in_flight_snapshot),
            )?;
        }
        Ok(())
    }

    /// Internal execution state machine.
    ///
    /// PHOENIX_V36_MIXED_QUEUE: every command application moved into
    /// `phoenix_v36_apply_command` with its renderer-local state in a
    /// `PhoenixV36ExecState`, so the cooperative scheduler can suspend a list
    /// on an unmet wait and resume from a persistent cursor with all bound
    /// state intact. The synchronous path runs the same state machine to
    /// completion and converts a suspended wait back into the historical
    /// unsupported-scheduling error.
    fn execute_command_list_internal(
        &mut self,
        queue: GraphicsHandle,
        list: GraphicsHandle,
        memory_access: PhoenixV27Memory<'_>,
        backend_renderer: Option<&BackendRenderer<'_>>,
        backend_id: GraphicsBackendId,
    ) -> Result<ExecutionOutcome, GraphicsError> {
        self.execute_command_list_internal_with_in_flight(
            queue,
            list,
            memory_access,
            backend_renderer,
            backend_id,
            None,
        )
    }

    /// Whether a synchronous submission on `queue` must be held for the
    /// cooperative queues instead of running now: recorded fence waits
    /// that are not yet satisfied, or pending V33/V36 jobs ahead of it on
    /// this queue. A peek error (unknown fence, or a backend mismatch
    /// judged under this context's backend) is not a hold: the
    /// synchronous `apply_queue_waits` path reports it with the caller's
    /// backend exactly as before.
    fn queue_must_hold_for_cooperative(&self, queue: GraphicsHandle) -> bool {
        self.phoenix_v33_pending(queue)
            || self.phoenix_v36_pending(queue)
            || matches!(self.queue_waits_satisfied(queue), Ok(false))
    }

    /// Hold `list` on `queue`'s cooperative V36 tail instead of running
    /// it synchronously. Nothing runs early: the V36 step applies the
    /// queue's recorded fence waits before its front job and stops at
    /// the first unmet wait (FIFO drain), and a pending V33 prefix owns
    /// the queue until its cursor retires, so this list runs only once
    /// every wait ahead of it is satisfied and in submission order.
    /// Enqueueing needs no guest memory (the pump supplies it later),
    /// so a read-only synchronous caller can hold as well as a live
    /// guest caller. Returns the empty outcome: work that the
    /// best-effort pump below does retire during this call publishes
    /// through the usual presentation accounting, not this outcome.
    fn hold_submission_for_cooperative(
        &mut self,
        queue: GraphicsHandle,
        list: GraphicsHandle,
        memory_access: &mut PhoenixV27Memory<'_>,
        backend_id: GraphicsBackendId,
    ) -> Result<ExecutionOutcome, GraphicsError> {
        self.phoenix_v36_enqueue(queue, &[list])?;
        if let Some(n) = submit_sync_log_sample(&HELD_SUBMISSION_LOG_COUNT) {
            eprintln!(
                "[queue-hold] count={n} queue={queue:?} list={list:?} held for cooperative queue (unmet fence wait or pending jobs ahead); not run early"
            );
        }
        if let PhoenixV27Memory::Live(memory) = memory_access {
            let _ = self.phoenix_v36_pump(&mut **memory);
        }
        Ok(ExecutionOutcome {
            backend: backend_id,
            pixels: Vec::new(),
            width: 0,
            height: 0,
            draw_count: 0,
        })
    }

    /// `execute_command_list_internal` with the preflight in-flight test
    /// answered from a batch snapshot (see
    /// `preflight_command_submission_with_in_flight`); `None` keeps the
    /// original all-queues scan for single-list callers.
    #[allow(clippy::too_many_arguments)]
    fn execute_command_list_internal_with_in_flight(
        &mut self,
        queue: GraphicsHandle,
        list: GraphicsHandle,
        mut memory_access: PhoenixV27Memory<'_>,
        backend_renderer: Option<&BackendRenderer<'_>>,
        backend_id: GraphicsBackendId,
        in_flight: Option<&std::collections::HashSet<GraphicsHandle>>,
    ) -> Result<ExecutionOutcome, GraphicsError> {
        let submission_started_ns = monotonic_nanos();
        let textured_backend = self.textured_backend.clone();
        self.preflight_command_submission_with_in_flight(queue, list, in_flight)?;

        // Fence-wait region: a synchronous list's queue waits may name a
        // fence whose signal is queued behind a suspended list on another
        // queue (cross-queue wait). Pump the cooperative queues first, as
        // the service-boundary pumps do, so a producer that can run signals
        // before this queue's waits are applied; larp drains every queue's
        // held work after each submission and signal for the same reason.
        // Best-effort: a producer queue that still cannot run leaves its
        // fence unreached, and a failed producer queue surfaces at its own
        // pump boundaries as before. Read-only memory cannot pump, so the
        // hold check below is the only path there.
        if let PhoenixV27Memory::Live(memory) = &mut memory_access {
            let _ = self.phoenix_v33_pump(&mut **memory);
            let _ = self.phoenix_v36_pump(&mut **memory);
        }
        // Held queue: unsatisfied fence waits or pending V33/V36 jobs
        // ahead of this list on its queue. Holding is not an error: the
        // guest thread may submit the producer later, so this submission
        // joins the cooperative tail (in order, nothing runs early)
        // instead of faulting the whole submission on an unmet wait.
        if self.queue_must_hold_for_cooperative(queue) {
            return self.hold_submission_for_cooperative(
                queue,
                list,
                &mut memory_access,
                backend_id,
            );
        }
        match self.apply_queue_waits(queue, backend_id) {
            Ok(()) => {}
            // A native fence still lagging its CPU timeline (or a signal
            // that lost the race with the peek above) surfaces here as a
            // timeout with the waits still recorded: hold the same way
            // instead of propagating `FenceTimeout` to the caller.
            Err(GraphicsError::FenceTimeout { .. }) => {
                return self.hold_submission_for_cooperative(
                    queue,
                    list,
                    &mut memory_access,
                    backend_id,
                );
            }
            Err(e) => return Err(e),
        }
        let (device, list_type, command_count) = {
            let cmd_list = self.command_lists.get(&list).unwrap();
            (cmd_list.device, cmd_list.list_type, cmd_list.commands.len())
        };
        self.queues
            .get_mut(&queue)
            .unwrap()
            .submitted_lists
            .push(list);
        // One map lookup for the whole scan instead of one per command.
        // Borrowed in place: nothing here needs `&mut self`, so the
        // historical clone only copied each command to walk it.
        let mut in_flight_resources = Vec::with_capacity(command_count.min(32));
        let cmd_list = self.command_lists.get(&list).unwrap();
        for cmd in &cmd_list.commands {
            Self::collect_command_resources(cmd, &mut in_flight_resources);
        }
        in_flight_resources.sort_by_key(|handle| handle.id);
        in_flight_resources.dedup();
        let q = self.queues.get_mut(&queue).unwrap();
        q.in_flight.push(InFlightSubmission {
            list,
            resources: in_flight_resources,
        });
        q.submitted_submissions = q.submitted_submissions.saturating_add(1);

        let live_memory = matches!(&memory_access, PhoenixV27Memory::Live(_));
        let mut ctx = PhoenixV36ExecCtx {
            queue,
            list,
            device,
            list_type,
            memory_access,
            backend_renderer,
            textured_renderer: match &textured_backend {
                Some(arc) => Some(arc.as_ref()),
                None => None,
            },
            backend_id,
            rdna2_backend: self.rdna2_renderer.clone(),
            rdna2_geometry_backend: self.rdna2_geometry_renderer.clone(),
            rdna2_pipelines_snapshot: self.rdna2_pipelines_snapshot_arc(),
        };
        let mut st = PhoenixV36ExecState::new();
        for command_index in 0..command_count {
            // An unmet wait in the synchronous executor has no producer to
            // pump, so it stays the historical hard error. The cooperative
            // V36 queue suspends instead.
            let failure =
                match self.phoenix_v36_apply_command_at(&mut ctx, &mut st, list, command_index) {
                    Ok(true) => None,
                    Ok(false) => Some((
                        GraphicsError::Unsupported(
                            "V30 pending memory wait requires asynchronous queue scheduling",
                        ),
                        true,
                    )),
                    Err(e) => Some((e, false)),
                };
            if let Some((e, unmet_wait)) = failure {
                // Only an unmet wait drops this submission's in-flight entry
                // (preflight made it unique for this list): no work ran for
                // the wait itself, so nothing is poisoned. Real apply errors
                // keep the historical contract — the failed submission stays
                // in flight until list reset and a retry reports
                // SubmissionFailed instead of re-running partial work.
                if unmet_wait {
                    if let Some(q) = self.queues.get_mut(&queue) {
                        if let Some(position) = q
                            .in_flight
                            .iter()
                            .position(|submission| submission.list == list)
                        {
                            q.in_flight.remove(position);
                        }
                    }
                }
                return Err(e);
            }
        }
        self.phoenix_v36_finish_list(
            queue,
            list,
            &mut st,
            backend_id,
            live_memory,
            submission_started_ns,
        )
    }

    /// Apply the command recorded at `command_index` in `list` without
    /// cloning the `GraphicsCommand` for the variants handled here.
    ///
    /// The variants in `CopyPayload` have entirely `Copy` payloads and
    /// arm bodies that, after payload extraction, need no borrow of the
    /// recorded command: statebind assignments to the execution state,
    /// the pipeline-presence check, and the two barrier arms' resource
    /// state checks. The payload is extracted under a shared borrow of
    /// `self.command_lists`, that borrow ends, and the (moved, unchanged)
    /// arm body runs on the owned payload — the same borrow split the
    /// callers' clone bought, without copying the whole command enum.
    /// Every other variant keeps the historical clone-and-apply path in
    /// `phoenix_v36_apply_command`: memory waits/writes, clears, copies
    /// and resolves (their bodies interleave `ctx`, `self` and live
    /// guest-memory access), root-signature/table binds, every draw,
    /// and the `Vec`-carrying variants (`DrawAbiGeometry`,
    /// `SetDescriptorHeaps`, `SetGraphicsRoot32BitConstants`), whose
    /// clone allocates and is left exactly as it was.
    fn phoenix_v36_apply_command_at(
        &mut self,
        ctx: &mut PhoenixV36ExecCtx<'_>,
        st: &mut PhoenixV36ExecState,
        list: GraphicsHandle,
        command_index: usize,
    ) -> Result<bool, GraphicsError> {
        // Cached: a per-command `var_os` locks the process environment and
        // allocates on every command. The census is a launch-time
        // diagnostic toggle, so reading it once per process is equivalent.
        static CMD_CENSUS: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        let cmd_census = *CMD_CENSUS
            .get_or_init(|| std::env::var_os("XENORA_CMD_CENSUS").is_some_and(|v| v == "1"));
        if cmd_census {
            if let Some(cmd0) = self
                .command_lists
                .get(&list)
                .and_then(|l| l.commands.get(command_index))
            {
                eprintln!("[CMD-CENSUS] list={list:?} idx={command_index} cmd={cmd0:?}");
            }
        }
        enum CopyPayload {
            SetProvisionedDxilPipeline {
                id: u32,
            },
            SetRdna2Pipeline {
                pipeline: GraphicsHandle,
            },
            SetProvisionedDxilRoot,
            SetProvisionedDxilTarget {
                target: GraphicsHandle,
            },
            SetProvisionedDxilTopology,
            ResourceBarrier {
                resource: GraphicsHandle,
                before: ResourceStates,
                after: ResourceStates,
            },
            UavBarrier {
                resource: Option<GraphicsHandle>,
            },
            SetRenderTargets {
                additional: [Option<GraphicsHandle>; 7],
                color_target: Option<GraphicsHandle>,
                clear_color: [u8; 4],
            },
            PhoenixV371StencilRef {
                reference: u32,
            },
            PhoenixV372BlendFactor {
                factor: [f32; 4],
            },
            PhoenixV373QuadMask {
                mask: u64,
            },
            PhoenixV374DepthBounds {
                min: f32,
                max: f32,
            },
            PhoenixV368DepthTarget {
                depth: Option<GraphicsHandle>,
            },
            SetViewport {
                width: usize,
                height: usize,
            },
            SetScissorRect {
                left: i32,
                top: i32,
                right: i32,
                bottom: i32,
            },
            SetVertexBuffer {
                resource: GraphicsHandle,
                offset: usize,
                stride: usize,
            },
            SetIndexBuffer {
                resource: GraphicsHandle,
                offset: usize,
                format: IndexFormat,
            },
            ClearIndexBuffer,
            SetGraphicsRootConstantBufferView {
                root_parameter_index: u32,
                buffer_location: u64,
            },
            SetGraphicsRootShaderResourceView {
                root_parameter_index: u32,
                buffer_location: u64,
            },
        }
        // One lookup for the length, the payload extraction and — only on
        // a payload miss — the owned clone the tail path below applies:
        // three hash probes of the same list became one per command. The
        // payload is `Copy` data (and the clone is owned), so the borrow
        // ends before the arm bodies run under `&mut self`.
        let (command_count, payload, cloned_command) = {
            let commands = &self.command_lists.get(&list).unwrap().commands;
            let cmd = &commands[command_index];
            let payload = match cmd {
                GraphicsCommand::SetProvisionedDxilPipeline { id } => {
                    Some(CopyPayload::SetProvisionedDxilPipeline { id: *id })
                }
                GraphicsCommand::SetRdna2Pipeline { pipeline } => {
                    Some(CopyPayload::SetRdna2Pipeline {
                        pipeline: *pipeline,
                    })
                }
                GraphicsCommand::SetProvisionedDxilRoot => {
                    Some(CopyPayload::SetProvisionedDxilRoot)
                }
                GraphicsCommand::SetProvisionedDxilTarget { target } => {
                    Some(CopyPayload::SetProvisionedDxilTarget { target: *target })
                }
                GraphicsCommand::SetProvisionedDxilTopology => {
                    Some(CopyPayload::SetProvisionedDxilTopology)
                }
                GraphicsCommand::ResourceBarrier {
                    resource,
                    before,
                    after,
                } => Some(CopyPayload::ResourceBarrier {
                    resource: *resource,
                    before: *before,
                    after: *after,
                }),
                GraphicsCommand::UavBarrier { resource } => Some(CopyPayload::UavBarrier {
                    resource: *resource,
                }),
                GraphicsCommand::SetRenderTargets {
                    additional,
                    color_target,
                    clear_color,
                } => Some(CopyPayload::SetRenderTargets {
                    additional: *additional,
                    color_target: *color_target,
                    clear_color: *clear_color,
                }),
                GraphicsCommand::PhoenixV371StencilRef { reference } => {
                    Some(CopyPayload::PhoenixV371StencilRef {
                        reference: *reference,
                    })
                }
                GraphicsCommand::PhoenixV372BlendFactor { factor } => {
                    Some(CopyPayload::PhoenixV372BlendFactor { factor: *factor })
                }
                GraphicsCommand::PhoenixV373QuadMask { mask } => {
                    Some(CopyPayload::PhoenixV373QuadMask { mask: *mask })
                }
                GraphicsCommand::PhoenixV374DepthBounds { min, max } => {
                    Some(CopyPayload::PhoenixV374DepthBounds {
                        min: *min,
                        max: *max,
                    })
                }
                GraphicsCommand::PhoenixV368DepthTarget { depth } => {
                    Some(CopyPayload::PhoenixV368DepthTarget { depth: *depth })
                }
                GraphicsCommand::SetViewport { width, height } => Some(CopyPayload::SetViewport {
                    width: *width,
                    height: *height,
                }),
                GraphicsCommand::SetScissorRect {
                    left,
                    top,
                    right,
                    bottom,
                } => Some(CopyPayload::SetScissorRect {
                    left: *left,
                    top: *top,
                    right: *right,
                    bottom: *bottom,
                }),
                GraphicsCommand::SetVertexBuffer {
                    resource,
                    offset,
                    stride,
                } => Some(CopyPayload::SetVertexBuffer {
                    resource: *resource,
                    offset: *offset,
                    stride: *stride,
                }),
                GraphicsCommand::SetIndexBuffer {
                    resource,
                    offset,
                    format,
                } => Some(CopyPayload::SetIndexBuffer {
                    resource: *resource,
                    offset: *offset,
                    format: *format,
                }),
                GraphicsCommand::ClearIndexBuffer => Some(CopyPayload::ClearIndexBuffer),
                GraphicsCommand::SetGraphicsRootConstantBufferView {
                    root_parameter_index,
                    buffer_location,
                } => Some(CopyPayload::SetGraphicsRootConstantBufferView {
                    root_parameter_index: *root_parameter_index,
                    buffer_location: *buffer_location,
                }),
                GraphicsCommand::SetGraphicsRootShaderResourceView {
                    root_parameter_index,
                    buffer_location,
                } => Some(CopyPayload::SetGraphicsRootShaderResourceView {
                    root_parameter_index: *root_parameter_index,
                    buffer_location: *buffer_location,
                }),
                _ => None,
            };
            let cloned_command = payload.is_none().then(|| cmd.clone());
            (commands.len(), payload, cloned_command)
        };
        if let Some(payload) = payload {
            match payload {
                CopyPayload::SetProvisionedDxilPipeline { id } => {
                    st.dxil_id = Some(id);
                }
                CopyPayload::SetRdna2Pipeline { pipeline } => {
                    if !self.rdna2_pipelines.contains_key(&pipeline) {
                        return Err(GraphicsError::InvalidDescriptor);
                    }
                    st.active_rdna2_pipeline = Some(pipeline);
                }
                CopyPayload::SetProvisionedDxilRoot => {
                    st.dxil_root = true;
                }
                CopyPayload::SetProvisionedDxilTarget { target } => {
                    st.dxil_target = Some(target);
                    st.additional = [None; 7];
                    st.target_handle = Some(target);
                    st.pending_clear = false;
                }
                CopyPayload::SetProvisionedDxilTopology => {
                    st.dxil_triangle = true;
                }
                CopyPayload::ResourceBarrier {
                    resource,
                    before,
                    after,
                } => {
                    if let Some(r) = self.phoenix_v16_msaa.get_mut(&resource) {
                        if r.state != before {
                            return Err(GraphicsError::ResourceLifetimeViolation);
                        }
                        r.state = after;
                        st.phoenix_v18_attachment_work = true;
                        // Timestamp deferral: an MSAA barrier can be a
                        // list's last command; flush before this exit too.
                        if command_index + 1 == command_count {
                            self.phoenix_v36_flush_pending_timestamps(ctx, list)?;
                        }
                        return Ok(true);
                    }
                    let res = self
                        .resources
                        .get_mut(&resource)
                        .ok_or(GraphicsError::InvalidResourceHandle)?;
                    if res.state != before && before != ResourceStates::COMMON {
                        return Err(GraphicsError::ResourceLifetimeViolation);
                    }
                    res.state = after;
                }
                CopyPayload::UavBarrier { resource } => {
                    if let Some(handle) = resource {
                        self.resources
                            .get(&handle)
                            .ok_or(GraphicsError::InvalidResourceHandle)?;
                    }
                }
                CopyPayload::SetRenderTargets {
                    additional,
                    color_target,
                    clear_color,
                } => {
                    st.additional = additional;
                    st.target_handle = color_target;
                    st.depth_target = None;
                    st.clear_color = clear_color;
                    st.pending_clear = true;
                }
                CopyPayload::PhoenixV371StencilRef { reference } => {
                    st.stencil_reference = reference;
                }
                CopyPayload::PhoenixV372BlendFactor { factor } => {
                    st.blend_factor = factor;
                }
                CopyPayload::PhoenixV373QuadMask { mask } => {
                    st.quad_mask = mask;
                }
                CopyPayload::PhoenixV374DepthBounds { min, max } => {
                    st.depth_bounds = (min, max);
                }
                CopyPayload::PhoenixV368DepthTarget { depth } => {
                    st.depth_target = depth;
                    st.pending_clear = false;
                    if let Some(n) = submit_sync_log_sample(&DSV_BIND_LOG_COUNT) {
                        eprintln!("[PHOENIX-V36.8-DSV-BIND] count={n} {depth:?}");
                    }
                }
                CopyPayload::SetViewport { width, height } => {
                    st.viewport = (width, height);
                }
                CopyPayload::SetScissorRect {
                    left,
                    top,
                    right,
                    bottom,
                } => {
                    st.scissor = Some((left, top, right, bottom));
                }
                CopyPayload::SetVertexBuffer {
                    resource,
                    offset,
                    stride,
                } => {
                    st.vertex_resource = Some(resource);
                    st.vertex_offset = offset;
                    st.vertex_stride = stride;
                }
                CopyPayload::SetIndexBuffer {
                    resource,
                    offset,
                    format,
                } => st.index_buffer = Some((resource, offset, format)),
                CopyPayload::ClearIndexBuffer => st.index_buffer = None,
                CopyPayload::SetGraphicsRootConstantBufferView {
                    root_parameter_index,
                    buffer_location,
                } => {
                    let (_, layout) = st
                        .bindings
                        .root_signature
                        .as_ref()
                        .ok_or(GraphicsError::InvalidDescriptor)?;
                    let parameter = layout
                        .model
                        .parameters
                        .get(root_parameter_index as usize)
                        .ok_or(GraphicsError::InvalidDescriptor)?;
                    let Binding::Descriptor { kind: 2, .. } = parameter.binding else {
                        return Err(GraphicsError::InvalidDescriptor);
                    };
                    st.bindings
                        .root_cbvs
                        .insert(root_parameter_index as usize, buffer_location);
                }
                CopyPayload::SetGraphicsRootShaderResourceView {
                    root_parameter_index,
                    buffer_location,
                } => {
                    let (_, layout) = st
                        .bindings
                        .root_signature
                        .as_ref()
                        .ok_or(GraphicsError::InvalidDescriptor)?;
                    let parameter = layout
                        .model
                        .parameters
                        .get(root_parameter_index as usize)
                        .ok_or(GraphicsError::InvalidDescriptor)?;
                    let Binding::Descriptor { kind: 3, .. } = parameter.binding else {
                        return Err(GraphicsError::InvalidDescriptor);
                    };
                    st.bindings
                        .root_srvs
                        .insert(root_parameter_index as usize, buffer_location);
                }
            }
            // Timestamp deferral: a state-bind can be the last command
            // after a deferred timestamp; flush on completion here.
            if command_index + 1 == command_count {
                self.phoenix_v36_flush_pending_timestamps(ctx, list)?;
            }
            return Ok(true);
        }
        let cmd = cloned_command.expect("payload miss clones under the single lookup above");
        let applied = self.phoenix_v36_apply_command(ctx, st, &cmd, command_index)?;
        // Timestamp deferral: only a fully applied last command completes
        // the flight; an unmet wait (`applied == false`) never flushes.
        if applied && command_index + 1 == command_count {
            self.phoenix_v36_flush_pending_timestamps(ctx, list)?;
        }
        Ok(applied)
    }

    /// Store every `PhoenixV33bTimestamp` recorded in `list`, in recorded
    /// order, sampling the 100 MHz virtual clock at store time.
    ///
    /// Called exactly when the list's last command has applied, which is
    /// immediately before both callers retire the submission
    /// (`phoenix_v36_finish_list`: counters, presentation, in-flight
    /// removal) with no guest-visible point in between. The pending set
    /// is derived from the recording itself: the cooperative cursor
    /// advances monotonically and never replays a completed command, so
    /// by the last command every timestamp has applied exactly once and
    /// none is stored twice. A list that suspends or fails before its
    /// last command stores nothing. This mirrors larp's `defer_write` /
    /// `Late::Write` landing only after the flight has run.
    fn phoenix_v36_flush_pending_timestamps(
        &mut self,
        ctx: &mut PhoenixV36ExecCtx<'_>,
        list: GraphicsHandle,
    ) -> Result<(), GraphicsError> {
        let Some(recorded) = self.command_lists.get(&list) else {
            return Ok(());
        };
        // Store in place rather than staging every address in a fresh
        // Vec: `recorded` borrows `command_lists` while the store mutates
        // the disjoint `resources` field. The pre-scan keeps the
        // live-memory demand (and its error) conditional on a timestamp
        // actually being recorded, exactly as the staging version did.
        if !recorded
            .commands
            .iter()
            .any(|command| matches!(command, GraphicsCommand::PhoenixV33bTimestamp { .. }))
        {
            return Ok(());
        }
        let PhoenixV27Memory::Live(m) = &mut ctx.memory_access else {
            return Err(GraphicsError::Unsupported(
                "V33B timestamp requires live memory",
            ));
        };
        for command in &recorded.commands {
            if let GraphicsCommand::PhoenixV33bTimestamp { address, width } = command {
                Self::phoenix_v33_store(
                    &mut self.resources,
                    m,
                    *address,
                    *width,
                    Self::guest_timestamp(*width),
                )?;
            }
        }
        Ok(())
    }

    /// Execution arm for a recorded `GraphicsCommand::Dispatch`.
    ///
    /// There is still no compute executor to run: a compute PSO created
    /// through the service layer is deferred there (a pipeline object
    /// wrapping a null graphics handle, its shader bytes never compiled
    /// into an `Rdna2PipelineEntry`), `Rdna2PipelineEntry.compiled` is a
    /// graphics VS/PS program with no stage field, and the Wave64 kernel
    /// (`crates/shader/src/phoenix_v36_wave.rs`) takes an explicit
    /// register/position/vertex ABI (at most 65,536 invocations, no
    /// UAV/SRV roots, no `SV_GroupID`) — none of that is a guest compute
    /// program. So instead of the wildcard arm's misleading
    /// "state-bind command reached clone apply path" error, a dispatch
    /// here is an explicit *counted drop*: the process counters above
    /// are incremented, one `[compute-dispatch-dropped]` line is logged
    /// with the pipeline, the verbatim group counts and the
    /// `split_compute_dispatch` parts a future executor would run, and
    /// execution continues with the rest of the list (later commands,
    /// timestamps and fence work are not poisoned by an un-runnable
    /// dispatch). This mirrors larp's `State::dispatch`, which counts
    /// and logs every drop (`DROPPED`, `0x… dispatch: dropped, …`)
    /// instead of running the work.
    ///
    /// The pipeline must still exist and belong to the executing device:
    /// unknown or foreign pipelines fail closed exactly as a state-bind
    /// would, and are not counted as drops. A dispatch requesting zero
    /// groups in any dimension asks for no work, so it is a true no-op
    /// and is not counted either.
    ///
    /// Builder attribution: this arm cannot tell a guest
    /// `XboxBvhBuilder.dll` builder dispatch from any other dropped
    /// compute dispatch (no provenance is recorded with
    /// `GraphicsCommand::Dispatch`), so it does not increment the
    /// separate `dropped_bvh_builder_*` counters; the log line carries
    /// `bvh_builder_origin=unattributable-at-this-layer` with the
    /// builder counter's current value instead of guessing. See
    /// `DROPPED_BVH_BUILDER_DISPATCHES` for the full audit.
    ///
    /// Contract for the future executor (Apple SDK, `MTLComputeCommandEncoder.h`
    /// / `MTLComputePipeline.h`; recorded here because this arm is where a
    /// dispatch first meets execution, the Metal-side changes themselves
    /// live in `crates/metal`): encode with `dispatchThreads` so grids
    /// that are not multiples of the threadgroup size still run their
    /// tail groups (`dispatchThreadgroups` would need exact multiples
    /// plus bounds guards); choose threadgroup widths that are multiples
    /// of `threadExecutionWidth`, except the exact-64 Wave64 kernels;
    /// assert `staticThreadgroupMemoryLength <= maxThreadgroupMemoryLength`
    /// when a pipeline is prepared (Wave64 kernels allocate roughly
    /// 10–20 KB of static threadgroup memory, `lds_stamp` dominating);
    /// do not encode `memoryBarrierWithScope` between dispatches on a
    /// serial encoder (a documented no-op there — barriers belong to the
    /// concurrent-dispatch/`MTLDispatchTypeConcurrent` design, and only
    /// for aliasing slots); batch dispatches into as few command buffers
    /// as possible instead of waiting per dispatch; and set
    /// `MTLComputePipelineDescriptor.maxTotalThreadsPerThreadgroup = 64`
    /// for Wave64 pipelines.
    fn phoenix_v36_apply_dispatch(
        ctx: &PhoenixV36ExecCtx<'_>,
        pipeline: GraphicsHandle,
        group_counts: [u32; 3],
    ) -> Result<(), GraphicsError> {
        let entry = ctx
            .rdna2_pipelines_snapshot
            .get(&pipeline)
            .ok_or(GraphicsError::InvalidDescriptor)?;
        if entry.device != ctx.device {
            return Err(GraphicsError::Unsupported(
                "pipeline belongs to another device",
            ));
        }
        let requested_groups = group_counts
            .iter()
            .map(|&n| u128::from(n))
            .product::<u128>();
        if requested_groups == 0 {
            return Ok(());
        }
        let parts = split_compute_dispatch(group_counts[0], group_counts[1], group_counts[2]);
        let runnable_parts = parts
            .iter()
            .filter(|part| part.groups.iter().all(|&n| n != 0))
            .count();
        let reason = if entry.compiled.is_none() {
            "no-compiled-program"
        } else {
            "pipeline-has-no-compute-program"
        };
        let total_dropped =
            DROPPED_COMPUTE_DISPATCHES.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
        let groups_added = u64::try_from(requested_groups).unwrap_or(u64::MAX);
        let _ = DROPPED_COMPUTE_GROUPS.try_update(
            std::sync::atomic::Ordering::Relaxed,
            std::sync::atomic::Ordering::Relaxed,
            |current| Some(current.saturating_add(groups_added)),
        );
        // Sampled like the other submit_sync diagnostics: the atomic
        // counters above remain the per-dispatch evidence record, and
        // the line prints on the first drop and every 120th thereafter
        // (carrying the running totals) instead of once per dispatch.
        if total_dropped == 1 || total_dropped % 120 == 0 {
            eprintln!(
                "[compute-dispatch-dropped] list={:?} pipeline={pipeline:?} groups={group_counts:?} requested_groups={requested_groups} split_parts={runnable_parts} parts={parts:?} total_dropped={total_dropped} total_groups_dropped={} reason={reason} bvh_builder_dropped={} bvh_builder_origin=unattributable-at-this-layer; no compute executor exists yet, work not run",
                ctx.list,
                DROPPED_COMPUTE_GROUPS.load(std::sync::atomic::Ordering::Relaxed),
                // Separate builder counter (see DROPPED_BVH_BUILDER_DISPATCHES):
                // deliberately not incremented by this generic arm.
                DROPPED_BVH_BUILDER_DISPATCHES.load(std::sync::atomic::Ordering::Relaxed),
            );
        }
        Ok(())
    }

    /// Apply one recorded command to the executing list state.
    ///
    /// Returns `Ok(false)` only for an unmet `WaitValue`: the caller either
    /// suspends (cooperative V36 queue) or fails (synchronous executor). Any
    /// `Ok(true)` command is fully applied; a resumed cursor never re-runs it.
    /// The `Copy`-payload state-bind and barrier variants handled by
    /// `phoenix_v36_apply_command_at` never reach this clone path.
    fn phoenix_v36_apply_command(
        &mut self,
        ctx: &mut PhoenixV36ExecCtx<'_>,
        st: &mut PhoenixV36ExecState,
        cmd: &GraphicsCommand,
        command_index: usize,
    ) -> Result<bool, GraphicsError> {
        let queue = ctx.queue;
        let list = ctx.list;
        let backend_id = ctx.backend_id;
        let memory = ctx.memory_access.read();
        // Draw/dispatch bind resolution re-reads bound heap guest
        // records first: plain guest stores between binds are invisible
        // to the host slot mirror (and to its revision), so without this
        // the draw resolves the descriptor the slot held at bind time.
        if matches!(
            cmd,
            GraphicsCommand::DrawInstanced { .. }
                | GraphicsCommand::DrawIndexedInstanced { .. }
                | GraphicsCommand::Dispatch { .. }
                | GraphicsCommand::DrawAbiGeometry { .. }
        ) {
            self.remirror_bound_descriptor_tables(&mut st.bindings, memory);
        }
        match cmd {
            GraphicsCommand::PhoenixV30WaitValue {
                address,
                width,
                comparison,
                value,
                mask,
            } => {
                let satisfied = Self::guest_wait_met(memory, *address, *width, *comparison, *value, *mask)?;
                if let Some(n) = submit_sync_log_sample(&V30_WAIT_LOG_COUNT) {
                    eprintln!(
                        "[PHOENIX-V30-WAIT] count={n} address={address:#x} width={width} op={comparison} reference={value:#x} mask={mask:#x} satisfied={satisfied}"
                    );
                }
                // The current queue is synchronous. Never skip an unmet wait or
                // spin while the guest thread cannot publish its next store.
                // The cooperative V36 queue suspends the list instead.
                if !satisfied {
                    return Ok(false);
                }
            }
            GraphicsCommand::PhoenixV33bTimestamp { address, width } => {
                // Bottom-of-pipe timestamp: never stored at its place. The
                // store is deferred to flight completion
                // (`phoenix_v36_flush_pending_timestamps`, run when the
                // list's last command applies, immediately before
                // `phoenix_v36_finish_list` retires the submission), so a
                // list suspended after this command cannot publish it
                // early to a title CPU polling it without a fence. Only
                // the live-memory and alignment admission stays here;
                // the store arithmetic is rechecked at the flush.
                let PhoenixV27Memory::Live(_) = &ctx.memory_access else {
                    return Err(GraphicsError::Unsupported(
                        "V33B timestamp requires live memory",
                    ));
                };
                if !matches!(*width, 4 | 8) || *address == 0 || !address.is_multiple_of(u64::from(*width)) {
                    return Err(GraphicsError::InvalidDescriptor);
                }
            }
            GraphicsCommand::PhoenixV30WriteValue {
                address,
                width,
                value,
            } => {
                let PhoenixV27Memory::Live(m) = &mut ctx.memory_access else {
                    return Err(GraphicsError::Unsupported(
                        "V30 immediate write requires live guest memory",
                    ));
                };
                Self::phoenix_v33_store(&mut self.resources, m, *address, *width, *value)?;
                if let Some(n) = submit_sync_log_sample(&V30_WRITE_LOG_COUNT) {
                    eprintln!(
                        "[PHOENIX-V30-WRITE] count={n} address={address:#x} width={width} value={value:#x}"
                    );
                }
            }
            GraphicsCommand::Dispatch {
                pipeline,
                group_count_x,
                group_count_y,
                group_count_z,
            } => {
                Self::phoenix_v36_apply_dispatch(
                    ctx,
                    *pipeline,
                    [*group_count_x, *group_count_y, *group_count_z],
                )?;
            }
            GraphicsCommand::DrawProvisionedDxilTriangle => {
                if !st.dxil_root
                    || !st.dxil_triangle
                    || backend_id != GraphicsBackendId::MetalNative
                    || ctx.list_type != CommandListType::Direct
                    || self.queues[&queue].device != ctx.device
                    || self.queues[&queue].list_type != CommandListType::Direct
                {
                    return Err(GraphicsError::Unsupported("DXIL triangle state or backend"));
                }
                let id = st
                    .dxil_id
                    .ok_or(GraphicsError::Unsupported("no DXIL pipeline"))?;
                let h = st.dxil_target.ok_or(GraphicsError::InvalidResourceHandle)?;
                let provider = self
                    .provisioned_dxil
                    .as_ref()
                    .ok_or(GraphicsError::NativeMetalRequired)?;
                if id as usize >= provider.pairs.len() {
                    return Err(GraphicsError::Unsupported("unprovisioned DXIL pipeline"));
                }
                let renderer = Arc::clone(&provider.render);
                let r = self
                    .resources
                    .get_mut(&h)
                    .ok_or(GraphicsError::InvalidResourceHandle)?;
                let (w, hh) = st.viewport;
                if r.device != ctx.device
                    || r.state != ResourceStates::RENDER_TARGET
                    || r.texture_format != Some(TextureFormat::Rgba8Unorm)
                    || w != r.desc.width as usize
                    || hh != r.desc.height as usize
                    || w == 0
                    || hh == 0
                    || w > 256
                    || hh > 256
                    || r.data.len() != w * hh * 4
                    || st.scissor.is_some_and(|v| v != (0, 0, w as i32, hh as i32))
                {
                    return Err(GraphicsError::Unsupported(
                        "DXIL triangle target or scissor",
                    ));
                }
                let pixels = renderer(id, st.viewport, &r.data)?;
                if pixels.len() != r.data.len() {
                    return Err(GraphicsError::BackendError(
                        "DXIL renderer returned wrong pixel length".into(),
                    ));
                }
                r.data.copy_from_slice(&pixels);
                st.rendered_output = Some((st.viewport, pixels));
                st.pending_clear = false;
                st.draw_count += 1;
            }
            GraphicsCommand::PhoenixV366ColorClear { target, color } => {
                let r = self
                    .resources
                    .get(target)
                    .ok_or(GraphicsError::InvalidResourceHandle)?;
                if r.device != ctx.device
                    || r.state != ResourceStates::RENDER_TARGET
                    || r.guest_backing_addr.is_some()
                    || r.desc.mip_levels != 1
                    || r.desc.depth_or_array_size != 1
                    || self.swizzle_modes.contains_key(target)
                {
                    return Err(GraphicsError::ResourceLifetimeViolation);
                }
                let callback = self
                    .phoenix_v36_6_color_clear
                    .as_ref()
                    .ok_or(GraphicsError::NativeMetalRequired)?;
                let raw = callback(
                    r.dxgi_format,
                    [r.desc.width as usize, r.desc.height as usize],
                    *color,
                )?;
                if raw.len() != r.data.len() {
                    return Err(GraphicsError::InvalidDescriptor);
                }
                let fmt = r.dxgi_format;
                self.resources
                    .get_mut(target)
                    .unwrap()
                    .data
                    .copy_from_slice(&raw);
                if st.target_handle == Some(*target) {
                    st.pending_clear = false;
                    st.rendered_output = None;
                }
                st.phoenix_v18_attachment_work = true;
                if let Some(n) = submit_sync_log_sample(&RAW_CLEAR_LOG_COUNT) {
                    eprintln!(
                        "[PHOENIX-V36.6-RAW-CLEAR] count={n} target={target:?} format={fmt} bytes={}",
                        raw.len()
                    );
                }
            }
            GraphicsCommand::PhoenixV368Resolve { dst, src } => {
                self.phoenix_v368_execute_resolve(*dst, *src, ctx.device, memory)?;
                st.phoenix_v18_attachment_work = true;
                if st.target_handle == Some(*dst) {
                    st.rendered_output = None;
                    st.pending_clear = false;
                }
            }
            GraphicsCommand::PhoenixV18AttachmentClear { target, clear } => {
                self.phoenix_v18_execute_clear(*target, *clear, memory)?;
                st.phoenix_v18_attachment_work = true;
            }
            GraphicsCommand::ClearRenderTarget { target, color } => {
                let scope = ctx.list_type == CommandListType::Direct
                    && phoenix_v36_4_display_clear_enabled()
                    && self.command_lists.get(&list).is_some_and(|l| {
                        phoenix_v36_4_clear_scope(&l.commands, command_index, *target)
                    });
                let resource = self
                    .resources
                    .get_mut(target)
                    .ok_or(GraphicsError::InvalidResourceHandle)?;
                phoenix_v36_4_clear_pixels(resource, *color, scope, &mut ctx.memory_access)?;
                // ClearRenderTargetView names its target independently of OM.
                // Publish only after the whole list has completed successfully.
                if !self.swapchains.is_empty() {
                    st.explicit_clears.insert(*target);
                }
                // A clear of the bound target replaces the frame the
                // execution reports, and it counts as the clear of that
                // bind, so the bind does not clear the target again.
                if st.target_handle == Some(*target) {
                    st.pending_clear = false;
                    let width = resource.desc.width as usize;
                    let mut frame = st.clear_color.repeat(st.viewport.0 * st.viewport.1);
                    Self::copy_rgba_rows(&resource.data, width, &mut frame, st.viewport.0);
                    st.rendered_output = Some((st.viewport, frame));
                }
            }
            GraphicsCommand::CopyBufferRegion {
                dst,
                dst_offset,
                src,
                src_offset,
                num_bytes,
            } => {
                // The handles are re-checked here: a resource may have
                // been destroyed after the list was recorded.
                let bytes =
                    usize::try_from(*num_bytes).map_err(|_| GraphicsError::CopyOutOfRange)?;
                let src_offset =
                    usize::try_from(*src_offset).map_err(|_| GraphicsError::CopyOutOfRange)?;
                // Live guest-backed copies must observe preceding barriers.
                let destination = self
                    .resources
                    .get(dst)
                    .ok_or(GraphicsError::InvalidResourceHandle)?;
                if matches!(&ctx.memory_access, PhoenixV27Memory::Live(_)) {
                    let source = self
                        .resources
                        .get(src)
                        .ok_or(GraphicsError::InvalidResourceHandle)?;
                    let read_states = phoenix_v27_copy_source_read_states();
                    if destination.state != ResourceStates::COPY_DEST
                        || source.state.0 & ResourceStates::COPY_SOURCE.0 == 0
                        || source.state.0 & !read_states != 0
                    {
                        return Err(GraphicsError::ResourceLifetimeViolation);
                    }
                }
                let mut buf = vec![0u8; bytes];
                {
                    let src_resource = self
                        .resources
                        .get(src)
                        .ok_or(GraphicsError::InvalidResourceHandle)?;
                    Self::read_resource(src_resource, memory, src_offset, &mut buf)?;
                }
                let dst_resource = self
                    .resources
                    .get_mut(dst)
                    .ok_or(GraphicsError::InvalidResourceHandle)?;
                let dst_offset =
                    usize::try_from(*dst_offset).map_err(|_| GraphicsError::CopyOutOfRange)?;
                let end = dst_offset
                    .checked_add(bytes)
                    .filter(|&end| end <= dst_resource.data.len())
                    .ok_or(GraphicsError::CopyOutOfRange)?;
                ctx.memory_access
                    .write_buffer(dst_resource, dst_offset, &buf)?;
                dst_resource.data[dst_offset..end].copy_from_slice(&buf);
            }
            GraphicsCommand::CopyResource { dst, src } => {
                // The handles are re-checked here: a resource may have
                // been destroyed after the list was recorded.
                let dst_resource = self
                    .resources
                    .get(dst)
                    .ok_or(GraphicsError::InvalidResourceHandle)?;
                let src_resource = self
                    .resources
                    .get(src)
                    .ok_or(GraphicsError::InvalidResourceHandle)?;
                let read_states = phoenix_v27_copy_source_read_states();
                if dst_resource.state != ResourceStates::COPY_DEST
                    || src_resource.state.0 & ResourceStates::COPY_SOURCE.0 == 0
                    || src_resource.state.0 & !read_states != 0
                {
                    return Err(GraphicsError::ResourceLifetimeViolation);
                }
                let mut buf = vec![0u8; dst_resource.data.len()];
                Self::read_resource(src_resource, memory, 0, &mut buf)?;
                let dst_resource = self
                    .resources
                    .get_mut(dst)
                    .ok_or(GraphicsError::InvalidResourceHandle)?;
                ctx.memory_access.write_buffer(dst_resource, 0, &buf)?;
                dst_resource.data.copy_from_slice(&buf);
                // Copy-only operations are never genuine rendered frames.
                dst_resource.draw_count_since_present = 0;
                // A copy into the bound target replaces the target's
                // contents, so the reported frame shows the copied
                // texels and a later draw composes over them.
                if st.target_handle == Some(*dst)
                    && dst_resource.texture_format == Some(TextureFormat::Rgba8Unorm)
                {
                    st.pending_clear = false;
                    let width = dst_resource.desc.width as usize;
                    let mut frame = st.clear_color.repeat(st.viewport.0 * st.viewport.1);
                    Self::copy_rgba_rows(&dst_resource.data, width, &mut frame, st.viewport.0);
                    st.rendered_output = Some((st.viewport, frame));
                }
            }
            GraphicsCommand::CopyBufferToTextureMip {
                dst,
                dst_mip,
                src,
                src_offset,
                row_pitch,
            } => {
                let dst_res = self
                    .resources
                    .get(dst)
                    .ok_or(GraphicsError::InvalidResourceHandle)?;
                let src_res = self
                    .resources
                    .get(src)
                    .ok_or(GraphicsError::InvalidResourceHandle)?;
                if dst_res.state != ResourceStates::COPY_DEST
                    || src_res.state.0 & ResourceStates::COPY_SOURCE.0 == 0
                {
                    return Err(GraphicsError::ResourceLifetimeViolation);
                }
                let format = dst_res
                    .texture_format
                    .ok_or(GraphicsError::InvalidResourceHandle)?;
                let (w, h) = (dst_res.desc.width as u32, dst_res.desc.height);
                let (lw, lh) = TextureFormat::level_extent(w, h, *dst_mip);
                let min_row_bytes = match format {
                    TextureFormat::Rgba8Unorm
                    | TextureFormat::R32Uint
                    | TextureFormat::R11G11B10Float
                    | TextureFormat::Rg16Float
                    | TextureFormat::Rg16Unorm
                    | TextureFormat::R32Float
                    | TextureFormat::Rgb10A2Unorm
                    | TextureFormat::Rgb10A2Uint
                    | TextureFormat::Rgba8UnormSrgb
                    | TextureFormat::Rgba8Uint
                    | TextureFormat::Rgba8Snorm
                    | TextureFormat::Rgba8Sint
                    | TextureFormat::Rg16Uint
                    | TextureFormat::Rg16Snorm
                    | TextureFormat::Rg16Sint
                    | TextureFormat::R32Sint => lw as usize * 4,
                    TextureFormat::Rgba16Float
                    | TextureFormat::Rg32Float
                    | TextureFormat::Rgba16Unorm
                    | TextureFormat::Rgba16Uint
                    | TextureFormat::Rgba16Snorm
                    | TextureFormat::Rgba16Sint
                    | TextureFormat::Rg32Uint
                    | TextureFormat::Rg32Sint
                    | TextureFormat::R32FloatX8X24Typeless
                    | TextureFormat::X32TypelessG8X24Uint => lw as usize * 8,
                    TextureFormat::Rgba32Float
                    | TextureFormat::Rgba32Uint
                    | TextureFormat::Rgba32Sint => lw as usize * 16,
                    TextureFormat::Rg8Unorm
                    | TextureFormat::Rg8Uint
                    | TextureFormat::Rg8Snorm
                    | TextureFormat::Rg8Sint
                    | TextureFormat::R16Float
                    | TextureFormat::R16Unorm
                    | TextureFormat::R16Uint
                    | TextureFormat::R16Snorm
                    | TextureFormat::R16Sint => lw as usize * 2,
                    TextureFormat::R8Unorm
                    | TextureFormat::R8Uint
                    | TextureFormat::R8Snorm
                    | TextureFormat::R8Sint => lw as usize,
                    TextureFormat::Bc1Unorm => lw.div_ceil(4) as usize * 8,
                };
                let row_count = match format {
                    TextureFormat::Rgba8Unorm
                    | TextureFormat::R32Uint
                    | TextureFormat::R8Unorm
                    | TextureFormat::R8Uint
                    | TextureFormat::Rgba16Float
                    | TextureFormat::Rg16Float
                    | TextureFormat::Rg16Unorm
                    | TextureFormat::Rgba32Float
                    | TextureFormat::Rgba32Uint
                    | TextureFormat::Rgba32Sint
                    | TextureFormat::Rgba16Unorm
                    | TextureFormat::Rgba16Uint
                    | TextureFormat::Rgba16Snorm
                    | TextureFormat::Rgba16Sint
                    | TextureFormat::Rg32Uint
                    | TextureFormat::Rg32Sint
                    | TextureFormat::Rgb10A2Unorm
                    | TextureFormat::Rgb10A2Uint
                    | TextureFormat::Rgba8UnormSrgb
                    | TextureFormat::Rgba8Uint
                    | TextureFormat::Rgba8Snorm
                    | TextureFormat::Rgba8Sint
                    | TextureFormat::Rg16Uint
                    | TextureFormat::Rg16Snorm
                    | TextureFormat::Rg16Sint
                    | TextureFormat::R32Sint
                    | TextureFormat::Rg8Unorm
                    | TextureFormat::Rg8Uint
                    | TextureFormat::Rg8Snorm
                    | TextureFormat::Rg8Sint
                    | TextureFormat::R16Float
                    | TextureFormat::R16Unorm
                    | TextureFormat::R16Uint
                    | TextureFormat::R16Snorm
                    | TextureFormat::R16Sint
                    | TextureFormat::R8Snorm
                    | TextureFormat::R8Sint
                    | TextureFormat::Rg32Float
                    | TextureFormat::R32Float
                    | TextureFormat::R11G11B10Float
                    | TextureFormat::R32FloatX8X24Typeless
                    | TextureFormat::X32TypelessG8X24Uint => lh as usize,
                    TextureFormat::Bc1Unorm => lh.div_ceil(4) as usize,
                };
                let row_pitch = *row_pitch as usize;
                if row_pitch < min_row_bytes || row_count == 0 {
                    return Err(GraphicsError::CopyOutOfRange);
                }
                let dst_off = format.level_offset(w, h, *dst_mip);
                let dst_end = dst_off
                    .checked_add(min_row_bytes * row_count)
                    .filter(|&end| end <= dst_res.data.len())
                    .ok_or(GraphicsError::CopyOutOfRange)?;
                let src_base =
                    usize::try_from(*src_offset).map_err(|_| GraphicsError::CopyOutOfRange)?;
                let mut staged = Vec::with_capacity(min_row_bytes * row_count);
                for row in 0..row_count {
                    let off = src_base
                        .checked_add(row * row_pitch)
                        .ok_or(GraphicsError::CopyOutOfRange)?;
                    let mut line = vec![0u8; min_row_bytes];
                    Self::read_resource(src_res, memory, off, &mut line)?;
                    staged.extend_from_slice(&line);
                }
                let dst_res = self
                    .resources
                    .get_mut(dst)
                    .ok_or(GraphicsError::InvalidResourceHandle)?;
                if let Some(&swizzle) = self.swizzle_modes.get(dst) {
                    if *dst_mip != 0
                        || !matches!(format, TextureFormat::Rgba8Unorm | TextureFormat::R8Unorm)
                        || dst_res.desc.mip_levels != 1
                        || dst_res.desc.depth_or_array_size != 1
                        || dst_res.guest_backing_addr.is_some()
                    {
                        return Err(GraphicsError::Unsupported("tiled upload subresource"));
                    }
                    let tiled = xenora_texture::tile_from_linear(
                        &staged,
                        xenora_texture::TiledSurfaceDesc {
                            width: lw as usize,
                            height: lh as usize,
                            element: if format == TextureFormat::R8Unorm {
                                xenora_texture::ElementLayout::from_bytes(1)
                                    .map_err(|_| GraphicsError::InvalidDescriptor)?
                            } else {
                                xenora_texture::ElementLayout::Bpp4
                            },
                            swizzle,
                            pipe_bank_xor: 0,
                        },
                    )
                    .map_err(|_| GraphicsError::Unsupported("tiled texture upload"))?;
                    if tiled.len() != dst_res.data.len() {
                        return Err(GraphicsError::CopyOutOfRange);
                    }
                    dst_res.data.copy_from_slice(&tiled);
                } else {
                    dst_res.data[dst_off..dst_end].copy_from_slice(&staged);
                }
            }
            GraphicsCommand::DrawAbiGeometry {
                pipeline,
                vertex_buffers,
                constant_buffers,
                vertex_count,
            } => {
                let entry = ctx
                    .rdna2_pipelines_snapshot
                    .get(pipeline)
                    .ok_or(GraphicsError::InvalidDescriptor)?;
                let abi = entry
                    .abi
                    .as_ref()
                    .ok_or(GraphicsError::Unsupported("pipeline has no explicit ABI"))?;
                let compiled = entry.compiled.as_ref().ok_or(GraphicsError::Unsupported(
                    "pipeline has no compiled program",
                ))?;
                let renderer = ctx.rdna2_geometry_backend.as_ref().ok_or_else(|| {
                    GraphicsError::BackendError(
                        "no explicit-ABI geometry renderer is configured".to_string(),
                    )
                })?;
                let initial_pixels = if !st.pending_clear {
                    st.rendered_output
                        .as_ref()
                        .filter(|(v, _)| *v == st.viewport)
                        .map(|(_, frame)| frame.as_slice())
                } else {
                    None
                };
                let sampled = self.resolve_explicit_abi_sampled(memory, &st.bindings, abi)?;
                let pixels = renderer(&AbiGeometryDraw {
                    msl: &compiled.msl,
                    abi,
                    prepared: compiled.prepared.as_ref(),
                    vertex_buffers,
                    constant_buffers,
                    vertex_count: *vertex_count,
                    instance_count: 1,
                    viewport: st.viewport,
                    clear_color: st.clear_color,
                    initial_pixels,
                    texture: sampled
                        .as_ref()
                        .map(|(fmt, w, h, bytes, hash, _)| TextureView {
                            format: *fmt,
                            width: *w,
                            height: *h,
                            bytes,
                            content_hash: *hash,
                        }),
                    sampler: sampled.as_ref().map(|(_, _, _, _, _, s)| *s),
                })?;
                st.draw_count += 1;
                Self::phoenix_v36_commit_draw_full(
                    &mut self.resources,
                    st.viewport,
                    st.scissor,
                    st.clear_color,
                    st.target_handle,
                    &mut st.rendered_output,
                    &mut st.pending_clear,
                    &pixels,
                )?;
            }
            GraphicsCommand::SetDescriptorHeaps { heaps } => {
                let (mut srv_heap, mut sampler_heap) = (None, None);
                for &heap in heaps {
                    match self.descriptor_heap(heap)?.heap_type {
                        DescriptorHeapType::CbvSrvUav => srv_heap = Some(heap.id),
                        DescriptorHeapType::Sampler => sampler_heap = Some(heap.id),
                    }
                }
                // Changing the heaps invalidates tables bound in the old
                // ones; setting the same heaps again keeps them.
                if (srv_heap, sampler_heap) != (st.bindings.srv_heap, st.bindings.sampler_heap) {
                    st.bindings.clear_tables();
                }
                st.bindings.srv_heap = srv_heap;
                st.bindings.sampler_heap = sampler_heap;
            }
            GraphicsCommand::SetGraphicsRootSignature { root_signature } => {
                let layout = self
                    .root_signatures
                    .get(root_signature)
                    .ok_or(GraphicsError::InvalidDescriptor)?
                    .clone();
                if !layout.model.static_samplers.is_empty() {
                    return Err(GraphicsError::Unsupported("static sampler execution"));
                }
                if layout.device != ctx.device {
                    return Err(GraphicsError::Unsupported(
                        "root signature belongs to another device",
                    ));
                }
                // Console COM layouts preserve equivalent bindings. The
                // authored texture ABI invalidates tables on identity change.
                if !st
                    .bindings
                    .root_signature
                    .as_ref()
                    .is_some_and(|(handle, bound)| {
                        handle == root_signature
                            || (layout.preserve_equal_com_layout && bound == &layout)
                    })
                {
                    st.bindings.clear_root_bindings();
                }
                st.bindings.root_signature = Some((*root_signature, layout));
            }
            GraphicsCommand::SetGraphicsRootDescriptorTable {
                root_parameter_index,
                base,
            } => {
                let (_, layout) = st
                    .bindings
                    .root_signature
                    .as_ref()
                    .ok_or(GraphicsError::InvalidDescriptor)?;
                let parameter = layout
                    .model
                    .parameters
                    .get(*root_parameter_index as usize)
                    .ok_or(GraphicsError::InvalidDescriptor)?;
                let Binding::Table(ranges) = &parameter.binding else {
                    return Err(GraphicsError::InvalidDescriptor);
                };
                // The codec rejects empty and mixed-kind tables at creation
                // (root_signature_codec.rs), so the first range decides the
                // heap type; the guard keeps a directly constructed model
                // from panicking here instead of failing closed.
                let Some(first_range) = ranges.first() else {
                    return Err(GraphicsError::InvalidDescriptor);
                };
                let sampler_table = first_range.kind == 3;
                let bound_heap = if sampler_table {
                    st.bindings.sampler_heap
                } else {
                    st.bindings.srv_heap
                };
                // The base must name an aligned slot of the bound heap of
                // the table's type, and every descriptor in every range
                // must fit that heap. Descriptor contents are read at the
                // draw so destroying or rewriting a slot is observed then.
                // Console guests pass the guest-address form of the base
                // (see `decode_root_table_base`); the canonical GPU form is
                // what gets stored, so draw-time resolution decodes it in
                // the one space it expects.
                let (heap_id, index, canonical_base) = self
                    .decode_root_table_base(base.0)
                    .ok_or(GraphicsError::InvalidDescriptor)?;
                if bound_heap != Some(heap_id) {
                    return Err(GraphicsError::InvalidDescriptor);
                }
                let heap = self
                    .descriptor_heaps
                    .get(&heap_id)
                    .ok_or(GraphicsError::InvalidDescriptor)?;
                if heap.device != ctx.device || layout.device != ctx.device {
                    return Err(GraphicsError::Unsupported(
                        "descriptor binding belongs to another device",
                    ));
                }
                Self::validate_table_capacity(ranges, index, heap.slots.len())?;
                // Filled descriptors must still view a live resource at bind
                // time; a stale slot faults here instead of at the GPU.
                self.check_table_descriptors_live(heap, ranges, index)?;
                let parameter = *root_parameter_index as usize;
                st.bindings.tables[parameter] = Some(canonical_base);
                st.bindings.table_revisions[parameter] = Some(heap.revision);
            }
            GraphicsCommand::SetGraphicsRoot32BitConstants {
                root_parameter_index,
                dest_offset,
                values,
            } => {
                let (_, layout) = st
                    .bindings
                    .root_signature
                    .as_ref()
                    .ok_or(GraphicsError::InvalidDescriptor)?;
                let parameter = layout
                    .model
                    .parameters
                    .get(*root_parameter_index as usize)
                    .ok_or(GraphicsError::InvalidDescriptor)?;
                let Binding::Constants { count, .. } = parameter.binding else {
                    return Err(GraphicsError::InvalidDescriptor);
                };
                let end = dest_offset
                    .checked_add(values.len() as u32)
                    .filter(|&end| end <= count)
                    .ok_or(GraphicsError::InvalidDescriptor)?;
                let _ = end;
                let slot = st
                    .bindings
                    .root_constants
                    .entry(*root_parameter_index as usize)
                    .or_insert_with(|| vec![0u32; count as usize]);
                let start = *dest_offset as usize;
                slot[start..start + values.len()].copy_from_slice(values);
                st.bindings
                    .phoenix_v44_written
                    .entry(*root_parameter_index as usize)
                    .or_default()
                    .extend(*dest_offset..end);
            }
            GraphicsCommand::DrawIndexedInstanced {
                index_count_per_instance,
                instance_count,
                start_index_location,
                base_vertex_location,
                start_instance_location,
            } => {
                if let Some(entry) = st
                    .active_rdna2_pipeline
                    .and_then(|h| ctx.rdna2_pipelines_snapshot.get(&h))
                    .filter(|e| e.phoenix_v44.is_some())
                    .cloned()
                {
                    if *instance_count == 0 || *index_count_per_instance < 3 {
                        return Ok(true);
                    }
                    if *instance_count != 1 || *start_instance_location != 0 {
                        return Err(GraphicsError::Unsupported("V44 instance subset"));
                    }
                    match &mut ctx.memory_access {
                        PhoenixV27Memory::Live(m) => self.phoenix_v44_draw_explicit(
                            st,
                            &entry,
                            m,
                            ctx.device,
                            *index_count_per_instance / 3 * 3,
                            0,
                            Some((*start_index_location, *base_vertex_location)),
                        )?,
                        PhoenixV27Memory::ReadOnly(m) => self.phoenix_v44_draw_explicit_ro(
                            st,
                            &entry,
                            m,
                            ctx.device,
                            *index_count_per_instance / 3 * 3,
                            0,
                            Some((*start_index_location, *base_vertex_location)),
                        )?,
                    }
                    return Ok(true);
                }
                if st.additional[0].is_some()
                    && !st
                        .active_rdna2_pipeline
                        .and_then(|h| ctx.rdna2_pipelines_snapshot.get(&h))
                        .is_some_and(|e| e.phoenix_v36_graphics.is_some())
                {
                    if let Some(n) = submit_sync_log_sample(&MRT_DRAW_DROP_LOG_COUNT) {
                        eprintln!("[PHOENIX-MRT-DRAW-DROP] count={n} no matching native pipeline");
                    }
                    return Ok(true);
                }
                if (st.depth_target.is_some()
                    || st
                        .target_handle
                        .is_some_and(|h| self.phoenix_v16_msaa.contains_key(&h)))
                    && !st
                        .active_rdna2_pipeline
                        .and_then(|h| ctx.rdna2_pipelines_snapshot.get(&h))
                        .is_some_and(|e| e.phoenix_v36_graphics.is_some())
                {
                    // The list's pipeline was recorded but never translated to
                    // a native one (its bind is dropped at the service
                    // boundary). Drop the draw, as larp drops draws against
                    // uncompiled pipelines, instead of faulting the guest.
                    if let Some(n) = submit_sync_log_sample(&DRAW_DROP_LOG_COUNT) {
                        eprintln!(
                            "[PHOENIX-V36.8-DRAW-DROP] count={n} depth={} pipeline={:?} reason=untranslated",
                            st.depth_target.is_some(),
                            st.active_rdna2_pipeline
                        );
                    }
                    return Ok(true);
                }
                if let Some(entry) = st
                    .active_rdna2_pipeline
                    .and_then(|h| ctx.rdna2_pipelines_snapshot.get(&h))
                    .filter(|p| p.phoenix_v36_graphics.is_some())
                    .cloned()
                {
                    if *instance_count == 0 || *index_count_per_instance < 3 {
                        return Ok(true);
                    }
                    if *instance_count != 1 || *start_instance_location != 0 {
                        return Err(GraphicsError::Unsupported("V36 instance ABI"));
                    }
                    let count = *index_count_per_instance / 3 * 3;
                    if count > 65_535 {
                        return Err(GraphicsError::Unsupported("V36 bounded index count"));
                    }
                    let (handle, offset, format) = st
                        .index_buffer
                        .ok_or(GraphicsError::InvalidResourceHandle)?;
                    let res = self
                        .resources
                        .get(&handle)
                        .ok_or(GraphicsError::InvalidResourceHandle)?;
                    if res.device != ctx.device
                        || res.desc.dimension != ResourceDimension::Buffer
                        || st.target_handle == Some(handle)
                        || (res.state.0 != 0
                            && (res.state.0 & !READ_STATES != 0
                                || res.state.0 & ResourceStates::INDEX_BUFFER.0 == 0))
                    {
                        return Err(GraphicsError::ResourceLifetimeViolation);
                    }
                    let mut indices = Vec::with_capacity(count as usize);
                    for tri in 0..count / 3 {
                        let first = start_index_location
                            .checked_add(tri * 3)
                            .ok_or(GraphicsError::IndexOutOfRange)?;
                        for v in Self::resolve_triangle_indices(
                            memory,
                            (res, offset, format),
                            (first, *base_vertex_location),
                        )? {
                            indices.push(
                                u32::try_from(v).map_err(|_| GraphicsError::IndexOutOfRange)?,
                            );
                        }
                    }
                    self.phoenix_v36_draw_pulling(
                        st,
                        &entry,
                        memory,
                        ctx.device,
                        count,
                        0,
                        Some(&indices),
                    )?;
                    return Ok(true);
                }

                if *instance_count > 1 || *start_instance_location != 0 {
                    return Err(GraphicsError::InvalidDescriptor);
                }
                // A triangle list: every complete group of three indices
                // from the start index is one triangle, drawn in order,
                // and a trailing partial triangle is discarded. Fewer
                // than three indices, or no instance, draws nothing.
                if *index_count_per_instance < 3 || *instance_count == 0 {
                    return Ok(true);
                }
                if let Some(entry) = st
                    .active_rdna2_pipeline
                    .and_then(|h| ctx.rdna2_pipelines_snapshot.get(&h))
                    .filter(|e| e.abi.is_some())
                {
                    let abi = entry.abi.as_ref().unwrap();
                    let compiled = entry.compiled.as_ref().ok_or(GraphicsError::Unsupported(
                        "pipeline has no compiled program",
                    ))?;
                    let renderer = ctx.rdna2_geometry_backend.as_ref().ok_or_else(|| {
                        GraphicsError::BackendError(
                            "no explicit-ABI geometry renderer is configured".to_string(),
                        )
                    })?;
                    if abi.vertex_buffers.len() != 1 || abi.vertex_buffers[0].slot != 0 {
                        return Err(GraphicsError::Unsupported(
                            "ordinary indexed draw requires single slot-0 vertex buffer ABI",
                        ));
                    }
                    let vb_stride = abi.vertex_buffers[0].stride as usize;
                    if st.vertex_stride < vb_stride {
                        return Err(GraphicsError::InvalidDescriptor);
                    }
                    let (index_handle, index_offset, format) = st
                        .index_buffer
                        .ok_or(GraphicsError::InvalidResourceHandle)?;
                    let index_resource = self
                        .resources
                        .get(&index_handle)
                        .ok_or(GraphicsError::InvalidResourceHandle)?;
                    let vertex_handle = st
                        .vertex_resource
                        .ok_or(GraphicsError::InvalidResourceHandle)?;
                    let vertex_res = self
                        .resources
                        .get(&vertex_handle)
                        .ok_or(GraphicsError::InvalidResourceHandle)?;
                    let device = ctx.device;
                    if st.target_handle == Some(vertex_handle)
                        || st.target_handle == Some(index_handle)
                    {
                        return Err(GraphicsError::InvalidDescriptor);
                    }
                    if index_resource.device != device
                        || vertex_res.device != device
                        || self.queues[&queue].device != device
                    {
                        return Err(GraphicsError::Unsupported(
                            "indexed input belongs to another device",
                        ));
                    }
                    let triangle_count = *index_count_per_instance / 3;
                    let draw_vertices = triangle_count * 3;
                    let mut gathered =
                        Vec::with_capacity(draw_vertices as usize * st.vertex_stride);
                    let mut one_vertex = vec![0u8; st.vertex_stride];
                    for triangle in 0..triangle_count {
                        let first = start_index_location
                            .checked_add(triangle * 3)
                            .ok_or(GraphicsError::IndexOutOfRange)?;
                        let indices = Self::resolve_triangle_indices(
                            memory,
                            (index_resource, index_offset, format),
                            (first, *base_vertex_location),
                        )?;
                        for idx in indices {
                            let v_off = idx
                                .checked_mul(st.vertex_stride)
                                .and_then(|b| b.checked_add(st.vertex_offset))
                                .ok_or(GraphicsError::IndexOutOfRange)?;
                            Self::read_resource(vertex_res, memory, v_off, &mut one_vertex)?;
                            gathered.extend_from_slice(&one_vertex);
                        }
                    }
                    let constant_buffers = if entry.phoenix_v27_roots.is_some() {
                        self.phoenix_v27_draw_constants(list, command_index, entry, memory)?
                    } else {
                        self.resolve_explicit_abi_constants(
                            memory,
                            &st.bindings,
                            device,
                            &abi.constant_buffers,
                        )?
                    };
                    let vertex_buffers = [AbiBufferStream {
                        slot: 0,
                        bytes: gathered,
                    }];
                    let initial_pixels = if !st.pending_clear {
                        st.rendered_output
                            .as_ref()
                            .filter(|(v, _)| *v == st.viewport)
                            .map(|(_, frame)| frame.as_slice())
                    } else {
                        None
                    };
                    let sampled = self.resolve_explicit_abi_sampled(memory, &st.bindings, abi)?;
                    let pixels = renderer(&AbiGeometryDraw {
                        msl: &compiled.msl,
                        abi,
                        prepared: compiled.prepared.as_ref(),
                        vertex_buffers: &vertex_buffers,
                        constant_buffers: &constant_buffers,
                        vertex_count: draw_vertices,
                        instance_count: *instance_count,
                        viewport: st.viewport,
                        clear_color: st.clear_color,
                        initial_pixels,
                        texture: sampled
                            .as_ref()
                            .map(|(fmt, w, h, bytes, hash, _)| TextureView {
                                format: *fmt,
                                width: *w,
                                height: *h,
                                bytes,
                                content_hash: *hash,
                            }),
                        sampler: sampled.as_ref().map(|(_, _, _, _, _, s)| *s),
                    })?;
                    st.draw_count += 1;
                    Self::phoenix_v36_commit_draw_full(
                        &mut self.resources,
                        st.viewport,
                        st.scissor,
                        st.clear_color,
                        st.target_handle,
                        &mut st.rendered_output,
                        &mut st.pending_clear,
                        &pixels,
                    )?;
                    return Ok(true);
                }
                let (index_handle, index_offset, format) = st
                    .index_buffer
                    .ok_or(GraphicsError::InvalidResourceHandle)?;
                let index_resource = self
                    .resources
                    .get(&index_handle)
                    .ok_or(GraphicsError::InvalidResourceHandle)?;
                let vertex_handle = st
                    .vertex_resource
                    .ok_or(GraphicsError::InvalidResourceHandle)?;
                let vertex_res = self
                    .resources
                    .get(&vertex_handle)
                    .ok_or(GraphicsError::InvalidResourceHandle)?;
                let textured = st
                    .bindings
                    .root_signature
                    .as_ref()
                    .map(|(_, signature)| signature)
                    .filter(|signature| signature.srv.is_some() && signature.sampler.is_some());
                let min_stride = if textured.is_some() { 32 } else { 16 };
                if st.vertex_stride < min_stride
                    || st.target_handle == Some(vertex_handle)
                    || st.target_handle == Some(index_handle)
                {
                    return Err(GraphicsError::InvalidDescriptor);
                }
                let device = ctx.device;
                if index_resource.device != device
                    || vertex_res.device != device
                    || self.queues[&queue].device != device
                {
                    return Err(GraphicsError::Unsupported(
                        "indexed input belongs to another device",
                    ));
                }
                if let Some(signature) = textured {
                    self.validate_sampled_texture_binding(
                        &st.bindings,
                        signature,
                        device,
                        st.target_handle,
                    )?;
                }
                let vertex_view = (st.vertex_resource, st.vertex_offset, st.vertex_stride);
                let triangle_count = *index_count_per_instance / 3;
                let index_range = |triangle: u32| {
                    start_index_location
                        .checked_add(triangle * 3)
                        .map(|first| (first, *base_vertex_location))
                        .ok_or(GraphicsError::IndexOutOfRange)
                };
                let (last_start, _) = index_range(triangle_count - 1)?;
                let end = (last_start as usize)
                    .checked_mul(format.size())
                    .and_then(|bytes| bytes.checked_add(index_offset))
                    .and_then(|bytes| bytes.checked_add(3 * format.size()))
                    .ok_or(GraphicsError::IndexOutOfRange)?;
                if end > index_resource.data.len() {
                    return Err(GraphicsError::IndexOutOfRange);
                }

                // Preflight all complete indices and vertex records before
                // drawing, without allocating one entry per triangle. The
                // bound target cannot alias any source used by this draw.
                for triangle in 0..triangle_count {
                    let range = index_range(triangle)?;
                    let view = (index_resource, index_offset, format);
                    if textured.is_some() {
                        let indices = Self::resolve_triangle_indices(memory, view, range)?;
                        self.preflight_textured_vertices(
                            memory,
                            vertex_view,
                            indices,
                            ctx.textured_renderer.is_none()
                                && backend_id != GraphicsBackendId::MetalNative,
                        )?;
                    } else {
                        let positions =
                            self.fetch_indexed_positions(memory, vertex_view, view, range)?;
                        if positions.iter().flatten().any(|value| !value.is_finite()) {
                            return Err(GraphicsError::InvalidDescriptor);
                        }
                    }
                }
                st.draw_count += 1;
                for triangle in 0..triangle_count {
                    let index_resource = self
                        .resources
                        .get(&index_handle)
                        .ok_or(GraphicsError::InvalidResourceHandle)?;
                    let view = (index_resource, index_offset, format);
                    let range = index_range(triangle)?;
                    let (pixels, coverage) = if let Some(root_signature) = textured {
                        let indices = Self::resolve_triangle_indices(memory, view, range)?;
                        let custom_msl = st
                            .active_rdna2_pipeline
                            .and_then(|h| ctx.rdna2_pipelines_snapshot.get(&h))
                            .and_then(|p| p.compiled.as_ref())
                            .filter(|_| ctx.rdna2_backend.is_some())
                            .map(|c| (&*c.msl, ctx.rdna2_backend.as_ref().unwrap()));
                        self.textured_draw_with_pipeline(
                            memory,
                            &st.bindings,
                            root_signature,
                            vertex_view,
                            indices,
                            (st.viewport, st.clear_color),
                            (ctx.textured_renderer, backend_id),
                            custom_msl,
                        )?
                    } else {
                        let vertices =
                            self.fetch_indexed_positions(memory, vertex_view, view, range)?;
                        let coverage = Self::triangle_coverage(&vertices, st.viewport)?;
                        let custom_msl = st
                            .active_rdna2_pipeline
                            .and_then(|h| ctx.rdna2_pipelines_snapshot.get(&h))
                            .and_then(|p| p.compiled.as_ref())
                            .filter(|_| ctx.rdna2_backend.is_some())
                            .map(|c| (&*c.msl, ctx.rdna2_backend.as_ref().unwrap()));
                        let mut pixels = if let Some((msl, r)) = custom_msl {
                            r(&Rdna2Draw {
                                msl,
                                positions: vertices,
                                texcoords: None,
                                viewport: st.viewport,
                                clear_color: st.clear_color,
                                texture: None,
                                sampler: None,
                            })?
                        } else if let Some(renderer) = ctx.backend_renderer {
                            renderer(&vertices, st.viewport, st.clear_color)?
                        } else if backend_id == GraphicsBackendId::MetalNative {
                            return Err(GraphicsError::NativeMetalRequired);
                        } else {
                            Self::execute_software_reference_draw(
                                &vertices,
                                st.viewport,
                                st.clear_color,
                            )?
                        };
                        if let Some(tint) = st.bindings.root_constant_tint() {
                            for (i, covered) in coverage.iter().enumerate() {
                                if *covered {
                                    let off = i * 4;
                                    pixels[off..off + 4].copy_from_slice(&tint);
                                }
                            }
                        }
                        (pixels, coverage)
                    };
                    Self::phoenix_v36_commit_draw(
                        &mut self.resources,
                        st.viewport,
                        st.scissor,
                        st.clear_color,
                        st.target_handle,
                        &mut st.rendered_output,
                        &mut st.pending_clear,
                        &pixels,
                        &coverage,
                    )?;
                }
            }
            GraphicsCommand::DrawInstanced {
                vertex_count_per_instance,
                instance_count,
                start_vertex_location,
                start_instance_location,
            } => {
                if let Some(entry) = st
                    .active_rdna2_pipeline
                    .and_then(|h| ctx.rdna2_pipelines_snapshot.get(&h))
                    .filter(|e| e.phoenix_v44.is_some())
                    .cloned()
                {
                    if *instance_count == 0 || *vertex_count_per_instance < 3 {
                        return Ok(true);
                    }
                    if *instance_count != 1 || *start_instance_location != 0 {
                        return Err(GraphicsError::Unsupported("V44 instance subset"));
                    }
                    match &mut ctx.memory_access {
                        PhoenixV27Memory::Live(m) => self.phoenix_v44_draw_explicit(
                            st,
                            &entry,
                            m,
                            ctx.device,
                            *vertex_count_per_instance / 3 * 3,
                            *start_vertex_location,
                            None,
                        )?,
                        PhoenixV27Memory::ReadOnly(m) => self.phoenix_v44_draw_explicit_ro(
                            st,
                            &entry,
                            m,
                            ctx.device,
                            *vertex_count_per_instance / 3 * 3,
                            *start_vertex_location,
                            None,
                        )?,
                    }
                    return Ok(true);
                }
                if st.additional[0].is_some()
                    && !st
                        .active_rdna2_pipeline
                        .and_then(|h| ctx.rdna2_pipelines_snapshot.get(&h))
                        .is_some_and(|e| e.phoenix_v36_graphics.is_some())
                {
                    if let Some(n) = submit_sync_log_sample(&MRT_DRAW_DROP_LOG_COUNT) {
                        eprintln!("[PHOENIX-MRT-DRAW-DROP] count={n} no matching native pipeline");
                    }
                    return Ok(true);
                }
                if (st.depth_target.is_some()
                    || st
                        .target_handle
                        .is_some_and(|h| self.phoenix_v16_msaa.contains_key(&h)))
                    && !st
                        .active_rdna2_pipeline
                        .and_then(|h| ctx.rdna2_pipelines_snapshot.get(&h))
                        .is_some_and(|e| e.phoenix_v36_graphics.is_some())
                {
                    // The list's pipeline was recorded but never translated to
                    // a native one (its bind is dropped at the service
                    // boundary). Drop the draw, as larp drops draws against
                    // uncompiled pipelines, instead of faulting the guest.
                    if let Some(n) = submit_sync_log_sample(&DRAW_DROP_LOG_COUNT) {
                        eprintln!(
                            "[PHOENIX-V36.8-DRAW-DROP] count={n} depth={} pipeline={:?} reason=untranslated",
                            st.depth_target.is_some(),
                            st.active_rdna2_pipeline
                        );
                    }
                    return Ok(true);
                }
                if let Some(entry) = st
                    .active_rdna2_pipeline
                    .and_then(|h| ctx.rdna2_pipelines_snapshot.get(&h))
                    .filter(|p| p.phoenix_v36_graphics.is_some())
                    .cloned()
                {
                    if *instance_count == 0 || *vertex_count_per_instance < 3 {
                        return Ok(true);
                    }
                    if *instance_count != 1 || *start_instance_location != 0 {
                        return Err(GraphicsError::Unsupported("V36 instance ABI"));
                    }
                    let count = *vertex_count_per_instance / 3 * 3;
                    if count > 65_535 {
                        return Err(GraphicsError::Unsupported("V36 bounded vertex count"));
                    }
                    self.phoenix_v36_draw_pulling(
                        st,
                        &entry,
                        memory,
                        ctx.device,
                        count,
                        *start_vertex_location,
                        None,
                    )?;
                    return Ok(true);
                }

                if let Some((_, root_signature)) =
                    st.bindings
                        .root_signature
                        .as_ref()
                        .filter(|(_, signature)| {
                            signature.srv.is_some()
                                && signature.sampler.is_some()
                                && !st
                                    .active_rdna2_pipeline
                                    .and_then(|h| ctx.rdna2_pipelines_snapshot.get(&h))
                                    .is_some_and(|e| e.phoenix_v27_roots.is_some())
                        })
                {
                    // A textured triangle list: every complete triangle
                    // from the start vertex is drawn in order, and a
                    // trailing partial triangle is discarded. Fewer than
                    // three vertices, or no instance, draws nothing.
                    if *vertex_count_per_instance < 3 || *instance_count == 0 {
                        return Ok(true);
                    }
                    if *instance_count != 1 || *start_instance_location != 0 {
                        return Err(GraphicsError::Unsupported(
                            "textured draw other than one instance",
                        ));
                    }
                    let vertex_handle = st
                        .vertex_resource
                        .ok_or(GraphicsError::InvalidResourceHandle)?;
                    let vertex_res = self
                        .resources
                        .get(&vertex_handle)
                        .ok_or(GraphicsError::InvalidResourceHandle)?;
                    let device = ctx.device;
                    if st.vertex_stride < 32 || st.target_handle == Some(vertex_handle) {
                        return Err(GraphicsError::InvalidDescriptor);
                    }
                    if vertex_res.device != device || self.queues[&queue].device != device {
                        return Err(GraphicsError::Unsupported(
                            "textured vertex buffer belongs to another device",
                        ));
                    }
                    self.validate_sampled_texture_binding(
                        &st.bindings,
                        root_signature,
                        device,
                        st.target_handle,
                    )?;
                    let triangle_count = *vertex_count_per_instance / 3;
                    let first = u64::from(*start_vertex_location);
                    let last = first + u64::from(triangle_count) * 3 - 1;
                    let end = usize::try_from(last)
                        .ok()
                        .and_then(|index| index.checked_mul(st.vertex_stride))
                        .and_then(|bytes| bytes.checked_add(st.vertex_offset))
                        .and_then(|bytes| bytes.checked_add(32))
                        .ok_or(GraphicsError::IndexOutOfRange)?;
                    if end > vertex_res.data.len() {
                        return Err(GraphicsError::IndexOutOfRange);
                    }
                    let indices_for = |triangle: u32| {
                        let first = first + u64::from(triangle) * 3;
                        [first as usize, (first + 1) as usize, (first + 2) as usize]
                    };
                    let vertex_view = (st.vertex_resource, st.vertex_offset, st.vertex_stride);
                    // Check every complete vertex before the first backend call.
                    for triangle in 0..triangle_count {
                        self.preflight_textured_vertices(
                            memory,
                            vertex_view,
                            indices_for(triangle),
                            ctx.textured_renderer.is_none()
                                && backend_id != GraphicsBackendId::MetalNative,
                        )?;
                    }
                    st.draw_count += 1;
                    for triangle in 0..triangle_count {
                        let custom_msl = st
                            .active_rdna2_pipeline
                            .and_then(|h| ctx.rdna2_pipelines_snapshot.get(&h))
                            .and_then(|p| p.compiled.as_ref())
                            .filter(|_| ctx.rdna2_backend.is_some())
                            .map(|c| (&*c.msl, ctx.rdna2_backend.as_ref().unwrap()));
                        let (pixels, coverage) = self.textured_draw_with_pipeline(
                            memory,
                            &st.bindings,
                            root_signature,
                            vertex_view,
                            indices_for(triangle),
                            (st.viewport, st.clear_color),
                            (ctx.textured_renderer, backend_id),
                            custom_msl,
                        )?;
                        Self::phoenix_v36_commit_draw(
                            &mut self.resources,
                            st.viewport,
                            st.scissor,
                            st.clear_color,
                            st.target_handle,
                            &mut st.rendered_output,
                            &mut st.pending_clear,
                            &pixels,
                            &coverage,
                        )?;
                    }
                    return Ok(true);
                }
                // Zero instances, or fewer vertices than one triangle,
                // draw nothing. The flat path draws a triangle list: it
                // starts at the start vertex, reads every vertex with the
                // bound view's stride and draws each complete triangle
                // once, in order. A trailing partial triangle is
                // discarded.
                if *vertex_count_per_instance < 3 || *instance_count == 0 {
                    return Ok(true);
                }
                if let Some(entry) = st
                    .active_rdna2_pipeline
                    .and_then(|h| ctx.rdna2_pipelines_snapshot.get(&h))
                    .filter(|e| e.abi.is_some())
                {
                    let abi = entry.abi.as_ref().unwrap();
                    let compiled = entry.compiled.as_ref().ok_or(GraphicsError::Unsupported(
                        "pipeline has no compiled program",
                    ))?;
                    let renderer = ctx.rdna2_geometry_backend.as_ref().ok_or_else(|| {
                        GraphicsError::BackendError(
                            "no explicit-ABI geometry renderer is configured".to_string(),
                        )
                    })?;
                    if abi.vertex_buffers.len() != 1 || abi.vertex_buffers[0].slot != 0 {
                        return Err(GraphicsError::Unsupported(
                            "ordinary draw requires single slot-0 vertex buffer ABI",
                        ));
                    }
                    let vb_stride = abi.vertex_buffers[0].stride as usize;
                    if st.vertex_stride < vb_stride {
                        return Err(GraphicsError::InvalidDescriptor);
                    }
                    let v_res_handle = st
                        .vertex_resource
                        .ok_or(GraphicsError::InvalidResourceHandle)?;
                    if st.target_handle == Some(v_res_handle) {
                        return Err(GraphicsError::InvalidDescriptor);
                    }
                    let v_res = self
                        .resources
                        .get(&v_res_handle)
                        .ok_or(GraphicsError::InvalidResourceHandle)?;
                    let device = ctx.device;
                    if v_res.device != device || self.queues[&queue].device != device {
                        return Err(GraphicsError::Unsupported(
                            "vertex buffer belongs to another device",
                        ));
                    }
                    let triangle_count = *vertex_count_per_instance / 3;
                    let draw_vertices = triangle_count * 3;
                    let start_off = usize::try_from(*start_vertex_location)
                        .ok()
                        .and_then(|idx| idx.checked_mul(st.vertex_stride))
                        .and_then(|b| b.checked_add(st.vertex_offset))
                        .ok_or(GraphicsError::IndexOutOfRange)?;
                    let byte_len = (draw_vertices as usize)
                        .checked_mul(st.vertex_stride)
                        .ok_or(GraphicsError::IndexOutOfRange)?;
                    let mut vertex_bytes = vec![0u8; byte_len];
                    Self::read_resource(v_res, memory, start_off, &mut vertex_bytes)?;
                    let constant_buffers = if entry.phoenix_v27_roots.is_some() {
                        self.phoenix_v27_draw_constants(list, command_index, entry, memory)?
                    } else {
                        self.resolve_explicit_abi_constants(
                            memory,
                            &st.bindings,
                            device,
                            &abi.constant_buffers,
                        )?
                    };
                    let vertex_buffers = [AbiBufferStream {
                        slot: 0,
                        bytes: vertex_bytes,
                    }];
                    let initial_pixels = if !st.pending_clear {
                        st.rendered_output
                            .as_ref()
                            .filter(|(v, _)| *v == st.viewport)
                            .map(|(_, frame)| frame.as_slice())
                    } else {
                        None
                    };
                    let sampled = self.resolve_explicit_abi_sampled(memory, &st.bindings, abi)?;
                    let pixels = renderer(&AbiGeometryDraw {
                        msl: &compiled.msl,
                        abi,
                        prepared: compiled.prepared.as_ref(),
                        vertex_buffers: &vertex_buffers,
                        constant_buffers: &constant_buffers,
                        vertex_count: draw_vertices,
                        instance_count: *instance_count,
                        viewport: st.viewport,
                        clear_color: st.clear_color,
                        initial_pixels,
                        texture: sampled
                            .as_ref()
                            .map(|(fmt, w, h, bytes, hash, _)| TextureView {
                                format: *fmt,
                                width: *w,
                                height: *h,
                                bytes,
                                content_hash: *hash,
                            }),
                        sampler: sampled.as_ref().map(|(_, _, _, _, _, s)| *s),
                    })?;
                    st.draw_count += 1;
                    Self::phoenix_v36_commit_draw_full(
                        &mut self.resources,
                        st.viewport,
                        st.scissor,
                        st.clear_color,
                        st.target_handle,
                        &mut st.rendered_output,
                        &mut st.pending_clear,
                        &pixels,
                    )?;
                    return Ok(true);
                }
                // The bounded flat pipeline has no per-instance inputs or
                // instance-dependent shader behavior. Its opaque writes
                // compose identically for every positive count, so render
                // the list once regardless of the count or start instance.
                st.draw_count += 1;
                let v_res_handle = st
                    .vertex_resource
                    .ok_or(GraphicsError::InvalidResourceHandle)?;
                // A target write must not change the preflighted vertices.
                if st.target_handle == Some(v_res_handle) {
                    return Err(GraphicsError::InvalidDescriptor);
                }
                let v_res = self
                    .resources
                    .get(&v_res_handle)
                    .ok_or(GraphicsError::InvalidResourceHandle)?;
                if v_res.device != ctx.device || v_res.device != self.queues[&queue].device {
                    return Err(GraphicsError::Unsupported(
                        "vertex buffer belongs to another device",
                    ));
                }
                if st.vertex_stride < 16 {
                    return Err(GraphicsError::InvalidDescriptor);
                }

                let custom_msl = st
                    .active_rdna2_pipeline
                    .and_then(|h| ctx.rdna2_pipelines_snapshot.get(&h))
                    .and_then(|p| p.compiled.as_ref())
                    .filter(|_| ctx.rdna2_backend.is_some())
                    .map(|c| (&*c.msl, ctx.rdna2_backend.as_ref().unwrap()));
                // The native backend needs its renderer. Without one the
                // draw cannot run at all, so that error is reported
                // before the vertices are read.
                if ctx.backend_renderer.is_none()
                    && custom_msl.is_none()
                    && backend_id == GraphicsBackendId::MetalNative
                {
                    return Err(GraphicsError::NativeMetalRequired);
                }

                // Validate the entire complete-vertex range before changing the target.
                let triangle_count = *vertex_count_per_instance / 3;
                // Copy the bound strides into locals: the closure below
                // must not hold a borrow of the list state across a commit.
                let vertex_stride = st.vertex_stride;
                let vertex_offset = st.vertex_offset;
                let vertex_address = |index: u64| {
                    usize::try_from(index)
                        .ok()
                        .and_then(|index| index.checked_mul(vertex_stride))
                        .and_then(|bytes| bytes.checked_add(vertex_offset))
                        .ok_or(GraphicsError::IndexOutOfRange)
                };
                let first = u64::from(*start_vertex_location);
                let last = first + u64::from(triangle_count) * 3 - 1;
                let end = vertex_address(last)?
                    .checked_add(16)
                    .ok_or(GraphicsError::IndexOutOfRange)?;
                if end > v_res.data.len() {
                    return Err(GraphicsError::IndexOutOfRange);
                }
                // Reject unreadable or non-finite positions before any triangle renders.
                let mut raw = [0u8; 16];
                for index in first..=last {
                    Self::read_resource(v_res, memory, vertex_address(index)?, &mut raw)?;
                    if raw
                        .as_chunks::<4>()
                        .0
                        .iter()
                        .any(|bytes| !f32::from_le_bytes(*bytes).is_finite())
                    {
                        return Err(GraphicsError::InvalidDescriptor);
                    }
                }

                for triangle in 0..triangle_count {
                    let v_res = self
                        .resources
                        .get(&v_res_handle)
                        .ok_or(GraphicsError::InvalidResourceHandle)?;
                    // Three float4 positions, one vertex per stride step
                    // from the start vertex, inside the resource whether
                    // it is backed by guest memory or by its own bytes.
                    let mut vertices = [[0.0f32; 4]; 3];
                    for (corner, row) in vertices.iter_mut().enumerate() {
                        let index = first + u64::from(triangle) * 3 + corner as u64;
                        let at = vertex_address(index)?;
                        let mut raw = [0u8; 16];
                        Self::read_resource(v_res, memory, at, &mut raw)?;
                        for (value, bytes) in row.iter_mut().zip(raw.as_chunks::<4>().0) {
                            *value = f32::from_le_bytes(*bytes);
                        }
                    }

                    let coverage = Self::triangle_coverage(&vertices, st.viewport)?;
                    let mut pixels = if let Some((msl, r)) = custom_msl {
                        r(&Rdna2Draw {
                            msl,
                            positions: vertices,
                            texcoords: None,
                            viewport: st.viewport,
                            clear_color: st.clear_color,
                            texture: None,
                            sampler: None,
                        })?
                    } else if let Some(renderer) = ctx.backend_renderer {
                        renderer(&vertices, st.viewport, st.clear_color)?
                    } else {
                        Self::execute_software_reference_draw(
                            &vertices,
                            st.viewport,
                            st.clear_color,
                        )?
                    };
                    if let Some(tint) = st.bindings.root_constant_tint() {
                        for (i, covered) in coverage.iter().enumerate() {
                            if *covered {
                                let off = i * 4;
                                pixels[off..off + 4].copy_from_slice(&tint);
                            }
                        }
                    }
                    Self::phoenix_v36_commit_draw(
                        &mut self.resources,
                        st.viewport,
                        st.scissor,
                        st.clear_color,
                        st.target_handle,
                        &mut st.rendered_output,
                        &mut st.pending_clear,
                        &pixels,
                        &coverage,
                    )?;
                }
            }
            // The `Copy`-payload state-bind and barrier variants are
            // applied by `phoenix_v36_apply_command_at` and never reach
            // this clone path; every other variant is matched above.
            _ => {
                return Err(GraphicsError::Unsupported(
                    "state-bind command reached clone apply path",
                ));
            }
        }
        Ok(true)
    }

    /// Compose one completed backend draw into the executing list's frame and
    /// the bound render target. Extracted from the historical `commit_draw!`
    /// macro; behavior is unchanged.
    #[allow(clippy::too_many_arguments)]
    fn phoenix_v36_commit_draw(
        resources: &mut HashMap<GraphicsHandle, GraphicsResource>,
        viewport: (usize, usize),
        scissor: Option<(i32, i32, i32, i32)>,
        clear_color: [u8; 4],
        target_handle: Option<GraphicsHandle>,
        rendered_output: &mut Option<((usize, usize), Vec<u8>)>,
        pending_clear: &mut bool,
        pixels: &[u8],
        coverage: &[bool],
    ) -> Result<(), GraphicsError> {
        Self::phoenix_v36_commit_draw_inner(
            resources,
            viewport,
            scissor,
            clear_color,
            target_handle,
            rendered_output,
            pending_clear,
            pixels,
            Some(coverage),
        )
    }

    /// `phoenix_v36_commit_draw` for backend draws that covered the whole
    /// viewport. Taking no mask spares the caller a viewport-sized
    /// all-true `Vec<bool>` per draw; coverage is conceptually all-true,
    /// so extent validation and the scissor filter are unchanged.
    #[allow(clippy::too_many_arguments)]
    fn phoenix_v36_commit_draw_full(
        resources: &mut HashMap<GraphicsHandle, GraphicsResource>,
        viewport: (usize, usize),
        scissor: Option<(i32, i32, i32, i32)>,
        clear_color: [u8; 4],
        target_handle: Option<GraphicsHandle>,
        rendered_output: &mut Option<((usize, usize), Vec<u8>)>,
        pending_clear: &mut bool,
        pixels: &[u8],
    ) -> Result<(), GraphicsError> {
        Self::phoenix_v36_commit_draw_inner(
            resources,
            viewport,
            scissor,
            clear_color,
            target_handle,
            rendered_output,
            pending_clear,
            pixels,
            None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn phoenix_v36_commit_draw_inner(
        resources: &mut HashMap<GraphicsHandle, GraphicsResource>,
        viewport: (usize, usize),
        scissor: Option<(i32, i32, i32, i32)>,
        clear_color: [u8; 4],
        target_handle: Option<GraphicsHandle>,
        rendered_output: &mut Option<((usize, usize), Vec<u8>)>,
        pending_clear: &mut bool,
        pixels: &[u8],
        coverage: Option<&[bool]>,
    ) -> Result<(), GraphicsError> {
        let total = viewport
            .0
            .checked_mul(viewport.1)
            .and_then(|count| count.checked_mul(4))
            .ok_or(GraphicsError::InvalidViewport)?;
        if pixels.len() < total || coverage.is_some_and(|c| c.len() != viewport.0 * viewport.1) {
            return Err(GraphicsError::BackendError(
                "backend returned a frame with the wrong extent".to_string(),
            ));
        }
        let mut target = target_handle.and_then(|handle| resources.get_mut(&handle));
        let target_width = target.as_ref().and_then(|resource| {
            let width = resource.desc.width as usize;
            (resource.texture_format == Some(TextureFormat::Rgba8Unorm)
                && width != 0
                && resource.desc.height != 0)
                .then_some(width)
        });
        // Fast path: when the effective scissor admits the whole viewport
        // and every texel is covered, the seeded frame contents are dead
        // — every texel is overwritten by `pixels` — so skip the seed
        // copy/fill and the per-texel loop. The one case that must keep
        // the seed is a pending clear with a live target: texels outside
        // the writeback intersection still have to become the clear color.
        let scissor_covers_viewport = match scissor {
            None => true,
            Some((left, top, right, bottom)) => {
                left <= 0
                    && top <= 0
                    && i64::from(right) >= viewport.0 as i64
                    && i64::from(bottom) >= viewport.1 as i64
            }
        };
        let all_covered = scissor_covers_viewport
            && (!*pending_clear || target.is_none())
            && coverage.is_none_or(|c| c.iter().all(|covered| *covered));
        if all_covered {
            // Reuse the previous frame allocation even when its extent or
            // length no longer matches: dropping it here forced a fresh
            // full-frame allocation (an mmap at 3840x2160) on the next draw.
            let frame = match rendered_output.take() {
                Some((extent, mut frame)) if extent == viewport && frame.len() == total => {
                    frame.copy_from_slice(&pixels[..total]);
                    frame
                }
                Some((_, mut frame)) if frame.capacity() >= total => {
                    frame.resize(total, 0);
                    frame.copy_from_slice(&pixels[..total]);
                    frame
                }
                _ => pixels[..total].to_vec(),
            };
            *pending_clear = false;
            if let Some(resource) = target {
                if let Some(width) = target_width {
                    // Equal widths make the row loop a row-per-memcpy of the
                    // same bytes; one contiguous copy is the same pixels.
                    if width == viewport.0 && resource.data.len() >= total {
                        resource.data[..total].copy_from_slice(&frame[..total]);
                    } else {
                        Self::copy_rgba_rows(&frame, viewport.0, &mut resource.data, width);
                    }
                } else if resource.data.len() >= total {
                    resource.data[..total].copy_from_slice(&frame);
                }
            }
            *rendered_output = Some((viewport, frame));
            return Ok(());
        }
        let mut frame = match rendered_output.take() {
            Some((extent, frame)) if !*pending_clear && extent == viewport => frame,
            // Salvage the discarded frame allocation instead of dropping it
            // and allocating a fresh full-frame clear buffer: refill it with
            // the clear color, byte-identical to `clear_color.repeat(total)`.
            Some((_, mut frame)) if frame.capacity() >= total => {
                frame.resize(total, 0);
                for texel in frame.chunks_exact_mut(4) {
                    texel.copy_from_slice(&clear_color);
                }
                frame
            }
            _ => clear_color.repeat(viewport.0 * viewport.1),
        };
        if let Some(resource) = &mut target {
            if let Some(width) = target_width {
                if *pending_clear {
                    for texel in resource.data.chunks_exact_mut(4) {
                        texel.copy_from_slice(&clear_color);
                    }
                } else if width == viewport.0 && resource.data.len() >= total {
                    frame[..total].copy_from_slice(&resource.data[..total]);
                } else {
                    Self::copy_rgba_rows(&resource.data, width, &mut frame, viewport.0);
                }
            } else if !*pending_clear && resource.data.len() >= total {
                frame.copy_from_slice(&resource.data[..total]);
            }
        }
        *pending_clear = false;
        // Row-major walk with running coordinates: the same texels the
        // historical per-texel `%`/`/` decomposition selected, without
        // two divisions per covered texel when a scissor is bound.
        let mut x: i64 = 0;
        let mut y: i64 = 0;
        for index in 0..viewport.0 * viewport.1 {
            let covered = coverage.is_none_or(|c| c[index]);
            // A pixel is written only when it is covered and inside
            // the scissor rectangle, when the list set one.
            let in_scissor = match scissor {
                None => true,
                Some((left, top, right, bottom)) => {
                    x >= i64::from(left)
                        && x < i64::from(right)
                        && y >= i64::from(top)
                        && y < i64::from(bottom)
                }
            };
            if covered && in_scissor {
                let offset = index * 4;
                frame[offset..offset + 4].copy_from_slice(&pixels[offset..offset + 4]);
            }
            x += 1;
            if x as usize == viewport.0 {
                x = 0;
                y += 1;
            }
        }
        if let Some(resource) = target {
            if let Some(width) = target_width {
                if width == viewport.0 && resource.data.len() >= total {
                    resource.data[..total].copy_from_slice(&frame[..total]);
                } else {
                    Self::copy_rgba_rows(&frame, viewport.0, &mut resource.data, width);
                }
            } else if resource.data.len() >= total {
                resource.data[..total].copy_from_slice(&frame);
            }
        }
        *rendered_output = Some((viewport, frame));
        Ok(())
    }

    /// Complete one executed (or cooperatively resumed) command list: publish
    /// its frame, update resource progress counters and retire its in-flight
    /// ownership. Shared by the synchronous executor and the V36 scheduler.
    fn phoenix_v36_finish_list(
        &mut self,
        queue: GraphicsHandle,
        list: GraphicsHandle,
        st: &mut PhoenixV36ExecState,
        backend_id: GraphicsBackendId,
        live_memory: bool,
        submission_started_ns: u64,
    ) -> Result<ExecutionOutcome, GraphicsError> {
        // Each frame keeps the viewport of the draw that produced its pixels.
        let has_rendered_output = st.rendered_output.is_some();
        let ((width, height), out) = st.rendered_output.take().unwrap_or_else(|| {
            let total = st.viewport.0 * st.viewport.1;
            (st.viewport, st.clear_color.repeat(total))
        });

        // Store into last presentation only for offscreen/non-swapchain contexts;
        // swapchain contexts publish explicitly on SwapChain::Present/Present1.
        let publish_presentation = self.swapchains.is_empty()
            && (!live_memory || has_rendered_output)
            && (!st.phoenix_v18_attachment_work || has_rendered_output);
        if publish_presentation {
            // Refill the retained presentation buffer in place instead of
            // cloning `out` (a fresh full-frame allocation: 33,177,600 bytes
            // at 3840x2160, plus dropping the old buffer's allocation after
            // assignment). Steady state this is one memcpy and no allocation;
            // `out` still moves into the returned outcome below, so the one
            // unavoidable copy into presentation storage remains. The copy
            // runs under the lock (readers still only ever observe a complete
            // old or new frame, exactly as the field-assignment version
            // guaranteed); a poisoned lock leaves the presentation untouched
            // exactly as before.
            if let Ok(mut pres) = self.last_presentation.lock() {
                pres.pixels.resize(out.len(), 0);
                pres.pixels.copy_from_slice(&out);
                pres.width = width;
                pres.height = height;
                pres.frame_index += 1;
                pres.draw_count = st.draw_count;
                pres.backend = Some(backend_id);
            }
        }

        let completed_ns = monotonic_nanos().max(submission_started_ns);
        for handle in st.explicit_clears.drain() {
            if let Some(resource) = self.resources.get_mut(&handle) {
                resource.explicit_clear_since_present = true;
                resource.last_submitted_ns = submission_started_ns;
                resource.last_gpu_completed_ns = completed_ns;
            }
        }
        // A later bind can change the current target. Retire every output
        // against the handle it actually wrote, once per submitted list.
        let single_draws = st.draw_count.saturating_sub(st.multi_draw_count);
        if single_draws > 0
            && has_rendered_output
            && let Some(th) = st.target_handle
        {
            *st.color_draws.entry(th).or_default() += single_draws;
        }
        for (handle, draws) in st.color_draws.drain() {
            let Some(res) = self.resources.get_mut(&handle) else {
                continue;
            };
            res.rendered_epoch = res.rendered_epoch.saturating_add(1);
            res.draw_count_since_present = res.draw_count_since_present.saturating_add(draws);
            res.last_submitted_ns = submission_started_ns;
            res.last_gpu_completed_ns = completed_ns;
        }

        // The synchronous executor has finished this submission's GPU work,
        // so retire its in-flight ownership. The command list keeps its own
        // recorded references until it is reset or destroyed. The cooperative
        // V36 scheduler performs the same retirement at list completion.
        if let Some(q) = self.queues.get_mut(&queue) {
            if let Some(position) = q
                .in_flight
                .iter()
                .position(|submission| submission.list == list)
            {
                q.in_flight.remove(position);
            }
            q.retired_submissions = q.retired_submissions.saturating_add(1);
            q.gpu_completed_submissions = q.gpu_completed_submissions.saturating_add(1);
            q.last_completed_ns = completed_ns;
        }

        self.milestone_draws_total = self
            .milestone_draws_total
            .saturating_add(u64::try_from(st.draw_count).unwrap_or(u64::MAX));
        Ok(ExecutionOutcome {
            backend: backend_id,
            pixels: out,
            width,
            height,
            draw_count: st.draw_count,
        })
    }
}

#[cfg(test)]
mod root_binding_tests {
    use super::*;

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
            .resolve_table(
                &dst_bindings,
                RequiredTableBinding {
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
            .resolve_table(
                &dst_bindings,
                RequiredTableBinding {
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
            g.resolve_table(
                bindings,
                RequiredTableBinding {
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

#[cfg(test)]
mod dispatch_counted_drop_tests {
    use super::*;

    fn dispatch_fixture() -> (GraphicsContext, PhoenixV36ExecCtx<'static>, GraphicsHandle) {
        // The ctx borrows nothing from `g` (snapshot is an Arc, memory is
        // leaked for the fixture's lifetime), so a 'static ctx is sound here.
        let mut g = GraphicsContext::new();
        let device = g.create_device().unwrap();
        let pipeline = g.allocate_handle();
        g.rdna2_pipelines.insert(
            pipeline,
            Rdna2PipelineEntry {
                phoenix_v44: None,
                phoenix_v36_graphics: None,
                phoenix_v27_roots: None,
                device,
                compiled: None,
                abi: None,
            },
        );
        g.bump_rdna2_pipelines_version();
        let alloc = g
            .create_command_allocator(device, CommandListType::Direct)
            .unwrap();
        let list = g
            .create_command_list(device, alloc, CommandListType::Direct)
            .unwrap();
        let queue = g
            .create_command_queue(device, CommandListType::Direct)
            .unwrap();
        let memory: &'static GuestMemory = Box::leak(Box::new(GuestMemory::new()));
        let ctx = PhoenixV36ExecCtx {
            queue,
            list,
            device,
            list_type: CommandListType::Direct,
            memory_access: PhoenixV27Memory::ReadOnly(memory),
            backend_renderer: None,
            textured_renderer: None,
            backend_id: GraphicsBackendId::SoftwareReference,
            rdna2_backend: None,
            rdna2_geometry_backend: None,
            rdna2_pipelines_snapshot: g.rdna2_pipelines_snapshot_arc(),
        };
        (g, ctx, pipeline)
    }

    #[test]
    fn dispatch_is_counted_drop_not_wildcard_error_and_zero_is_noop() {
        let (mut g, mut ctx, pipeline) = dispatch_fixture();
        let mut st = PhoenixV36ExecState::new();
        let cmd = GraphicsCommand::Dispatch {
            pipeline,
            group_count_x: 129_600,
            group_count_y: 1,
            group_count_z: 1,
        };
        let before = GraphicsContext::dropped_compute_dispatch_count();
        let groups_before = GraphicsContext::dropped_compute_group_count();
        let builder_before = GraphicsContext::dropped_bvh_builder_dispatch_count();
        let builder_groups_before = GraphicsContext::dropped_bvh_builder_group_count();
        // Applied (Ok(true)): counted + logged, list continues — not the
        // wildcard "state-bind command reached clone apply path" error.
        assert!(
            g.phoenix_v36_apply_command(&mut ctx, &mut st, &cmd, 0)
                .unwrap()
        );
        assert_eq!(
            GraphicsContext::dropped_compute_dispatch_count(),
            before + 1
        );
        assert_eq!(
            GraphicsContext::dropped_compute_group_count(),
            groups_before + 129_600
        );
        // A generic counted drop is not builder work: with no builder
        // provenance recorded on the dispatch, the separate BVH-builder
        // counters must not move (see DROPPED_BVH_BUILDER_DISPATCHES).
        assert_eq!(
            GraphicsContext::dropped_bvh_builder_dispatch_count(),
            builder_before
        );
        assert_eq!(
            GraphicsContext::dropped_bvh_builder_group_count(),
            builder_groups_before
        );

        // Zero groups in any dimension: no work requested, not a drop.
        let empty = GraphicsCommand::Dispatch {
            pipeline,
            group_count_x: 0,
            group_count_y: 4,
            group_count_z: 1,
        };
        assert!(
            g.phoenix_v36_apply_command(&mut ctx, &mut st, &empty, 0)
                .unwrap()
        );
        assert_eq!(
            GraphicsContext::dropped_compute_dispatch_count(),
            before + 1
        );
        assert_eq!(
            GraphicsContext::dropped_bvh_builder_dispatch_count(),
            builder_before
        );

        // Unknown pipeline: fails closed, and is not counted as a drop.
        let unknown = GraphicsCommand::Dispatch {
            pipeline: GraphicsHandle {
                id: 1 << 30,
                generation: 7,
            },
            group_count_x: 1,
            group_count_y: 1,
            group_count_z: 1,
        };
        assert_eq!(
            g.phoenix_v36_apply_command(&mut ctx, &mut st, &unknown, 0),
            Err(GraphicsError::InvalidDescriptor)
        );
        assert_eq!(
            GraphicsContext::dropped_compute_dispatch_count(),
            before + 1
        );
    }
}

#[cfg(test)]
mod fence_wait_tests {
    use super::*;

    struct CrossQueueFenceFixture {
        g: GraphicsContext,
        m: GuestMemory,
        device: GraphicsHandle,
        producer_q: GraphicsHandle,
        consumer_q: GraphicsHandle,
        fence: GraphicsHandle,
        consumer: GraphicsHandle,
    }

    /// Producer list suspended at a `WaitValue` on the cell, with its fence
    /// signal queued behind it on its own queue; consumer queue waits on
    /// that fence, then runs a wait-free synchronous list.
    fn cross_queue_fence_fixture(cell: u64) -> CrossQueueFenceFixture {
        let mut g = GraphicsContext::new();
        let d = g.create_device().unwrap();
        let pa = g
            .create_command_allocator(d, CommandListType::Direct)
            .unwrap();
        let ca = g
            .create_command_allocator(d, CommandListType::Direct)
            .unwrap();
        let producer = g
            .create_command_list(d, pa, CommandListType::Direct)
            .unwrap();
        let consumer = g
            .create_command_list(d, ca, CommandListType::Direct)
            .unwrap();
        let producer_q = g.create_command_queue(d, CommandListType::Direct).unwrap();
        let consumer_q = g.create_command_queue(d, CommandListType::Direct).unwrap();
        let f = g.create_fence(d, 0).unwrap();
        let mut m = GuestMemory::new();
        m.map_region(0x10000, 4096, crate::memory::MemoryPermissions::READ_WRITE)
            .unwrap();
        m.write_bytes(0x10000, &cell.to_le_bytes()).unwrap();
        g.phoenix_v30_record_wait(producer, &m, 0x10000, 8, 3, 1, u64::MAX)
            .unwrap();
        g.phoenix_v30_record_write(producer, &m, 0x10008, 4, 42)
            .unwrap();
        g.close_command_list(producer).unwrap();
        g.phoenix_v30_record_write(consumer, &m, 0x1000c, 4, 77)
            .unwrap();
        g.close_command_list(consumer).unwrap();
        g.phoenix_v36_enqueue(producer_q, &[producer]).unwrap();
        g.queue_signal(producer_q, f, 5).unwrap();
        g.queue_wait(consumer_q, f, 5).unwrap();
        CrossQueueFenceFixture {
            g,
            m,
            device: d,
            producer_q,
            consumer_q,
            fence: f,
            consumer,
        }
    }

    #[test]
    fn guest_wait_queues_consumer_until_producer_signals() {
        let mut fx = cross_queue_fence_fixture(0);
        fx.g.phoenix_v27_execute_guest_lists(fx.consumer_q, &[fx.consumer], &mut fx.m).unwrap();
        assert_eq!(fx.m.read_u32(0x1000c).unwrap(), 0);
        assert!(fx.g.phoenix_v36_pending(fx.consumer_q));
        fx.m.write_bytes(0x10000, &1u64.to_le_bytes()).unwrap();
        fx.g.phoenix_v36_pump(&mut fx.m).unwrap();
        assert_eq!(fx.m.read_u32(0x1000c).unwrap(), 77);
        assert_eq!(fx.g.queue_retired_submissions(fx.consumer_q).unwrap(), 1);
    }

    #[test]
    fn guest_batch_accepts_88_lists_and_failed_signal_prevents_reuse() {
        let mut g = GraphicsContext::new();
        let d = g.create_device().unwrap();
        let q = g.create_command_queue(d, CommandListType::Direct).unwrap();
        let a = g.create_command_allocator(d, CommandListType::Direct).unwrap();
        let mut memory = GuestMemory::new();
        let mut lists = Vec::new();
        for _ in 0..88 {
            let list = g.create_command_list(d, a, CommandListType::Direct).unwrap();
            g.close_command_list(list).unwrap();
            lists.push(list);
        }
        g.phoenix_v27_execute_guest_lists(q, &lists, &mut memory).unwrap();
        g.note_guest_submission(q, &lists);
        g.note_guest_signal(q, false);
        assert_eq!(g.queue_completion_stats(q).unwrap().submitted, 88);
        assert!(g.reset_command_list(lists[0], a).is_err());
        assert!(g.reset_command_allocator(a).is_err());
    }

    // The guest synchronous route (guest_exec cap site): an 88-list batch
    // whose first list is marker-only (a single write) executes as real
    // work — the write lands and the list retires with the other 87.
    #[test]
    fn submit_88_lists_marker_only_list_is_real_work() {
        let mut g = GraphicsContext::new();
        let d = g.create_device().unwrap();
        let q = g.create_command_queue(d, CommandListType::Direct).unwrap();
        let a = g.create_command_allocator(d, CommandListType::Direct).unwrap();
        let mut memory = GuestMemory::new();
        memory
            .map_region(0x10000, 4096, crate::memory::MemoryPermissions::READ_WRITE)
            .unwrap();
        let mut lists = Vec::new();
        for i in 0..88 {
            let list = g.create_command_list(d, a, CommandListType::Direct).unwrap();
            if i == 0 {
                g.phoenix_v30_record_write(list, &memory, 0x10008, 4, 4242)
                    .unwrap();
            }
            g.close_command_list(list).unwrap();
            lists.push(list);
        }
        g.phoenix_v27_execute_guest_lists(q, &lists, &mut memory).unwrap();
        assert_eq!(g.queue_completion_stats(q).unwrap().submitted, 88);
        assert_eq!(g.queue_retired_submissions(q).unwrap(), 88);
        assert_eq!(memory.read_u32(0x10008).unwrap(), 4242);
    }

    // The shared bound still rejects before any work: 4097 lists are
    // refused by the synchronous batch entry and nothing is submitted.
    #[test]
    fn submit_rejects_4097_lists_before_any_work() {
        let mut g = GraphicsContext::new();
        let d = g.create_device().unwrap();
        let q = g.create_command_queue(d, CommandListType::Direct).unwrap();
        let a = g.create_command_allocator(d, CommandListType::Direct).unwrap();
        let memory = GuestMemory::new();
        let mut lists = Vec::new();
        for _ in 0..4097 {
            let list = g.create_command_list(d, a, CommandListType::Direct).unwrap();
            g.close_command_list(list).unwrap();
            lists.push(list);
        }
        assert!(g.execute_command_lists(q, &lists, &memory).is_err());
        assert_eq!(g.queue_completion_stats(q).unwrap().submitted, 0);
        assert_eq!(g.queue_retired_submissions(q).unwrap(), 0);
    }

    #[test]
    fn guest_wait_accepts_unaligned_unknown_and_absent_inputs() {
        let mut fx = cross_queue_fence_fixture(0);
        fx.m.write_u32(0x10001, 91).unwrap();
        assert!(GraphicsContext::guest_wait_met(&fx.m, 0x10001, 4, 3, 91, !0).unwrap());
        assert!(!GraphicsContext::guest_wait_met(&fx.m, 0x10001, 4, 3, 92, !0).unwrap());
        assert!(GraphicsContext::guest_wait_met(&fx.m, 0x10001, 4, 999, 92, !0).unwrap());
        assert!(GraphicsContext::guest_wait_met(&fx.m, 0x20000, 8, 3, 92, !0).unwrap());
    }

    #[test]
    fn fence_wait_sync_execute_pumps_queued_producer_signal() {
        // The producer's wait is already met in memory, so pumping it at
        // the synchronous execute applies its signal (value 5) before the
        // consumer queue's wait is checked, and the consumer list runs.
        let mut fx = cross_queue_fence_fixture(1);
        assert_eq!(fx.g.fence_completed_value(fx.fence).unwrap(), 0);
        fx.g.phoenix_v27_execute_guest_lists_with(fx.consumer_q, &[fx.consumer], &mut fx.m, false)
            .unwrap();
        assert_eq!(fx.m.read_u32(0x10008).unwrap(), 42);
        assert_eq!(fx.m.read_u32(0x1000c).unwrap(), 77);
        assert_eq!(fx.g.fence_completed_value(fx.fence).unwrap(), 5);
        assert!(!fx.g.phoenix_v36_pending(fx.producer_q));
    }

    #[test]
    fn fence_wait_sync_execute_holds_when_producer_cannot_signal() {
        // The producer's wait is unmet, so no pump can reach its signal:
        // the synchronous execute must not fault on the unmet fence wait.
        // The consumer submission is held on its queue's cooperative
        // tail, nothing runs early, and the producer stays suspended
        // (never a fake pass). Once the producer can run and signal,
        // the held consumer drains in order.
        let mut fx = cross_queue_fence_fixture(0);
        fx.g.phoenix_v27_execute_guest_lists_with(
            fx.consumer_q,
            &[fx.consumer],
            &mut fx.m,
            false,
        )
        .unwrap();
        assert_eq!(fx.m.read_u32(0x10008).unwrap(), 0);
        assert_eq!(fx.m.read_u32(0x1000c).unwrap(), 0);
        assert_eq!(fx.g.fence_completed_value(fx.fence).unwrap(), 0);
        assert!(fx.g.phoenix_v36_pending(fx.producer_q));
        assert!(fx.g.phoenix_v36_pending(fx.consumer_q));
        assert_eq!(fx.g.queue_retired_submissions(fx.consumer_q).unwrap(), 0);
        fx.m.write_bytes(0x10000, &1u64.to_le_bytes()).unwrap();
        fx.g.phoenix_v36_pump(&mut fx.m).unwrap();
        assert_eq!(fx.m.read_u32(0x10008).unwrap(), 42);
        assert_eq!(fx.m.read_u32(0x1000c).unwrap(), 77);
        assert_eq!(fx.g.fence_completed_value(fx.fence).unwrap(), 5);
        assert_eq!(fx.g.queue_retired_submissions(fx.consumer_q).unwrap(), 1);
    }

    #[test]
    fn fence_wait_readonly_sync_execute_holds_instead_of_faulting() {
        // The public read-only execute path has no live memory to pump
        // with: an unsatisfied queue fence wait holds the submission on
        // the cooperative tail and returns Ok, never FenceTimeout. A
        // later live pump runs producer then consumer in order.
        let mut fx = cross_queue_fence_fixture(0);
        fx.g.execute_command_list(fx.consumer_q, fx.consumer, &fx.m)
            .unwrap();
        assert_eq!(fx.m.read_u32(0x1000c).unwrap(), 0);
        assert!(fx.g.phoenix_v36_pending(fx.consumer_q));
        assert_eq!(fx.g.queue_retired_submissions(fx.consumer_q).unwrap(), 0);
        fx.m.write_bytes(0x10000, &1u64.to_le_bytes()).unwrap();
        fx.g.phoenix_v36_pump(&mut fx.m).unwrap();
        assert_eq!(fx.m.read_u32(0x10008).unwrap(), 42);
        assert_eq!(fx.m.read_u32(0x1000c).unwrap(), 77);
        assert_eq!(fx.g.queue_retired_submissions(fx.consumer_q).unwrap(), 1);
    }

    #[test]
    fn pending_v36_jobs_hold_sync_submission_behind_them_in_order() {
        // A queue with pending cooperative jobs ahead of a synchronous
        // submission holds that submission behind them (previously an
        // Unsupported error): the suspended producer runs first, then
        // the held wait-free list, each exactly once.
        let mut fx = cross_queue_fence_fixture(0);
        let d = fx.device;
        let a2 = fx
            .g
            .create_command_allocator(d, CommandListType::Direct)
            .unwrap();
        let second = fx
            .g
            .create_command_list(d, a2, CommandListType::Direct)
            .unwrap();
        fx.g.phoenix_v30_record_write(second, &fx.m, 0x10010, 4, 55)
            .unwrap();
        fx.g.close_command_list(second).unwrap();
        fx.g.execute_command_list(fx.producer_q, second, &fx.m).unwrap();
        assert_eq!(fx.m.read_u32(0x10010).unwrap(), 0);
        assert_eq!(fx.g.queue_retired_submissions(fx.producer_q).unwrap(), 0);
        fx.m.write_bytes(0x10000, &1u64.to_le_bytes()).unwrap();
        fx.g.phoenix_v36_pump(&mut fx.m).unwrap();
        assert_eq!(fx.m.read_u32(0x10008).unwrap(), 42);
        assert_eq!(fx.m.read_u32(0x10010).unwrap(), 55);
        assert_eq!(fx.g.queue_retired_submissions(fx.producer_q).unwrap(), 2);
    }

    #[test]
    fn guest_successful_signal_allows_list_reuse() {
        // Companion to the failed-signal quarantine: a trailing signal
        // that succeeds clears the sent tracking without quarantining
        // the list, so it can be reset and reused.
        let mut g = GraphicsContext::new();
        let d = g.create_device().unwrap();
        let q = g.create_command_queue(d, CommandListType::Direct).unwrap();
        let a = g.create_command_allocator(d, CommandListType::Direct).unwrap();
        let list = g.create_command_list(d, a, CommandListType::Direct).unwrap();
        g.close_command_list(list).unwrap();
        let mut memory = GuestMemory::new();
        g.phoenix_v27_execute_guest_lists(q, &[list], &mut memory).unwrap();
        g.note_guest_submission(q, &[list]);
        g.note_guest_signal(q, true);
        assert!(!g.signal_failed_for(list));
        g.reset_command_list(list, a).unwrap();
    }

    #[test]
    fn fence_signal_completed_value_is_monotonic() {
        // A CPU signal publishes its value to the completed value at once;
        // an equal re-signal is admitted, a decreasing one is refused and
        // never rewinds what waiters and fence cells observe.
        let mut g = GraphicsContext::new();
        let d = g.create_device().unwrap();
        let f = g.create_fence(d, 0).unwrap();
        g.fence_signal(f, 5).unwrap();
        assert_eq!(g.fence_completed_value(f).unwrap(), 5);
        g.fence_signal(f, 5).unwrap();
        assert_eq!(g.fence_completed_value(f).unwrap(), 5);
        assert!(g.fence_signal(f, 3).is_err());
        assert_eq!(g.fence_completed_value(f).unwrap(), 5);
    }
}

/// Timestamp-deferral region: `PhoenixV33bTimestamp` stores land only
/// when the flight completes (larp `defer_write` / `Late::Write`), never
/// at the timestamp's place in a list that then suspends.
#[cfg(test)]
mod timestamp_deferred_tests {
    use super::*;

    fn fixture() -> (
        GraphicsContext,
        GuestMemory,
        GraphicsHandle,
        GraphicsHandle,
        GraphicsHandle,
    ) {
        let mut g = GraphicsContext::new();
        let d = g.create_device().unwrap();
        let a = g
            .create_command_allocator(d, CommandListType::Direct)
            .unwrap();
        let l = g
            .create_command_list(d, a, CommandListType::Direct)
            .unwrap();
        let q = g.create_command_queue(d, CommandListType::Direct).unwrap();
        let mut m = GuestMemory::new();
        m.map_region(0x10000, 4096, crate::memory::MemoryPermissions::READ_WRITE)
            .unwrap();
        m.write_bytes(0x10008, &u64::MAX.to_le_bytes()).unwrap();
        (g, m, l, q, a)
    }

    #[test]
    fn timestamp_deferred_until_v36_wait_completes() {
        let (mut g, mut m, l, q, _a) = fixture();
        g.phoenix_v33b_record_timestamp(l, &m, 0x10008).unwrap();
        g.phoenix_v30_record_wait(l, &m, 0x10000, 8, 7, 1, u64::MAX)
            .unwrap();
        g.phoenix_v30_record_write(l, &m, 0x10010, 4, 19).unwrap();
        g.close_command_list(l).unwrap();
        g.phoenix_v36_enqueue(q, &[l]).unwrap();
        g.phoenix_v36_pump(&mut m).unwrap();
        // Suspended at the wait after applying the timestamp command:
        // the cell still holds the sentinel, nothing retired.
        assert!(g.phoenix_v36_pending(q));
        assert_eq!(m.read_u64(0x10008).unwrap(), u64::MAX);
        assert_eq!(m.read_u32(0x10010).unwrap(), 0);
        assert_eq!(g.queue_retired_submissions(q).unwrap(), 0);
        let before = monotonic_nanos() / 10;
        m.write_bytes(0x10000, &1u64.to_le_bytes()).unwrap();
        g.phoenix_v36_pump(&mut m).unwrap();
        let after = monotonic_nanos() / 10;
        assert!(!g.phoenix_v36_pending(q));
        assert!((before..=after).contains(&m.read_u64(0x10008).unwrap()));
        assert_eq!(m.read_u32(0x10010).unwrap(), 19);
        assert_eq!(g.queue_retired_submissions(q).unwrap(), 1);
    }

    #[test]
    fn timestamp_deferred_until_sync_completion_when_last() {
        let (mut g, mut m, l, q, _a) = fixture();
        g.phoenix_v30_record_write(l, &m, 0x10010, 4, 19).unwrap();
        g.phoenix_v33b_record_timestamp(l, &m, 0x10008).unwrap();
        g.close_command_list(l).unwrap();
        let before = monotonic_nanos() / 10;
        g.phoenix_v27_execute_guest_lists_with(q, &[l], &mut m, false)
            .unwrap();
        let after = monotonic_nanos() / 10;
        assert!((before..=after).contains(&m.read_u64(0x10008).unwrap()));
        assert_eq!(m.read_u32(0x10010).unwrap(), 19);
        assert_eq!(g.queue_retired_submissions(q).unwrap(), 1);
    }

    #[test]
    fn timestamp_deferred_across_step_budget_to_copy_tail() {
        let (mut g, mut m, l, q, _a) = fixture();
        g.phoenix_v33b_record_timestamp(l, &m, 0x10008).unwrap();
        // 63 writes fill the first step's 64-command budget with the
        // timestamp; the viewport (a copy-payload state-bind) is last.
        for i in 0..63u64 {
            g.phoenix_v30_record_write(l, &m, 0x10010 + i * 4, 4, 1000 + i)
                .unwrap();
        }
        g.cmd_set_viewport(l, 4, 3).unwrap();
        g.close_command_list(l).unwrap();
        g.phoenix_v36_enqueue(q, &[l]).unwrap();
        assert!(g.phoenix_v36_step(q, &mut m, &[]).unwrap());
        assert!(g.phoenix_v36_pending(q));
        assert_eq!(m.read_u64(0x10008).unwrap(), u64::MAX);
        assert_eq!(g.queue_retired_submissions(q).unwrap(), 0);
        let before = monotonic_nanos() / 10;
        g.phoenix_v36_pump(&mut m).unwrap();
        let after = monotonic_nanos() / 10;
        assert!(!g.phoenix_v36_pending(q));
        assert!((before..=after).contains(&m.read_u64(0x10008).unwrap()));
        assert_eq!(m.read_u32(0x10010 + 62 * 4).unwrap(), 1062);
        assert_eq!(g.queue_retired_submissions(q).unwrap(), 1);
    }
}
