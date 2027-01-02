// Pool of reusable MRT seed buffers for `render_color_set_with_guest_memory`.
// A seed is a full-frame copy of its target (33,177,600 bytes per RGBA8
// attachment at 3840x2160); allocating one per attachment per draw meant a
// large mmap/munmap pair plus a zero-fill that the seed copy immediately
// overwrote. Buffers are returned at their filled length, so a same-size
// reuse needs no zeroing: `mrt_seed_take` only truncates or extends to the
// requested size, and every byte is then overwritten by the seed fill
// (shadow copy or guest-backing read) before the render callback sees it.
// Thread-local because execution state has no scratch field for this and
// the pool is only a cache: dropping it simply loses reuse.
thread_local! {
    static MRT_SEED_POOL: std::cell::RefCell<Vec<Vec<u8>>> =
        std::cell::RefCell::new(Vec::new());
}

/// Cap on pooled seed buffers (two maximal 8-attachment MRT draws).
const MRT_SEED_POOL_MAX: usize = 16;

// Retained root-signature scratch for the V36 vertex-pulling draw. Every draw
// reads a prefix of the live root SRV into a temporary buffer; keeping that
// allocation on the thread avoids a fresh zeroed allocation per draw. The
// buffer is only scratch: the read fills every byte before it is observed, so
// reuse never exposes stale data. Reentrancy is safe because the buffer is
// taken out of the thread-local for the duration of the read, so a nested draw
// on the same thread allocates its own.
thread_local! {
    static ROOT_SCRATCH: std::cell::RefCell<Vec<u8>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

/// Largest root scratch retained between draws. The common prefix read is
/// 256 KiB; a full-extent fallback read can be much larger and is dropped
/// instead of pinned for the life of the thread.
const MAX_RETAINED_ROOT_SCRATCH: usize = 1024 * 1024;

/// Run `f` with the retained root scratch, then return it for reuse unless a
/// nested draw already retained one or it exceeds the retention cap.
fn with_root_scratch<R>(f: impl FnOnce(&mut Vec<u8>) -> R) -> R {
    let mut scratch = ROOT_SCRATCH.with_borrow_mut(std::mem::take);
    scratch.clear();
    let result = f(&mut scratch);
    scratch.clear();
    ROOT_SCRATCH.with_borrow_mut(|slot| {
        if slot.is_empty()
            && slot.capacity() == 0
            && scratch.capacity() <= MAX_RETAINED_ROOT_SCRATCH
        {
            *slot = scratch;
        }
    });
    result
}

/// Take a seed buffer of `size` bytes, preferring the smallest pooled buffer
/// that already fits; otherwise allocate.
fn mrt_seed_take(size: usize) -> Vec<u8> {
    let pooled = MRT_SEED_POOL.with(|pool| {
        let mut pool = pool.borrow_mut();
        let best = pool
            .iter()
            .enumerate()
            .filter(|(_, buf)| buf.capacity() >= size)
            .min_by_key(|(_, buf)| buf.capacity())
            .map(|(index, _)| index);
        best.map(|index| pool.swap_remove(index))
    });
    let mut seed = pooled.unwrap_or_default();
    // No-op when a returned buffer already has this length; extends with
    // zeros (overwritten by the fill) only for a smaller pooled buffer.
    seed.resize(size, 0);
    seed
}

/// Bound first-time pipeline compilation process-wide, narrowly.
///
/// History: this was a plain serial `Mutex` around every compiler
/// callback. The Wine reference launcher PR #24 (the Wine reference launcher) measured the parallel
/// form of Metal shader conversion: handing ~3000 early pipelines to
/// workers at once made the Metal Shader Converter return damaged
/// libraries, with ~1150 pipelines refused (`Failed to materializeAll`,
/// unlowered `air.sample_`) and a black screen; one conversion at a
/// time brought refused pipelines to 0.
///
/// The split now applied here is based on what each callback actually
/// does (verified at the install sites in the runner): five of the six
/// gated invocations in this file run only the pure-CPU RDNA→MSL
/// translation in `xenora-shader` (decode/lift/emit over owned inputs;
/// its translation cache is a `Mutex` held only for lookup/insert, never
/// across a compile). That work is parallel-safe by construction and
/// is now bounded-parallel instead of serialized. The sixth (the V43
/// stage compiler) additionally prepares a Metal pipeline; its
/// Metal-touching phases stay bounded inside `xenora-metal`:
/// `newLibraryWithSource` on a library-cache miss runs under a bounded
/// compile semaphore (`with_serial_library_compile` in `archive.rs`,
/// default two overlapping compiles, `XENORA_PSO_SERIAL_COMPILE=1`
/// restores the former one-at-a-time gate), archive searches hold the
/// per-shard lock, archive hits probe unthrottled, and miss builds take
/// a bounded semaphore.
///
/// Environment (`XENORA_PSO_SERIAL_COMPILE`, latched on first use):
/// unset/other = bounded (permits below); `1` = the legacy fully
/// serial gate (one permit); `0` = the legacy unbounded parallel path
/// (also disables the Metal-side serial library gate). The bounded
/// override is `XENORA_PSO_COMPILE_PARALLELISM` (1..=16; anything else
/// falls back to the default formula). The gate is non-reentrant — a
/// compiler callback must not create a pipeline on the same thread.
const PSO_COMPILE_PERMIT_MAX: usize = 16;

/// Pure permits table for the PSO compile semaphore, factored out of
/// the environment read so tests can pin it. Mirrors the prewarm pool's
/// worker-count formula (`slot86_prewarm_worker_count_for` in
/// `pso.rs`: `min(parallelism - 2, 6)`, floor 2) so the compile bounds
/// downstream of the pool do not strangle a pool sized for six.
fn pso_compile_permits_for(
    serial: Option<&str>,
    override_env: Option<&str>,
    parallelism: usize,
) -> usize {
    match serial {
        Some("0") => usize::MAX,
        Some("1") => 1,
        _ => match override_env.and_then(|value| value.parse::<usize>().ok()) {
            Some(permits @ 1..=PSO_COMPILE_PERMIT_MAX) => permits,
            _ => parallelism.saturating_sub(2).clamp(2, 6),
        },
    }
}

fn pso_compile_permits() -> usize {
    static PERMITS: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *PERMITS.get_or_init(|| {
        let parallelism = std::thread::available_parallelism().map_or(2, |count| count.get());
        pso_compile_permits_for(
            std::env::var("XENORA_PSO_SERIAL_COMPILE").ok().as_deref(),
            std::env::var("XENORA_PSO_COMPILE_PARALLELISM")
                .ok()
                .as_deref(),
            parallelism,
        )
    })
}

/// Counting semaphore bounding concurrent compiler-callback runs.
/// `usize::MAX` permits means unbounded (acquire never blocks).
struct PsoCompileSemaphore {
    available: std::sync::Mutex<usize>,
    released: std::sync::Condvar,
    unbounded: bool,
}
struct PsoCompilePermit<'a> {
    semaphore: Option<&'a PsoCompileSemaphore>,
}

impl PsoCompileSemaphore {
    fn new(permits: usize) -> Self {
        Self {
            available: std::sync::Mutex::new(if permits == usize::MAX { 0 } else { permits }),
            released: std::sync::Condvar::new(),
            unbounded: permits == usize::MAX,
        }
    }

    fn acquire(&self) -> PsoCompilePermit<'_> {
        if self.unbounded {
            return PsoCompilePermit { semaphore: None };
        }
        let mut available = self
            .available
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        while *available == 0 {
            available = self
                .released
                .wait(available)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
        }
        *available -= 1;
        PsoCompilePermit {
            semaphore: Some(self),
        }
    }

    #[cfg(test)]
    fn available(&self) -> usize {
        *self
            .available
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

impl Drop for PsoCompilePermit<'_> {
    fn drop(&mut self) {
        if let Some(semaphore) = self.semaphore {
            let mut available = semaphore
                .available
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            *available += 1;
            drop(available);
            semaphore.released.notify_one();
        }
    }
}

static PSO_COMPILE_SEMAPHORE: std::sync::OnceLock<PsoCompileSemaphore> = std::sync::OnceLock::new();

fn pso_compile_semaphore() -> &'static PsoCompileSemaphore {
    PSO_COMPILE_SEMAPHORE.get_or_init(|| PsoCompileSemaphore::new(pso_compile_permits()))
}

// SLOT86 gate stopwatch: invocations of the bounded compile gate, time
// spent waiting for a permit, and time spent holding one (the compile
// itself), with the worst hold. Read by the `[SLOT86-LIVE]` milestone
// (`pso.rs`) so a run log attributes compiler-callback cost to queueing
// behind the gate versus actual compilation. Relaxed atomics only; no
// decision reads them.
static PSO_GATE_WAITS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static PSO_GATE_WAIT_NS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static PSO_GATE_HOLD_NS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static PSO_GATE_HOLD_MAX_NS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn pso_gate_ns_of(elapsed: std::time::Duration) -> u64 {
    elapsed.as_nanos().min(u128::from(u64::MAX)) as u64
}

/// `(waits, wait_ns, hold_ns, hold_max_ns)` for the bounded PSO compile
/// gate (see the statics above).
pub(crate) fn pso_compile_gate_stats() -> (u64, u64, u64, u64) {
    use std::sync::atomic::Ordering::Relaxed;
    (
        PSO_GATE_WAITS.load(Relaxed),
        PSO_GATE_WAIT_NS.load(Relaxed),
        PSO_GATE_HOLD_NS.load(Relaxed),
        PSO_GATE_HOLD_MAX_NS.load(Relaxed),
    )
}

/// Runs one compiler-callback invocation under the bounded PSO compile
/// semaphore (see the gate note above). Poison recovers into the
/// semaphore instead of falling back to unbounded compilation: a
/// panicked compile must not reopen the race.
fn with_bounded_pso_compile<T>(compile: impl FnOnce() -> T) -> T {
    use std::sync::atomic::Ordering::Relaxed;
    let queued = std::time::Instant::now();
    let _permit = pso_compile_semaphore().acquire();
    let waited_ns = pso_gate_ns_of(queued.elapsed());
    PSO_GATE_WAITS.fetch_add(1, Relaxed);
    PSO_GATE_WAIT_NS.fetch_add(waited_ns, Relaxed);
    let started = std::time::Instant::now();
    let result = compile();
    let held_ns = pso_gate_ns_of(started.elapsed());
    PSO_GATE_HOLD_NS.fetch_add(held_ns, Relaxed);
    PSO_GATE_HOLD_MAX_NS.fetch_max(held_ns, Relaxed);
    result
}

/// Return a dead seed buffer to the pool for the next draw, length preserved.
fn mrt_seed_return(buf: Vec<u8>) {
    if buf.is_empty() {
        return;
    }
    MRT_SEED_POOL.with(|pool| {
        let mut pool = pool.borrow_mut();
        if matches!(
            crate::dbt_pressure::observed_pressure(),
            "warning" | "critical"
        ) {
            pool.clear();
            return;
        }
        if pool.len() < MRT_SEED_POOL_MAX
            && pool
                .iter()
                .map(Vec::capacity)
                .sum::<usize>()
                .saturating_add(buf.capacity())
                <= 64 << 20
        {
            pool.push(buf);
        }
    });
}

// One process-wide allowance for replaceable pipeline data and frame history.
// The latest frame and live guest handles are required state, not cache entries.
pub(crate) const GRAPHICS_CACHE_LIMIT: usize = 256 << 20;
static GRAPHICS_CACHE_BYTES: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

#[derive(Default)]
pub(crate) struct GraphicsCacheCharge(usize);

impl GraphicsCacheCharge {
    pub(crate) const fn new() -> Self {
        Self(0)
    }

    pub(crate) fn resize(&mut self, bytes: usize) -> bool {
        use std::sync::atomic::Ordering::Relaxed;
        if GRAPHICS_CACHE_BYTES
            .try_update(Relaxed, Relaxed, |used| {
                let next = (used - self.0).checked_add(bytes)?;
                (next <= GRAPHICS_CACHE_LIMIT || bytes <= self.0).then_some(next)
            })
            .is_err()
        {
            return false;
        }
        self.0 = bytes;
        true
    }
}

impl Drop for GraphicsCacheCharge {
    fn drop(&mut self) {
        GRAPHICS_CACHE_BYTES.fetch_sub(self.0, std::sync::atomic::Ordering::Relaxed);
    }
}

pub(crate) fn graphics_cache_digest(bytes: &[u8]) -> Vec<u8> {
    use sha2::Digest;
    sha2::Sha256::digest(bytes).to_vec()
}

/// Streaming form of `graphics_cache_digest`: digests the concatenation
/// of `parts` without first copying them into one contiguous buffer.
/// The result is identical to `graphics_cache_digest` over the
/// concatenated bytes; only the copying is avoided.
pub(crate) fn graphics_cache_digest_parts(parts: &[&[u8]]) -> Vec<u8> {
    use sha2::Digest;
    let mut hasher = sha2::Sha256::new();
    for part in parts {
        hasher.update(part);
    }
    hasher.finalize().to_vec()
}

type PipelineMap = HashMap<GraphicsHandle, Arc<Rdna2PipelineEntry>>;

// Guest handles are live objects, never eviction candidates. The index only
// provides reuse and cannot keep a destroyed pipeline or Metal state alive.
#[derive(Default)]
struct PipelineRegistry {
    entries: PipelineMap,
    shared: HashMap<u64, (std::sync::Weak<CompiledRdna2Pipeline>, usize)>,
    charged: usize,
    prepared_bytes: usize,
}

impl std::ops::Deref for PipelineRegistry {
    type Target = PipelineMap;
    fn deref(&self) -> &Self::Target {
        &self.entries
    }
}

impl PipelineRegistry {
    const BUDGET: usize = 32 * 1024 * 1024;

    fn intern(&mut self, value: CompiledRdna2Pipeline) -> Arc<CompiledRdna2Pipeline> {
        use std::hash::{Hash, Hasher};
        let mut hash = std::collections::hash_map::DefaultHasher::new();
        // Content id of the MSL, memoized by allocation and shared with the
        // prepare path's key (see `archive::msl_content_id_cached` in
        // `xenora-metal`): one 32-byte hash instead of a SipHash over the
        // whole source on every intern.
        xenora_metal::archive::msl_content_id_cached(&value.msl).hash(&mut hash);
        value.uses_textures.hash(&mut hash);
        // The runner's V44/V36 compilers store the identical `Arc<str>`
        // allocation in both `msl` and `prepared_desc.msl`. Hashing the
        // descriptor wholesale therefore re-hashed the full MSL source a
        // second time on every intern (tens of thousands of prewarm
        // compiles). When the descriptor's MSL is that same allocation it
        // is already covered by the `value.msl` hash above, so hash only
        // the descriptor's remaining fields (in declaration order, with
        // the `Some` discriminant the derived `Option` hash would have
        // written). A distinct descriptor allocation is hashed in full,
        // preserving the derived-hash equality relation up to the
        // allocation-shape split noted below: two content-identical
        // values whose descriptor/compiled MSL allocations differ in
        // sharing shape can land on different keys and simply miss dedup
        // (a duplicated intern entry, never a wrong merge -- the full
        // equality check below still guards every hit).
        match &value.prepared_desc {
            None => false.hash(&mut hash),
            Some(desc) => {
                true.hash(&mut hash);
                if !Arc::ptr_eq(&desc.msl, &value.msl) {
                    desc.msl.hash(&mut hash);
                }
                desc.expected_fragment_slots.hash(&mut hash);
                desc.entries.hash(&mut hash);
                desc.color_formats.hash(&mut hash);
                desc.depth_format.hash(&mut hash);
                desc.sample_count.hash(&mut hash);
                desc.attachments.hash(&mut hash);
            }
        }
        let key = hash.finish();
        if let Some((weak, _)) = self.shared.get(&key)
            && let Some(old) = weak.upgrade()
            && old.msl == value.msl
            && old.uses_textures == value.uses_textures
            && old.prepared_desc == value.prepared_desc
            && match (&old.prepared, &value.prepared) {
                (None, None) => true,
                (Some(a), Some(b)) => Arc::ptr_eq(a, b),
                _ => false,
            }
        {
            return old;
        }
        let value = Arc::new(value);
        let charge = value
            .msl
            .len()
            .saturating_add(std::mem::size_of::<CompiledRdna2Pipeline>())
            .saturating_add(std::mem::size_of::<(
                u64,
                (std::sync::Weak<CompiledRdna2Pipeline>, usize),
            )>());
        if charge <= Self::BUDGET {
            // Evict only enough `Weak` dedup entries to fit the new one.
            // Clearing the whole index discarded every hot pipeline's
            // sharing at once: the next identical pipeline then built a
            // fresh `CompiledRdna2Pipeline` (and re-prepared from source)
            // instead of reusing the retained Arc. Entries are `Weak`, so
            // eviction cannot free a pipeline a live handle still holds.
            while self.charged + charge > Self::BUDGET {
                let Some(victim) = self.shared.keys().next().cloned() else {
                    break;
                };
                let (_, evicted) = self
                    .shared
                    .remove(&victim)
                    .expect("victim key taken from the same map");
                self.charged = self.charged.saturating_sub(evicted);
            }
            if let Some((_, old)) = self.shared.insert(key, (Arc::downgrade(&value), charge)) {
                self.charged -= old;
            }
            self.charged += charge;
        }
        value
    }

    fn insert(&mut self, handle: GraphicsHandle, entry: Rdna2PipelineEntry<CompiledRdna2Pipeline>) {
        let compiled = entry.compiled.map(|value| self.intern(value));
        if let Some(c) = &compiled
            && c.prepared.is_some()
            && (entry.abi.is_some() || c.can_reprepare())
        {
            // Metal does not expose PSO allocation size. Charge retained
            // source bytes and cap the count via a minimum per-state charge.
            self.prepared_bytes = self.prepared_bytes.saturating_add(c.msl.len().max(16384));
        }
        self.entries.insert(
            handle,
            Arc::new(Rdna2PipelineEntry {
                compiled,
                device: entry.device,
                abi: entry.abi,
                phoenix_v44: entry.phoenix_v44,
                phoenix_v36_graphics: entry.phoenix_v36_graphics,
                phoenix_v27_roots: entry.phoenix_v27_roots,
            }),
        );
    }

    fn get_mut(&mut self, handle: &GraphicsHandle) -> Option<&mut Rdna2PipelineEntry> {
        self.entries.get_mut(handle).map(Arc::make_mut)
    }

    /// Cache a draw-time rebuilt compiled pipeline (see
    /// `phoenix_v36_draw_pulling`) back into the registry entry it was
    /// rebuilt for, identified by the entry allocation's address (the
    /// draw path holds only the cloned `Arc<Rdna2PipelineEntry>` from a
    /// snapshot, never the handle). Returns false without touching
    /// anything when no live entry matches (destroyed meanwhile).
    /// The rebuilt value is interned like any creation compile, and
    /// the prepared-state charge mirrors `insert`'s, so the
    /// present-boundary release accounting stays consistent. The
    /// caller bumps the pipelines version afterwards so snapshot
    /// caches stop serving the pre-rebuild entry.
    fn store_rebuilt_compiled(
        &mut self,
        entry_ptr: *const Rdna2PipelineEntry,
        rebuilt: CompiledRdna2Pipeline,
    ) -> bool {
        let Some(handle) = self
            .entries
            .iter()
            .find(|(_, e)| std::ptr::eq(Arc::as_ptr(e), entry_ptr))
            .map(|(handle, _)| *handle)
        else {
            return false;
        };
        let charge_entry = self.entries[&handle].abi.is_some() || rebuilt.can_reprepare();
        let interned = self.intern(rebuilt);
        if interned.prepared.is_some() && charge_entry {
            self.prepared_bytes = self
                .prepared_bytes
                .saturating_add(interned.msl.len().max(16384));
        }
        match self.get_mut(&handle) {
            Some(slot) => {
                slot.compiled = Some(interned);
                true
            }
            None => false,
        }
    }
}

impl GraphicsContext {
    /// Install the host's real Metal evaluator. No change to draw accounting.
    pub fn set_phoenix_v40_fragment_backend<F>(&mut self, backend: F)
    where
        F: Fn(
                &[u8],
                &crate::cci::V38FragmentSnapshot,
                &[u32],
                &[f32],
            ) -> Result<Vec<[f32; 4]>, GraphicsError>
            + Send
            + Sync
            + 'static,
    {
        self.phoenix_v40_fragment_backend = Some(Arc::new(backend));
    }

    /// Dispatch an explicitly supplied fragment wave using the immutable V38
    /// snapshot. Callers must recapture after changing guest resource contents.
    /// A successful evaluation is not a raster draw or a presented frame.
    pub fn phoenix_v40_evaluate_fragment(
        &self,
        code: &[u8],
        snapshot: &crate::cci::V38FragmentSnapshot,
        vgprs: &[u32],
        interpolated: &[f32],
    ) -> Result<Vec<[f32; 4]>, GraphicsError> {
        let abi = snapshot.abi().map_err(GraphicsError::BackendError)?;
        let expected = abi.runtime.base.invocations as usize;
        let evaluate = self
            .phoenix_v40_fragment_backend
            .as_ref()
            .ok_or(GraphicsError::NativeMetalRequired)?;
        let colors = evaluate(code, snapshot, vgprs, interpolated)?;
        if colors.len() != expected || colors.iter().flatten().any(|v| !v.is_finite()) {
            return Err(GraphicsError::BackendError(
                "V40 invalid fragment output".into(),
            ));
        }
        Ok(colors)
    }
    pub fn new() -> Self {
        // Contexts are identified by a process-unique word rather than their
        // address: process-wide caches keyed by context must not confuse a
        // dropped context with a later one that reuses its address.
        static NEXT_CONTEXT_IDENTITY: std::sync::atomic::AtomicU64 =
            std::sync::atomic::AtomicU64::new(1);
        Self {
            identity: NEXT_CONTEXT_IDENTITY
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed),
            phoenix_v16_msaa: HashMap::new(),
            phoenix_v16_msaa_factory: None,
            phoenix_v18_clear: None,
            phoenix_v369_alpha_read: None,
            phoenix_v370_bgra_write: None,
            phoenix_v368_resolve: None,
            phoenix_v36_8_draw_seq: 0,
            phoenix_v36_8_present_source: None,
            provisioned_dxil: None,
            rdna2_pipelines: PipelineRegistry::default(),
            rdna2_pipelines_version: 0,
            rdna2_snapshot_cache: None,
            swizzle_modes: HashMap::new(),
            address_r8_resources: Vec::new(),
            released_back_buffers: Vec::new(),
            rdna2_compiler: None,
            rdna2_renderer: None,
            phoenix_v36_graphics_compiler: None,
            phoenix_v36_6_color_clear: None,
            phoenix_v36_graphics_renderer: None,
            phoenix_v40_fragment_backend: None,
            phoenix_v43_stage_compiler: None,
            phoenix_v44_compiler: None,
            phoenix_v44_renderer: None,
            rdna2_abi_compiler: None,
            pipeline_prepare: None,
            rdna2_geometry_renderer: None,
            next_id: 1,
            devices: HashMap::new(),
            queues: HashMap::new(),
            fences: HashMap::new(),
            fence_events: Vec::new(),
            queue_completion_events: Vec::new(),
            native_fences: None,
            allocators: HashMap::new(),
            command_lists: HashMap::new(),
            deferred_executes: Vec::new(),
            recording_owner_teb: None,
            resources: HashMap::new(),
            ray_structures: BTreeMap::new(),
            range_table_version: 0,
            range_table_cache: None,
            parallel_writes: None,
            descriptor_heaps: HashMap::new(),
            descriptor_mirror_index: HashMap::new(),
            cpu_heap_bases: Default::default(),
            root_signatures: HashMap::new(),
            last_presentation: Arc::new(Mutex::new(FramePresentation::default())),
            history_charge: GraphicsCacheCharge::new(),
            pressure_owner: None,
            presented_frames: Arc::new(Mutex::default()),
            presented_frame_history: present_frame_history_enabled(),
            last_swapchain_presentation: Arc::new(Mutex::new(None)),
            swapchains: HashMap::new(),
            next_swapchain_id: 1,
            present_sequence: 0,
            milestone_pipelines_created: 0,
            milestone_draws_total: 0,
            phoenix_v36_5_presented_draw: false,
            native_presenter: None,
            backend: None,
            textured_backend: None,
            backend_id: GraphicsBackendId::SoftwareReference,
            frame: frame::FrameState::default(),
            gpu_addresses: GpuAddressSpace::default(),
        }
    }

    /// Invoke backend cache relief off the system memory pressure queue.
    pub fn set_graphics_pressure_handler(&mut self, owner: Arc<dyn Fn() + Send + Sync>) {
        crate::dbt_pressure::register_cache_owner(&owner);
        self.pressure_owner = Some(owner);
    }

    /// Share immutable entries with submissions. Mutations copy only the
    /// affected entry, so a pending submission keeps its original bindings.
    fn rdna2_pipelines_snapshot_arc(&mut self) -> Arc<PipelineMap> {
        let version = self.rdna2_pipelines_version;
        let live = &self.rdna2_pipelines.entries;
        if let Some((cached_version, arc)) = &mut self.rdna2_snapshot_cache {
            if *cached_version == version {
                return Arc::clone(arc);
            }
            if let Some(snapshot) = Arc::get_mut(arc) {
                snapshot.clone_from(live);
                *cached_version = version;
                return Arc::clone(arc);
            }
        }
        let arc = Arc::new(live.clone());
        self.rdna2_snapshot_cache = Some((version, Arc::clone(&arc)));
        arc
    }

    fn bump_rdna2_pipelines_version(&mut self) {
        self.rdna2_pipelines_version = self.rdna2_pipelines_version.wrapping_add(1);
        if self.rdna2_pipelines.prepared_bytes >= PipelineRegistry::BUDGET {
            self.release_abi_pipeline_prepared();
        }
    }

    pub fn set_phoenix_v16_msaa_factory<F>(&mut self, f: F)
    where
        F: Fn(
                PhoenixV16MsaaDesc,
                Option<&PhoenixV16MsaaToken>,
            ) -> Result<PhoenixV16MsaaToken, GraphicsError>
            + Send
            + Sync
            + 'static,
    {
        self.phoenix_v16_msaa_factory = Some(Arc::new(f));
    }
    // Keep these native textures OUT of the single-sample resource store.
    // Existing draw, copy and descriptor paths reject the handles until they
    // acquire explicit multisample and alias-barrier support.
    pub(crate) fn create_phoenix_v16_msaa(
        &mut self,
        device: GraphicsHandle,
        desc: PhoenixV16MsaaDesc,
    ) -> Result<GraphicsHandle, GraphicsError> {
        if !self.devices.contains_key(&device) {
            return Err(GraphicsError::InvalidDeviceHandle);
        }
        let end = desc
            .base
            .checked_add(desc.bytes)
            .ok_or(GraphicsError::InvalidGpuAddress)?;
        if desc.base == 0
            || desc.bytes == 0
            || desc.bytes > 128 * 1024 * 1024
            // PHOENIX_V79_PLACED_LINEAR0X100_SUBALIGN (factory side): single-
            // sample placements only need the 0x100 alignment our Alloc2X
            // service promised for linear layout word 0x100 (witness fmt41
            // at base%64K=0x800); multisample placements keep 64 KiB. Guest
            // VA alignment is accounting metadata here — alias/overlap and
            // budget checks below are alignment-independent.
            || (desc.samples == 1 && desc.base % 0x100 != 0)
            || (desc.samples > 1 && desc.base % 65536 != 0)
            || !matches!(desc.samples, 1 | 2 | 4 | 8)
            || desc.mip_levels == 0
            || desc.mip_levels > 16
            || (desc.samples > 1 && desc.mip_levels != 1)
            || desc.width == 0
            || desc.height == 0
        {
            return Err(GraphicsError::InvalidDescriptor);
        }
        if self.phoenix_v16_msaa.len() >= 128 {
            return Err(GraphicsError::Unsupported("MSAA resource budget"));
        }
        // PHOENIX_V86: a guest placement over the span of a *borrowed*
        // texture is a lifetime signal. Placements are exclusive, so the
        // guest re-using that guest virtual address means the texture we
        // borrowed from it is gone. Measured: the boot splash was borrowed at
        // 0x1c5abf0000, then the title placed a 1280x720 MSAA resource at the
        // same VA; the alias check below fired
        // (`native=Unsupported("MSAA aliases ordinary resource")`), the call
        // returned null, and the title asserted at RVA 0x1647d03
        // (`test rax,rax ; jne ok ; int3`). Revoke the borrow instead of
        // refusing the placement. A span owned by a real (non-borrowed)
        // resource still refuses exactly as before. This scan runs before the
        // MSAA registry loop below, which holds a borrow of `self`.
        let mut revoke: Vec<GraphicsHandle> = Vec::new();
        for (handle, res) in self.resources.iter() {
            if res.device != device {
                continue;
            }
            let Some(base) = res.guest_backing_addr else {
                continue;
            };
            if base < end && desc.base < base.saturating_add(res.shadow_len) {
                if res.guest_borrowed {
                    revoke.push(*handle);
                    continue;
                }
                return Err(GraphicsError::Unsupported("MSAA aliases ordinary resource"));
            }
        }
        for handle in revoke {
            self.revoke_guest_borrow(handle);
        }
        let mut alias = None;
        let mut budget = 0u64;
        let mut spans = std::collections::HashSet::new();
        for x in self.phoenix_v16_msaa.values() {
            if spans.insert((x.device, x.desc.base, x.desc.bytes)) {
                budget = budget.saturating_add(x.desc.bytes);
            }
            if x.device == device && desc.base < x.desc.base + x.desc.bytes && x.desc.base < end {
                if desc.samples == 1 || x.desc.samples == 1 {
                    return Err(GraphicsError::Unsupported(
                        "V36.8 native single-sample alias",
                    ));
                }
                if desc.base != x.desc.base || desc.bytes != x.desc.bytes {
                    return Err(GraphicsError::Unsupported("partial MSAA aliases"));
                }
                alias = Some(&x.token);
            }
        }
        if alias.is_none() && budget.saturating_add(desc.bytes) > 256 * 1024 * 1024 {
            return Err(GraphicsError::Unsupported("MSAA heap budget"));
        }
        let factory = self
            .phoenix_v16_msaa_factory
            .as_ref()
            .ok_or(GraphicsError::NativeMetalRequired)?;
        let token = factory(desc, alias)?;
        let handle = self.allocate_handle();
        self.phoenix_v16_msaa.insert(
            handle,
            PhoenixV16MsaaEntry {
                device,
                desc,
                token,
                state: ResourceStates(0xc0),
                phoenix_v368_clear_mask: 0,
                phoenix_v36_8_draw_seq: 0,
            },
        );
        Ok(handle)
    }
    // PHOENIX_V79_PLACED_LINEAR0X100_SRVBASE: Slot70 RawSrvX views of
    // placed linear textures carry base=0 in the view (the guest VA lives
    // only in the placement registry). Resolve by exact (device, extent,
    // format, mip_levels) match over single-sample placed entries. The
    // guest re-registers identical textures at new VAs and views each
    // immediately after placing it (run4 witness: second identical fmt41
    // placement), so ambiguity resolves to the most recently created
    // entry (highest handle id); absent matches resolve to None.
    pub(crate) fn phoenix_v79_resolve_placed_texture_base(
        &self,
        device: GraphicsHandle,
        width: u64,
        height: u32,
        format: u32,
        mip_levels: u32,
    ) -> Option<u64> {
        let mut found: Option<(u32, u64)> = None;
        for (handle, entry) in &self.phoenix_v16_msaa {
            if entry.device != device
                || entry.desc.depth
                || entry.desc.samples != 1
                || u32::from_le_bytes(entry.desc.clear[..4].try_into().unwrap()) != format
                || entry.desc.width as u64 != width
                || entry.desc.height != height as usize
                || entry.desc.mip_levels != mip_levels
            {
                continue;
            }
            let id = handle.id;
            if found.is_none_or(|(best, _)| id > best) {
                found = Some((id, entry.desc.base));
            }
        }
        found.map(|(_, base)| base)
    }
    /// Retain a typed view of an existing multisample allocation. The renderer
    /// must explicitly bind a multisample texture; ordinary sampling rejects it.
    pub(crate) fn phoenix_v17_create_msaa_srv(
        &mut self,
        resource: GraphicsHandle,
        format: u32,
        dest: CpuDescriptorHandle,
    ) -> Result<(), GraphicsError> {
        let entry = self
            .phoenix_v16_msaa
            .get(&resource)
            .ok_or(GraphicsError::InvalidResourceHandle)?;
        if entry.desc.samples == 1
            || !matches!((entry.desc.depth, format), (false, 28) | (true, 21))
        {
            return Err(GraphicsError::InvalidDescriptor);
        }
        let device = entry.device;
        self.write_descriptor(
            dest,
            DescriptorHeapType::CbvSrvUav,
            Descriptor::PhoenixV17MsaaSrv { resource, format },
            Some(device),
        )
    }
    /// Resolve the descriptor against its current live resource; preserve sample
    /// count, format, placement identity and the retained native texture token.
    pub fn phoenix_v17_msaa_srv(
        &self,
        device: GraphicsHandle,
        dest: CpuDescriptorHandle,
    ) -> Result<(PhoenixV16MsaaDesc, u32, PhoenixV16MsaaToken), GraphicsError> {
        let (heap, index) = self
            .decode_cpu_descriptor_handle(dest.0)
            .ok_or(GraphicsError::InvalidDescriptor)?;
        let heap = self
            .descriptor_heaps
            .get(&heap.id)
            .ok_or(GraphicsError::InvalidDescriptor)?;
        if heap.device != device {
            return Err(GraphicsError::InvalidDescriptor);
        }
        let Some(Descriptor::PhoenixV17MsaaSrv { resource, format }) =
            heap.slots.get(index as usize)
        else {
            return Err(GraphicsError::InvalidDescriptor);
        };
        let entry = self
            .phoenix_v16_msaa
            .get(&resource)
            .ok_or(GraphicsError::InvalidResourceHandle)?;
        if entry.device != device || entry.desc.samples == 1 || format == 65 {
            return Err(GraphicsError::InvalidDescriptor);
        }
        Ok((entry.desc, format, entry.token.clone()))
    }
    pub fn set_phoenix_v18_clear<F>(&mut self, f: F)
    where
        F: Fn(&PhoenixV16MsaaToken, PhoenixV18Clear) -> Result<(), GraphicsError>
            + Send
            + Sync
            + 'static,
    {
        self.phoenix_v18_clear = Some(Arc::new(f));
    }

    pub fn set_phoenix_v368_resolve<F>(&mut self, f: F)
    where
        F: Fn(&PhoenixV16MsaaToken) -> Result<Vec<u8>, GraphicsError> + Send + Sync + 'static,
    {
        self.phoenix_v368_resolve = Some(Arc::new(f));
    }
    pub(crate) fn phoenix_v368_record_resolve(
        &mut self,
        list: GraphicsHandle,
        dst: GraphicsHandle,
        src: GraphicsHandle,
    ) -> Result<(), GraphicsError> {
        let c = self
            .command_lists
            .get(&list)
            .ok_or(GraphicsError::InvalidCommandListHandle)?;
        let a = self
            .phoenix_v16_msaa
            .get(&src)
            .ok_or(GraphicsError::InvalidResourceHandle)?;
        let b = self
            .resources
            .get(&dst)
            .ok_or(GraphicsError::InvalidResourceHandle)?;
        if self.backend_id != GraphicsBackendId::MetalNative
            || !c.is_recording
            || c.list_type != CommandListType::Direct
            || a.device != c.device
            || b.device != c.device
            || a.desc.depth
            || a.desc.samples <= 1
            || b.desc.dimension != ResourceDimension::Texture2D
            || b.dxgi_format != 28
            || b.desc.mip_levels != 1
            || b.desc.depth_or_array_size != 1
            || b.guest_backing_addr.is_some()
            || self.swizzle_modes.contains_key(&dst)
            || a.desc.width != b.desc.width as usize
            || a.desc.height != b.desc.height as usize
            || self.phoenix_v368_resolve.is_none()
        {
            return Err(GraphicsError::InvalidDescriptor);
        }
        self.command_lists
            .get_mut(&list)
            .unwrap()
            .commands
            .push(GraphicsCommand::PhoenixV368Resolve { dst, src });
        Ok(())
    }
    fn phoenix_v368_execute_resolve(
        &mut self,
        dst: GraphicsHandle,
        src: GraphicsHandle,
        device: GraphicsHandle,
        memory: &GuestMemory,
    ) -> Result<(), GraphicsError> {
        let a = self
            .phoenix_v16_msaa
            .get(&src)
            .ok_or(GraphicsError::InvalidResourceHandle)?;
        let b = self
            .resources
            .get(&dst)
            .ok_or(GraphicsError::InvalidResourceHandle)?;
        if self.backend_id != GraphicsBackendId::MetalNative
            || a.device != device
            || b.device != device
            || a.state.0 != 0x2000
            || b.state.0 != 0x1000
            || a.desc.depth
            || a.desc.samples <= 1
            || a.phoenix_v368_clear_mask & 4 == 0
            || b.dxgi_format != 28
            || b.guest_backing_addr.is_some()
            || a.desc.width != b.desc.width as usize
            || a.desc.height != b.desc.height as usize
            || self.swizzle_modes.contains_key(&dst)
            || (!memory.cxxviii_is_physical_span(a.desc.base, a.desc.bytes)
                && memory
                    .clxxvii_sparse_backing(a.desc.base, a.desc.bytes)
                    .is_none())
        {
            return Err(GraphicsError::ResourceLifetimeViolation);
        }
        if self
            .phoenix_v16_msaa
            .iter()
            .any(|(h, x)| *h != src && x.device == device && x.desc.base == a.desc.base)
        {
            return Err(GraphicsError::Unsupported("V36.8 resolve alias"));
        }
        let raw = self
            .phoenix_v368_resolve
            .as_ref()
            .ok_or(GraphicsError::NativeMetalRequired)?(&a.token)?;
        if raw.len() != (b.data.len() as u64).max(b.shadow_len) as usize {
            return Err(GraphicsError::InvalidDescriptor);
        }
        let dst_res = self.resources.get_mut(&dst).unwrap();
        if dst_res.data.len() != raw.len() {
            dst_res.materialize_shadow();
        }
        let raw_len = raw.len();
        // Lengths are equal here (the check above, plus the shadow
        // re-materialization to `raw.len()`), so move the owned resolve
        // buffer in instead of copying the full frame; the replaced
        // allocation drops here.
        drop(std::mem::replace(&mut dst_res.data, raw));
        // Sampled like the present-frame logs in presentation.rs: first
        // three resolves, then every 120th, instead of one line per resolve.
        static MSAA_RESOLVE_SEQ: std::sync::atomic::AtomicUsize =
            std::sync::atomic::AtomicUsize::new(0);
        let seq = MSAA_RESOLVE_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
        if seq <= 3 || seq % 120 == 0 {
            eprintln!(
                "[PHOENIX-V36.8-MSAA-RESOLVE] seq={seq} src={src:?} dst={dst:?} bytes={raw_len} genuine_draw=false"
            );
        }
        Ok(())
    }

    // V17's historical retained-view descriptor already participates in
    // descriptor copies and lifetime accounting. Distinguish A8 by format
    // and reject it in the old multisample-only accessor.
    fn phoenix_v369_alpha_entry(
        &self,
        h: GraphicsHandle,
    ) -> Result<&PhoenixV16MsaaEntry, GraphicsError> {
        let r = self
            .phoenix_v16_msaa
            .get(&h)
            .ok_or(GraphicsError::InvalidResourceHandle)?;
        if r.desc.depth
            || r.desc.samples != 1
            || u32::from_le_bytes(r.desc.clear[..4].try_into().unwrap()) != 65
        {
            return Err(GraphicsError::InvalidDescriptor);
        }
        Ok(r)
    }
    pub(crate) fn phoenix_v369_create_alpha_srv(
        &mut self,
        h: GraphicsHandle,
        dest: CpuDescriptorHandle,
    ) -> Result<(), GraphicsError> {
        let device = self.phoenix_v369_alpha_entry(h)?.device;
        self.write_descriptor(
            dest,
            DescriptorHeapType::CbvSrvUav,
            Descriptor::PhoenixV17MsaaSrv {
                resource: h,
                format: 65,
            },
            Some(device),
        )
    }
    pub(crate) fn phoenix_v369_record_alpha_clear(
        &mut self,
        list: GraphicsHandle,
        h: GraphicsHandle,
        alpha: u8,
    ) -> Result<(), GraphicsError> {
        self.phoenix_v369_alpha_entry(h)?;
        self.phoenix_v18_record_clear(list, h, PhoenixV18Clear::Color([0, 0, 0, alpha]))
    }
    pub fn set_phoenix_v369_alpha_read<F>(&mut self, f: F)
    where
        F: Fn(&PhoenixV16MsaaToken) -> Result<Vec<u8>, GraphicsError> + Send + Sync + 'static,
    {
        self.phoenix_v369_alpha_read = Some(Arc::new(f));
    }
    fn phoenix_v369_sample_alpha(
        &self,
        h: GraphicsHandle,
        device: GraphicsHandle,
        memory: &GuestMemory,
    ) -> Result<(TextureFormat, u32, u32, Vec<u8>), GraphicsError> {
        let r = self.phoenix_v369_alpha_entry(h)?;
        if r.device != device
            || r.state.0 & ResourceStates::PIXEL_SHADER_RESOURCE.0 == 0
            || r.state.0 & !READ_STATES != 0
            || r.phoenix_v368_clear_mask & 4 == 0
        {
            return Err(GraphicsError::ResourceLifetimeViolation);
        }
        if !memory.cxxviii_is_physical_span(r.desc.base, r.desc.bytes)
            && memory
                .clxxvii_sparse_backing(r.desc.base, r.desc.bytes)
                .is_none()
        {
            return Err(GraphicsError::ResourceLifetimeViolation);
        }
        if self
            .phoenix_v16_msaa
            .iter()
            .any(|(k, x)| *k != h && x.device == device && x.desc.base == r.desc.base)
        {
            return Err(GraphicsError::ResourceLifetimeViolation);
        }
        let read = self
            .phoenix_v369_alpha_read
            .as_ref()
            .ok_or(GraphicsError::NativeMetalRequired)?;
        let alpha = read(&r.token)?;
        let pixels = r
            .desc
            .width
            .checked_mul(r.desc.height)
            .ok_or(GraphicsError::InvalidDescriptor)?;
        if pixels == 0 || pixels > 4096 * 4096 || alpha.len() != pixels {
            return Err(GraphicsError::InvalidDescriptor);
        }
        // Convert the physical R8 storage into the logical A8 sample.
        // Preserve alpha; do not replicate red into RGB or synthesize opacity.
        let rgba = phoenix_v369_expand_alpha(&alpha);
        static A8_SAMPLE_SEQ: std::sync::atomic::AtomicUsize =
            std::sync::atomic::AtomicUsize::new(0);
        let seq = A8_SAMPLE_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
        if seq <= 3 || seq % 120 == 0 {
            eprintln!(
                "[PHOENIX-V36.9-A8-SAMPLE] seq={seq} resource={h:?} pixels={pixels} native_readback=true"
            );
        }
        Ok((
            TextureFormat::Rgba8Unorm,
            r.desc.width as u32,
            r.desc.height as u32,
            rgba,
        ))
    }

    fn phoenix_v370_color_entry(
        &self,
        h: GraphicsHandle,
        fmt: u32,
    ) -> Result<&PhoenixV16MsaaEntry, GraphicsError> {
        let r = self
            .phoenix_v16_msaa
            .get(&h)
            .ok_or(GraphicsError::InvalidResourceHandle)?;
        if !matches!(fmt, 65 | 87)
            || r.desc.depth
            || r.desc.samples != 1
            || u32::from_le_bytes(r.desc.clear[..4].try_into().unwrap()) != fmt
        {
            return Err(GraphicsError::InvalidDescriptor);
        }
        Ok(r)
    }
    pub(crate) fn phoenix_v370_create_color_srv(
        &mut self,
        h: GraphicsHandle,
        fmt: u32,
        dest: CpuDescriptorHandle,
    ) -> Result<(), GraphicsError> {
        if fmt == 65 {
            return self.phoenix_v369_create_alpha_srv(h, dest);
        }
        let device = self.phoenix_v370_color_entry(h, fmt)?.device;
        self.write_descriptor(
            dest,
            DescriptorHeapType::CbvSrvUav,
            Descriptor::PhoenixV17MsaaSrv {
                resource: h,
                format: fmt,
            },
            Some(device),
        )
    }
    pub(crate) fn phoenix_v370_record_bgra_clear(
        &mut self,
        list: GraphicsHandle,
        h: GraphicsHandle,
        rgba: [u8; 4],
    ) -> Result<(), GraphicsError> {
        self.phoenix_v370_color_entry(h, 87)?;
        self.phoenix_v18_record_clear(list, h, PhoenixV18Clear::Color(rgba))
    }
    fn phoenix_v370_sample_bgra(
        &self,
        h: GraphicsHandle,
        device: GraphicsHandle,
        memory: &GuestMemory,
    ) -> Result<(TextureFormat, u32, u32, Vec<u8>), GraphicsError> {
        let r = self.phoenix_v370_color_entry(h, 87)?;
        if r.device != device
            || r.state.0 & ResourceStates::PIXEL_SHADER_RESOURCE.0 == 0
            || r.state.0 & !READ_STATES != 0
            || r.phoenix_v368_clear_mask & 4 == 0
        {
            return Err(GraphicsError::ResourceLifetimeViolation);
        }
        if !memory.cxxviii_is_physical_span(r.desc.base, r.desc.bytes)
            && memory
                .clxxvii_sparse_backing(r.desc.base, r.desc.bytes)
                .is_none()
        {
            return Err(GraphicsError::ResourceLifetimeViolation);
        }
        if self
            .phoenix_v16_msaa
            .iter()
            .any(|(k, x)| *k != h && x.device == device && x.desc.base == r.desc.base)
        {
            return Err(GraphicsError::ResourceLifetimeViolation);
        }
        let mut bytes = self
            .phoenix_v369_alpha_read
            .as_ref()
            .ok_or(GraphicsError::NativeMetalRequired)?(&r.token)?;
        let len = r
            .desc
            .width
            .checked_mul(r.desc.height)
            .and_then(|p| p.checked_mul(4))
            .ok_or(GraphicsError::InvalidDescriptor)?;
        if len == 0 || len > 4096 * 4096 * 4 || bytes.len() != len {
            return Err(GraphicsError::InvalidDescriptor);
        }
        xenora_metal::presentation::swap_red_blue_in_place(&mut bytes)
            .map_err(|error| GraphicsError::BackendError(error.to_string()))?;
        static BGRA_SAMPLE_SEQ: std::sync::atomic::AtomicUsize =
            std::sync::atomic::AtomicUsize::new(0);
        let seq = BGRA_SAMPLE_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
        if seq <= 3 || seq % 120 == 0 {
            eprintln!("[PHOENIX-V37.0-BGRA-SAMPLE] seq={seq} resource={h:?} bytes={len}");
        }
        Ok((
            TextureFormat::Rgba8Unorm,
            r.desc.width as u32,
            r.desc.height as u32,
            bytes,
        ))
    }
    pub fn set_phoenix_v370_bgra_write<F>(&mut self, f: F)
    where
        F: Fn(&PhoenixV16MsaaToken, &[u8]) -> Result<(), GraphicsError> + Send + Sync + 'static,
    {
        self.phoenix_v370_bgra_write = Some(Arc::new(f));
    }

    pub(crate) fn phoenix_v371_record_stencil_ref(
        &mut self,
        list: GraphicsHandle,
        reference: u32,
    ) -> Result<(), GraphicsError> {
        let c = self
            .command_lists
            .get_mut(&list)
            .ok_or(GraphicsError::InvalidCommandListHandle)?;
        if !c.is_recording || c.list_type != CommandListType::Direct {
            return Err(GraphicsError::InvalidDescriptor);
        }
        c.commands.push(GraphicsCommand::PhoenixV371StencilRef {
            reference: reference & 255,
        });
        Ok(())
    }
    pub(crate) fn phoenix_v372_record_blend_factor(
        &mut self,
        list: GraphicsHandle,
        factor: [f32; 4],
    ) -> Result<(), GraphicsError> {
        let c = self
            .command_lists
            .get_mut(&list)
            .ok_or(GraphicsError::InvalidCommandListHandle)?;
        if !c.is_recording || c.list_type != CommandListType::Direct {
            return Err(GraphicsError::InvalidDescriptor);
        }
        c.commands
            .push(GraphicsCommand::PhoenixV372BlendFactor { factor });
        Ok(())
    }
    pub(crate) fn phoenix_v373_record_quad_mask(
        &mut self,
        list: GraphicsHandle,
        mask: u64,
    ) -> Result<(), GraphicsError> {
        let c = self
            .command_lists
            .get_mut(&list)
            .ok_or(GraphicsError::InvalidCommandListHandle)?;
        if !c.is_recording || c.list_type != CommandListType::Direct {
            return Err(GraphicsError::InvalidDescriptor);
        }
        c.commands
            .push(GraphicsCommand::PhoenixV373QuadMask { mask });
        Ok(())
    }
    pub(crate) fn phoenix_v374_record_depth_bounds(
        &mut self,
        list: GraphicsHandle,
        min: f32,
        max: f32,
    ) -> Result<(), GraphicsError> {
        let c = self
            .command_lists
            .get_mut(&list)
            .ok_or(GraphicsError::InvalidCommandListHandle)?;
        if !c.is_recording || c.list_type != CommandListType::Direct {
            return Err(GraphicsError::InvalidDescriptor);
        }
        c.commands
            .push(GraphicsCommand::PhoenixV374DepthBounds { min, max });
        Ok(())
    }
    pub(crate) fn phoenix_v368_validate_single_attachment(
        &self,
        device: GraphicsHandle,
        h: GraphicsHandle,
        depth: bool,
        format: u32,
    ) -> Result<(), GraphicsError> {
        let r = self
            .phoenix_v16_msaa
            .get(&h)
            .ok_or(GraphicsError::InvalidResourceHandle)?;
        if r.device != device
            || r.desc.samples != 1
            || r.desc.depth != depth
            || format
                != (if depth {
                    20
                } else {
                    u32::from_le_bytes(r.desc.clear[..4].try_into().unwrap())
                })
            || (!depth && !matches!(format, 65 | 87))
        {
            return Err(GraphicsError::InvalidDescriptor);
        }
        Ok(())
    }
    /// Validate all color outputs before committing any of the returned bytes.
    fn render_color_set(
        &mut self,
        st: &mut PhoenixV36ExecState,
        device: GraphicsHandle,
        target: GraphicsHandle,
        first_format: u32,
        additional_formats: &[u32],
        render: impl FnOnce(&[&[u8]]) -> Result<Vec<Vec<u8>>, GraphicsError>,
    ) -> Result<(), GraphicsError> {
        // Callers on the shared-memory submit path hold only `&GuestMemory`
        // and cannot supply mutable guest memory; backed targets then seed
        // from and commit to the host shadow only. Callers with live memory
        // use `render_color_set_with_guest_memory` so backed targets seed
        // from and write back to guest memory as well.
        self.render_color_set_with_guest_memory(
            st,
            device,
            target,
            first_format,
            additional_formats,
            None,
            render,
        )
    }

    /// As `render_color_set`, with live guest memory for backed targets.
    /// A guest-backed target seeds from its backing (the guest may have
    /// rewritten the shadow's contents there), and successful outputs are
    /// written to both the shadow and the backing so later guest reads of
    /// the G-buffer observe the draw. Every target and every guest span
    /// is validated before anything is mutated.
    fn render_color_set_with_guest_memory(
        &mut self,
        st: &mut PhoenixV36ExecState,
        device: GraphicsHandle,
        target: GraphicsHandle,
        first_format: u32,
        additional_formats: &[u32],
        mut memory: Option<&mut GuestMemory>,
        render: impl FnOnce(&[&[u8]]) -> Result<Vec<Vec<u8>>, GraphicsError>,
    ) -> Result<(), GraphicsError> {
        let (w, h) = st.viewport;
        if st.scissor.is_some_and(|r| r != (0, 0, w as i32, h as i32)) {
            return Err(GraphicsError::Unsupported("multi-target partial scissor"));
        }
        // Stack-sized attachment lists (at most 1 + 7): no per-draw heap
        // allocation for the handle/backing/seed-reference lists.
        let mut handles = [target; 8];
        let mut handle_count = 1usize;
        for additional in st.additional.iter().flatten().copied() {
            handles[handle_count] = additional;
            handle_count += 1;
        }
        let handles = &handles[..handle_count];
        if handles.len() != 1 + additional_formats.len() {
            return Err(GraphicsError::InvalidDescriptor);
        }
        if handles.len() > 1 {
            // OM binding does not clear. Preserve each attachment's contents
            // for blending, partial masks and pixels outside the primitive.
            // Seeds come from the thread-local pool: after warmup a draw
            // allocates no seed buffer (the zero-fill the old `vec![0; size]`
            // paid for was always overwritten by the fill below).
            let formats = std::iter::once(&first_format).chain(additional_formats);
            let mut seeds: [Vec<u8>; 8] = std::array::from_fn(|_| Vec::new());
            let mut backings = [None::<u64>; 8];
            for (i, (&handle, &fmt)) in handles.iter().zip(formats).enumerate() {
                let r = self
                    .resources
                    .get(&handle)
                    .ok_or(GraphicsError::InvalidResourceHandle)?;
                let size = crate::graphics_pipeline::phoenix_v36_6_color_bpp(fmt)
                    .and_then(|n| n.checked_mul(w)?.checked_mul(h))
                    .filter(|&n| n <= 128 * 1024 * 1024)
                    .ok_or(GraphicsError::InvalidViewport)?;
                if handles[..i].contains(&handle)
                    || r.device != device
                    || r.dxgi_format != fmt
                    || r.state != ResourceStates::RENDER_TARGET
                    || r.desc.dimension != ResourceDimension::Texture2D
                    || r.desc.depth_or_array_size != 1
                    || r.desc.mip_levels != 1
                    || r.desc.width != w as u64
                    || r.desc.height as usize != h
                    || (r.data.len() as u64).max(r.shadow_len) as usize != size
                    || self.swizzle_modes.contains_key(&handle)
                {
                    return Err(GraphicsError::InvalidDescriptor);
                }
                let mut seed = mrt_seed_take(size);
                match (r.guest_backing_addr, memory.as_deref()) {
                    (Some(base), Some(mem)) => {
                        Self::read_resource_with_backing(r, mem, 0, &mut seed, Some(base))?;
                    }
                    _ => {
                        if r.data.len() == seed.len() {
                            seed.copy_from_slice(&r.data);
                        } else {
                            // Bind-dropped shadow with no live backing
                            // path: capacity is shadow_len, contents are
                            // unrecoverable zeros (never pooled stale bytes).
                            seed.fill(0);
                        }
                    }
                }
                backings[i] = r.guest_backing_addr;
                seeds[i] = seed;
            }
            let seed_slice = &seeds[..handle_count];
            let backing_slice = &backings[..handle_count];
            let mut seed_refs: [&[u8]; 8] = [&[]; 8];
            for (slot, seed) in seed_refs[..handle_count].iter_mut().zip(seed_slice.iter()) {
                *slot = seed;
            }
            let outputs = render(&seed_refs[..handle_count])?;
            if outputs.len() != handles.len()
                || outputs
                    .iter()
                    .zip(seed_slice)
                    .any(|(out, seed)| out.len() != seed.len())
            {
                return Err(GraphicsError::InvalidDescriptor);
            }
            // Pre-check every guest span before mutating anything, so a
            // bad backing cannot leave a half-committed target set.
            if let Some(mem) = memory.as_deref() {
                for (backing, seed) in backing_slice.iter().zip(seed_slice) {
                    if let Some(base) = backing {
                        base.checked_add(seed.len() as u64)
                            .ok_or(GraphicsError::InvalidDescriptor)?;
                        mem.check_write(*base, seed.len())?;
                    }
                }
            }
            // Cached like the command census in `submit_sync.rs`: a
            // per-draw `var_os` locks the process environment and allocates.
            static SLOT86_TRACE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
            let slot86_trace =
                *SLOT86_TRACE.get_or_init(|| std::env::var_os("XENORA_SLOT86_TRACE").is_some());
            if slot86_trace {
                eprintln!("[PHOENIX-MRT-COMMIT] targets={handles:?} extent={w}x{h}");
            }
            if let Some(mem) = memory.as_deref_mut() {
                for (backing, pixels) in backing_slice.iter().zip(&outputs) {
                    if let Some(base) = backing {
                        mem.write_bytes(*base, pixels)?;
                    }
                }
            }
            for (handle, pixels) in handles.iter().zip(outputs) {
                // The replaced shadow buffer is full-frame and dead after
                // this draw: pool it as a future seed instead of freeing
                // its allocation (steady state: no seed alloc/free per draw;
                // the renderer's output allocation becomes the new shadow).
                let replaced =
                    std::mem::replace(&mut self.resources.get_mut(handle).unwrap().data, pixels);
                mrt_seed_return(replaced);
                *st.color_draws.entry(*handle).or_default() += 1;
            }
            if memory.is_some() {
                for (backing, seed) in backing_slice.iter().zip(seed_slice) {
                    if let Some(base) = backing {
                        self.note_guest_write(*base, seed.len() as u64);
                    }
                }
            }
            // Seeds are dead once outputs are committed and guest-write
            // notes are recorded; return them to the pool at full length.
            for seed in seeds {
                mrt_seed_return(seed);
            }
            st.draw_count += 1;
            st.multi_draw_count += 1;
            st.rendered_output = None;
            st.pending_clear = false;
            st.phoenix_v18_attachment_work = true;
        } else {
            return Err(GraphicsError::InvalidDescriptor);
        }
        Ok(())
    }

    pub(crate) fn bind_color_targets(
        &mut self,
        list: GraphicsHandle,
        colors: &[GraphicsHandle],
        depth: Option<GraphicsHandle>,
    ) -> Result<(), GraphicsError> {
        if !(2..=8).contains(&colors.len()) {
            return Err(GraphicsError::InvalidDescriptor);
        }
        let cl = self
            .command_lists
            .get(&list)
            .ok_or(GraphicsError::InvalidCommandListHandle)?;
        let mut additional = [None; 7];
        for (index, &handle) in colors.iter().enumerate() {
            let r = self
                .resources
                .get(&handle)
                .ok_or(GraphicsError::InvalidResourceHandle)?;
            // Guest-backed targets are accepted: placed-pool G-buffer
            // textures carry proven guest backing, and execution seeds
            // and writes them back through that backing.
            if r.device != cl.device
                || r.desc.dimension != ResourceDimension::Texture2D
                || self.swizzle_modes.contains_key(&handle)
                || colors[..index].contains(&handle)
                || depth == Some(handle)
            {
                return Err(GraphicsError::InvalidDescriptor);
            }
            if index != 0 {
                additional[index - 1] = Some(handle);
            }
        }
        if !cl.is_recording || cl.list_type != CommandListType::Direct {
            return Err(GraphicsError::InvalidDescriptor);
        }
        if let Some(h) = depth {
            let r = self
                .phoenix_v16_msaa
                .get(&h)
                .ok_or(GraphicsError::InvalidResourceHandle)?;
            if r.device != cl.device || !r.desc.depth {
                return Err(GraphicsError::InvalidDescriptor);
            }
        }
        let commands = &mut self.command_lists.get_mut(&list).unwrap().commands;
        commands.push(GraphicsCommand::SetRenderTargets {
            color_target: Some(colors[0]),
            additional,
            clear_color: [0, 0, 0, 255],
        });
        commands.push(GraphicsCommand::PhoenixV368DepthTarget { depth });
        Ok(())
    }

    pub(crate) fn phoenix_v368_set_targets(
        &mut self,
        list: GraphicsHandle,
        color: Option<GraphicsHandle>,
        depth: Option<GraphicsHandle>,
    ) -> Result<(), GraphicsError> {
        let cl = self
            .command_lists
            .get(&list)
            .ok_or(GraphicsError::InvalidCommandListHandle)?;
        if !cl.is_recording || cl.list_type != CommandListType::Direct {
            return Err(GraphicsError::InvalidDescriptor);
        }
        if let Some(h) = depth {
            let r = self
                .phoenix_v16_msaa
                .get(&h)
                .ok_or(GraphicsError::InvalidResourceHandle)?;
            if r.device != cl.device || !r.desc.depth {
                return Err(GraphicsError::InvalidDescriptor);
            }
        }
        // MSAA-registered color targets (placed-linear resources live in
        // this registry, not in `resources`) record directly; execution
        // decides format support fail-closed. The V370 BGRA write path
        // additionally requires a format-87 entry and the write callback.
        let msaa_color = color.filter(|h| self.phoenix_v16_msaa.contains_key(h));
        if let Some(h) = msaa_color {
            let (device_ok, is_depth, fmt) = {
                let r = self.phoenix_v16_msaa.get(&h).unwrap();
                (
                    r.device == cl.device,
                    r.desc.depth,
                    u32::from_le_bytes(r.desc.clear[..4].try_into().unwrap()),
                )
            };
            if !device_ok || is_depth {
                eprintln!(
                    "[PHOENIX-V36.8-OM-REJECT] msaa target={h:?} device_match={device_ok} depth={is_depth}"
                );
                return Err(GraphicsError::InvalidDescriptor);
            }
            if fmt == 87 {
                let r = self.phoenix_v370_color_entry(h, 87)?;
                if self.phoenix_v370_bgra_write.is_none() {
                    eprintln!("[PHOENIX-V36.8-OM-REJECT] bgra target={h:?} bgra_write=false");
                    return Err(GraphicsError::InvalidDescriptor);
                }
                let _ = r;
            } else {
                static OM_MSAA_TARGET_LOG_COUNT: std::sync::atomic::AtomicU64 =
                    std::sync::atomic::AtomicU64::new(0);
                if submit_sync_log_sample(&OM_MSAA_TARGET_LOG_COUNT).is_some() {
                    eprintln!(
                        "[PHOENIX-V36.8-OM-MSAATARGET] target={h:?} fmt={fmt} recorded; execution admission decides support"
                    );
                }
            }
            self.command_lists.get_mut(&list).unwrap().commands.push(
                GraphicsCommand::SetRenderTargets {
                    additional: [None; 7],
                    color_target: Some(h),
                    clear_color: [0, 0, 0, 255],
                },
            );
        } else {
            self.cmd_set_render_targets(list, color, [0, 0, 0, 255])?;
        }
        self.command_lists
            .get_mut(&list)
            .unwrap()
            .commands
            .push(GraphicsCommand::PhoenixV368DepthTarget { depth });
        Ok(())
    }

    // On rejection the diagnostic needs both backing flags, even for physical spans.
    fn depth_backing_rejection(
        descriptor_invalid: bool,
        physical: bool,
        sparse_lookup: impl FnOnce() -> bool,
    ) -> Option<bool> {
        if physical && !descriptor_invalid {
            return None;
        }
        let sparse = sparse_lookup();
        (descriptor_invalid || !sparse).then_some(sparse)
    }

    fn phoenix_v368_depth_for_draw(
        &self,
        h: Option<GraphicsHandle>,
        device: GraphicsHandle,
        format: u32,
        state: [u32; 2],
        extent: (usize, usize),
        memory: &GuestMemory,
    ) -> Result<Option<PhoenixV16MsaaToken>, GraphicsError> {
        if format == 0 {
            return if h.is_none() {
                Ok(None)
            } else {
                Err(GraphicsError::InvalidDescriptor)
            };
        }
        let h = h.ok_or(GraphicsError::InvalidDescriptor)?;
        let r = self
            .phoenix_v16_msaa
            .get(&h)
            .ok_or(GraphicsError::InvalidResourceHandle)?;
        let physical = memory.cxxviii_is_physical_span(r.desc.base, r.desc.bytes);
        // Creation state 0xc0 (shader-resource states assigned by
        // create_phoenix_v16_msaa) is also admitted: the token is a real
        // depth texture, and barrier146 texture transitions do not update
        // this bookkeeping state. Uninitialized depth (clear_mask==0) is
        // admitted only when depth writes are disabled, with a warning:
        // the guest bound this DSV without any clear reaching Xenora, so
        // depth-test reads may observe uninitialized contents.
        let uninitialized_depth_ok = state[1] == 0 && r.phoenix_v368_clear_mask & 3 != 3;
        if uninitialized_depth_ok {
            static DSV_UNINITIALIZED_SEQ: std::sync::atomic::AtomicUsize =
                std::sync::atomic::AtomicUsize::new(0);
            let seq = DSV_UNINITIALIZED_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
            if seq <= 3 || seq % 120 == 0 {
                eprintln!(
                    "[PHOENIX-V36.8-DSV-UNINITIALIZED] seq={seq} h={h:?} depth writes disabled, depth never cleared through Xenora; contents uninitialized"
                );
            }
        }
        let descriptor_invalid = format != 20
            || !r.desc.depth
            || r.desc.samples != 1
            || r.device != device
            || (r.desc.width, r.desc.height) != extent
            || !matches!(r.state.0, 0x10 | 0x20 | 0xc0)
            || (state[1] != 0 && r.state.0 != 0x10 && r.state.0 != 0xc0)
            || (r.phoenix_v368_clear_mask & 3 != 3 && !uninitialized_depth_ok);
        if let Some(sparse) = Self::depth_backing_rejection(descriptor_invalid, physical, || {
            memory
                .clxxvii_sparse_backing(r.desc.base, r.desc.bytes)
                .is_some()
        }) {
            eprintln!(
                "[PHOENIX-V36.8-DSV-REJECT] h={h:?} fmt={format} depth={} samples={} device_ok={} dims={}x{} extent={extent:?} state={:#x} write={} clear_mask={:#x} physical={physical} sparse={sparse}",
                r.desc.depth,
                r.desc.samples,
                r.device == device,
                r.desc.width,
                r.desc.height,
                r.state.0,
                state[1],
                r.phoenix_v368_clear_mask
            );
            return Err(GraphicsError::Unsupported(
                "V36.8 DSV identity/state/extent/initialization",
            ));
        }
        if self
            .phoenix_v16_msaa
            .iter()
            .any(|(k, x)| *k != h && x.device == device && x.desc.base == r.desc.base)
        {
            return Err(GraphicsError::Unsupported("V36.8 DSV aliases"));
        }
        Ok(Some(r.token.clone()))
    }

    /// Depth token for a draw whose pipeline declares a depth format but
    /// the guest bound no DSV. Format 0 needs no token. The factory only
    /// creates `D32_FLOAT_S8X24_UINT` (DXGI 20 =
    /// `MTLPixelFormat::Depth32Float_Stencil8`, the same format
    /// `PreparedDepthFormat::from_dxgi(20)` prepares), so any other
    /// non-zero format is rejected instead of synthesizing a token whose
    /// pixel format would mismatch the prepared pipeline. A newly created
    /// token is cleared to depth 1.0 / stencil 0 before it is cached or
    /// used: the draw loads (never clears) its depth attachment, so an
    /// uncleared token would make the first draw's depth/stencil tests
    /// read uninitialized heap contents. A failed clear leaves nothing
    /// cached, so the next draw retries creation instead of reusing an
    /// uninitialized token. The cache is keyed by extent only, which is
    /// sound because the token format is fixed above and the execution
    /// state (hence the device and factory) is per list execution.
    fn phoenix_v368_synth_depth_for_draw(
        &mut self,
        st: &mut PhoenixV36ExecState,
        format: u32,
        extent: (usize, usize),
    ) -> Result<Option<PhoenixV16MsaaToken>, GraphicsError> {
        if format == 0 {
            return Ok(None);
        }
        if format != 20 {
            return Err(GraphicsError::Unsupported(
                "synthesized depth requires DXGI_FORMAT_D32_FLOAT_S8X24_UINT (20)",
            ));
        }
        let cached = matches!(&st.synth_depth, Some((_, e)) if *e == extent);
        if cached {
            return Ok(st.synth_depth.as_ref().map(|(token, _)| token.clone()));
        }
        let factory = self
            .phoenix_v16_msaa_factory
            .as_ref()
            .ok_or(GraphicsError::NativeMetalRequired)?
            .clone();
        let (width, height) = extent;
        let bytes = (width as u64)
            .checked_mul(height as u64)
            .and_then(|n| n.checked_mul(8))
            .ok_or(GraphicsError::InvalidViewport)?;
        let mut clear = [0u8; 20];
        clear[..4].copy_from_slice(&20u32.to_le_bytes());
        let token = factory(
            PhoenixV16MsaaDesc {
                base: 0x3800_0000_0000,
                bytes,
                width,
                height,
                samples: 1,
                mip_levels: 1,
                depth: true,
                clear,
            },
            None,
        )?;
        let clear_depth = self
            .phoenix_v18_clear
            .as_ref()
            .ok_or(GraphicsError::NativeMetalRequired)?;
        clear_depth(
            &token,
            PhoenixV18Clear::Depth {
                flags: 3,
                depth: 1.0,
                stencil: 0,
            },
        )?;
        st.synth_depth = Some((token, extent));
        eprintln!(
            "[PHOENIX-V36.6-RGBA-DRAW] synthesized depth token {width}x{height} (guest bound no DSV)"
        );
        Ok(st.synth_depth.as_ref().map(|(token, _)| token.clone()))
    }
}

#[cfg(test)]
mod phoenix_v368_synth_depth_tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn depth_backing_skips_sparse_scan_only_for_valid_physical_spans() {
        for invalid in [false, true] {
            for physical in [false, true] {
                for sparse in [false, true] {
                    let mut scanned = false;
                    let rejection = GraphicsContext::depth_backing_rejection(invalid, physical, || {
                        scanned = true;
                        sparse
                    });
                    assert_eq!(scanned, invalid || !physical);
                    assert_eq!(rejection, (invalid || !(physical || sparse)).then_some(sparse));
                }
            }
        }
    }

    fn counting_factory(
        created: Arc<AtomicUsize>,
        descs: Arc<Mutex<Vec<PhoenixV16MsaaDesc>>>,
    ) -> impl Fn(
        PhoenixV16MsaaDesc,
        Option<&PhoenixV16MsaaToken>,
    ) -> Result<PhoenixV16MsaaToken, GraphicsError>
    + Send
    + Sync
    + 'static {
        move |desc, alias| {
            assert!(alias.is_none());
            let n = created.fetch_add(1, Ordering::SeqCst) + 1;
            descs.lock().unwrap().push(desc);
            Ok(Arc::new(n as u32))
        }
    }

    fn recording_clear(
        cleared: Arc<Mutex<Vec<PhoenixV18Clear>>>,
    ) -> impl Fn(&PhoenixV16MsaaToken, PhoenixV18Clear) -> Result<(), GraphicsError>
    + Send
    + Sync
    + 'static {
        move |_token, clear| {
            cleared.lock().unwrap().push(clear);
            Ok(())
        }
    }

    #[test]
    fn synth_depth_clears_created_token_once_and_reuses_it_per_extent() {
        let mut ctx = GraphicsContext::new();
        let created = Arc::new(AtomicUsize::new(0));
        let descs = Arc::new(Mutex::new(Vec::new()));
        let cleared = Arc::new(Mutex::new(Vec::new()));
        ctx.set_phoenix_v16_msaa_factory(counting_factory(
            Arc::clone(&created),
            Arc::clone(&descs),
        ));
        ctx.set_phoenix_v18_clear(recording_clear(Arc::clone(&cleared)));
        let mut st = PhoenixV36ExecState::new();

        let first = ctx
            .phoenix_v368_synth_depth_for_draw(&mut st, 20, (4, 3))
            .unwrap();
        let second = ctx
            .phoenix_v368_synth_depth_for_draw(&mut st, 20, (4, 3))
            .unwrap();
        assert!(first.is_some());
        assert!(Arc::ptr_eq(
            first.as_ref().unwrap(),
            second.as_ref().unwrap()
        ));
        assert_eq!(created.load(Ordering::SeqCst), 1);
        {
            let descs = descs.lock().unwrap();
            assert_eq!(descs.len(), 1);
            assert!(descs[0].depth);
            assert_eq!(
                (descs[0].width, descs[0].height, descs[0].samples),
                (4, 3, 1)
            );
            assert_eq!(descs[0].bytes, 4 * 3 * 8);
            assert_eq!(
                u32::from_le_bytes(descs[0].clear[..4].try_into().unwrap()),
                20
            );
        }
        {
            let cleared = cleared.lock().unwrap();
            assert_eq!(cleared.len(), 1);
            let PhoenixV18Clear::Depth {
                flags,
                depth,
                stencil,
            } = cleared[0]
            else {
                panic!("synthesized depth token must be cleared as depth, not color");
            };
            assert_eq!((flags, stencil), (3, 0));
            assert_eq!(depth.to_bits(), 1.0f32.to_bits());
        }

        // An extent change creates and clears a fresh token.
        let third = ctx
            .phoenix_v368_synth_depth_for_draw(&mut st, 20, (8, 3))
            .unwrap();
        assert!(!Arc::ptr_eq(
            first.as_ref().unwrap(),
            third.as_ref().unwrap()
        ));
        assert_eq!(created.load(Ordering::SeqCst), 2);
        assert_eq!(cleared.lock().unwrap().len(), 2);
    }

    #[test]
    fn synth_depth_format_gate_rejects_non_d32s8_without_creating() {
        let mut ctx = GraphicsContext::new();
        let created = Arc::new(AtomicUsize::new(0));
        let descs = Arc::new(Mutex::new(Vec::new()));
        let cleared = Arc::new(Mutex::new(Vec::new()));
        ctx.set_phoenix_v16_msaa_factory(counting_factory(
            Arc::clone(&created),
            Arc::clone(&descs),
        ));
        ctx.set_phoenix_v18_clear(recording_clear(Arc::clone(&cleared)));
        let mut st = PhoenixV36ExecState::new();

        // Format 0 (DXGI_FORMAT_UNKNOWN: no depth) needs no token.
        assert!(
            ctx.phoenix_v368_synth_depth_for_draw(&mut st, 0, (4, 3))
                .unwrap()
                .is_none()
        );

        // Only DXGI 20 (D32_FLOAT_S8X24_UINT) matches the token the
        // factory creates; D32_FLOAT (40) must not create a D32S8 token.
        assert!(matches!(
            ctx.phoenix_v368_synth_depth_for_draw(&mut st, 40, (4, 3)),
            Err(GraphicsError::Unsupported(_))
        ));
        assert_eq!(created.load(Ordering::SeqCst), 0);
        assert!(st.synth_depth.is_none());
        assert!(cleared.lock().unwrap().is_empty());

        // A cached format-20 token is not handed to a format-40 pipeline.
        assert!(
            ctx.phoenix_v368_synth_depth_for_draw(&mut st, 20, (4, 3))
                .unwrap()
                .is_some()
        );
        assert!(matches!(
            ctx.phoenix_v368_synth_depth_for_draw(&mut st, 40, (4, 3)),
            Err(GraphicsError::Unsupported(_))
        ));
        assert_eq!(created.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn synth_depth_without_clear_backend_fails_without_caching() {
        let mut ctx = GraphicsContext::new();
        let created = Arc::new(AtomicUsize::new(0));
        let descs = Arc::new(Mutex::new(Vec::new()));
        ctx.set_phoenix_v16_msaa_factory(counting_factory(
            Arc::clone(&created),
            Arc::clone(&descs),
        ));
        let mut st = PhoenixV36ExecState::new();

        // No clear backend: the first draw would load uninitialized
        // depth, so creation must fail and leave nothing cached.
        assert!(matches!(
            ctx.phoenix_v368_synth_depth_for_draw(&mut st, 20, (4, 3)),
            Err(GraphicsError::NativeMetalRequired)
        ));
        assert!(st.synth_depth.is_none());

        let cleared = Arc::new(Mutex::new(Vec::new()));
        ctx.set_phoenix_v18_clear(recording_clear(Arc::clone(&cleared)));
        assert!(
            ctx.phoenix_v368_synth_depth_for_draw(&mut st, 20, (4, 3))
                .unwrap()
                .is_some()
        );
        assert_eq!(created.load(Ordering::SeqCst), 2);
        assert_eq!(cleared.lock().unwrap().len(), 1);
    }
}

impl GraphicsContext {
    pub(crate) fn phoenix_v18_validate_attachment(
        &self,
        device: GraphicsHandle,
        resource: GraphicsHandle,
        depth: bool,
        format: u32,
    ) -> Result<(), GraphicsError> {
        let r = self
            .phoenix_v16_msaa
            .get(&resource)
            .ok_or(GraphicsError::InvalidResourceHandle)?;
        if r.device != device
            || r.desc.depth != depth
            || r.desc.samples != 4
            || format != (if depth { 20 } else { 28 })
        {
            return Err(GraphicsError::InvalidDescriptor);
        }
        Ok(())
    }
    fn phoenix_v18_record_clear(
        &mut self,
        list: GraphicsHandle,
        target: GraphicsHandle,
        clear: PhoenixV18Clear,
    ) -> Result<(), GraphicsError> {
        let r = self
            .phoenix_v16_msaa
            .get(&target)
            .ok_or(GraphicsError::InvalidResourceHandle)?;
        let cmd = self
            .command_lists
            .get_mut(&list)
            .ok_or(GraphicsError::InvalidCommandListHandle)?;
        if !cmd.is_recording {
            return Err(GraphicsError::CommandListNotRecording);
        }
        if r.device != cmd.device
            || cmd.list_type != CommandListType::Direct
            || r.desc.depth != matches!(clear, PhoenixV18Clear::Depth { .. })
            || self.phoenix_v18_clear.is_none()
        {
            return Err(GraphicsError::InvalidDescriptor);
        }
        cmd.commands
            .push(GraphicsCommand::PhoenixV18AttachmentClear { target, clear });
        Ok(())
    }
    pub(crate) fn phoenix_v18_cmd_clear_depth(
        &mut self,
        list: GraphicsHandle,
        target: GraphicsHandle,
        flags: u32,
        depth: f32,
        stencil: u8,
    ) -> Result<(), GraphicsError> {
        if flags == 0 || flags & !3 != 0 || !depth.is_finite() || !(0.0..=1.0).contains(&depth) {
            return Err(GraphicsError::InvalidDescriptor);
        }
        self.phoenix_v18_record_clear(
            list,
            target,
            PhoenixV18Clear::Depth {
                flags,
                depth,
                stencil,
            },
        )
    }
    fn phoenix_v18_execute_clear(
        &mut self,
        target: GraphicsHandle,
        clear: PhoenixV18Clear,
        memory: &GuestMemory,
    ) -> Result<(), GraphicsError> {
        let r = self
            .phoenix_v16_msaa
            .get(&target)
            .ok_or(GraphicsError::InvalidResourceHandle)?;
        let expected = if r.desc.depth {
            ResourceStates::DEPTH_WRITE
        } else {
            ResourceStates::RENDER_TARGET
        };
        if r.state != expected || r.desc.depth != matches!(clear, PhoenixV18Clear::Depth { .. }) {
            return Err(GraphicsError::ResourceLifetimeViolation);
        }
        if !memory.cxxviii_is_physical_span(r.desc.base, r.desc.bytes)
            && memory
                .clxxvii_sparse_backing(r.desc.base, r.desc.bytes)
                .is_none()
        {
            return Err(GraphicsError::ResourceLifetimeViolation);
        }
        // An exact-overlap pair needs explicit alias activation and content
        // invalidation. Do not execute against competing live aliases yet.
        if self
            .phoenix_v16_msaa
            .iter()
            .any(|(h, x)| *h != target && x.device == r.device && x.desc.base == r.desc.base)
        {
            return Err(GraphicsError::Unsupported("MSAA alias activation required"));
        }
        self.phoenix_v18_clear
            .as_ref()
            .ok_or(GraphicsError::NativeMetalRequired)?(&r.token, clear)?;
        match clear {
            PhoenixV18Clear::Depth { flags, .. } => {
                self.phoenix_v16_msaa
                    .get_mut(&target)
                    .unwrap()
                    .phoenix_v368_clear_mask |= flags
            }
            PhoenixV18Clear::Color(_) => {
                self.phoenix_v16_msaa
                    .get_mut(&target)
                    .unwrap()
                    .phoenix_v368_clear_mask |= 4
            }
        };
        static NATIVE_CLEAR_SEQ: std::sync::atomic::AtomicUsize =
            std::sync::atomic::AtomicUsize::new(0);
        let seq = NATIVE_CLEAR_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
        if seq <= 3 || seq % 120 == 0 {
            eprintln!("[PHOENIX-V18-NATIVE-CLEAR] seq={seq} resource={target:?} completed=true");
        }
        Ok(())
    }
    /// Count live guest devices. A device cannot be destroyed while it owns
    /// queues, allocators, command lists, resources, heaps, signatures or fences.
    pub fn live_device_count(&self) -> usize {
        self.devices.len()
    }

    /// Live object counts for the service tests: devices, queues, allocators,
    /// command lists and resources. A creation that fails must not change them.
    #[cfg(test)]
    pub(crate) fn live_counts(&self) -> [usize; 5] {
        [
            self.live_device_count(),
            self.queues.len(),
            self.allocators.len(),
            self.command_lists.len(),
            self.resources.len(),
        ]
    }

    /// Install a native Metal backend adapter.
    pub fn set_metal_backend<F>(&mut self, renderer: F)
    where
        F: Fn(&[[f32; 4]; 3], (usize, usize), [u8; 4]) -> Result<Vec<u8>, GraphicsError>
            + Send
            + Sync
            + 'static,
    {
        self.backend = Some(Arc::new(renderer));
        self.backend_id = GraphicsBackendId::MetalNative;
    }

    /// Install a native Metal adapter for draws that sample a bound texture.
    pub fn set_metal_textured_backend<F>(&mut self, renderer: F)
    where
        F: Fn(&TexturedDraw<'_>) -> Result<Vec<u8>, GraphicsError> + Send + Sync + 'static,
    {
        self.textured_backend = Some(Arc::new(renderer));
        self.backend_id = GraphicsBackendId::MetalNative;
    }

    /// Explicitly configure context to require native Metal without an attached backend.
    /// Useful for verifying that missing/unsupported Metal devices correctly fail execution.
    pub fn set_require_metal_without_backend(&mut self) {
        self.phoenix_v16_msaa_factory = None;
        self.phoenix_v18_clear = None;
        self.provisioned_dxil = None;
        self.rdna2_compiler = None;
        self.rdna2_renderer = None;
        self.phoenix_v36_graphics_compiler = None;
        self.phoenix_v36_6_color_clear = None;
        self.phoenix_v36_graphics_renderer = None;
        self.rdna2_abi_compiler = None;
        self.rdna2_geometry_renderer = None;
        self.backend = None;
        self.textured_backend = None;
        self.backend_id = GraphicsBackendId::MetalNative;
    }

    /// Install the RDNA2->MSL shader compiler and Metal pipeline executor.
    pub fn set_rdna2_pipeline_backend<C, R>(&mut self, compiler: C, renderer: R)
    where
        C: Fn(&[u8], &[u8]) -> Result<CompiledRdna2Pipeline, GraphicsError> + Send + Sync + 'static,
        R: Fn(&Rdna2Draw<'_>) -> Result<Vec<u8>, GraphicsError> + Send + Sync + 'static,
    {
        self.rdna2_compiler = Some(Arc::new(compiler));
        self.rdna2_renderer = Some(Arc::new(renderer));
        self.backend_id = GraphicsBackendId::MetalNative;
    }

    /// Install a backend that compiles and draws with explicit ABI metadata.
    ///
    /// The compiler receives the guest native code and the exact ABI the
    /// pipeline was created with. The renderer receives the caller's buffer
    /// streams. A pipeline created with
    /// [`Self::create_rdna2_pipeline_from_native`] is executable only when both
    /// callbacks are attached.
    pub fn set_rdna2_abi_pipeline_backend<C, R>(&mut self, compiler: C, renderer: R)
    where
        C: Fn(&[u8], &[u8], &GraphicsAbi) -> Result<CompiledRdna2Pipeline, GraphicsError>
            + Send
            + Sync
            + 'static,
        R: Fn(&AbiGeometryDraw<'_>) -> Result<Vec<u8>, GraphicsError> + Send + Sync + 'static,
    {
        self.rdna2_abi_compiler = Some(Arc::new(compiler));
        self.rdna2_geometry_renderer = Some(Arc::new(renderer));
        self.backend_id = GraphicsBackendId::MetalNative;
    }

    /// Install a real native clear provider for exact packed color formats.
    pub fn set_phoenix_v36_6_color_clear<F>(&mut self, f: F)
    where
        F: Fn(u32, [usize; 2], [f32; 4]) -> Result<Vec<u8>, GraphicsError> + Send + Sync + 'static,
    {
        self.phoenix_v36_6_color_clear = Some(Arc::new(f));
    }

    /// Called only for bounded, committed, single-sample render attachments.
    /// Keep raw color storage distinct from legacy RGBA8 shader sampling.
    pub(crate) fn phoenix_v36_6_set_attachment_format(
        &mut self,
        h: GraphicsHandle,
        format: u32,
    ) -> Result<(), GraphicsError> {
        let bpp = crate::graphics_pipeline::phoenix_v36_6_color_bpp(format)
            .filter(|_| format != 28)
            .ok_or(GraphicsError::InvalidDescriptor)?;
        let r = self
            .resources
            .get_mut(&h)
            .ok_or(GraphicsError::InvalidResourceHandle)?;
        if r.desc.dimension != ResourceDimension::Texture2D
            || r.desc.depth_or_array_size != 1
            || r.desc.mip_levels != 1
            || r.guest_backing_addr.is_some()
        {
            return Err(GraphicsError::InvalidDescriptor);
        }
        let size = usize::try_from(r.desc.width)
            .ok()
            .and_then(|w| w.checked_mul(r.desc.height as usize))
            .and_then(|n| n.checked_mul(bpp))
            .filter(|n| *n > 0 && *n <= 128 * 1024 * 1024)
            .ok_or(GraphicsError::InvalidDescriptor)?;
        r.data
            .try_reserve_exact(size.saturating_sub(r.data.len()))
            .map_err(|_| GraphicsError::InvalidDescriptor)?;
        r.data.resize(size, 0);
        r.shadow_len = size as u64;
        r.dxgi_format = format;
        r.desc.format_rgba8 = false;
        // R8 remains a typed sampled resource. All other new color formats
        // remain raw render attachments, not legacy sampled RGBA8 textures.
        r.texture_format = if format == 61 {
            Some(TextureFormat::R8Unorm)
        } else {
            None
        };
        Ok(())
    }

    pub(crate) fn phoenix_v36_6_record_color_clear(
        &mut self,
        list: GraphicsHandle,
        target: GraphicsHandle,
        color: [f32; 4],
    ) -> Result<(), GraphicsError> {
        if color.iter().any(|x| !x.is_finite()) || self.phoenix_v36_6_color_clear.is_none() {
            return Err(GraphicsError::InvalidDescriptor);
        }
        let r = self
            .resources
            .get(&target)
            .ok_or(GraphicsError::InvalidResourceHandle)?;
        let cmd = self
            .command_lists
            .get_mut(&list)
            .ok_or(GraphicsError::InvalidCommandListHandle)?;
        if !cmd.is_recording
            || cmd.device != r.device
            || cmd.list_type != CommandListType::Direct
            || r.dxgi_format == 28
            || crate::graphics_pipeline::phoenix_v36_6_color_bpp(r.dxgi_format).is_none()
            || r.guest_backing_addr.is_some()
            || r.desc.mip_levels != 1
            || r.desc.depth_or_array_size != 1
            || r.desc.dimension != ResourceDimension::Texture2D
        {
            return Err(GraphicsError::InvalidDescriptor);
        }
        cmd.commands
            .push(GraphicsCommand::PhoenixV366ColorClear { target, color });
        Ok(())
    }

    /// Install the native V36 renderer without modifying the existing ABI paths.
    pub fn set_phoenix_v36_graphics_backend<C, R>(&mut self, compiler: C, renderer: R)
    where
        C: Fn(
                &[u8],
                &[u8],
                u32,
                u32,
                [u8; 8],
                xenora_shader::phoenix_v36_graphics::Topology,
            ) -> Result<CompiledRdna2Pipeline, GraphicsError>
            + Send
            + Sync
            + 'static,
        R: Fn(&PhoenixV36GraphicsDraw<'_>) -> Result<Vec<u8>, GraphicsError>
            + Send
            + Sync
            + 'static,
    {
        self.set_phoenix_v36_attachment_backend(
            move |vs, ps, colors, depth, topology| {
                let [(format, blend)] = colors else {
                    return Err(GraphicsError::Unsupported("single-target compiler"));
                };
                compiler(vs, ps, *format, depth, *blend, topology)
            },
            move |draw| renderer(draw).map(|out| vec![out]),
        );
    }

    pub fn set_phoenix_v36_attachment_backend<C, R>(&mut self, compiler: C, renderer: R)
    where
        C: Fn(
                &[u8],
                &[u8],
                &[(u32, [u8; 8])],
                u32,
                xenora_shader::phoenix_v36_graphics::Topology,
            ) -> Result<CompiledRdna2Pipeline, GraphicsError>
            + Send
            + Sync
            + 'static,
        R: Fn(&PhoenixV36GraphicsDraw<'_>) -> Result<Vec<Vec<u8>>, GraphicsError>
            + Send
            + Sync
            + 'static,
    {
        self.phoenix_v36_graphics_compiler = Some(Arc::new(compiler));
        self.phoenix_v36_graphics_renderer = Some(Arc::new(renderer));
        self.backend_id = GraphicsBackendId::MetalNative;
    }

    pub(crate) fn phoenix_v36_create_graphics_pipeline(
        &mut self,
        device: GraphicsHandle,
        vertex: &[u8],
        pixel: &[u8],
        vs: &crate::cci::NativeRecordCensus,
        ps: &crate::cci::NativeRecordCensus,
        root_signature: GraphicsHandle,
        spec: &crate::graphics_pipeline::PipelineSpec,
        depth_state: [u32; 2],
        stencil_state: [u32; 7],
    ) -> Result<GraphicsHandle, GraphicsError> {
        use xenora_shader::phoenix_v36_graphics as v36;
        // PHOENIX_V44_EXPLICIT_NATIVE: opt-in, no fallback success.
        // A shape carrying textures, scalar constants/buffers or constant
        // buffers cannot be compiled by the V36 graphics path at all (the
        // gate below refuses it), so it is admitted through the same V44
        // planner and explicit-subset validation the opt-in branch uses,
        // instead of the blanket refusal. Routing decides only which
        // validator sees the shape: every unsupported entry still fails
        // closed in the V44 planner with its own named error.
        let v44_extended_abi = !spec.abi.scalar_constants.is_empty()
            || !spec.abi.scalar_buffers.is_empty()
            || !spec.abi.constant_buffers.is_empty()
            || !spec.abi.texture_bindings.is_empty();
        if v44_extended_abi
            || (std::env::var_os("XENORA_PHOENIX_V44_EXPLICIT").is_some_and(|v| v == "1")
                && !spec.abi.vertex_buffers.is_empty())
        {
            // The v44 compiler lives in another module and does not take
            // the gate itself, so bound the whole creation here.
            let result = with_bounded_pso_compile(|| {
                self.phoenix_v44_create_numeric(
                    device,
                    vertex,
                    pixel,
                    vs,
                    ps,
                    root_signature,
                    spec,
                    depth_state,
                    stencil_state,
                )
            });
            if let Err(ref error) = result {
                if std::env::var_os("XENORA_SLOT86_TRACE").is_some() {
                    eprintln!("[PHOENIX-V46-PSO-REJECT] {error:?}");
                }
            }
            return result;
        }
        if !self.devices.contains_key(&device)
            || vs.wave32
            || ps.wave32
            || vs.slot != "VS"
            || ps.slot != "PS"
            || !(1..=8).contains(&spec.render_targets.count)
            || !matches!(spec.depth_format, 0 | 20)
            || !spec.abi.vertex_buffers.is_empty()
            || !spec.abi.scalar_constants.is_empty()
            || !spec.abi.texture_bindings.is_empty()
        {
            eprintln!(
                "[PHOENIX-V37.2-ABI-REJECT] wave32=({},{}) rt_count={} depth={} vb={} attrs={:?} scalar_constants={} textures={} vs_roots={} vs_used={} ps_roots={} ps_used={}",
                vs.wave32,
                ps.wave32,
                spec.render_targets.count,
                spec.depth_format,
                spec.abi.vertex_buffers.len(),
                spec.abi.vertex_attributes,
                spec.abi.scalar_constants.len(),
                spec.abi.texture_bindings.len(),
                vs.roots.len(),
                vs.used.len(),
                ps.roots.len(),
                ps.used.len()
            );

            // V37.3: opt-in, strictly equivalent explicit-ABI fallback.
            // The old explicit draw path is RGBA8, one per-vertex stream,
            // no depth, no blend. Never publish a PSO for different state.
            if std::env::var_os("XENORA_PHOENIX_V37_3_EXPLICIT").is_some_and(|v|v=="1")
                && self.devices.contains_key(&device) && !vs.wave32 && !ps.wave32
                && vs.slot=="VS" && ps.slot=="PS"
                && spec.render_targets.active()==[28] && spec.depth_format==0
                && spec.sample.count==1 && spec.sample_mask==u32::MAX
                && !spec.blend.alpha_to_coverage && !spec.blend.targets[0].blend_enable
                && !spec.blend.targets[0].logic_op_enable && spec.blend.targets[0].write_mask==15
                && spec.rasterizer.fill_mode==3 && spec.rasterizer.cull_mode==1
                && spec.rasterizer.depth_bias==0 && spec.rasterizer.depth_bias_clamp==0.0
                && spec.rasterizer.slope_scaled_depth_bias==0.0
                && spec.rasterizer.forced_sample_count==0 && spec.rasterizer.conservative_raster==0
                && spec.abi.vertex_buffers.len()==1 && spec.abi.vertex_buffers[0].slot==0
                && spec.abi.vertex_buffers[0].step_rate==xenora_shader::InputRate::PerVertex
                && !spec.abi.vertex_attributes.is_empty()
                && spec.abi.texture_bindings.is_empty() && spec.abi.scalar_constants.is_empty()
                && spec.abi.scalar_buffers.is_empty() && spec.abi.constant_buffers.is_empty()
                && self.root_signatures.get(&root_signature).is_some_and(|layout|{
                    layout.device==device && layout.model.static_samplers.is_empty() &&
                    [(vs,1u32),(ps,5u32)].iter().all(|(record,visibility)|{
                        record.roots.iter().all(|r|r.kind==1 && r.words==2 && r.table_offset_dwords==0 &&
                            layout.model.parameters.get(usize::from(r.root_slot)).is_some_and(|p|{
                                (p.visibility==0 || u32::from(p.visibility)==*visibility) &&
                                matches!(&p.binding,Binding::Descriptor{kind:2|3,register,space:0,flags:0} if *register==r.register)
                            })) && record.used.iter().all(|u|u.root_kind==1 && u.kind!=3)
                    })
                }) {
                // V27 performs the independent lane-safety check, derives the
                // direct buffer extents and prepares a real Metal pipeline.
                // A compiler rejection remains an error, not a success handle.
                match self.phoenix_v27_create_direct_pipeline(device,vertex,pixel,vs,ps,&spec.abi){
                    Ok(h)=>{eprintln!("[PHOENIX-V37.3-EXPLICIT] prepared handle={}",h.to_u64());return Ok(h);}
                    Err(e)=>{eprintln!("[PHOENIX-V37.3-EXPLICIT] rejected: {e}");return Err(e);}
                }
            }
            if std::env::var_os("XENORA_PHOENIX_V37_3_RESOURCE_TRACE").is_some_and(|v| v == "1") {
                eprintln!(
                    "[PHOENIX-V37.3-RESOURCE-PLAN] VS={:?} PS={:?}",
                    vs.phoenix_v373_resource_plan(),
                    ps.phoenix_v373_resource_plan()
                );
                // PHOENIX_V42_SLOT86_RESOURCE: expose the exact ABI blockers,
                // without changing which pipelines are eligible for execution.
                eprintln!(
                    "[PHOENIX-V42-ABI] device_ok={} stages_ok={} wave64={} rt_count={} rt_formats={:?} depth={} vertex_buffers={:?} attrs={:?} constants={} textures={}",
                    self.devices.contains_key(&device),
                    vs.slot == "VS" && ps.slot == "PS",
                    !vs.wave32 && !ps.wave32,
                    spec.render_targets.count,
                    spec.render_targets.active(),
                    spec.depth_format,
                    spec.abi.vertex_buffers,
                    spec.abi.vertex_attributes,
                    spec.abi.scalar_constants.len(),
                    spec.abi.texture_bindings.len()
                );
                for record in [vs, ps] {
                    for line in record.phoenix_v42_resource_diagnostics() {
                        eprintln!("[PHOENIX-V42-ROOT] {} {line}", record.slot);
                    }
                }
            }
            return Err(GraphicsError::Unsupported(
                "V36 native Wave64 input/root ABI not implemented for this pipeline",
            ));
        }
        let color_format = spec.render_targets.active()[0];
        if crate::graphics_pipeline::phoenix_v36_6_color_bpp(color_format).is_none()
            || (color_format != 28
                && (!std::env::var_os("XENORA_PHOENIX_V36_6_FORMATS").is_some_and(|v| v == "1")
                    || self.phoenix_v36_6_color_clear.is_none()))
        {
            return Err(GraphicsError::Unsupported(
                "V36.6 color format backend not enabled",
            ));
        }
        // RectList pipelines (stream topology type 19) compile through
        // the output-space completion wrapper; every other type keeps
        // the triangle-list entry it compiled with before.
        let topology = if spec.topology == crate::pipeline_stream::PrimitiveTopology::RectList {
            v36::Topology::RectList
        } else {
            v36::Topology::Triangle
        };
        let translated = v36::compile_with_topology(vertex, pixel, &v36::Abi::new(0), topology)
            .map_err(|e| GraphicsError::BackendError(format!("V36 graphics analysis: {e}")))?;
        let descriptor = translated
            .vertex
            .descriptor
            .as_ref()
            .filter(|d| d.dynamic)
            .ok_or(GraphicsError::InvalidDescriptor)?;
        let mut roots = vs.roots.iter().filter(|r| {
            r.kind == 1
                && r.words == 2
                && r.table_offset_dwords == 0
                && r.user_data == descriptor.low
        });
        let root = roots.next().ok_or(GraphicsError::Unsupported(
            "V36 descriptor user SGPR pair has no matching direct root",
        ))?;
        if roots.next().is_some()
            || descriptor.high != descriptor.low + 1
            || vs.used.iter().any(|u| {
                u.root_kind != 1 || u.root_slot != root.root_slot || u.register != root.register
            })
            || !ps.used.is_empty()
        {
            return Err(GraphicsError::Unsupported(
                "V36 ambiguous or additional native resources",
            ));
        }
        let layout = self
            .root_signatures
            .get(&root_signature)
            .ok_or(GraphicsError::InvalidDescriptor)?;
        let parameter = layout
            .model
            .parameters
            .get(usize::from(root.root_slot))
            .ok_or(GraphicsError::InvalidDescriptor)?;
        let register_space = phoenix_v36_2_root_space(&parameter.binding, root.register)
            .ok_or_else(|| {
                eprintln!(
                    "[PHOENIX-V36.2-ROOT-REJECT] slot={} register={} binding={:?}",
                    root.root_slot, root.register, &parameter.binding
                );
                GraphicsError::Unsupported(
                    "V36 requires matching direct root SRV in supported register space",
                )
            })?;
        eprintln!(
            "[PHOENIX-V36.2-ROOT] slot={} register={} space={} user_sgpr={}",
            root.root_slot, root.register, register_space, root.user_data
        );
        let compiler = self
            .phoenix_v36_graphics_compiler
            .as_ref()
            .ok_or(GraphicsError::NativeMetalRequired)?;
        if self.phoenix_v36_graphics_renderer.is_none() {
            return Err(GraphicsError::NativeMetalRequired);
        }
        let attachments = spec
            .render_targets
            .active()
            .iter()
            .enumerate()
            .map(|(i, &format)| {
                crate::graphics_pipeline::attachment_blend(&spec.blend, i)
                    .map(|blend| (format, blend))
                    .ok_or(GraphicsError::InvalidDescriptor)
            })
            .collect::<Result<Vec<_>, _>>()?;
        let compiled = with_bounded_pso_compile(|| {
            compiler(vertex, pixel, &attachments, spec.depth_format, topology)
        })?;
        let exact_descriptor = compiled
            .prepared_desc
            .as_ref()
            .is_some_and(|desc| desc.msl.as_ref() == translated.msl);
        if (compiled.prepared.is_none() && !exact_descriptor)
            || &*compiled.msl != translated.msl.as_str()
        {
            return Err(GraphicsError::Unsupported(
                "V36 backend did not prepare the exact translation",
            ));
        }
        let plan = PhoenixV36GraphicsPlan {
            pixel_code: Arc::from(pixel),
            attachments: attachments.into(),
            code: vertex.to_vec(),
            stage: translated.vertex,
            root_signature,
            root_slot: root.root_slot,
            register: root.register,
            register_space,
            color_format,
            additional_formats: spec.render_targets.active()[1..].to_vec(),
            depth_format: spec.depth_format,
            depth_state,
            stencil_state,
            topology,
        };
        let handle = self.allocate_handle();
        self.rdna2_pipelines.insert(
            handle,
            Rdna2PipelineEntry {
                phoenix_v44: None,
                device,
                compiled: Some(compiled),
                abi: None,
                phoenix_v27_roots: None,
                phoenix_v36_graphics: Some(plan),
            },
        );
        self.bump_rdna2_pipelines_version();
        self.milestone_pipelines_created = self.milestone_pipelines_created.saturating_add(1);
        eprintln!(
            "[PHOENIX-V36-GRAPHICS-PSO] registered pipeline handle={} root_slot={}",
            handle.to_u64(),
            root.root_slot
        );
        eprintln!(
            "[PHOENIX-V36.6-PSO] color_dxgi={color_format} depth_dxgi={} samples=1 handle={}",
            spec.depth_format,
            handle.to_u64()
        );
        Ok(handle)
    }

    /// Read the live root SRV into `scratch` and validate the dynamic access
    /// extent against it.
    ///
    /// Only a capped prefix is read first: most roots touch a small prefix
    /// (scalar offsets and dynamic loads near the base), and copying a
    /// multi-megabyte remainder per draw dominated the frame loop. The full
    /// extent is read only when the prefix fails validation. Validation is
    /// deterministic and side-effect free for the same bytes, so the first
    /// result is kept and only a fallback re-read is validated again.
    fn read_and_validate_root(
        scratch: &mut Vec<u8>,
        extent: usize,
        mut read: impl FnMut(&mut Vec<u8>, usize) -> Result<(), GraphicsError>,
        validate: impl Fn(&[u8]) -> Result<(), String>,
    ) -> Result<(), GraphicsError> {
        const ROOT_PREFIX_CAP: usize = 256 * 1024;
        read(scratch, extent.min(ROOT_PREFIX_CAP))?;
        match validate(scratch) {
            Ok(()) => return Ok(()),
            // No more bytes exist: the prefix result is final.
            Err(first) if scratch.len() >= extent => {
                return Err(GraphicsError::BackendError(format!(
                    "V36 live root extent: {first}"
                )));
            }
            Err(_) => {}
        }
        read(scratch, extent)?;
        validate(scratch)
            .map_err(|e| GraphicsError::BackendError(format!("V36 live root extent: {e}")))
    }

    /// Resolve the exact live root SRV, preserving the real mapped extent.
    /// Native indexed draws use adjusted guest indices, not gathered CPU positions.
    fn phoenix_v36_draw_pulling(
        &mut self,
        st: &mut PhoenixV36ExecState,
        entry: &Rdna2PipelineEntry,
        memory: &GuestMemory,
        device: GraphicsHandle,
        count: u32,
        base_vertex: u32,
        indices: Option<&[u32]>,
    ) -> Result<(), GraphicsError> {
        use xenora_shader::phoenix_v36_graphics as v36;
        let plan = entry
            .phoenix_v36_graphics
            .as_ref()
            .ok_or(GraphicsError::InvalidDescriptor)?;
        if entry.device != device || count == 0 || count % 3 != 0 {
            return Err(GraphicsError::InvalidDescriptor);
        }
        // Descriptor-less backends need the original shaders after a burst eviction.
        let compiled = entry
            .compiled
            .as_deref()
            .ok_or(GraphicsError::InvalidDescriptor)?;
        let rebuilt;
        let active = if compiled.prepared.is_none() && compiled.prepared_desc.is_none() {
            let compiler = self
                .phoenix_v36_graphics_compiler
                .as_ref()
                .ok_or(GraphicsError::NativeMetalRequired)?;
            rebuilt = with_bounded_pso_compile(|| {
                compiler(
                    &plan.code,
                    &plan.pixel_code,
                    &plan.attachments,
                    plan.depth_format,
                    plan.topology,
                )
            })?;
            if rebuilt.msl != compiled.msl || rebuilt.prepared.is_none() {
                return Err(GraphicsError::InvalidDescriptor);
            }
            // Cache the rebuild in the registry entry: discarding it
            // re-ran the full compiler callback on every subsequent
            // draw until the next present-boundary release. A miss
            // (entry destroyed meanwhile) only loses the caching.
            if self
                .rdna2_pipelines
                .store_rebuilt_compiled(entry as *const Rdna2PipelineEntry, rebuilt.clone())
            {
                self.bump_rdna2_pipelines_version();
            }
            &rebuilt
        } else {
            compiled
        };
        let (prepared, prepared_desc) = (active.prepared.as_ref(), active.prepared_desc.as_ref());
        // RectList completion lives in the vertex wrapper keyed on the
        // issued vertex id, so it covers non-indexed draws only; an
        // indexed RectList draw would need index-buffer expansion.
        let issued_count = if plan.topology == v36::Topology::RectList {
            if indices.is_some() {
                return Err(GraphicsError::Unsupported(
                    "V36 RectList indexed draws are not expanded",
                ));
            }
            v36::rect_expanded_vertex_count(count).ok_or(GraphicsError::InvalidDescriptor)?
        } else {
            count
        };
        let (signature, layout) = st
            .bindings
            .root_signature
            .as_ref()
            .ok_or(GraphicsError::InvalidDescriptor)?;
        let slot = usize::from(plan.root_slot);
        // The bound root signature need not be the identical COM object the
        // pipeline was created with: what matters is that its layout at
        // the plan's slot is the same descriptor binding (kind/register/
        // space). Distinct-but-equal root signature objects are legal.
        let _ = signature;
        if !matches!(layout.model.parameters.get(slot).map(|p|&p.binding),Some(Binding::Descriptor{kind:3,register,space,..}) if *register==plan.register && *space==plan.register_space)
        {
            return Err(GraphicsError::InvalidDescriptor);
        }
        let address = match st.bindings.root_srvs.get(&slot) {
            Some(address) => *address,
            None => {
                // Bound through a descriptor table instead of a raw root
                // SRV: resolve slot 0 of the table to its source address.
                let desc = self.resolve_binding(
                    &st.bindings,
                    RequiredBinding::Table {
                        parameter: slot,
                        descriptor_offset: 0,
                    },
                    st.bindings.srv_heap,
                )?;
                let guest_base =
                    |resource: GraphicsHandle, off: u64| -> Result<u64, GraphicsError> {
                        let r = self
                            .resources
                            .get(&resource)
                            .ok_or(GraphicsError::InvalidResourceHandle)?;
                        r.guest_backing_addr
                            .ok_or(GraphicsError::InvalidDescriptor)?
                            .checked_add(off)
                            .ok_or(GraphicsError::InvalidDescriptor)
                    };
                match desc {
                    Descriptor::RawBufferSrv {
                        resource, _offset, ..
                    }
                    | Descriptor::R16UintBufferSrv {
                        resource, _offset, ..
                    }
                    | Descriptor::TypedBufferSrv { resource, _offset, .. }
                    | Descriptor::R32UintBufferSrv {
                        resource, _offset, ..
                    } => guest_base(resource, _offset)?,
                    Descriptor::StructuredBufferSrv {
                        resource, first, ..
                    } => guest_base(resource, first)?,
                    Descriptor::PhoenixV23Structured { base, .. } => base,
                    Descriptor::PhoenixV22Srgb1d { address, .. } => address,
                    Descriptor::SparseRawSrv { _address, .. } => _address,
                    // A volume can describe reserved VA before any pages exist.
                    // It cannot supply a buffer address or be sampled here.
                    Descriptor::SparseTypedTextureSrv { _dimension: 4, _format: 10, .. } => {
                        return Err(GraphicsError::InvalidDescriptor);
                    }
                    Descriptor::SparseTypedTextureSrv { _address, .. } => _address,
                    _ => return Err(GraphicsError::InvalidDescriptor),
                }
            }
        };
        if address == 0 || address >> 48 != 0 || address & 3 != 0 {
            return Err(GraphicsError::InvalidGpuAddress);
        }
        let (handle, offset) = self.translate_gpu_address(device, address, 4)?;
        let source = self
            .resources
            .get(&handle)
            .ok_or(GraphicsError::InvalidResourceHandle)?;
        if source.device != device
            || source.desc.dimension != ResourceDimension::Buffer
            || st.target_handle == Some(handle)
            || (source.state.0 != 0
                && (source.state.0 & !READ_STATES != 0
                    || source.state.0 & ResourceStates::NON_PIXEL_SHADER_RESOURCE.0 == 0))
        {
            return Err(GraphicsError::ResourceLifetimeViolation);
        }
        let capacity = usize::try_from(source.desc.width)
            .map_err(|_| GraphicsError::InvalidDescriptor)?
            .min(source.data.len());
        let extent = capacity
            .checked_sub(offset)
            .filter(|&n| n >= 4 && n <= u32::MAX as usize)
            .ok_or(GraphicsError::InvalidDescriptor)?;
        // Verify a complete contiguous VA mapping, not a guessed prefix.
        if self.translate_gpu_address(device, address, extent as u64)? != (handle, offset) {
            return Err(GraphicsError::InvalidDescriptor);
        }
        let (validation_count, validation_base) = if let Some(indices) = indices {
            if indices.len() != count as usize || base_vertex != 0 {
                return Err(GraphicsError::InvalidDescriptor);
            }
            let max = *indices.iter().max().ok_or(GraphicsError::IndexOutOfRange)?;
            (max.checked_add(1).ok_or(GraphicsError::IndexOutOfRange)?, 0)
        } else {
            (count, base_vertex)
        };
        let packet = with_root_scratch(|scratch| -> Result<Vec<u8>, GraphicsError> {
            Self::read_and_validate_root(
                scratch,
                extent,
                |buf, n| {
                    buf.clear();
                    buf.try_reserve_exact(n)
                        .map_err(|_| GraphicsError::InvalidDescriptor)?;
                    // SAFETY: after `clear` and `try_reserve_exact` the vector
                    // owns at least `n` writable spare slots exclusively, and
                    // `read_resource` fills every byte on success (guest-backed
                    // read or shadow copy) before the length is published.
                    let spare = buf.spare_capacity_mut();
                    debug_assert!(spare.len() >= n);
                    let out = unsafe {
                        std::slice::from_raw_parts_mut(spare.as_mut_ptr().cast::<u8>(), n)
                    };
                    Self::read_resource(source, memory, offset, out)?;
                    // SAFETY: `read_resource` returned `Ok`, so all `n` bytes
                    // are initialized.
                    unsafe { buf.set_len(n) };
                    Ok(())
                },
                |bytes| {
                    v36::validate_extents_with_address(
                        &plan.code,
                        &plan.stage,
                        bytes,
                        validation_count,
                        validation_base,
                        Some(address),
                    )
                },
            )?;
            // Cached per process (submit_sync.rs census pattern): this runs on
            // every draw, and a per-draw `var_os` locks the environment.
            static DIAG_DRAW_PACKET: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
            let diag_draw_packet = *DIAG_DRAW_PACKET.get_or_init(|| {
                std::env::var_os("XENORA_DIAG_DRAW_PACKET").is_some_and(|v| v == "1")
            });
            if diag_draw_packet {
                static DIAG_PKT_N: std::sync::atomic::AtomicUsize =
                    std::sync::atomic::AtomicUsize::new(0);
                let n = DIAG_PKT_N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                if n < 3 || n == 300 {
                    eprintln!(
                        "[PHOENIX-DIAG-DRAW-PACKET] n={n} address={address:#x} source={handle:?} offset={offset} extent={extent} read={} prefix={:02x?}",
                        scratch.len(),
                        &scratch[..scratch.len().min(128)]
                    );
                }
            }
            v36::root_packet(scratch, base_vertex, address).map_err(GraphicsError::BackendError)
        })?;
        let target_handle = st
            .target_handle
            .ok_or(GraphicsError::InvalidResourceHandle)?;
        if !plan.additional_formats.is_empty() || st.additional[0].is_some() {
            if plan.depth_format != 0 || st.depth_target.is_some() {
                return Err(GraphicsError::Unsupported(
                    "V36 multi-target depth attachment",
                ));
            }
            let renderer = self
                .phoenix_v36_graphics_renderer
                .clone()
                .ok_or(GraphicsError::NativeMetalRequired)?;
            let viewport = st.viewport;
            let clear_color = st.clear_color;
            let (stencil_reference, blend_factor, quad_mask, depth_bounds) = (
                st.stencil_reference,
                st.blend_factor,
                st.quad_mask,
                st.depth_bounds,
            );
            return self.render_color_set(
                st,
                device,
                target_handle,
                plan.color_format,
                &plan.additional_formats,
                |seeds| {
                    renderer(&PhoenixV36GraphicsDraw {
                        target_handle,
                        prepared,
                        prepared_desc,
                        root_packet: &packet,
                        indices,
                        vertex_count: issued_count,
                        viewport,
                        clear_color,
                        initial_pixels: Some(seeds[0]),
                        additional: &seeds[1..],
                        color_format: plan.color_format,
                        depth: None,
                        depth_state: plan.depth_state,
                        stencil_state: plan.stencil_state,
                        stencil_reference,
                        blend_factor,
                        quad_mask,
                        retained_target: None,
                        depth_bounds,
                    })
                },
            );
        }
        let single_output = |mut outputs: Vec<Vec<u8>>| {
            if outputs.len() != 1 {
                return Err(GraphicsError::InvalidDescriptor);
            }
            Ok(outputs.remove(0))
        };
        let msaa_fmt = self
            .phoenix_v16_msaa
            .get(&target_handle)
            .map(|r| u32::from_le_bytes(r.desc.clear[..4].try_into().unwrap()));
        if msaa_fmt == Some(28) {
            // Retained RGBA8 path: same token ring as the BGRA branch
            // below, but bytes are RGBA end to end (no channel swap).
            let (device_ok, is_depth, samples, state0, clear_mask, dw, dh, base, bytes) = {
                let r = self.phoenix_v16_msaa.get(&target_handle).unwrap();
                (
                    r.device == device,
                    r.desc.depth,
                    r.desc.samples,
                    r.state.0,
                    r.phoenix_v368_clear_mask,
                    r.desc.width as usize,
                    r.desc.height as usize,
                    r.desc.base,
                    r.desc.bytes,
                )
            };
            let (width, height) = st.viewport;
            if plan.color_format != 28
                || !device_ok
                || is_depth
                || samples != 1
                || (dw, dh) != (width, height)
                || st
                    .scissor
                    .is_some_and(|x| x != (0, 0, width as i32, height as i32))
                || (!memory.cxxviii_is_physical_span(base, bytes)
                    && memory.clxxvii_sparse_backing(base, bytes).is_none())
            {
                eprintln!(
                    "[PHOENIX-V36.6-RGBA-REJECT] target={target_handle:?} state={state0:#x} clear_mask={clear_mask} plan_fmt={} dims={dw}x{dh} viewport={width}x{height}",
                    plan.color_format
                );
                return Err(GraphicsError::Unsupported(
                    "V36.6 retained RGBA draw state/extent/initialization",
                ));
            }
            if self
                .phoenix_v16_msaa
                .iter()
                .any(|(h, x)| *h != target_handle && x.device == device && x.desc.base == base)
            {
                return Err(GraphicsError::ResourceLifetimeViolation);
            }
            let depth: Option<PhoenixV16MsaaToken> = if st.depth_target.is_some() {
                self.phoenix_v368_depth_for_draw(
                    st.depth_target,
                    device,
                    plan.depth_format,
                    [
                        plan.depth_state[0],
                        u32::from(
                            plan.depth_state[1] != 0
                                || (plan.stencil_state[0] != 0
                                    && plan.stencil_state[2] != 0
                                    && plan.stencil_state[3..6].iter().any(|&op| op != 1)),
                        ),
                    ],
                    st.viewport,
                    memory,
                )?
            } else if plan.depth_format == 0 {
                None
            } else {
                // Pipeline declares a depth format but the guest bound no
                // DSV: synthesize a per-execution depth token at the
                // viewport extent (no guest resource is created).
                self.phoenix_v368_synth_depth_for_draw(st, plan.depth_format, (width, height))?
            };
            let token = self
                .phoenix_v16_msaa
                .get(&target_handle)
                .unwrap()
                .token
                .clone();
            let total = width
                .checked_mul(height)
                .and_then(|p| p.checked_mul(4))
                .ok_or(GraphicsError::InvalidViewport)?;
            let renderer = self
                .phoenix_v36_graphics_renderer
                .clone()
                .ok_or(GraphicsError::NativeMetalRequired)?;
            // In-place render into the retained token texture (load
            // action): no initial readback/upload, no result readback or
            // write-back. The token holds the frame afterwards.
            let _pixels = renderer(&PhoenixV36GraphicsDraw {
                additional: &[],
                target_handle,
                prepared,
                prepared_desc,
                root_packet: &packet,
                indices,
                vertex_count: issued_count,
                viewport: st.viewport,
                clear_color: st.clear_color,
                initial_pixels: None,
                color_format: 28,
                depth: depth.as_ref(),
                depth_state: plan.depth_state,
                stencil_state: plan.stencil_state,
                stencil_reference: st.stencil_reference,
                blend_factor: st.blend_factor,
                quad_mask: st.quad_mask,
                retained_target: Some(&token),
                depth_bounds: st.depth_bounds,
            })
            .and_then(single_output)?;
            st.pending_clear = false;
            st.rendered_output = None;
            st.draw_count += 1;
            st.phoenix_v18_attachment_work = true;
            // PHOENIX_V36.8_PRESENT_RESOLVE stamp: record this successful
            // in-place draw for present-time association (presentation.rs).
            // Only stamped after the renderer succeeded and the draw-time
            // span/format validation above passed.
            self.phoenix_v36_8_draw_seq = self.phoenix_v36_8_draw_seq.saturating_add(1);
            let draw_seq = self.phoenix_v36_8_draw_seq;
            if let Some(entry) = self.phoenix_v16_msaa.get_mut(&target_handle) {
                entry.phoenix_v36_8_draw_seq = draw_seq;
            }
            self.phoenix_v36_8_present_source = Some((target_handle, draw_seq));
            static RGBA_DRAW_LOG_COUNT: std::sync::atomic::AtomicU64 =
                std::sync::atomic::AtomicU64::new(0);
            if submit_sync_log_sample(&RGBA_DRAW_LOG_COUNT).is_some() {
                eprintln!(
                    "[PHOENIX-V36.6-RGBA-DRAW] vertices={count} bytes={total} native=true in_place=true target={target_handle:?} base={base:#x}"
                );
            }
            static DIAG_DRAW_CONTENT: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
            let diag_draw_content = *DIAG_DRAW_CONTENT.get_or_init(|| {
                std::env::var_os("XENORA_DIAG_DRAW_CONTENT").is_some_and(|v| v == "1")
            });
            if diag_draw_content {
                static DIAG_N: std::sync::atomic::AtomicUsize =
                    std::sync::atomic::AtomicUsize::new(0);
                let n = DIAG_N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                if n < 4 {
                    // Samples=1 retained tokens read back through the
                    // phoenix_v370_read_color callback (alpha_read slot);
                    // the V36.8 resolve callback demands samples > 1.
                    match self.phoenix_v369_alpha_read.as_ref() {
                        Some(cb) => match cb(&token) {
                            Ok(raw) => {
                                let mut hash = 0xcbf29ce484222325u64;
                                let mut varied = false;
                                let mut nonzero = 0usize;
                                if let Some(first) = raw.get(..4) {
                                    for p in raw.chunks_exact(4) {
                                        varied |= p != first;
                                        nonzero += usize::from(p.iter().any(|&b| b != 0));
                                        for &b in p {
                                            hash =
                                                (hash ^ u64::from(b)).wrapping_mul(0x100000001b3);
                                        }
                                    }
                                }
                                eprintln!(
                                    "[PHOENIX-DIAG-DRAW-CONTENT] n={n} target={target_handle:?} hash={hash:016x} varied={varied} nonzero_texels={nonzero} first_texel={first:?} bytes={}",
                                    raw.len(),
                                    first = raw.get(..4),
                                );
                            }
                            Err(e) => eprintln!(
                                "[PHOENIX-DIAG-DRAW-CONTENT] n={n} target={target_handle:?} readback rejected: {e:?}"
                            ),
                        },
                        None => eprintln!(
                            "[PHOENIX-DIAG-DRAW-CONTENT] n={n} target={target_handle:?} no resolve callback"
                        ),
                    }
                }
            }
            return Ok(());
        }
        // Preserve the native BGRA attachment and load it directly, without
        // materializing a CPU image or reinterpreting the channel order.
        if self.phoenix_v16_msaa.contains_key(&target_handle) {
            let r = self.phoenix_v370_color_entry(target_handle, 87)?;
            let (width, height) = st.viewport;
            if plan.color_format != 87
                || r.device != device
                || r.state != ResourceStates::RENDER_TARGET
                || r.phoenix_v368_clear_mask & 4 == 0
                || (r.desc.width, r.desc.height) != (width, height)
                || st
                    .scissor
                    .is_some_and(|x| x != (0, 0, width as i32, height as i32))
                || (!memory.cxxviii_is_physical_span(r.desc.base, r.desc.bytes)
                    && memory
                        .clxxvii_sparse_backing(r.desc.base, r.desc.bytes)
                        .is_none())
            {
                return Err(GraphicsError::Unsupported(
                    "V37.0 retained BGRA draw state/extent/initialization",
                ));
            }
            if self.phoenix_v16_msaa.iter().any(|(h, x)| {
                *h != target_handle && x.device == device && x.desc.base == r.desc.base
            }) {
                return Err(GraphicsError::ResourceLifetimeViolation);
            }
            let depth = self.phoenix_v368_depth_for_draw(
                st.depth_target,
                device,
                plan.depth_format,
                [
                    plan.depth_state[0],
                    u32::from(
                        plan.depth_state[1] != 0
                            || (plan.stencil_state[0] != 0
                                && plan.stencil_state[2] != 0
                                && plan.stencil_state[3..6].iter().any(|&op| op != 1)),
                    ),
                ],
                st.viewport,
                memory,
            )?;
            let token = r.token.clone();
            let total = width
                .checked_mul(height)
                .and_then(|p| p.checked_mul(4))
                .ok_or(GraphicsError::InvalidViewport)?;
            let renderer = self
                .phoenix_v36_graphics_renderer
                .clone()
                .ok_or(GraphicsError::NativeMetalRequired)?;
            let pixels = renderer(&PhoenixV36GraphicsDraw {
                additional: &[],
                target_handle,
                prepared,
                prepared_desc,
                root_packet: &packet,
                indices,
                vertex_count: issued_count,
                viewport: st.viewport,
                clear_color: st.clear_color,
                initial_pixels: None,
                color_format: 87,
                depth: depth.as_ref(),
                depth_state: plan.depth_state,
                stencil_state: plan.stencil_state,
                stencil_reference: st.stencil_reference,
                blend_factor: st.blend_factor,
                quad_mask: st.quad_mask,
                retained_target: Some(&token),
                depth_bounds: st.depth_bounds,
            })
            .and_then(single_output)?;
            if !pixels.is_empty() {
                return Err(GraphicsError::InvalidDescriptor);
            }
            st.pending_clear = false;
            st.rendered_output = None;
            st.draw_count += 1;
            st.phoenix_v18_attachment_work = true;
            eprintln!(
                "[PHOENIX-V37.0-BGRA-DRAW] vertices={count} bytes={total} native=true in_place=true"
            );
            return Ok(());
        }
        let target = self
            .resources
            .get(&target_handle)
            .ok_or(GraphicsError::InvalidResourceHandle)?;
        let (width, height) = st.viewport;
        let depth = self.phoenix_v368_depth_for_draw(
            st.depth_target,
            device,
            plan.depth_format,
            [
                plan.depth_state[0],
                u32::from(
                    plan.depth_state[1] != 0
                        || (plan.stencil_state[0] != 0
                            && plan.stencil_state[2] != 0
                            && plan.stencil_state[3..6].iter().any(|&op| op != 1)),
                ),
            ],
            st.viewport,
            memory,
        )?;
        if plan.color_format != 28 {
            let bpp = crate::graphics_pipeline::phoenix_v36_6_color_bpp(plan.color_format)
                .ok_or(GraphicsError::InvalidDescriptor)?;
            let total = width
                .checked_mul(height)
                .and_then(|n| n.checked_mul(bpp))
                .ok_or(GraphicsError::InvalidViewport)?;
            if target.device != device
                || target.dxgi_format != plan.color_format
                || target.state != ResourceStates::RENDER_TARGET
                || target.desc.dimension != ResourceDimension::Texture2D
                || target.desc.depth_or_array_size != 1
                || target.desc.mip_levels != 1
                || target.guest_backing_addr.is_some()
                || self.swizzle_modes.contains_key(&target_handle)
                || width == 0
                || height == 0
                || width != target.desc.width as usize
                || height != target.desc.height as usize
                || target.data.len() != total
                || st
                    .scissor
                    .is_some_and(|r| r != (0, 0, width as i32, height as i32))
            {
                return Err(GraphicsError::Unsupported(
                    "V36.6 raw attachment state, backing, format or viewport",
                ));
            }
            // OM binding itself does not clear a raw attachment. The ordered
            // explicit clear command writes the actual format before drawing.
            let renderer = self
                .phoenix_v36_graphics_renderer
                .clone()
                .ok_or(GraphicsError::NativeMetalRequired)?;
            let pixels = renderer(&PhoenixV36GraphicsDraw {
                additional: &[],
                target_handle,
                prepared,
                prepared_desc,
                root_packet: &packet,
                indices,
                vertex_count: issued_count,
                viewport: st.viewport,
                clear_color: st.clear_color,
                initial_pixels: Some(&target.data),
                color_format: plan.color_format,
                depth: depth.as_ref(),
                depth_state: plan.depth_state,
                stencil_state: plan.stencil_state,
                stencil_reference: st.stencil_reference,
                blend_factor: st.blend_factor,
                quad_mask: st.quad_mask,
                retained_target: None,
                depth_bounds: st.depth_bounds,
            })
            .and_then(single_output)?;
            if pixels.len() != total {
                return Err(GraphicsError::BackendError(
                    "V36.6 wrong raw framebuffer extent".into(),
                ));
            }
            // Lengths are equal (`pixels.len() == total` above and
            // `target.data.len() == total` in the state check), so move
            // the owned framebuffer in instead of copying the full
            // frame; the replaced allocation drops here.
            let target_res = self
                .resources
                .get_mut(&target_handle)
                .ok_or(GraphicsError::InvalidResourceHandle)?;
            drop(std::mem::replace(&mut target_res.data, pixels));
            // Raw offscreen attachment is not a display RGBA8 frame. Never
            // publish it as one. It remains available to typed future copies.
            st.pending_clear = false;
            st.rendered_output = None;
            st.draw_count += 1;
            st.phoenix_v18_attachment_work = true;
            eprintln!(
                "[PHOENIX-V36.6-RAW-DRAW] dxgi={} vertices={count} bytes={total}",
                plan.color_format
            );
            return Ok(());
        }
        if target.device != device
            || target.dxgi_format != 28
            || target.texture_format != Some(TextureFormat::Rgba8Unorm)
            || target.state.0 != ResourceStates::RENDER_TARGET.0
            || width == 0
            || height == 0
            || width > target.desc.width as usize
            || height > target.desc.height as usize
        {
            return Err(GraphicsError::Unsupported(
                "V36 requires live RGBA8 render attachment and matching viewport",
            ));
        }
        let total = width
            .checked_mul(height)
            .and_then(|n| n.checked_mul(4))
            .ok_or(GraphicsError::InvalidViewport)?;
        let target_bytes = (target.desc.width as usize)
            .checked_mul(target.desc.height as usize)
            .and_then(|n| n.checked_mul(4))
            .ok_or(GraphicsError::InvalidViewport)?;
        if ((target.data.len() as u64).max(target.shadow_len) as usize) < target_bytes {
            return Err(GraphicsError::InvalidDescriptor);
        }
        // Preserve the actual previous attachment contents for untouched pixels.
        let mut initial = Vec::new();
        let tw = target.desc.width as usize;
        let initial_pixels = if st.pending_clear {
            None
        } else if width == tw && target.data.len() >= total {
            // The renderer borrows the attachment until it returns. Only
            // cropped rows or an incomplete shadow need a staging buffer.
            Some(&target.data[..total])
        } else {
            initial.resize(total, 0);
            for y in 0..height {
                // A bind-dropped shadow reads as zeros here rather than
                // panicking on an empty `data` (capacity is shadow_len).
                if let Some(row) = target.data.get(y * tw * 4..y * tw * 4 + width * 4) {
                    initial[y * width * 4..(y + 1) * width * 4].copy_from_slice(row);
                }
            }
            Some(initial.as_slice())
        };
        let renderer = self
            .phoenix_v36_graphics_renderer
            .clone()
            .ok_or(GraphicsError::NativeMetalRequired)?;
        let pixels = renderer(&PhoenixV36GraphicsDraw {
            additional: &[],
            target_handle,
            prepared,
            prepared_desc,
            root_packet: &packet,
            indices,
            vertex_count: issued_count,
            viewport: st.viewport,
            clear_color: st.clear_color,
            initial_pixels,
            color_format: 28,
            depth: depth.as_ref(),
            depth_state: plan.depth_state,
            stencil_state: plan.stencil_state,
            stencil_reference: st.stencil_reference,
            blend_factor: st.blend_factor,
            quad_mask: st.quad_mask,
            retained_target: None,
            depth_bounds: st.depth_bounds,
        })
        .and_then(single_output)?;
        if pixels.len() != total {
            return Err(GraphicsError::BackendError(
                "V36 wrong framebuffer extent".into(),
            ));
        }
        Self::phoenix_v36_commit_draw_full(
            &mut self.resources,
            st.viewport,
            st.scissor,
            st.clear_color,
            st.target_handle,
            &mut st.rendered_output,
            &mut st.pending_clear,
            pixels,
        )?;
        st.draw_count += 1;
        static GRAPHICS_DRAW_LOG_COUNT: std::sync::atomic::AtomicU64 =
            std::sync::atomic::AtomicU64::new(0);
        if submit_sync_log_sample(&GRAPHICS_DRAW_LOG_COUNT).is_some() {
            eprintln!(
                "[PHOENIX-V36-GRAPHICS-DRAW] native Metal completion vertices={} indexed={} root_bytes={} target={}x{}",
                count,
                indices.is_some(),
                extent,
                width,
                height
            );
        }
        Ok(())
    }

    /// Parse `XR2S` (version 1) shader containers and compile them when a
    /// translator backend is attached.
    pub(crate) fn create_rdna2_pipeline(
        &mut self,
        device: GraphicsHandle,
        vs_container: &[u8],
        ps_container: &[u8],
    ) -> Result<GraphicsHandle, GraphicsError> {
        if !self.devices.contains_key(&device) {
            return Err(GraphicsError::InvalidDeviceHandle);
        }
        let vs_code = Self::parse_xr2s_container(vs_container, 0)?;
        let ps_code = Self::parse_xr2s_container(ps_container, 1)?;
        let compiled = if let Some(compiler) = &self.rdna2_compiler {
            Some(with_bounded_pso_compile(|| compiler(vs_code, ps_code))?)
        } else if self.backend_id == GraphicsBackendId::MetalNative {
            return Err(GraphicsError::NativeMetalRequired);
        } else {
            None
        };
        let handle = self.allocate_handle();
        self.rdna2_pipelines.insert(
            handle,
            Rdna2PipelineEntry {
                phoenix_v44: None,
                device,
                compiled,
                abi: None,
                phoenix_v27_roots: None,
                phoenix_v36_graphics: None,
            },
        );
        self.bump_rdna2_pipelines_version();
        self.milestone_pipelines_created = self.milestone_pipelines_created.saturating_add(1);
        Ok(handle)
    }

    /// Create a pipeline from guest-native RDNA2 code and an explicit ABI.
    ///
    /// The compiler must translate the code for the given ABI; there is no
    /// synthetic fallback. When no ABI compiler is attached the creation fails
    /// and nothing is allocated, so a caller cannot observe a pipeline handle
    /// that has no executable pipeline behind it.
    pub fn create_rdna2_pipeline_from_native(
        &mut self,
        device: GraphicsHandle,
        vertex_code: &[u8],
        pixel_code: &[u8],
        abi: &GraphicsAbi,
    ) -> Result<GraphicsHandle, GraphicsError> {
        if !self.devices.contains_key(&device) {
            return Err(GraphicsError::InvalidDeviceHandle);
        }
        if vertex_code.is_empty()
            || pixel_code.is_empty()
            || !vertex_code.len().is_multiple_of(4)
            || !pixel_code.len().is_multiple_of(4)
        {
            return Err(GraphicsError::Unsupported(
                "native shader code is empty or not four-byte aligned",
            ));
        }
        xenora_shader::validate_graphics_abi(abi)
            .map_err(|error| GraphicsError::BackendError(format!("graphics ABI: {error}")))?;
        let compiler = self
            .rdna2_abi_compiler
            .clone()
            .ok_or(GraphicsError::Unsupported(
                "no explicit-ABI RDNA2 pipeline compiler is configured",
            ))?;
        let compiled = with_bounded_pso_compile(|| compiler(vertex_code, pixel_code, abi))?;
        let handle = self.allocate_handle();
        self.rdna2_pipelines.insert(
            handle,
            Rdna2PipelineEntry {
                phoenix_v44: None,
                device,
                compiled: Some(compiled),
                abi: Some(abi.clone()),
                phoenix_v27_roots: None,
                phoenix_v36_graphics: None,
            },
        );
        self.bump_rdna2_pipelines_version();
        self.milestone_pipelines_created = self.milestone_pipelines_created.saturating_add(1);
        Ok(handle)
    }

    /// [`Self::create_rdna2_pipeline_from_native`] with the context lock
    /// released around the expensive compile and Metal prepare.
    ///
    /// The old shape held `graphics: &Mutex<GraphicsContext>` for the whole
    /// compile, so every prewarm worker serialized on one mutex (measured
    /// peak concurrency 1 over eight simultaneous compiles). Here:
    /// 1. under the lock: validate the device, the shader codes and the ABI,
    ///    and snapshot the compiler and prepare callbacks;
    /// 2. without the lock: run the bounded compile and, when the compiler
    ///    left a reconstructible descriptor, the prepare callback;
    /// 3. under the lock again: re-validate the device and compiler, then
    ///    publish the handle (or redo under the lock if the backend changed).
    ///
    /// Failures are never published: a compile error returns before phase 3,
    /// and a prepare error is fail-open exactly as `prepare_rdna2_pipeline`
    /// was at its caller (the pipeline stays re-preparable at draw time).
    pub(crate) fn create_rdna2_pipeline_off_lock(
        graphics: &Mutex<GraphicsContext>,
        device: GraphicsHandle,
        vertex_code: &[u8],
        pixel_code: &[u8],
        abi: &GraphicsAbi,
    ) -> Result<GraphicsHandle, GraphicsError> {
        // Phase 1: validate and snapshot under the lock.
        let (compiler, prepare) = {
            let g = graphics
                .lock()
                .map_err(|_| GraphicsError::Unsupported("graphics lock poisoned"))?;
            if !g.devices.contains_key(&device) {
                return Err(GraphicsError::InvalidDeviceHandle);
            }
            if vertex_code.is_empty()
                || pixel_code.is_empty()
                || !vertex_code.len().is_multiple_of(4)
                || !pixel_code.len().is_multiple_of(4)
            {
                return Err(GraphicsError::Unsupported(
                    "native shader code is empty or not four-byte aligned",
                ));
            }
            xenora_shader::validate_graphics_abi(abi)
                .map_err(|error| GraphicsError::BackendError(format!("graphics ABI: {error}")))?;
            let compiler = g
                .rdna2_abi_compiler
                .clone()
                .ok_or(GraphicsError::Unsupported(
                    "no explicit-ABI RDNA2 pipeline compiler is configured",
                ))?;
            (compiler, g.pipeline_prepare.clone())
        };
        // Phase 2: compile and prepare without the context lock. The
        // compile keeps its own bounded permit; the prepare callback is
        // `Send + Sync` and takes only the owned descriptor.
        let compiled = with_bounded_pso_compile(|| compiler(vertex_code, pixel_code, abi))?;
        let prepared = match (&prepare, &compiled.prepared_desc) {
            (Some(prepare), Some(descriptor)) if compiled.prepared.is_none() => {
                // Fail-open, as `prepare_rdna2_pipeline` was at its caller: a
                // prepare error leaves the entry re-preparable at draw time.
                prepare(descriptor).ok()
            }
            _ => None,
        };
        // Phase 3: re-acquire, re-validate, publish.
        let mut g = graphics
            .lock()
            .map_err(|_| GraphicsError::Unsupported("graphics lock poisoned"))?;
        if !g.devices.contains_key(&device) {
            // Handles are monotonic (`next_id` never reuses an id), so a
            // missing device is a released one, not a reused handle.
            return Err(GraphicsError::InvalidDeviceHandle);
        }
        let compiler_unchanged = g
            .rdna2_abi_compiler
            .as_ref()
            .is_some_and(|current| Arc::ptr_eq(current, &compiler));
        if !compiler_unchanged {
            // The backend was replaced while compiling: redo under the lock
            // so the published pipeline comes from the current compiler.
            let handle =
                g.create_rdna2_pipeline_from_native(device, vertex_code, pixel_code, abi)?;
            let _ = g.prepare_rdna2_pipeline(handle);
            return Ok(handle);
        }
        let prepare_unchanged = match (&prepare, &g.pipeline_prepare) {
            (Some(before), Some(current)) => Arc::ptr_eq(before, current),
            (None, None) => true,
            _ => false,
        };
        // Publication mirrors the old insert-then-prepare order exactly: the
        // registry charges the entry without `prepared` (as `insert` did
        // before the caller prepared it), then the prepared state is attached
        // in place without a second charge or version bump.
        let prepared = if prepare_unchanged { prepared } else { None };
        let handle = g.allocate_handle();
        g.rdna2_pipelines.insert(
            handle,
            Rdna2PipelineEntry {
                phoenix_v44: None,
                device,
                compiled: Some(compiled),
                abi: Some(abi.clone()),
                phoenix_v27_roots: None,
                phoenix_v36_graphics: None,
            },
        );
        g.bump_rdna2_pipelines_version();
        g.milestone_pipelines_created = g.milestone_pipelines_created.saturating_add(1);
        // Attach after the bump, in the same order the old caller did
        // (create returned, then `prepare_rdna2_pipeline` ran under the same
        // lock): the bump's retention pass never sees the new prepared state.
        if let Some(prepared) = prepared
            && let Some(entry) = g.rdna2_pipelines.get_mut(&handle)
            && let Some(compiled) = entry.compiled.as_mut()
        {
            let compiled = Arc::make_mut(compiled);
            if compiled.prepared.is_none() {
                compiled.prepared = Some(prepared);
            }
        }
        Ok(handle)
    }

    /// Construct a bounded graphics ABI for fixed-offset direct CBV/SRV
    /// loads. Only the compiler's supported Wave32 graphics forms are
    /// admitted. Table roots, heap roots, dynamic pointer chasing and
    /// Wave64 graphics are deliberately not silently approximated.
    fn phoenix_v27_direct_plan(
        vertex: &[u8],
        pixel: &[u8],
        vs: &crate::cci::NativeRecordCensus,
        ps: &crate::cci::NativeRecordCensus,
        base: &GraphicsAbi,
    ) -> Result<(GraphicsAbi, Vec<PhoenixV27StageRoots>), &'static str> {
        if vs.slot != "VS" || ps.slot != "PS" {
            return Err("V33B graphics stage mismatch");
        }
        xenora_shader::phoenix_v33b_graphics_code(vertex, vs.wave32)?;
        xenora_shader::phoenix_v33b_graphics_code(pixel, ps.wave32)?;
        if !base.scalar_buffers.is_empty()
            || !base.scalar_constants.is_empty()
            || !base.constant_buffers.is_empty()
            || !base.texture_bindings.is_empty()
        {
            return Err("V27 mixed explicit/native ABI");
        }
        let mut abi = base.clone();
        let mut stages = Vec::new();
        let mut slots = std::collections::BTreeMap::<u8, (u8, u32, u8, u32)>::new();
        for (code, record) in [(vertex, vs), (pixel, ps)] {
            let extents = xenora_shader::phoenix_v27_pointer_extents(code)?;
            if record.roots.len() > 16 || record.used.iter().any(|u| u.root_kind != 1) {
                return Err("V27 root/extent census mismatch");
            }
            let mut filtered = record.clone();
            filtered.roots.retain(|r| {
                r.kind != 1
                    || extents.contains_key(&r.user_data)
                    || record.used.iter().any(|u| u.root_slot == r.root_slot)
            });
            if filtered.roots.len() != extents.len() {
                return Err("V29 root/extent census mismatch");
            }
            filtered.root_count = filtered.roots.len() as _;
            let mut stage = PhoenixV27StageRoots {
                record: filtered.clone(),
                bindings: Vec::new(),
            };
            for r in &filtered.roots {
                if r.kind != 1
                    || r.words != 2
                    || r.table_offset_dwords != 0
                    || r.user_data % 2 != 0
                    || r.user_data > 102
                {
                    return Err("V27 non-direct root");
                }
                let need = *extents
                    .get(&r.user_data)
                    .ok_or("V27 no load for direct root")?;
                if stage.bindings.iter().any(|b| b.0 == r.root_slot) {
                    return Err("V27 duplicate root slot");
                }
                let slot = if let Some((root, reg, slot, size)) = slots.get_mut(&r.user_data) {
                    if *root != r.root_slot || *reg != r.register {
                        return Err("V27 stages disagree on shared SGPR mapping");
                    }
                    *size = (*size).max(need);
                    *slot
                } else {
                    // Existing GraphicsAbi scalar buffer entries reserve a
                    // quad. Do not allow even nominally unused overlap.
                    if slots.keys().any(|&b| {
                        u16::from(b) < u16::from(r.user_data) + 4
                            && u16::from(r.user_data) < u16::from(b) + 4
                    }) {
                        return Err("V27 overlapping scalar buffer banks");
                    }
                    let slot = (1u8..=30)
                        .find(|&s| {
                            !abi.vertex_buffers.iter().any(|b| b.slot == s)
                                && !slots.values().any(|b| b.2 == s)
                        })
                        .ok_or("V27 Metal buffer slots exhausted")?;
                    slots.insert(r.user_data, (r.root_slot, r.register, slot, need));
                    slot
                };
                stage
                    .bindings
                    .push((r.root_slot, r.register, u64::from(need), slot));
            }
            stages.push(stage);
        }
        for (sgpr, (_, _, slot, size)) in slots {
            abi.scalar_buffers
                .push(xenora_shader::ScalarBuffer { sgpr, slot });
            abi.constant_buffers
                .push(xenora_shader::ConstantBuffer { slot, size });
        }
        // Shared Metal slots require the maximum extent of both stages.
        for stage in &mut stages {
            for b in &mut stage.bindings {
                b.2 = u64::from(
                    abi.constant_buffers
                        .iter()
                        .find(|cb| cb.slot == b.3)
                        .ok_or("V27 missing slot")?
                        .size,
                );
            }
        }
        xenora_shader::validate_graphics_abi(&abi)
            .map_err(|_| "V27 generated graphics ABI rejected")?;
        Ok((abi, stages))
    }

    // PHOENIX_V43_STAGE_ABI: preserve the V27 live-resource resolver but
    // allocate separate Metal streams for independent stage SGPR namespaces.
    fn phoenix_v43_direct_plan(
        vertex: &[u8],
        pixel: &[u8],
        vs: &crate::cci::NativeRecordCensus,
        ps: &crate::cci::NativeRecordCensus,
        base: &GraphicsAbi,
    ) -> Result<
        (
            GraphicsAbi,
            GraphicsAbi,
            GraphicsAbi,
            Vec<PhoenixV27StageRoots>,
        ),
        &'static str,
    > {
        if vs.slot != "VS" || ps.slot != "PS" {
            return Err("V43 stage mismatch");
        }
        let end = 0xbf810000u32.to_le_bytes();
        let empty = |record: &crate::cci::NativeRecordCensus| {
            let mut r = record.clone();
            r.roots.clear();
            r.used.clear();
            r.root_count = 0;
            r.resource_count = 0;
            r.code_offset = 0;
            r.code_size = 4;
            r
        };
        let (vabi, mut vplan) = Self::phoenix_v27_direct_plan(vertex, &end, vs, &empty(ps), base)?;
        let (mut pabi, mut pplan) =
            Self::phoenix_v27_direct_plan(&end, pixel, &empty(vs), ps, base)?;
        // Retain only the actual stage from each independent proof.
        let vstage = vplan.remove(0);
        let mut pstage = pplan.remove(1);
        let mut occupied = std::collections::BTreeSet::new();
        occupied.extend(vabi.vertex_buffers.iter().map(|b| b.slot));
        occupied.extend(vabi.constant_buffers.iter().map(|b| b.slot));
        let mut slots = std::collections::BTreeMap::new();
        for cb in &mut pabi.constant_buffers {
            let old = cb.slot;
            let new = (1u8..=30)
                .find(|s| !occupied.contains(s))
                .ok_or("V43 Metal slots exhausted")?;
            occupied.insert(new);
            slots.insert(old, new);
            cb.slot = new;
        }
        for b in &mut pabi.scalar_buffers {
            b.slot = *slots.get(&b.slot).ok_or("V43 scalar slot missing")?;
        }
        for b in &mut pabi.scalar_constants {
            b.slot = *slots.get(&b.slot).ok_or("V43 constant slot missing")?;
        }
        for b in &mut pstage.bindings {
            b.3 = *slots.get(&b.3).ok_or("V43 root slot missing")?;
        }
        pabi.vertex_buffers.clear();
        pabi.vertex_attributes.clear();
        let mut draw_abi = base.clone();
        draw_abi
            .constant_buffers
            .extend(vabi.constant_buffers.iter().copied());
        draw_abi
            .constant_buffers
            .extend(pabi.constant_buffers.iter().copied());
        for abi in [&vabi, &pabi, &draw_abi] {
            xenora_shader::validate_graphics_abi(abi)
                .map_err(|_| "V43 invalid derived stage ABI")?;
        }
        Ok((vabi, pabi, draw_abi, vec![vstage, pstage]))
    }

    pub fn set_phoenix_v43_stage_compiler<C>(&mut self, compiler: C)
    where
        C: Fn(
                &[u8],
                &[u8],
                &GraphicsAbi,
                &GraphicsAbi,
            ) -> Result<CompiledRdna2Pipeline, GraphicsError>
            + Send
            + Sync
            + 'static,
    {
        self.phoenix_v43_stage_compiler = Some(Arc::new(compiler));
    }

    /// Install the backend that turns a stored pipeline descriptor into the
    /// prepared state a draw consumes (see [`PipelinePrepareBackend`]).
    /// With one installed, a prewarm worker builds the Metal pipeline ahead of
    /// the first draw instead of leaving that build to the draw thread.
    pub fn set_pipeline_prepare_backend<F>(&mut self, prepare: F)
    where
        F: Fn(
                &xenora_metal::PreparedPipelineDesc,
            ) -> Result<Arc<dyn std::any::Any + Send + Sync>, GraphicsError>
            + Send
            + Sync
            + 'static,
    {
        self.pipeline_prepare = Some(Arc::new(prepare));
    }

    /// Prepare `handle`'s stored descriptor when a prepare backend is
    /// installed and the entry carries a reconstructible descriptor but no
    /// prepared state yet. Returns whether a prepared state was installed.
    ///
    /// The descriptor is cloned out before the backend runs, so the backend
    /// never runs under a registry borrow. A missing entry, a handle without a
    /// compiled entry, or one without a stored descriptor is a no-op `false`;
    /// a backend error is returned to the caller, which decides whether to
    /// keep the uncompiled handle (the draw path re-prepares and reports the
    /// same error there).
    pub(crate) fn prepare_rdna2_pipeline(
        &mut self,
        handle: GraphicsHandle,
    ) -> Result<bool, GraphicsError> {
        let Some(prepare) = self.pipeline_prepare.clone() else {
            return Ok(false);
        };
        let descriptor = match self.rdna2_pipelines.get_mut(&handle) {
            Some(entry) => match entry.compiled.as_ref() {
                Some(compiled) if compiled.prepared.is_none() => match &compiled.prepared_desc {
                    Some(descriptor) => descriptor.clone(),
                    None => return Ok(false),
                },
                _ => return Ok(false),
            },
            None => return Ok(false),
        };
        let prepared = prepare(&descriptor)?;
        let Some(entry) = self.rdna2_pipelines.get_mut(&handle) else {
            return Ok(false);
        };
        let Some(compiled) = entry.compiled.as_mut() else {
            return Ok(false);
        };
        let compiled = Arc::make_mut(compiled);
        if compiled.prepared.is_none() {
            compiled.prepared = Some(prepared);
            return Ok(true);
        }
        Ok(false)
    }

    /// Test-only view: whether `handle`'s compiled entry carries a prepared
    /// state (see [`Self::prepare_rdna2_pipeline`]).
    #[cfg(test)]
    pub(crate) fn rdna2_pipeline_prepared_is_some(&self, handle: GraphicsHandle) -> bool {
        self.rdna2_pipelines
            .get(&handle)
            .and_then(|entry| entry.compiled.as_ref())
            .is_some_and(|compiled| compiled.prepared.is_some())
    }

    fn phoenix_v43_create_direct_pipeline(
        &mut self,
        device: GraphicsHandle,
        vertex: &[u8],
        pixel: &[u8],
        vs: &crate::cci::NativeRecordCensus,
        ps: &crate::cci::NativeRecordCensus,
        base: &GraphicsAbi,
        compiler: PhoenixV43StageCompiler,
    ) -> Result<GraphicsHandle, GraphicsError> {
        if !self.devices.contains_key(&device) {
            return Err(GraphicsError::InvalidDeviceHandle);
        }
        if self.rdna2_geometry_renderer.is_none() {
            return Err(GraphicsError::NativeMetalRequired);
        }
        let (va, pa, draw, plan) = Self::phoenix_v43_direct_plan(vertex, pixel, vs, ps, base)
            .map_err(GraphicsError::Unsupported)?;
        let v = xenora_shader::phoenix_v33b_graphics_code(vertex, vs.wave32)
            .map_err(GraphicsError::Unsupported)?;
        let p = xenora_shader::phoenix_v33b_graphics_code(pixel, ps.wave32)
            .map_err(GraphicsError::Unsupported)?;
        let compiled = with_bounded_pso_compile(|| compiler(v, p, &va, &pa))?;
        if compiled.prepared.is_none() {
            return Err(GraphicsError::NativeMetalRequired);
        }
        let handle = self.allocate_handle();
        self.rdna2_pipelines.insert(
            handle,
            Rdna2PipelineEntry {
                phoenix_v44: None,
                device,
                compiled: Some(compiled),
                abi: Some(draw),
                phoenix_v27_roots: Some(plan),
                phoenix_v36_graphics: None,
            },
        );
        self.bump_rdna2_pipelines_version();
        self.milestone_pipelines_created = self.milestone_pipelines_created.saturating_add(1);
        if std::env::var_os("XENORA_SLOT86_TRACE").is_some() {
            eprintln!(
                "[PHOENIX-V43-STAGE-PSO] prepared handle={}",
                handle.to_u64()
            );
        }
        Ok(handle)
    }

    pub(crate) fn phoenix_v27_create_direct_pipeline(
        &mut self,
        device: GraphicsHandle,
        vertex: &[u8],
        pixel: &[u8],
        vs: &crate::cci::NativeRecordCensus,
        ps: &crate::cci::NativeRecordCensus,
        base: &GraphicsAbi,
    ) -> Result<GraphicsHandle, GraphicsError> {
        if let Some(compiler) = self.phoenix_v43_stage_compiler.clone() {
            return self
                .phoenix_v43_create_direct_pipeline(device, vertex, pixel, vs, ps, base, compiler);
        }
        let (abi, plan) = Self::phoenix_v27_direct_plan(vertex, pixel, vs, ps, base)
            .map_err(GraphicsError::Unsupported)?;
        // This is the real existing Metal compiler and PSO preparation path.
        // No handle is published unless it succeeds.
        let vertex = xenora_shader::phoenix_v33b_graphics_code(vertex, vs.wave32)
            .map_err(GraphicsError::Unsupported)?;
        let pixel = xenora_shader::phoenix_v33b_graphics_code(pixel, ps.wave32)
            .map_err(GraphicsError::Unsupported)?;
        let h = self.create_rdna2_pipeline_from_native(device, vertex, pixel, &abi)?;
        self.rdna2_pipelines
            .get_mut(&h)
            .ok_or(GraphicsError::InvalidDescriptor)?
            .phoenix_v27_roots = Some(plan);
        // The fill is a registry mutation after the insertion bump:
        // bump again so a snapshot cache predating the fill refreshes.
        self.bump_rdna2_pipelines_version();
        Ok(h)
    }
    fn phoenix_v27_draw_constants(
        &self,
        list: GraphicsHandle,
        before: usize,
        entry: &Rdna2PipelineEntry,
        memory: &GuestMemory,
    ) -> Result<Vec<AbiBufferStream>, GraphicsError> {
        let plan = entry
            .phoenix_v27_roots
            .as_ref()
            .ok_or(GraphicsError::InvalidDescriptor)?;
        let cl = self
            .command_lists
            .get(&list)
            .ok_or(GraphicsError::InvalidCommandListHandle)?;
        if before > cl.commands.len() || entry.device != cl.device {
            return Err(GraphicsError::InvalidDescriptor);
        }
        let signature = cl.commands[..before]
            .iter()
            .rev()
            .find_map(|cmd| match cmd {
                GraphicsCommand::SetGraphicsRootSignature { root_signature } => {
                    Some(*root_signature)
                }
                _ => None,
            })
            .ok_or(GraphicsError::InvalidDescriptor)?;
        let root = self
            .root_signatures
            .get(&signature)
            .ok_or(GraphicsError::InvalidDescriptor)?;
        let mut snapshots = std::collections::BTreeMap::<u8, (u64, Vec<u8>)>::new();
        for stage in plan {
            if stage.bindings.is_empty() {
                continue;
            }
            let extents: Vec<_> = stage.bindings.iter().map(|b| (b.0, b.1, b.2)).collect();
            let resolved = self
                .phoenix_v26_recorded_live_roots(list, before, &stage.record, &extents, memory)
                .map_err(GraphicsError::Unsupported)?;
            for &(slot, register, bytes, metal) in &stage.bindings {
                let span = resolved
                    .direct
                    .iter()
                    .find(|s| {
                        s.root_slot == slot
                            && s.register == register
                            && s.bytes == bytes
                            && !s.writable
                    })
                    .ok_or(GraphicsError::InvalidDescriptor)?;
                let (handle, offset) =
                    self.translate_gpu_address(cl.device, span.address, bytes)?;
                let resource = self
                    .resources
                    .get(&handle)
                    .ok_or(GraphicsError::InvalidResourceHandle)?;
                if resource.device != cl.device
                    || resource.desc.dimension != ResourceDimension::Buffer
                    || resource
                        .guest_backing_addr
                        .and_then(|b| b.checked_add(offset as u64))
                        != Some(span.address)
                {
                    return Err(GraphicsError::InvalidDescriptor);
                }
                let parameter = root
                    .model
                    .parameters
                    .get(usize::from(slot))
                    .ok_or(GraphicsError::InvalidDescriptor)?;
                let required_state = match &parameter.binding {
                    Binding::Descriptor { kind: 2, .. } => {
                        ResourceStates::VERTEX_AND_CONSTANT_BUFFER.0
                    }
                    Binding::Descriptor { kind: 3, .. } => {
                        if stage.record.slot == "PS" {
                            ResourceStates::PIXEL_SHADER_RESOURCE.0
                        } else {
                            ResourceStates::NON_PIXEL_SHADER_RESOURCE.0
                        }
                    }
                    _ => return Err(GraphicsError::InvalidDescriptor),
                };
                // Common buffer promotion is permitted. Explicit write states
                // must transition before this read; do not ignore barriers.
                let read_states = 0x1 | 0x2 | 0x20 | 0x40 | 0x80 | 0x800;
                if resource.state.0 != 0
                    && (resource.state.0 & !read_states != 0
                        || resource.state.0 & required_state == 0)
                {
                    return Err(GraphicsError::ResourceLifetimeViolation);
                }
                if let Some((address, old)) = snapshots.get(&metal) {
                    if *address != span.address || old.len() as u64 != bytes {
                        return Err(GraphicsError::InvalidDescriptor);
                    }
                    continue;
                }
                let mut data =
                    vec![0; usize::try_from(bytes).map_err(|_| GraphicsError::InvalidDescriptor)?];
                Self::read_resource(resource, memory, offset, &mut data)?;
                snapshots.insert(metal, (span.address, data));
            }
        }
        let abi = entry.abi.as_ref().ok_or(GraphicsError::InvalidDescriptor)?;
        let mut streams = Vec::new();
        for cb in &abi.constant_buffers {
            let (_, bytes) = snapshots
                .remove(&cb.slot)
                .ok_or(GraphicsError::InvalidDescriptor)?;
            if bytes.len() != cb.size as usize {
                return Err(GraphicsError::InvalidDescriptor);
            }
            streams.push(AbiBufferStream {
                slot: cb.slot,
                bytes,
            });
        }
        if !snapshots.is_empty() {
            return Err(GraphicsError::InvalidDescriptor);
        }
        Ok(streams)
    }
}

#[cfg(test)]
mod pipeline_snapshot_tests {
    use super::*;
    use std::sync::Arc;

    fn entry(device: GraphicsHandle, msl: &str) -> Rdna2PipelineEntry<CompiledRdna2Pipeline> {
        Rdna2PipelineEntry {
            phoenix_v44: None,
            phoenix_v36_graphics: None,
            phoenix_v27_roots: None,
            device,
            compiled: Some(CompiledRdna2Pipeline {
                msl: Arc::from(msl),
                uses_textures: false,
                prepared: None,
                prepared_desc: None,
            }),
            abi: None,
        }
    }

    fn insert(
        ctx: &mut GraphicsContext,
        entry: Rdna2PipelineEntry<CompiledRdna2Pipeline>,
    ) -> GraphicsHandle {
        let handle = ctx.allocate_handle();
        ctx.rdna2_pipelines.insert(handle, entry);
        ctx.bump_rdna2_pipelines_version();
        handle
    }

    #[test]
    fn descriptor_index_obeys_gaps_and_replacement() {
        let mut ctx = GraphicsContext::new();
        let device = ctx.create_device().unwrap();
        let mut create = |base| {
            ctx.create_com_descriptor_heap_at(device, 0, 2, false, Some(base))
                .unwrap()
        };
        let high = create(0x30000);
        let low = create(0x10000);
        let step = u64::from(DESCRIPTOR_HANDLE_INCREMENT);
        assert_eq!(
            ctx.decode_cpu_descriptor_handle(0x10000 + step),
            Some((low, 1))
        );
        assert_eq!(ctx.decode_cpu_descriptor_handle(0x10000 + 2 * step), None);
        assert_eq!(ctx.decode_cpu_descriptor_handle(0x30001), None);
        assert_eq!(ctx.decode_cpu_descriptor_handle(0x30000), Some((high, 0)));
        ctx.destroy_descriptor_heap(low).unwrap();
        assert_eq!(ctx.decode_cpu_descriptor_handle(0x10000), None);
        let new = ctx
            .create_com_descriptor_heap_at(device, 0, 2, false, Some(0x10000))
            .unwrap();
        assert_ne!(new, low);
        assert_eq!(ctx.decode_cpu_descriptor_handle(0x10000), Some((new, 0)));
    }

    #[test]
    fn pipeline_snapshot_incremental_reuses_arc_allocations() {
        let mut ctx = GraphicsContext::new();
        let device = ctx.create_device().unwrap();
        let a = insert(&mut ctx, entry(device, "msl-a"));
        let first = ctx.rdna2_pipelines_snapshot_arc();
        let first_arc = Arc::as_ptr(&first);
        let first_msl = first[&a].compiled.as_ref().unwrap().msl.as_ptr();
        assert_eq!(first.len(), 1);
        drop(first);

        let b = insert(&mut ctx, entry(device, "msl-b"));
        let second = ctx.rdna2_pipelines_snapshot_arc();
        // Same cached Arc allocation, updated in place: the unchanged
        // entry's MSL allocation was not re-cloned.
        assert_eq!(Arc::as_ptr(&second), first_arc);
        assert_eq!(second.len(), 2);
        assert_eq!(
            second[&a].compiled.as_ref().unwrap().msl.as_ptr(),
            first_msl
        );
        assert_eq!(&*second[&b].compiled.as_ref().unwrap().msl, "msl-b");

        // Unchanged version: the fast path returns the same Arc.
        let third = ctx.rdna2_pipelines_snapshot_arc();
        assert!(Arc::ptr_eq(&second, &third));
    }

    #[test]
    fn pipeline_snapshot_falls_back_when_shared_and_applies_removal() {
        let mut ctx = GraphicsContext::new();
        let device = ctx.create_device().unwrap();
        let a = insert(&mut ctx, entry(device, "msl-a"));
        let b = insert(&mut ctx, entry(device, "msl-b"));

        let held = ctx.rdna2_pipelines_snapshot_arc();
        ctx.destroy_rdna2_pipeline(a).unwrap();
        // `held` keeps the cached Arc shared, so the next snapshot must
        // fall back to a fresh clone rather than mutate `held` in place.
        let after_removal = ctx.rdna2_pipelines_snapshot_arc();
        assert!(!Arc::ptr_eq(&held, &after_removal));
        assert!(held.contains_key(&a), "held snapshot must be immutable");
        assert!(!after_removal.contains_key(&a));
        assert!(after_removal.contains_key(&b));

        let after_arc = Arc::as_ptr(&after_removal);
        drop(held);
        drop(after_removal);
        let c = insert(&mut ctx, entry(device, "msl-c"));
        let later = ctx.rdna2_pipelines_snapshot_arc();
        assert_eq!(Arc::as_ptr(&later), after_arc);
        assert!(!later.contains_key(&a));
        assert!(later.contains_key(&b));
        assert!(later.contains_key(&c));
    }

    #[test]
    fn pipeline_snapshot_incremental_refreshes_shape_changed_entry() {
        let mut ctx = GraphicsContext::new();
        let device = ctx.create_device().unwrap();
        let a = insert(&mut ctx, entry(device, "msl-a"));
        let first = ctx.rdna2_pipelines_snapshot_arc();
        let first_arc = Arc::as_ptr(&first);
        drop(first);
        assert!(ctx.rdna2_pipelines[&a].abi.is_none());

        // The presence-flip fill `phoenix_v27_create_direct_pipeline`
        // performs on `phoenix_v27_roots`, exercised here through the
        // ABI presence flip the shape check also covers.
        ctx.rdna2_pipelines.get_mut(&a).unwrap().abi = Some(GraphicsAbi::default());
        ctx.bump_rdna2_pipelines_version();

        let second = ctx.rdna2_pipelines_snapshot_arc();
        assert_eq!(Arc::as_ptr(&second), first_arc);
        assert!(second[&a].abi.is_some());
    }

    #[test]
    fn intern_evicts_partially_instead_of_clearing_the_shared_index() {
        fn compiled(msl: String) -> CompiledRdna2Pipeline {
            CompiledRdna2Pipeline {
                msl: Arc::from(msl.as_str()),
                uses_textures: false,
                prepared: None,
                prepared_desc: None,
            }
        }
        // Distinct ~16 KiB MSL payloads: crossing the 32 MiB intern budget
        // takes ~2,000 interns. The returned Arcs are dropped so only the
        // registry's charge accounting (Weak entries) retains the cost.
        let mut registry = PipelineRegistry::default();
        let padding = "x".repeat(16 * 1024);
        for i in 0..2_100u32 {
            drop(registry.intern(compiled(format!("{i:08}{padding}"))));
        }
        // Under the old wholesale `shared.clear()` the index held only the
        // entries interned since the last clear (a handful); partial
        // eviction keeps it near the budget.
        assert!(
            registry.shared.len() > 1_000,
            "shared index was cleared wholesale: len={}",
            registry.shared.len()
        );
        assert!(registry.charged <= PipelineRegistry::BUDGET);
        // The most recent intern is retained and hits on an identical value.
        let held = registry.intern(compiled(format!("{:08}{padding}", 2099)));
        let again = registry.intern(compiled(format!("{:08}{padding}", 2099)));
        assert!(Arc::ptr_eq(&held, &again));
    }

    #[test]
    fn intern_dedups_prepared_desc_sharing_the_msl_arc() {
        fn with_desc(msl: Arc<str>, sample_count: u32) -> CompiledRdna2Pipeline {
            let mut desc =
                xenora_metal::PreparedPipelineDesc::single_rgba8(msl.clone(), "vs_main", "ps_main");
            desc.sample_count = sample_count;
            CompiledRdna2Pipeline {
                msl,
                uses_textures: false,
                prepared: None,
                prepared_desc: Some(desc),
            }
        }
        let mut registry = PipelineRegistry::default();
        // Runner-compiler shape: descriptor and compiled pipeline share
        // one MSL allocation. The shared-Arc hash path must still dedup
        // a content-identical repeat (same key, full equality hit).
        let msl: Arc<str> = Arc::from("shared-msl-source");
        let first = registry.intern(with_desc(Arc::clone(&msl), 1));
        let again = registry.intern(with_desc(Arc::clone(&msl), 1));
        assert!(Arc::ptr_eq(&first, &again));
        // A descriptor differing in a hashed field (sample count) must
        // not merge into the first entry.
        let merged = registry.intern(with_desc(Arc::clone(&msl), 4));
        assert!(!Arc::ptr_eq(&first, &merged));
        assert_eq!(merged.prepared_desc.as_ref().unwrap().sample_count, 4);
        // Content-identical repeat of the distinct descriptor dedups.
        let merged_again = registry.intern(with_desc(msl, 4));
        assert!(Arc::ptr_eq(&merged, &merged_again));
    }

    #[test]
    fn store_rebuilt_compiled_caches_into_the_live_entry_only() {
        let mut registry = PipelineRegistry::default();
        let handle = GraphicsHandle {
            id: 7,
            generation: 0,
        };
        registry.insert(
            handle,
            Rdna2PipelineEntry {
                phoenix_v44: None,
                device: GraphicsHandle {
                    id: 1,
                    generation: 0,
                },
                compiled: Some(CompiledRdna2Pipeline {
                    msl: Arc::from("msl"),
                    uses_textures: false,
                    prepared: None,
                    prepared_desc: None,
                }),
                abi: None,
                phoenix_v27_roots: None,
                phoenix_v36_graphics: None,
            },
        );
        let entry_ptr = Arc::as_ptr(&registry.entries[&handle]);
        let rebuilt = CompiledRdna2Pipeline {
            msl: Arc::from("msl"),
            uses_textures: false,
            prepared: Some(Arc::new(0x44u32)),
            prepared_desc: None,
        };
        // Unknown entry: nothing stored, no panic.
        let stray = CompiledRdna2Pipeline { ..rebuilt.clone() };
        assert!(!registry.store_rebuilt_compiled(std::ptr::null::<Rdna2PipelineEntry>(), stray,));
        assert!(
            registry.entries[&handle]
                .compiled
                .as_ref()
                .unwrap()
                .prepared
                .is_none()
        );

        assert!(registry.store_rebuilt_compiled(entry_ptr, rebuilt.clone()));
        let stored = Arc::clone(
            registry.entries[&handle]
                .compiled
                .as_ref()
                .expect("stored compiled"),
        );
        assert!(
            stored.prepared.is_some(),
            "rebuild must be cached for later draws"
        );
        // The stored value is the interned Arc a repeat compile returns.
        let reinterned = registry.intern(rebuilt);
        assert!(Arc::ptr_eq(&stored, &reinterned));
    }

    #[test]
    fn pso_compile_permits_for_table() {
        // Legacy kill switches dominate any override.
        assert_eq!(pso_compile_permits_for(Some("0"), None, 8), usize::MAX);
        assert_eq!(pso_compile_permits_for(Some("0"), Some("3"), 8), usize::MAX);
        assert_eq!(pso_compile_permits_for(Some("1"), None, 8), 1);
        assert_eq!(pso_compile_permits_for(Some("1"), Some("3"), 8), 1);
        // Bounded default mirrors the prewarm pool formula
        // `clamp(parallelism - 2, 2, 6)`.
        assert_eq!(pso_compile_permits_for(None, None, 0), 2);
        assert_eq!(pso_compile_permits_for(None, None, 2), 2);
        assert_eq!(pso_compile_permits_for(None, None, 4), 2);
        assert_eq!(pso_compile_permits_for(None, None, 7), 5);
        assert_eq!(pso_compile_permits_for(None, None, 8), 6);
        assert_eq!(pso_compile_permits_for(None, None, 16), 6);
        // Explicit override inside its clamp; out-of-clamp/unparseable
        // falls back to the formula, never to zero.
        assert_eq!(pso_compile_permits_for(None, Some("3"), 8), 3);
        assert_eq!(pso_compile_permits_for(None, Some("16"), 8), 16);
        assert_eq!(pso_compile_permits_for(None, Some("0"), 8), 6);
        assert_eq!(pso_compile_permits_for(None, Some("999"), 8), 6);
        assert_eq!(pso_compile_permits_for(None, Some("many"), 8), 6);
    }

    #[test]
    fn bounded_pso_compile_gate_bounds_concurrency_and_returns_permits() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let semaphore = Arc::new(PsoCompileSemaphore::new(3));
        let in_flight = Arc::new(AtomicUsize::new(0));
        let max_in_flight = Arc::new(AtomicUsize::new(0));
        let completed = Arc::new(AtomicUsize::new(0));
        let workers: Vec<_> = (0..8)
            .map(|_| {
                let semaphore = Arc::clone(&semaphore);
                let in_flight = Arc::clone(&in_flight);
                let max_in_flight = Arc::clone(&max_in_flight);
                let completed = Arc::clone(&completed);
                std::thread::spawn(move || {
                    let _permit = semaphore.acquire();
                    let now = in_flight.fetch_add(1, Ordering::SeqCst) + 1;
                    max_in_flight.fetch_max(now, Ordering::SeqCst);
                    // Widen the race window: without the bound these
                    // spins overlap past the permit count.
                    for _ in 0..20_000 {
                        std::hint::spin_loop();
                    }
                    in_flight.fetch_sub(1, Ordering::SeqCst);
                    completed.fetch_add(1, Ordering::SeqCst);
                })
            })
            .collect();
        for worker in workers {
            worker.join().unwrap();
        }
        assert_eq!(completed.load(Ordering::SeqCst), 8);
        assert!(
            max_in_flight.load(Ordering::SeqCst) <= 3,
            "gate admitted more compiles than its permits"
        );
        assert_eq!(semaphore.available(), 3, "every permit was returned");
        // Values and errors pass through the process gate unchanged
        // (whatever permits this test process latched).
        assert_eq!(with_bounded_pso_compile(|| 42), 42);
        let err: Result<(), GraphicsError> =
            with_bounded_pso_compile(|| Err(GraphicsError::InvalidDescriptor));
        assert!(matches!(err, Err(GraphicsError::InvalidDescriptor)));
    }

    #[test]
    fn pso_compile_gate_stats_count_wait_and_hold() {
        let (waits0, wait0, hold0, _) = pso_compile_gate_stats();
        let value = with_bounded_pso_compile(|| {
            std::thread::sleep(std::time::Duration::from_millis(2));
            7
        });
        assert_eq!(value, 7);
        let (waits1, wait1, hold1, max1) = pso_compile_gate_stats();
        // Other tests run this gate concurrently in the same binary, so
        // only monotonic deltas are asserted; the 2 ms sleep guarantees
        // at least that much hold time was counted by this call.
        assert!(waits1 >= waits0 + 1, "one gate invocation counted");
        assert!(wait1 >= wait0, "wait time is monotonic");
        assert!(hold1 >= hold0 + 2_000_000, "hold includes the 2 ms compile");
        assert!(max1 >= 2_000_000, "worst hold covers this test's compile");
    }
}

#[cfg(test)]
mod mrt_guest_backing_tests {
    use super::*;

    #[test]
    fn backed_targets_bind_and_commit_to_guest_and_shadow() {
        let mut g = GraphicsContext::new();
        let device = g.create_device().unwrap();
        let allocator = g
            .create_command_allocator(device, CommandListType::Direct)
            .unwrap();
        let list = g
            .create_command_list(device, allocator, CommandListType::Direct)
            .unwrap();
        let formats = [29u32, 28u32];
        let backings = [0x10000u64, 0x11000u64];
        let mut colors = Vec::new();
        for (i, format) in formats.into_iter().enumerate() {
            let h = g
                .create_committed_resource(
                    device,
                    ResourceDesc {
                        dimension: ResourceDimension::Texture2D,
                        width: 2,
                        height: 2,
                        depth_or_array_size: 1,
                        mip_levels: 1,
                        format_rgba8: true,
                    },
                    ResourceStates::RENDER_TARGET,
                    None,
                )
                .unwrap();
            let r = g.resources.get_mut(&h).unwrap();
            r.dxgi_format = format;
            r.data.fill(i as u8);
            colors.push(h);
        }
        // Guest G-buffer targets live in placed/guest memory: the proven
        // binder gives them guest backing, and the multi-target bind must
        // accept them. Regression: the bind rejected every backed target,
        // so the DXIL path suppressed all multi-target draws and no MRT
        // commit ever happened.
        for (i, &h) in colors.iter().enumerate() {
            g.bind_proven_guest_backing(h, backings[i], 4096).unwrap();
        }
        g.bind_color_targets(list, &colors, None).unwrap();
        let cmd = &g.command_lists[&list].commands[0];
        let GraphicsCommand::SetRenderTargets { additional, .. } = cmd else {
            panic!()
        };
        let mut st = PhoenixV36ExecState::new();
        st.viewport = (2, 2);
        st.additional = *additional;

        let mut m = GuestMemory::new();
        for &base in &backings {
            m.map_region(base, 4096, crate::memory::MemoryPermissions::READ_WRITE)
                .unwrap();
        }
        m.write_bytes(backings[0], &[0xA0; 16]).unwrap();
        m.write_bytes(backings[1], &[0xB0; 16]).unwrap();

        // A bad output length commits nothing, guest or shadow.
        assert!(
            g.render_color_set_with_guest_memory(
                &mut st,
                device,
                colors[0],
                29,
                &formats[1..],
                Some(&mut m),
                |_| Ok(vec![vec![99; 16]]),
            )
            .is_err()
        );
        let mut probe = [0u8; 16];
        m.read_bytes(backings[1], &mut probe).unwrap();
        assert_eq!(probe, [0xB0; 16]);
        // Bind dropped the shadow (R4): nothing committed means the
        // shadow stays dropped at full capacity, guest bytes untouched.
        assert!(g.resources[&colors[1]].data.is_empty());
        assert_eq!(g.resources[&colors[1]].shadow_len, 16);

        g.render_color_set_with_guest_memory(
            &mut st,
            device,
            colors[0],
            29,
            &formats[1..],
            Some(&mut m),
            |seeds| {
                // Seeds come from live guest backing, not the stale
                // shadows (filled 0 and 1 above).
                assert_eq!(seeds[0], &[0xA0; 16][..]);
                assert_eq!(seeds[1], &[0xB0; 16][..]);
                Ok(vec![vec![0xC0; 16], vec![0xD0; 16]])
            },
        )
        .unwrap();
        assert_eq!(st.draw_count, 1);
        assert_eq!(st.multi_draw_count, 1);
        for (i, &h) in colors.iter().enumerate() {
            assert_eq!(st.color_draws[&h], 1);
            let expected = [0xC0u8, 0xD0u8][i];
            assert_eq!(g.resources[&h].data.as_slice(), &[expected; 16][..]);
            m.read_bytes(backings[i], &mut probe).unwrap();
            assert_eq!(probe, [expected; 16]);
        }
    }
}

#[cfg(test)]
mod root_scratch_tests {
    use super::*;
    use std::cell::Cell;
    use xenora_shader::phoenix_v36_graphics as v36;

    fn fill(buf: &mut Vec<u8>, n: usize) {
        buf.clear();
        buf.extend((0..n).map(|i| (i.wrapping_mul(37) % 251) as u8));
    }

    #[test]
    fn prefix_fitting_root_reads_and_validates_once() {
        const EXTENT: usize = 512 * 1024;
        const PREFIX: usize = 256 * 1024;
        let reads = Cell::new(0);
        let validates = Cell::new(0);
        let mut scratch = Vec::new();
        GraphicsContext::read_and_validate_root(
            &mut scratch,
            EXTENT,
            |buf, n| {
                reads.set(reads.get() + 1);
                fill(buf, n);
                Ok(())
            },
            |bytes| {
                validates.set(validates.get() + 1);
                assert_eq!(bytes.len(), PREFIX);
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(reads.get(), 1, "the prefix read must not be repeated");
        assert_eq!(
            validates.get(),
            1,
            "a passing prefix must not be revalidated"
        );
        assert_eq!(scratch.len(), PREFIX);
    }

    #[test]
    fn failing_prefix_rereads_full_extent_and_revalidates_once() {
        const EXTENT: usize = 512 * 1024;
        let reads = Cell::new(0);
        let validates = Cell::new(0);
        let mut scratch = Vec::new();
        GraphicsContext::read_and_validate_root(
            &mut scratch,
            EXTENT,
            |buf, n| {
                reads.set(reads.get() + 1);
                fill(buf, n);
                Ok(())
            },
            |bytes| {
                validates.set(validates.get() + 1);
                if bytes.len() < EXTENT {
                    Err("prefix too short".into())
                } else {
                    Ok(())
                }
            },
        )
        .unwrap();
        assert_eq!(reads.get(), 2, "one prefix read and one full read");
        assert_eq!(
            validates.get(),
            2,
            "only the fallback re-read is revalidated"
        );
        assert_eq!(scratch.len(), EXTENT);
    }

    #[test]
    fn final_prefix_failure_is_reported_without_a_second_validate() {
        let validates = Cell::new(0);
        let mut scratch = Vec::new();
        let error = GraphicsContext::read_and_validate_root(
            &mut scratch,
            4096,
            |buf, n| {
                fill(buf, n);
                Ok(())
            },
            |_| {
                validates.set(validates.get() + 1);
                Err("bad root".into())
            },
        )
        .unwrap_err();
        assert_eq!(validates.get(), 1);
        assert!(matches!(error, GraphicsError::BackendError(ref m) if m.contains("bad root")));
    }

    #[test]
    fn retained_scratch_is_reused_with_identical_packet_bytes() {
        let run = |previous_pointer: &Cell<usize>| {
            with_root_scratch(|scratch| {
                GraphicsContext::read_and_validate_root(
                    scratch,
                    4096,
                    |buf, n| {
                        fill(buf, n);
                        Ok(())
                    },
                    |_| Ok(()),
                )
                .unwrap();
                let pointer = scratch.as_ptr() as usize;
                let previous = previous_pointer.replace(pointer);
                if previous != 0 {
                    assert_eq!(pointer, previous, "the same allocation must be reused");
                }
                v36::root_packet(scratch, 0, 0x1000).unwrap()
            })
        };
        let pointer = Cell::new(0);
        let first = run(&pointer);
        let second = run(&pointer);
        assert_eq!(first, second);
    }
}
