/// Apply per-attachment blend state to a render pipeline descriptor.
///
/// Independent blend is per attachment: attachment `i` takes
/// `attachments[i]` verbatim (write mask, blending flag, and the RGB
/// and alpha factors and operations). Alpha-to-coverage is never
/// enabled here: Metal takes it only from the descriptor's
/// `alphaToCoverageEnabled` flag, `PreparedBlendAttachment` carries
/// no such state, and guest alpha-to-coverage and logic-op pipelines
/// are rejected upstream before a prepared descriptor exists (Metal
/// has no logic-op API). The flag is set explicitly rather than
/// relying on the default.
fn apply_prepared_blend(
    descriptor: &MTLRenderPipelineDescriptor,
    color_formats: &[PreparedRenderTargetFormat],
    attachments: &[PreparedBlendAttachment],
) {
    debug_assert_eq!(attachments.len(), color_formats.len());
    descriptor.setAlphaToCoverageEnabled(false);
    for (index, format) in color_formats.iter().enumerate() {
        // SAFETY: color_formats.len() is validated to be in 1..=8 by the caller.
        let attachment = unsafe {
            descriptor
                .colorAttachments()
                .objectAtIndexedSubscript(index)
        };
        attachment.setPixelFormat(format.metal());
        let blend_cfg = attachments[index];
        attachment.setWriteMask(blend_cfg.write_mask.metal());
        attachment.setBlendingEnabled(blend_cfg.blend.is_some());
        if let Some(blend) = blend_cfg.blend {
            attachment.setSourceRGBBlendFactor(blend.source_rgb.metal());
            attachment.setDestinationRGBBlendFactor(blend.destination_rgb.metal());
            attachment.setRgbBlendOperation(blend.rgb_operation.metal());
            attachment.setSourceAlphaBlendFactor(blend.source_alpha.metal());
            attachment.setDestinationAlphaBlendFactor(blend.destination_alpha.metal());
            attachment.setAlphaBlendOperation(blend.alpha_operation.metal());
        }
    }
}

/// Upper bound on memoized prepared render pipelines per device.
///
/// Apple documents pipeline-state creation as expensive enough that
/// created states should be reused (`MTLDevice`: pipeline states store
/// configurations "which can be expensive to create — so that you can
/// reuse them"), and the synchronous creation API plus reflection can
/// require significant memory (`Pipeline state creation`). The
/// cross-run `MTLBinaryArchive` path in the compile below only reduces
/// creation cost; an identical repeat prepare still pays archive
/// lookup and creation. So `prepare_render_pipeline` memoizes by exact
/// `PreparedPipelineKey` identity (full MSL text, both entries, color
/// formats, depth format, sample count, and attachments with empty
/// attachments normalized to defaults -- never a hash-only or
/// source-normalized match) and returns the one shared
/// `Arc<PreparedRenderPipeline>`.
///
/// The bound caps what retention costs: each entry keeps a full copy of
/// its MSL (validated to at most 64 KiB) plus its driver pipeline
/// state, so an unbounded map grows without limit on a run preparing
/// tens of thousands of distinct pipelines. At the bound, inserting a
/// new key first evicts one existing entry (see
/// `evict_one_prepared_pipeline`); eviction is correctness-neutral --
/// callers holding the evicted `Arc` keep their pipeline, and a later
/// prepare of the evicted key simply recompiles it exactly.
const MAX_CACHED_PREPARED_PIPELINES: usize = 8192;
/// Upper bound on the total MSL/entry-name bytes retained in prepared
/// cache keys. The count bound alone permits 8192 * 64 KiB = 512 MiB of
/// key text (each key's MSL is validated to at most 64 KiB); this budget
/// caps the host-retained text at 64 MiB. Driver pipeline-state bytes
/// are not measurable from Rust and remain bounded only by the count
/// above. A key whose own text exceeds this budget runs uncached.
const MAX_CACHED_PREPARED_PIPELINE_KEY_BYTES: usize = 64 * 1024 * 1024;

/// Bounded retry budget for acquiring the selected archive shard in
/// normal (non fail-on-miss) mode: total try-lock attempts including
/// the first, and the delays between them
/// ([`selected_shard_retry_delay`]) sum to at most a few milliseconds.
/// A single try-lock miss hands the build to compile-from-source with
/// no archive search and no harvest, so a pipeline first prepared
/// while its shard was transiently contended by a neighbour's short
/// creation/harvest would never be persisted and, once evicted from
/// the bounded cache above, would recompile from source on every
/// re-prepare. Retrying briefly absorbs that transient contention;
/// a shard held by a whole-shard serialization still exhausts the
/// budget quickly and keeps the existing compile-from-source path.
const SELECTED_SHARD_MAX_TRY_ATTEMPTS: usize = 10;

/// Delay before retry `attempt` (0-based) of
/// [`try_acquire_with_bounded_retry`]: yields for the first two
/// retries (absorbs a neighbour finishing), then doubling sleeps
/// capped at 800 µs. Pure and monotonic so tests can pin the bound.
fn selected_shard_retry_delay(attempt: usize) -> std::time::Duration {
    match attempt {
        0 | 1 => std::time::Duration::ZERO,
        _ => std::time::Duration::from_micros(100u64 << (attempt - 2).min(3)),
    }
}

/// Try `acquire` up to [`SELECTED_SHARD_MAX_TRY_ATTEMPTS`] times,
/// waiting [`selected_shard_retry_delay`] between attempts, returning
/// the first acquired value or `None` when the budget is exhausted.
fn try_acquire_with_bounded_retry<T>(
    mut acquire: impl FnMut() -> Option<T>,
) -> Option<T> {
    for attempt in 0..SELECTED_SHARD_MAX_TRY_ATTEMPTS {
        if let Some(acquired) = acquire() {
            return Some(acquired);
        }
        if attempt + 1 < SELECTED_SHARD_MAX_TRY_ATTEMPTS {
            let delay = selected_shard_retry_delay(attempt);
            if delay.is_zero() {
                std::thread::yield_now();
            } else {
                std::thread::sleep(delay);
            }
        }
    }
    None
}

/// Best-effort harvest of a successfully created pipeline into its
/// selected shard, run *without* holding any search guard: one fresh
/// try-lock, skipped when the shard is currently held (by a neighbour
/// build or the writer serializing it). Harvesting is cross-run
/// warming only -- creation has already succeeded, so a skipped or
/// failed harvest cannot change the pipeline about to be returned
/// (see `harvest_admission` in `archive.rs`); it must never fail the
/// build or send it through the duplicate-creation fallback.
fn harvest_selected_shard_best_effort(
    shard: &crate::archive::PipelineBinaryArchive,
    descriptor: &MTLRenderPipelineDescriptor,
) {
    if let Some(mut guard) = shard.try_lock_for_search() {
        let _ = guard.add_render_pipeline_functions(descriptor);
    }
}

/// Whether a successful selected-shard attempt should harvest into the
/// selected shard. Only a miss-build harvests: a pipeline compiled from
/// source on this attempt is not yet in the shard, whereas a probe hit
/// (`probe_hit`) already found its functions there, so re-adding them
/// via `addRenderPipelineFunctions` would be redundant work that also
/// burns harvest admission and inflates `recorded_functions`. The
/// remaining conjuncts are the pre-existing gates: creation succeeded
/// and strict fail-on-miss mode (which sets `harvest_shard` to `None`)
/// never harvests. A contended shard is no longer a gate: the source
/// build runs outside the shard lock, and the harvest itself is a
/// fresh try-lock (`harvest_selected_shard_best_effort`), so a shard
/// still contended at harvest time simply skips that attempt.
fn selected_attempt_needs_harvest(
    created_ok: bool,
    probe_hit: bool,
    harvest_shard: Option<usize>,
) -> bool {
    created_ok && !probe_hit && harvest_shard.is_some()
}

/// Both cache lookup and in-flight registration use the descriptor state
/// Metal receives. Expected fragment slots are checked by the draw backend.
fn prepared_pipeline_key(desc: &PreparedPipelineDesc, content: [u8; 32]) -> PreparedPipelineKey {
    PreparedPipelineKey {
        content,
        msl: desc.msl.clone(),
        entries: desc.entries.clone(),
        color_formats: desc.color_formats.clone(),
        depth_format: desc.depth_format,
        sample_count: desc.sample_count,
        attachments: if desc.attachments.is_empty() {
            vec![PreparedBlendAttachment::default(); desc.color_formats.len()]
        } else {
            desc.attachments.clone()
        },
    }
}

/// Host-retained key text bytes of one prepared-pipeline entry.
fn prepared_key_bytes(key: &PreparedPipelineKey) -> usize {
    key.msl.len() + key.entries[0].len() + key.entries[1].len()
}

/// Monotonic stamp source for prepared-pipeline cache recency.
///
/// Every cache hit, leader re-check hit and insertion takes the next value
/// and stores it on the cached pipeline itself
/// ([`PreparedRenderPipeline::touch_last_used`]). Keeping the stamp with the
/// cached value makes a hit's recency refresh one relaxed atomic store: no
/// second mutex acquisition and no second hash of the key, where the previous
/// side table locked a global mutex and re-hashed the whole key immediately
/// after the cache lookup had already hashed it. Eviction scans the live
/// cache for the smallest stamp while holding the cache lock, so every
/// candidate is cached by construction and no stale side entries can exist.
///
/// Stamps are unique among coexisting entries (a wrapped counter would need
/// 2^64 touches between two live uses), so eviction's minimum is well
/// defined. Wrapping matches the previous counter's behaviour.
static PREPARED_PIPELINE_CLOCK: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

fn next_prepared_stamp() -> u64 {
    PREPARED_PIPELINE_CLOCK
        .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        .wrapping_add(1)
}

/// Whether the weak shared-pipeline layer is enabled
/// (`XENORA_PSO_SHARED_PIPELINE_CACHE=1`; default off until measured). When
/// on, a prepared pipeline is shared through a weak slot per key instead of
/// being retained by the strong prepared cache, so it is released with its
/// parent pipeline entry.
fn shared_pipeline_cache_enabled_from(var: Option<&str>) -> bool {
    var == Some("1")
}

fn shared_pipeline_cache_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| {
        shared_pipeline_cache_enabled_from(
            std::env::var_os("XENORA_PSO_SHARED_PIPELINE_CACHE")
                .as_deref()
                .and_then(|value| value.to_str()),
        )
    })
}

/// One weak slot per key, guarded per slot: a value is built once and shared
/// while any parent still holds it, and a dead slot is pruned on the next
/// access. Deliberately holds no strong reference, so a value is released
/// with its last parent instead of being retained by this table.
struct WeakShare<K, V> {
    slots: std::sync::Mutex<
        std::collections::HashMap<K, std::sync::Arc<std::sync::Mutex<std::sync::Weak<V>>>>,
    >,
    hits: std::sync::atomic::AtomicU64,
    misses: std::sync::atomic::AtomicU64,
    pruned: std::sync::atomic::AtomicU64,
}

impl<K: Eq + std::hash::Hash + Clone, V> WeakShare<K, V> {
    fn new() -> Self {
        Self {
            slots: std::sync::Mutex::new(std::collections::HashMap::new()),
            hits: std::sync::atomic::AtomicU64::new(0),
            misses: std::sync::atomic::AtomicU64::new(0),
            pruned: std::sync::atomic::AtomicU64::new(0),
        }
    }

    /// The live shared value for `key`, if any. A dead slot is removed (only
    /// when it is still the slot observed, so a racing insert is never
    /// dropped) and counted as a miss.
    fn get(&self, key: &K) -> Option<std::sync::Arc<V>> {
        use std::sync::atomic::Ordering::Relaxed;
        let slot = self
            .slots
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(key)
            .cloned();
        let Some(slot) = slot else {
            self.misses.fetch_add(1, Relaxed);
            return None;
        };
        let value = slot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .upgrade();
        match value {
            Some(value) => {
                self.hits.fetch_add(1, Relaxed);
                Some(value)
            }
            None => {
                let mut slots = self
                    .slots
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if slots
                    .get(key)
                    .is_some_and(|current| std::sync::Arc::ptr_eq(current, &slot))
                {
                    slots.remove(key);
                    self.pruned.fetch_add(1, Relaxed);
                }
                drop(slots);
                self.misses.fetch_add(1, Relaxed);
                None
            }
        }
    }

    /// Publishes `value` for `key` unless a live value is already there.
    fn put(&self, key: K, value: &std::sync::Arc<V>) {
        let mut slots = self
            .slots
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match slots.get(&key) {
            Some(slot) => {
                let mut weak = slot
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if weak.upgrade().is_none() {
                    *weak = std::sync::Arc::downgrade(value);
                }
            }
            None => {
                slots.insert(
                    key,
                    std::sync::Arc::new(std::sync::Mutex::new(std::sync::Arc::downgrade(value))),
                );
            }
        }
    }

    fn stats(&self) -> (u64, u64, u64) {
        use std::sync::atomic::Ordering::Relaxed;
        (
            self.hits.load(Relaxed),
            self.misses.load(Relaxed),
            self.pruned.load(Relaxed),
        )
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.slots
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .len()
    }
}

fn shared_prepared_pipelines()
-> &'static WeakShare<PreparedPipelineKey, PreparedRenderPipeline> {
    static SHARED: std::sync::OnceLock<
        WeakShare<PreparedPipelineKey, PreparedRenderPipeline>,
    > = std::sync::OnceLock::new();
    SHARED.get_or_init(WeakShare::new)
}

/// `(hits, misses, pruned)` for the opt-in weak shared prepared-pipeline table.
pub(crate) fn shared_pipeline_cache_stats() -> (u64, u64, u64) {
    shared_prepared_pipelines().stats()
}

/// Drop one entry from a full prepared-pipeline cache, returning its
/// key-text bytes. The victim is the least recently used entry: every hit,
/// re-check hit and insertion stamps its cached pipeline, so the smallest
/// stamp is the LRU entry (a repeatedly prepared pipeline is not dropped
/// while a never-reused one survives). `stamp` reads a cache value's stamp;
/// it is a parameter so the eviction policy stays testable without a GPU.
/// The caller holds the cache lock.
fn evict_one_prepared_pipeline<V>(
    cache: &mut std::collections::HashMap<PreparedPipelineKey, V>,
    stamp: impl Fn(&V) -> u64,
) -> Option<usize> {
    let victim = cache
        .iter()
        .min_by_key(|(_, value)| stamp(value))
        .map(|(key, _)| key.clone())?;
    let freed = cache
        .get_key_value(&victim)
        .map_or(0, |(key, _)| prepared_key_bytes(key));
    cache.remove(&victim);
    Some(freed)
}

/// ABI-derived binding slots for a prepared pipeline, per stage and kind.
///
/// Xenora authors the MSL it compiles, so a caller that knows the generated
/// entry points' used `[[buffer(n)]]` / `[[texture(n)]]` /
/// `[[sampler(n)]]` attributes (derived from its graphics ABI before
/// compilation) can supply them here and
/// [`NativeCompute::prepare_render_pipeline_with_abi`] skips Metal
/// reflection entirely. Each list must name the slots the named entry point
/// actually *uses* -- the same set `collect_binding_slots` recovers from
/// reflection (`isUsed` bindings only), not every declared-but-possibly-
/// dead-stripped attribute. Lists are normalized (sorted, deduplicated) by
/// the prepare path, mirroring reflection collection.
///
/// When present the lists are trusted: an under-inclusive list makes
/// draw-time binding validation reject a binding the shader needs, and an
/// over-inclusive one admits a binding reflection would not have listed.
/// The cross-check described on `prepare_render_pipeline_with_abi` exists
/// to catch exactly that drift while a caller is being brought up.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct PreparedPipelineAbiSlots {
    pub vertex_buffer_slots: Vec<u8>,
    pub fragment_buffer_slots: Vec<u8>,
    pub vertex_texture_slots: Vec<u8>,
    pub vertex_sampler_slots: Vec<u8>,
    pub fragment_texture_slots: Vec<u8>,
    pub fragment_sampler_slots: Vec<u8>,
}

impl PreparedPipelineAbiSlots {
    /// Sort and deduplicate every list, matching reflection collection.
    #[must_use]
    pub fn normalized(mut self) -> Self {
        fn normalize(slots: &mut Vec<u8>) {
            slots.sort_unstable();
            slots.dedup();
        }
        normalize(&mut self.vertex_buffer_slots);
        normalize(&mut self.fragment_buffer_slots);
        normalize(&mut self.vertex_texture_slots);
        normalize(&mut self.vertex_sampler_slots);
        normalize(&mut self.fragment_texture_slots);
        normalize(&mut self.fragment_sampler_slots);
        self
    }
}

/// Collect every used binding slot from a reflection object.
///
/// `vertexBindings()` / `fragmentBindings()` are each materialized once
/// and reused for all three kinds; calling them per kind (the previous
/// shape) rebuilt the same Objective-C array three times per stage.
fn slots_from_reflection(
    reflection: &MTLAutoreleasedRenderPipelineReflection,
) -> PreparedPipelineAbiSlots {
    let vertex_bindings = reflection.vertexBindings();
    let fragment_bindings = reflection.fragmentBindings();
    PreparedPipelineAbiSlots {
        vertex_buffer_slots: collect_binding_slots(&vertex_bindings, MTLBindingType::Buffer),
        fragment_buffer_slots: collect_binding_slots(&fragment_bindings, MTLBindingType::Buffer),
        vertex_texture_slots: collect_binding_slots(&vertex_bindings, MTLBindingType::Texture),
        vertex_sampler_slots: collect_binding_slots(&vertex_bindings, MTLBindingType::Sampler),
        fragment_texture_slots: collect_binding_slots(&fragment_bindings, MTLBindingType::Texture),
        fragment_sampler_slots: collect_binding_slots(&fragment_bindings, MTLBindingType::Sampler),
    }
}

/// Whether the `XENORA_PREPARED_PIPELINE_REFLECTION_CROSSCHECK` opt-in is set.
fn reflection_crosscheck_env_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| {
        std::env::var("XENORA_PREPARED_PIPELINE_REFLECTION_CROSSCHECK").as_deref() == Ok("1")
    })
}

/// Pick the slot lists for a freshly built pipeline and sanity-check them.
///
/// * No ABI slots: reflection is required and authoritative (the original
///   behaviour, including its "reflection was unavailable" error);
/// * ABI slots, no reflection requested: the ABI lists win untouched;
/// * Both present (cross-check): they must agree exactly -- a mismatch is
///   an error naming both lists, never a silent substitution. The caller
///   additionally `debug_assert`s equality, so in debug/test builds a
///   drifted ABI list fails as an assertion at the build site.
fn resolve_binding_slots(
    abi_slots: Option<PreparedPipelineAbiSlots>,
    reflected_slots: Option<PreparedPipelineAbiSlots>,
) -> Result<PreparedPipelineAbiSlots, MetalError> {
    match (abi_slots, reflected_slots) {
        (Some(abi), Some(reflected)) => {
            if abi != reflected {
                Err(MetalError::new(
                    "prepare_render_pipeline",
                    format!(
                        "ABI-derived binding slots do not match Metal reflection \
                         (abi: {abi:?}, reflected: {reflected:?})"
                    ),
                ))
            } else {
                Ok(abi)
            }
        }
        (Some(abi), None) => Ok(abi),
        (None, Some(reflected)) => Ok(reflected),
        (None, None) => Err(MetalError::new(
            "newRenderPipelineStateWithDescriptor",
            "pipeline reflection was unavailable",
        )),
    }
}

impl NativeCompute {
    /// Compile MSL, resolve entry points, build an `MTLRenderPipelineState` with
    /// reflection, and cache it by full pipeline state identity.
    ///
    /// An identical prepare (exact `PreparedPipelineKey` match) reuses
    /// the cached pipeline state without recompiling MSL, searching
    /// binary archives, or calling Metal creation; concurrent identical
    /// prepares share one singleflight build. The cache is bounded by
    /// [`MAX_CACHED_PREPARED_PIPELINES`]; a miss past the bound evicts
    /// one entry rather than growing it.
    pub fn prepare_render_pipeline(
        &self,
        desc: &PreparedPipelineDesc,
    ) -> Result<std::sync::Arc<PreparedRenderPipeline>, MetalError> {
        self.prepare_render_pipeline_with_abi(desc, None)
    }

    /// Like [`Self::prepare_render_pipeline`], optionally with ABI-derived
    /// binding slots (see [`PreparedPipelineAbiSlots`]).
    ///
    /// With `abi_slots: Some(..)` the pipeline is created with
    /// `MTLPipelineOption::None` (plus `FailOnBinaryArchiveMiss` when the
    /// binary-archive strict mode below is active) and no reflection object
    /// is requested; the normalized ABI lists become the pipeline's slot
    /// lists. Reflection is still collected as a cross-check when either
    /// `XENORA_PREPARED_PIPELINE_REFLECTION_CROSSCHECK=1` is set or this is
    /// a debug build (`cfg!(debug_assertions)`), and a mismatch between the
    /// ABI lists and reflection is an error (an assertion failure in debug
    /// builds). With `None` this is exactly `prepare_render_pipeline`.
    ///
    /// The cache key is unchanged: slot lists are a function of the MSL
    /// (identity of the key), so an identical prepare reuses the one cached
    /// pipeline regardless of which path its slots came from. Supplying
    /// wrong ABI slots for an MSL therefore poisons that cache entry for
    /// later identical prepares until it is evicted or the cache is
    /// cleared -- the cross-check is the guard while a caller is brought
    /// up, and the lists must only be supplied once they are known exact.
    pub fn prepare_render_pipeline_with_abi(
        &self,
        desc: &PreparedPipelineDesc,
        abi_slots: Option<&PreparedPipelineAbiSlots>,
    ) -> Result<std::sync::Arc<PreparedRenderPipeline>, MetalError> {
        let abi_slots = abi_slots.cloned().map(PreparedPipelineAbiSlots::normalized);
        if !(1..=8).contains(&desc.color_formats.len()) {
            return Err(MetalError::new(
                "prepare_render_pipeline",
                "expected 1..=8 color attachments",
            ));
        }
        if !desc.attachments.is_empty() && desc.attachments.len() != desc.color_formats.len() {
            return Err(MetalError::new(
                "prepare_render_pipeline",
                "attachment blend state count must match color format count",
            ));
        }
        let entries_ref = [desc.entries[0].as_str(), desc.entries[1].as_str()];
        // Cheap length/entry validation runs before the key clone below
        // so an oversized source is rejected without copying it.
        validate_source(&desc.msl, &entries_ref)?;

        // One pass over the MSL feeds the prepared-cache key, the archive
        // shard selection and the Metal library cache id (see
        // `archive::msl_hasher_cached`); the full source is never hashed
        // again on this path.
        let content_hasher = crate::archive::msl_hasher_cached(&desc.msl);
        let key = prepared_pipeline_key(desc, crate::archive::msl_content_id(&content_hasher));

        let shared = shared_pipeline_cache_enabled();
        if shared && let Some(hit) = shared_prepared_pipelines().get(&key) {
            return Ok(hit);
        }
        if !shared {
            let cache = self
                .render_pipelines
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(hit) = cache.get(&key) {
                self.prepared_cache_hits
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                hit.touch_last_used(next_prepared_stamp());
                return Ok(std::sync::Arc::clone(hit));
            }
        }

        // Cache miss: only now pay the device sample-count query. A hit
        // above implies this exact sample count was supported when its
        // pipeline was built on this same device, so re-querying it
        // could only repeat the same answer.
        if desc.sample_count == 0
            || !self
                .device
                .supportsTextureSampleCount(desc.sample_count as usize)
        {
            return Err(MetalError::new(
                "prepare_render_pipeline",
                format!("unsupported sample count {}", desc.sample_count),
            ));
        }

        // Singleflight cache misses on this key: one leader builds the
        // pipeline (holding no cache lock) and inserts it into
        // `render_pipelines` before publishing, so followers share that one
        // build instead of compiling duplicates and discarding the losers.
        // Different keys build in parallel.
        self.prepared_cache_misses
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let (prepared_arc, _leader) = super::singleflight(
            &self.render_pipeline_in_flight,
            key.clone(),
            move || -> Result<std::sync::Arc<PreparedRenderPipeline>, MetalError> {
                // Re-check the cache before compiling: a caller that
                // missed the fast path above can register as leader
                // after a concurrent build for this key already
                // inserted its pipeline and left the in-flight registry,
                // and must reuse that build instead of compiling a
                // duplicate and discarding it.
                if shared {
                    if let Some(hit) = shared_prepared_pipelines().get(&key) {
                        return Ok(hit);
                    }
                } else {
                    let cache = self
                        .render_pipelines
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    if let Some(hit) = cache.get(&key) {
                        hit.touch_last_used(next_prepared_stamp());
                        return Ok(std::sync::Arc::clone(hit));
                    }
                }
                // Instruments interval for this leader build (see
                // `crate::archive::SignpostInterval`): spans MSL compile,
                // descriptor setup, pipeline creation, and slot resolution
                // (reflection collection only when ABI slots were not
                // supplied, or when cross-checking them), and is dropped on
                // every exit path below.
                // Leaders for different keys build in parallel, so the
                // interval id is generated, not exclusive.
                let _signpost = crate::archive::SignpostInterval::begin(c"pipeline_compile");
                let prepared = autoreleasepool(
                    |_| -> Result<PreparedRenderPipeline, MetalError> {
                        let options = compile_options()?;
                        // Snapshot the archive set and select this
                        // pipeline's shard before compiling MSL, under
                        // only the short global `binary_archives` lock,
                        // which is dropped immediately: the clones share
                        // each shard's own lock, and no shard lock (and
                        // no miss-build permit) is held across the
                        // `compile_library` below or permit waits later.
                        // The probe creation itself must follow the
                        // library compile -- a probe descriptor needs the
                        // compiled `MTLFunction`s Metal searches the
                        // archive by, and `MTLBinaryArchive` exposes no
                        // search-only operation -- but that probe runs
                        // permit-free under a short try-lock (see the
                        // selected attempt below), and a probe miss drops
                        // the lock before its permit wait and source
                        // build. In strict fail-on-miss mode harvesting
                        // is skipped entirely (`harvest_shard == None`):
                        // adding functions before creation would make the
                        // creation search hit what was just added, masking
                        // a missing persisted archive entry (the exact
                        // condition FailOnBinaryArchiveMiss detects).
                        let fail_on_miss = self.fail_on_binary_archive_miss();
                        let shard_handles: Vec<crate::archive::PipelineBinaryArchive> = {
                            let guard = self
                                .binary_archives
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner);
                            guard.iter().cloned().collect()
                        };
                        let archive_shard_hash = prepared_key_hash(&key);
                        let selected_shard = (!shard_handles.is_empty()).then(|| {
                            crate::archive::shard_index(
                                archive_shard_hash,
                                shard_handles.len(),
                            )
                        });
                        let harvest_shard = if fail_on_miss {
                            None
                        } else {
                            selected_shard
                        };
                        if !shard_handles.is_empty() {
                            let shader_validation =
                                crate::archive::current_shader_validation();
                            if shard_handles
                                .iter()
                                .any(|archive| archive.shader_validation() != shader_validation)
                            {
                                return Err(MetalError::new(
                                    "prepare_render_pipeline",
                                    "attached binary archive validation mode does not match MTL_SHADER_VALIDATION",
                                ));
                            }
                        }
                        let library = self.compile_library_with_content(
                            &desc.msl,
                            &options,
                            Some(content_hasher),
                        )?;
                        let vertex = find_function(&library, &desc.entries[0])?;
                        let fragment = find_function(&library, &desc.entries[1])?;
                        let descriptor = MTLRenderPipelineDescriptor::new();
                        descriptor.setVertexFunction(Some(&vertex));
                        descriptor.setFragmentFunction(Some(&fragment));
                        descriptor.setRasterSampleCount(desc.sample_count as usize);

                        apply_prepared_blend(&descriptor, &desc.color_formats, &key.attachments);

                        if desc.depth_format != PreparedDepthFormat::None {
                            descriptor.setDepthAttachmentPixelFormat(desc.depth_format.metal());
                            if matches!(
                                desc.depth_format,
                                PreparedDepthFormat::Depth24UnormStencil8
                                    | PreparedDepthFormat::Depth32FloatStencil8
                            ) {
                                descriptor
                                    .setStencilAttachmentPixelFormat(desc.depth_format.metal());
                            }
                        }

                        // Binary-archive discipline: MTLBinaryArchive
                        // documents no thread safety for concurrent
                        // add/serialize/lookup, so each shard carries its
                        // own lock (see `archive.rs`). The shard handles
                        // were snapshotted above, before the library
                        // compile, under only the short global
                        // `binary_archives` lock, long dropped. The
                        // selected shard's lock is now held only across
                        // the permit-free probe creation (the archive
                        // lookup snapshot); the lock is released and the
                        // archives detached before any miss-build permit
                        // wait or source compile, so neither blocks other
                        // builds hashing to this shard, while builds
                        // hashing to other shards always ran in parallel.
                        // Harvesting happens only after creation succeeds
                        // (a failed creation must not poison the shard),
                        // after the search lock is released, via a fresh
                        // best-effort try-lock (see
                        // `harvest_selected_shard_best_effort`).
                        //
                        // Only the FNV-selected shard -- the one harvest
                        // would go to -- is attached for the search.
                        // Attaching every shard (16 with the sharded cache)
                        // made each creation linearly scan all of them.
                        // Legacy fallback: if the selected-shard attempt
                        // fails (in fail-on-miss mode, an entry persisted
                        // into a different shard by an older layout errors
                        // there), retry once searching every shard, locking
                        // all of them in attach order for the probe. In
                        // normal mode a selected-shard miss is silent and
                        // simply re-homes the entry into the selected
                        // shard on harvest. A single-shard attach has no
                        // distinct fallback and returns the first error.
                        //
                        // No autosave on this path: serializing a whole
                        // shard inline rewrites the entire archive file
                        // (`serializeToURL` writes it all) under lock --
                        // thousands of whole-shard rewrites over a long
                        // enumeration. The finish-time
                        // `save_binary_archives` (runner) persists each
                        // shard once instead.
                        // Reflection is requested only when no ABI slots
                        // were supplied, or when cross-checking supplied
                        // slots against Metal (env opt-in, or any debug
                        // build). The ABI-trusted path creates with
                        // `MTLPipelineOption::None`; the
                        // `FailOnBinaryArchiveMiss` bit OR-ed in below is
                        // archive discipline, not reflection, and stays.
                        let crosscheck = abi_slots.is_some()
                            && (cfg!(debug_assertions) || reflection_crosscheck_env_enabled());
                        let use_reflection = abi_slots.is_none() || crosscheck;
                        let base_pipeline_options = if use_reflection {
                            MTLPipelineOption::BindingInfo
                        } else {
                            MTLPipelineOption::None
                        };
                        let create_pipeline = |options: MTLPipelineOption,
                                               reflection: &mut Option<
                            Retained<MTLAutoreleasedRenderPipelineReflection>,
                        >| {
                            let reflection_arg = use_reflection.then_some(reflection);
                            self.device
                                .newRenderPipelineStateWithDescriptor_options_reflection_error(
                                    &descriptor,
                                    options,
                                    reflection_arg,
                                )
                                .map_err(|error| {
                                    MetalError::new(
                                        "newRenderPipelineStateWithDescriptor",
                                        error.localizedDescription().to_string(),
                                    )
                                })
                        };

                        // Binary-archive trace (XENORA_BINARY_ARCHIVE_TRACE=1):
                        // each attempt's interval starts just before its
                        // probe creation and is dropped just after the
                        // probe outcome, so it spans exactly that attempt's
                        // shard-lock-held probe section (the miss-build
                        // that follows a probe miss runs outside the lock
                        // and is not part of this interval). Nested
                        // add_render intervals on this thread are expected;
                        // any such interval for the same shard from another
                        // thread overlapping a probe interval would mean
                        // the shard lock was not held across the probe.
                        let mut reflection: Option<
                            Retained<MTLAutoreleasedRenderPipelineReflection>,
                        > = None;
                        let created_pipeline = if shard_handles.is_empty() {
                            let mut archive_trace = crate::archive::BinaryArchiveTraceGuard::begin(
                                "render_create",
                                "-",
                                "attached=0",
                            );
                            // No archive to hit: this creation compiles
                            // from source by definition, so it takes a
                            // miss-build permit (archive hits in the
                            // attached path below never do).
                            let _miss_permit = crate::archive::acquire_miss_build_permit();
                            let created = create_pipeline(base_pipeline_options, &mut reflection);
                            archive_trace.set_outcome(if created.is_ok() { "ok" } else { "err" });
                            drop(archive_trace);
                            created
                        } else {
                            // `selected_shard`/`harvest_shard` were computed
                            // from the pre-compile snapshot above.
                            let selected_shard = selected_shard
                                .expect("a non-empty shard snapshot selects a shard");
                            let mut pipeline_options = base_pipeline_options;
                            if fail_on_miss {
                                pipeline_options |= MTLPipelineOption::FailOnBinaryArchiveMiss;
                            }
                            // Selected-shard attempt: attach only the shard
                            // harvest would use, under its lock alone. The
                            // descriptor's `binaryArchives` property is a
                            // `copy` property (MTLRenderPipeline.h), and
                            // `archives` additionally stays alive until
                            // the probe creation completes; it is detached
                            // again before any outside-lock source build.
                            //
                            // In normal (non fail-on-miss) mode the shard
                            // lock is try-acquired with a bounded retry
                            // (`try_acquire_with_bounded_retry`), mirroring
                            // the compute path's non-blocking rule
                            // (`compile_compute_pipeline_with_archives`):
                            // transient contention from a neighbour's short
                            // creation/harvest is absorbed by the retry,
                            // while exhaustion (e.g. the archive writer
                            // serializing the whole shard) creates without
                            // searching any archive instead of queueing
                            // behind the whole-shard serialization. The
                            // miss compiles from source outside the shard
                            // lock (under the miss-build semaphore, which
                            // is likewise only waited on outside the lock;
                            // see the probe below) and harvests afterwards
                            // via a fresh try-lock. Strict fail-on-miss
                            // mode keeps the blocking lock so a persisted
                            // entry behind a contended shard still
                            // satisfies the strict check.
                            let mut result = {
                                let mut search_guard = if fail_on_miss {
                                    Some(shard_handles[selected_shard].lock_for_search())
                                } else {
                                    try_acquire_with_bounded_retry(|| {
                                        shard_handles[selected_shard].try_lock_for_search()
                                    })
                                };
                                if let Some(guard) = search_guard.as_mut() {
                                    guard.record_render_lookup();
                                }
                                let archives = search_guard.as_ref().map(|_| {
                                    crate::archive::PipelineBinaryArchive::archives_array(
                                        &shard_handles[selected_shard..=selected_shard],
                                    )
                                });
                                match &archives {
                                    Some(archives) => descriptor.setBinaryArchives(Some(archives)),
                                    None => descriptor.setBinaryArchives(None),
                                }

                                let contended = archives.is_none();
                                let mut archive_trace =
                                    crate::archive::BinaryArchiveTraceGuard::begin(
                                        "render_create",
                                        if contended {
                                            "-".to_owned()
                                        } else {
                                            shard_handles[selected_shard].trace_identity()
                                        },
                                        format!(
                                            "attached={} harvest_shard={harvest_shard:?} \
                                             mode={} shards={}",
                                            usize::from(!contended),
                                            if contended {
                                                "selected_contended_skip"
                                            } else {
                                                "selected"
                                            },
                                            shard_handles.len()
                                        ),
                                    );
                                // PSO gate split (normal mode, shard
                                // searched): probe with
                                // `FailOnBinaryArchiveMiss` and no permit --
                                // an archive hit loads the pipeline and stays
                                // unthrottled. Any probe error (miss, or an
                                // unrelated failure the source build below
                                // reproduces deterministically) builds from
                                // source outside this shard's lock: the
                                // guard is dropped and the archives detached
                                // first, so the miss-build permit wait and
                                // the source compile never run under the
                                // shard lock. Strict fail-on-miss mode keeps
                                // its single probe-only creation unchanged,
                                // and a contended shard (normal mode only,
                                // since strict mode locks blocking) skips
                                // the probe and builds from source outside
                                // the lock with nothing searched.
                                //
                                // A probe hit means the selected shard
                                // already holds these functions, so the
                                // harvest below is skipped for it
                                // (`probe_hit`, see
                                // `selected_attempt_needs_harvest`): only a
                                // pipeline compiled from source on this
                                // attempt harvests.
                                let mut probe_hit = false;
                                let probed = if fail_on_miss {
                                    Some(create_pipeline(pipeline_options, &mut reflection))
                                } else if contended {
                                    None
                                } else {
                                    Some(create_pipeline(
                                        pipeline_options
                                            | MTLPipelineOption::FailOnBinaryArchiveMiss,
                                        &mut reflection,
                                    ))
                                };
                                archive_trace.set_outcome(match &probed {
                                    Some(Ok(_)) => "ok",
                                    Some(Err(_)) => "err",
                                    None => "skip",
                                });
                                drop(archive_trace);
                                drop(archives);
                                // Release the shard lock (and detach the
                                // archives) before the miss-build permit
                                // wait and source build: holding it across
                                // the permit wait and the from-source
                                // creation serialized every other build
                                // hashing to this shard behind the slowest
                                // of them. The detached source build is
                                // the same creation the probe just missed,
                                // so it needs no archive search; a probe
                                // error that was not a miss reproduces
                                // deterministically here. Strict mode
                                // (probe already carries
                                // FailOnBinaryArchiveMiss) keeps its error
                                // and never builds from source. A harvest
                                // error must not discard an already-created
                                // pipeline (harvest is warming only, so the
                                // best-effort re-try-lock harvest below is
                                // free to skip or fail without failing the
                                // build or triggering the fallback's
                                // duplicate creation). A probe hit skips
                                // the harvest entirely (`probe_hit`): the
                                // selected shard already holds the
                                // functions this attempt loaded.
                                drop(search_guard);
                                descriptor.setBinaryArchives(None);
                                let created = match probed {
                                    Some(Ok(pipeline)) => {
                                        probe_hit = true;
                                        Ok(pipeline)
                                    }
                                    Some(Err(error)) if fail_on_miss => Err(error),
                                    _ => {
                                        let _miss_permit =
                                            crate::archive::acquire_miss_build_permit();
                                        create_pipeline(base_pipeline_options, &mut reflection)
                                    }
                                };
                                if selected_attempt_needs_harvest(
                                    created.is_ok(),
                                    probe_hit,
                                    harvest_shard,
                                ) {
                                    harvest_selected_shard_best_effort(
                                        &shard_handles[selected_shard],
                                        &descriptor,
                                    );
                                }
                                created
                            };
                            // Legacy fallback: full search over every shard.
                            // In normal mode this runs only when every
                            // shard try-locks immediately (same rule as the
                            // selected attempt); a partially contended set
                            // keeps the first result instead of queueing
                            // behind whole-shard locking. Strict
                            // fail-on-miss mode keeps blocking full locks.
                            if result.is_err() && shard_handles.len() > 1 {
                                let mut guards = if fail_on_miss {
                                    Some(
                                        crate::archive::PipelineBinaryArchive::lock_all_for_search(
                                            &shard_handles,
                                        )
                                        .into_iter()
                                        .enumerate()
                                        .collect::<Vec<_>>(),
                                    )
                                } else {
                                    let acquired =
                                        crate::archive::PipelineBinaryArchive::try_lock_all_for_search(
                                            &shard_handles,
                                        );
                                    (acquired.len() == shard_handles.len()).then_some(acquired)
                                };
                                if let Some(mut guards) = guards.take() {
                                    for (_, guard) in guards.iter_mut() {
                                        guard.record_render_lookup();
                                    }
                                    let archives =
                                        crate::archive::PipelineBinaryArchive::archives_array(
                                            &shard_handles,
                                        );
                                    descriptor.setBinaryArchives(Some(&archives));
                                    let mut archive_trace =
                                        crate::archive::BinaryArchiveTraceGuard::begin(
                                            "render_create",
                                            crate::archive::archive_trace_identities(
                                                &shard_handles,
                                            ),
                                            format!(
                                                "attached={} harvest_shard={harvest_shard:?} \
                                                 mode=fallback_full_search",
                                                shard_handles.len()
                                            ),
                                        );
                                    // Reached only after the selected-shard
                                    // attempt already failed. Probe every
                                    // shard permit-free under their locks
                                    // (strict fail-on-miss keeps its
                                    // probe-only form); a normal-mode probe
                                    // miss drops every lock and detaches the
                                    // archives before its miss-build permit
                                    // wait and source build, exactly as in
                                    // the selected attempt above.
                                    let probed = if fail_on_miss {
                                        Some(create_pipeline(pipeline_options, &mut reflection))
                                    } else {
                                        Some(create_pipeline(
                                            pipeline_options
                                                | MTLPipelineOption::FailOnBinaryArchiveMiss,
                                            &mut reflection,
                                        ))
                                    };
                                    archive_trace.set_outcome(if matches!(probed, Some(Ok(_))) {
                                        "ok"
                                    } else {
                                        "err"
                                    });
                                    drop(archive_trace);
                                    drop(archives);
                                    // Harvest only after every shard lock
                                    // is released (see the selected attempt
                                    // above): harvesting while holding all
                                    // shards blocks builds hashing to any
                                    // of them, and a harvest failure must
                                    // not discard the created pipeline.
                                    drop(guards);
                                    descriptor.setBinaryArchives(None);
                                    let created = match probed {
                                        Some(Ok(pipeline)) => Ok(pipeline),
                                        Some(Err(error)) if fail_on_miss => Err(error),
                                        _ => {
                                            let _miss_permit =
                                                crate::archive::acquire_miss_build_permit();
                                            create_pipeline(
                                                base_pipeline_options,
                                                &mut reflection,
                                            )
                                        }
                                    };
                                    if created.is_ok() && harvest_shard.is_some() {
                                        harvest_selected_shard_best_effort(
                                            &shard_handles[selected_shard],
                                            &descriptor,
                                        );
                                    }
                                    result = created;
                                }
                            }
                            result
                        };
                        let pipeline = created_pipeline?;
                        verify_render_validation(&pipeline)?;

                        // Slot lists: ABI-supplied when present, reflected
                        // otherwise; both present means cross-checking, in
                        // which case they must agree (asserted in debug
                        // builds, an error everywhere the check runs).
                        let reflected_slots = reflection
                            .as_ref()
                            .map(|reflected| slots_from_reflection(reflected));
                        if let (Some(abi), Some(reflected)) = (&abi_slots, &reflected_slots) {
                            debug_assert_eq!(
                                abi, reflected,
                                "ABI-derived prepared binding slots drifted from Metal reflection"
                            );
                        }
                        let PreparedPipelineAbiSlots {
                            vertex_buffer_slots,
                            fragment_buffer_slots,
                            vertex_texture_slots,
                            vertex_sampler_slots,
                            fragment_texture_slots,
                            fragment_sampler_slots,
                        } = resolve_binding_slots(abi_slots, reflected_slots)?;

                        Ok(PreparedRenderPipeline {
                            pipeline,
                            key_hash: archive_shard_hash,
                            last_used: std::sync::atomic::AtomicU64::new(0),
                            color_formats: desc.color_formats.clone(),
                            depth_format: desc.depth_format,
                            sample_count: desc.sample_count,
                            vertex_buffer_slots,
                            fragment_buffer_slots,
                            vertex_texture_slots,
                            vertex_sampler_slots,
                            fragment_texture_slots,
                            fragment_sampler_slots,
                        })
                    },
                )?;

                let arc = std::sync::Arc::new(prepared);
                if shared {
                    // Weak sharing: publish without retaining, so the state
                    // lives exactly as long as its parent pipeline entry.
                    shared_prepared_pipelines().put(key, &arc);
                    return Ok(arc);
                }
                let mut cache = self
                    .render_pipelines
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                // Bounded insertion, atomic under this one lock hold:
                // reuse a racing build if one landed, otherwise evict
                // one entry when full (the key being inserted is
                // absent, checked just above, so eviction cannot drop
                // it), then insert. `key` moves into the cache for the
                // vacant entry; the returned `Arc` is cloned either
                // way, so followers and this caller share the one
                // built pipeline state.
                if let Some(hit) = cache.get(&key) {
                    hit.touch_last_used(next_prepared_stamp());
                    return Ok(std::sync::Arc::clone(hit));
                }
                let new_key_bytes = prepared_key_bytes(&key);
                if new_key_bytes > MAX_CACHED_PREPARED_PIPELINE_KEY_BYTES {
                    return Ok(arc);
                }
                let stamp_of = |pipeline: &std::sync::Arc<PreparedRenderPipeline>| {
                    pipeline.last_used_stamp()
                };
                let mut evicted = 0usize;
                if cache.len() >= MAX_CACHED_PREPARED_PIPELINES {
                    // Batch-evict down to the low-water mark (3/4) in
                    // one insert instead of one entry per insert:
                    // evict-one at the cap churns a full entry on every
                    // miss while the entry count sits at the bound.
                    let low_water = MAX_CACHED_PREPARED_PIPELINES * 3 / 4;
                    while cache.len() > low_water {
                        let before = cache.len();
                        let _ = evict_one_prepared_pipeline(&mut cache, stamp_of);
                        if cache.len() == before {
                            break;
                        }
                        evicted += 1;
                    }
                }
                // Byte budget: evict least-recently-used entries until
                // the new key fits. The total is recomputed from
                // the live keys under this one lock hold, so it cannot
                // desync from entries removed by any other path.
                let mut cached_bytes: usize = cache.keys().map(prepared_key_bytes).sum();
                while cached_bytes.saturating_add(new_key_bytes)
                    > MAX_CACHED_PREPARED_PIPELINE_KEY_BYTES
                {
                    match evict_one_prepared_pipeline(&mut cache, stamp_of) {
                        Some(freed) => {
                            cached_bytes = cached_bytes.saturating_sub(freed);
                            evicted += 1;
                        }
                        None => break,
                    }
                }
                if evicted > 0 {
                    self.prepared_cache_evictions
                        .fetch_add(evicted, std::sync::atomic::Ordering::Relaxed);
                }
                // The key is about to be cached, so it is the most
                // recently used entry regardless of whether `entry`
                // finds a racing build already inserted.
                let stamp = next_prepared_stamp();
                let entry = cache.entry(key).or_insert(arc);
                entry.touch_last_used(stamp);
                Ok(std::sync::Arc::clone(entry))
            },
            super::SingleflightPoison::Recover,
        )?;
        Ok(prepared_arc)
    }

    /// Cumulative `(hits, misses, evictions)` for the prepared-pipeline
    /// cache on this device context: fast-path hits, calls that missed
    /// the fast path and entered the singleflight build, and entries
    /// evicted at insertion when the cache was at its bound. Counters
    /// are cumulative for the life of the context; clearing the cache
    /// does not reset them. A leader re-check hit inside the build
    /// counts as a miss (it missed the fast path), never as a hit.
    #[must_use]
    pub fn prepared_pipeline_cache_stats(&self) -> (usize, usize, usize) {
        use std::sync::atomic::Ordering::Relaxed;
        (
            self.prepared_cache_hits.load(Relaxed),
            self.prepared_cache_misses.load(Relaxed),
            self.prepared_cache_evictions.load(Relaxed),
        )
    }

    /// Number of cached prepared render pipelines.
    #[must_use]
    pub fn prepared_pipeline_cache_len(&self) -> usize {
        self.render_pipelines
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .len()
    }

    /// Clear all cached prepared render pipelines.
    pub fn clear_prepared_pipeline_cache(&self) {
        // Stamps live on the cached values, so dropping the entries drops
        // their recency with them; the clock is not reset, exactly as the
        // previous stamp counter kept counting across a clear.
        self.render_pipelines
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();
    }
}

#[cfg(test)]
mod prepared_blend_tests {
    use super::*;

    #[test]
    fn prepared_blend_applies_independent_state_per_target() {
        autoreleasepool(|_| {
            let descriptor = MTLRenderPipelineDescriptor::new();
            let formats = [
                PreparedRenderTargetFormat::Rgba8Unorm,
                PreparedRenderTargetFormat::Bgra8Unorm,
            ];
            let attachments = [
                PreparedBlendAttachment {
                    blend: Some(BlendState {
                        source_rgb: BlendFactor::SourceAlpha,
                        destination_rgb: BlendFactor::OneMinusSourceAlpha,
                        rgb_operation: BlendOperation::Add,
                        source_alpha: BlendFactor::One,
                        destination_alpha: BlendFactor::Zero,
                        alpha_operation: BlendOperation::Add,
                    }),
                    write_mask: ColorWriteMask {
                        red: true,
                        green: true,
                        blue: true,
                        alpha: false,
                    },
                },
                PreparedBlendAttachment {
                    blend: None,
                    write_mask: ColorWriteMask {
                        red: false,
                        green: false,
                        blue: false,
                        alpha: true,
                    },
                },
            ];
            apply_prepared_blend(&descriptor, &formats, &attachments);

            // SAFETY: indices 0 and 1 are within the descriptor's 8 attachments.
            let att0 = unsafe { descriptor.colorAttachments().objectAtIndexedSubscript(0) };
            let att1 = unsafe { descriptor.colorAttachments().objectAtIndexedSubscript(1) };
            assert_eq!(att0.pixelFormat(), MTLPixelFormat::RGBA8Unorm);
            assert!(att0.isBlendingEnabled());
            assert_eq!(
                att0.writeMask(),
                MTLColorWriteMask::Red | MTLColorWriteMask::Green | MTLColorWriteMask::Blue
            );
            assert_eq!(att0.sourceRGBBlendFactor(), MTLBlendFactor::SourceAlpha);
            assert_eq!(
                att0.destinationRGBBlendFactor(),
                MTLBlendFactor::OneMinusSourceAlpha
            );
            assert_eq!(att0.rgbBlendOperation(), MTLBlendOperation::Add);
            assert_eq!(att0.sourceAlphaBlendFactor(), MTLBlendFactor::One);
            assert_eq!(att0.destinationAlphaBlendFactor(), MTLBlendFactor::Zero);
            assert_eq!(att0.alphaBlendOperation(), MTLBlendOperation::Add);

            assert_eq!(att1.pixelFormat(), MTLPixelFormat::BGRA8Unorm);
            assert!(!att1.isBlendingEnabled());
            assert_eq!(att1.writeMask(), MTLColorWriteMask::Alpha);
        });
    }

    #[test]
    fn prepared_blend_never_enables_alpha_to_coverage() {
        autoreleasepool(|_| {
            let descriptor = MTLRenderPipelineDescriptor::new();
            descriptor.setAlphaToCoverageEnabled(true);
            apply_prepared_blend(
                &descriptor,
                &[PreparedRenderTargetFormat::Rgba8Unorm],
                &[PreparedBlendAttachment::default()],
            );
            assert!(!descriptor.isAlphaToCoverageEnabled());
        });
    }
}

#[cfg(test)]
mod prepared_abi_slots_tests {
    use super::*;

    #[test]
    fn abi_slots_normalize_like_reflection_collection() {
        let normalized = PreparedPipelineAbiSlots {
            vertex_buffer_slots: vec![2, 0, 2, 1],
            fragment_texture_slots: vec![3, 3],
            ..PreparedPipelineAbiSlots::default()
        }
        .normalized();
        assert_eq!(normalized.vertex_buffer_slots, [0, 1, 2]);
        assert_eq!(normalized.fragment_texture_slots, [3]);
        assert!(normalized.fragment_buffer_slots.is_empty());
    }

    #[test]
    fn resolve_prefers_abi_without_reflection_and_reflection_without_abi() {
        let abi = PreparedPipelineAbiSlots {
            vertex_buffer_slots: vec![0],
            ..PreparedPipelineAbiSlots::default()
        };
        assert_eq!(
            resolve_binding_slots(Some(abi.clone()), None).expect("abi only"),
            abi
        );
        assert_eq!(
            resolve_binding_slots(None, Some(abi.clone())).expect("reflected only"),
            abi
        );
        assert_eq!(
            resolve_binding_slots(Some(abi.clone()), Some(abi.clone())).expect("agreeing pair"),
            abi
        );
    }

    #[test]
    fn resolve_rejects_crosscheck_mismatch_and_missing_reflection() {
        let abi = PreparedPipelineAbiSlots {
            vertex_buffer_slots: vec![0],
            ..PreparedPipelineAbiSlots::default()
        };
        let reflected = PreparedPipelineAbiSlots {
            vertex_buffer_slots: vec![0, 1],
            ..PreparedPipelineAbiSlots::default()
        };
        assert!(resolve_binding_slots(Some(abi), Some(reflected)).is_err());
        assert!(resolve_binding_slots(None, None).is_err());
    }

    /// With ABI slots supplied (deliberately unsorted, with a duplicate)
    /// the built pipeline carries the normalized ABI lists; in debug/test
    /// builds the prepare path also cross-checks them against reflection.
    #[test]
    fn abi_supplied_pipeline_uses_normalized_abi_slots() {
        let Ok(gpu) = NativeCompute::new() else {
            eprintln!("skipping ABI-slots test: no Metal device");
            return;
        };
        const MSL: &str = r#"
            #include <metal_stdlib>
            using namespace metal;
            struct VsOut { float4 position [[position]]; float4 color; };
            vertex VsOut abi_vs(
                const device float4 *positions [[buffer(0)]],
                const device float4 *colors [[buffer(1)]],
                uint vid [[vertex_id]]
            ) {
                VsOut out;
                out.position = positions[vid];
                out.color = colors[vid];
                return out;
            }
            fragment float4 abi_ps(VsOut in [[stage_in]]) { return in.color; }
        "#;
        let desc = PreparedPipelineDesc::single_rgba8(MSL.to_string(), "abi_vs", "abi_ps");
        let abi = PreparedPipelineAbiSlots {
            vertex_buffer_slots: vec![1, 0, 1],
            ..PreparedPipelineAbiSlots::default()
        };
        let pipeline = gpu
            .prepare_render_pipeline_with_abi(&desc, Some(&abi))
            .expect("prepare with ABI slots");
        assert_eq!(pipeline.vertex_buffer_slots, [0, 1]);
        assert!(pipeline.fragment_buffer_slots.is_empty());
        assert!(pipeline.vertex_texture_slots.is_empty());
        assert!(pipeline.vertex_sampler_slots.is_empty());
        assert!(pipeline.fragment_texture_slots.is_empty());
        assert!(pipeline.fragment_sampler_slots.is_empty());
    }
}

#[cfg(test)]
mod prepared_cache_lru_tests {
    use super::*;
    use std::collections::HashMap;

    fn test_key(msl: &str) -> PreparedPipelineKey {
        prepared_pipeline_key(
            &PreparedPipelineDesc::single_rgba8(msl, "vs", "ps"),
            crate::archive::msl_content_id(&crate::archive::msl_content_hasher(msl)),
        )
    }

    #[test]
    fn equivalent_prepares_join_the_active_build_and_retry_after_error() {
        use super::super::{SingleflightPoison, register_singleflight, singleflight};
        let flights = std::sync::Mutex::new(HashMap::new());
        let mut implicit = PreparedPipelineDesc::single_rgba8("source", "vs", "ps");
        implicit.attachments.clear();
        implicit.expected_fragment_slots = Some((vec![1], vec![2]));
        let explicit = test_key("source");
        let equivalent = prepared_pipeline_key(&implicit, explicit.content);
        let error = singleflight(
            &flights,
            explicit,
            || {
                // Register during the leader's build without a scheduler race.
                let mut map = flights.lock().unwrap();
                let (_, leader) = register_singleflight(&mut map, equivalent.clone());
                assert!(!leader);
                Err(MetalError::new("compile", "failed"))
            },
            SingleflightPoison::Recover,
        )
        .unwrap_err();
        assert_eq!(error.operation, "compile");
        assert!(flights.lock().unwrap().is_empty());
        let retry = singleflight(&flights, equivalent, || Ok(42), SingleflightPoison::Recover);
        assert_eq!(retry.unwrap(), (42, true));
    }

    #[test]
    fn prepared_builds_distinguish_source_and_fixed_function_state() {
        let key = test_key("source");
        let mut variants = vec![PreparedPipelineDesc::single_rgba8("source", "vs", "ps"); 8];
        variants[0].msl = "different source with the same synthetic content id".into();
        variants[1].entries[0] = "other_vs".into();
        variants[2].entries[1] = "other_ps".into();
        variants[3].color_formats[0] = PreparedRenderTargetFormat::Bgra8Unorm;
        variants[4].depth_format = PreparedDepthFormat::Depth32Float;
        variants[5].sample_count = 4;
        variants[6].attachments[0].write_mask.alpha = false;
        variants[7].attachments[0].blend = Some(BlendState {
            source_rgb: BlendFactor::SourceAlpha,
            destination_rgb: BlendFactor::OneMinusSourceAlpha,
            rgb_operation: BlendOperation::Add,
            source_alpha: BlendFactor::One,
            destination_alpha: BlendFactor::Zero,
            alpha_operation: BlendOperation::Add,
        });
        for variant in variants {
            assert_ne!(prepared_pipeline_key(&variant, key.content), key);
        }
    }

    /// The pre-change recency side table, kept as the reference model for
    /// the equivalence test below: a global stamp counter and a map from key
    /// to its latest stamp. Eviction prunes tracked keys that left the cache
    /// and returns the smallest live stamp.
    #[derive(Default)]
    struct StampMapModel {
        next_stamp: u64,
        latest: HashMap<PreparedPipelineKey, u64>,
    }

    impl StampMapModel {
        fn touch(&mut self, key: &PreparedPipelineKey) {
            self.next_stamp = self.next_stamp.wrapping_add(1);
            match self.latest.get_mut(key) {
                Some(stamp) => *stamp = self.next_stamp,
                None => {
                    self.latest.insert(key.clone(), self.next_stamp);
                }
            }
        }

        fn victim<V>(
            &mut self,
            cache: &HashMap<PreparedPipelineKey, V>,
        ) -> Option<PreparedPipelineKey> {
            self.latest.retain(|key, _| cache.contains_key(key));
            let victim = self
                .latest
                .iter()
                .min_by_key(|(_, stamp)| **stamp)
                .map(|(key, _)| key.clone());
            if let Some(key) = &victim {
                self.latest.remove(key);
            }
            victim
        }
    }

    fn median(samples: &mut [f64]) -> f64 {
        samples.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        samples[samples.len() / 2]
    }

    #[test]
    fn prepared_eviction_picks_the_least_recent_entry() {
        let keys = [test_key("a"), test_key("b"), test_key("c")];
        let mut cache: HashMap<PreparedPipelineKey, u64> = HashMap::new();
        for (stamp, key) in keys.iter().enumerate() {
            cache.insert(key.clone(), stamp as u64);
        }
        // `b` was prepared again: `a` is now the least recently used.
        *cache.get_mut(&keys[1]).unwrap() = 3;
        assert_eq!(
            evict_one_prepared_pipeline(&mut cache, |stamp| *stamp),
            Some(prepared_key_bytes(&keys[0]))
        );
        assert!(!cache.contains_key(&keys[0]));
        assert!(cache.contains_key(&keys[1]) && cache.contains_key(&keys[2]));
        assert_eq!(
            evict_one_prepared_pipeline(&mut cache, |stamp| *stamp),
            Some(prepared_key_bytes(&keys[2]))
        );
        assert_eq!(
            evict_one_prepared_pipeline(&mut cache, |stamp| *stamp),
            Some(prepared_key_bytes(&keys[1]))
        );
        assert_eq!(evict_one_prepared_pipeline(&mut cache, |stamp| *stamp), None);
        assert!(cache.is_empty());
    }

    /// A hit must refresh the stamped value: the repeatedly prepared entry
    /// survives while the never-reused one is evicted.
    #[test]
    fn prepared_hit_refreshes_the_stamped_entry() {
        let keys = [test_key("a"), test_key("b")];
        let mut cache: HashMap<PreparedPipelineKey, u64> =
            keys.iter().enumerate().map(|(i, k)| (k.clone(), i as u64)).collect();
        // Hit on `a`, the oldest entry.
        *cache.get_mut(&keys[0]).unwrap() = 2;
        assert_eq!(
            evict_one_prepared_pipeline(&mut cache, |stamp| *stamp),
            Some(prepared_key_bytes(&keys[1]))
        );
        assert!(cache.contains_key(&keys[0]));
    }

    /// The stamp now lives on the cached value instead of a side table. Under
    /// a randomized mix of inserts, hits and evictions, eviction must pick
    /// exactly the key the old stamp map picked, every time.
    #[test]
    fn cache_value_stamps_evict_exactly_like_the_stamp_map() {
        let mut cache: HashMap<PreparedPipelineKey, u64> = HashMap::new();
        let mut model = StampMapModel::default();
        let mut pool: Vec<PreparedPipelineKey> = Vec::new();
        let mut state = 0x9e37_79b9_7f4a_7c15u64;
        let mut next = || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        let mut evictions = 0usize;
        for step in 0..2_000u32 {
            let choice = next() % 4;
            if pool.is_empty() || choice == 0 {
                // A fresh prepare: insert in both.
                let key = test_key(&format!("source {step}"));
                model.touch(&key);
                cache.insert(key.clone(), model.next_stamp);
                pool.push(key);
            } else if choice <= 2 {
                // A repeat prepare (hit): refresh in both. A key evicted
                // earlier is re-prepared, so it re-enters the cache.
                let key = pool[(next() as usize) % pool.len()].clone();
                model.touch(&key);
                cache.insert(key, model.next_stamp);
            } else if !cache.is_empty() {
                // Eviction: both must name the same victim.
                let expected = model.victim(&cache);
                let actual = cache
                    .iter()
                    .min_by_key(|(_, stamp)| **stamp)
                    .map(|(key, _)| key.clone());
                assert_eq!(actual, expected, "step {step}");
                assert!(evict_one_prepared_pipeline(&mut cache, |stamp| *stamp).is_some());
                if let Some(key) = expected {
                    assert!(!cache.contains_key(&key), "step {step}");
                }
                evictions += 1;
            }
        }
        assert!(evictions > 100, "the run must exercise eviction: {evictions}");
    }

    /// Component microbenchmark of the per-hit recency refresh, before and
    /// after: the old mechanism locked a global mutex and re-hashed the full
    /// key in a stamp map; the new one is a relaxed atomic store on the
    /// already-looked-up cached value. Timing only (no timing assertion in a
    /// normal run); run with `--ignored --nocapture`.
    #[test]
    #[ignore = "timing microbenchmark; run with --ignored --nocapture"]
    fn recency_refresh_microbenchmark() {
        use std::hint::black_box;
        use std::sync::Mutex;
        use std::sync::atomic::{AtomicU64, Ordering};
        use std::time::Instant;

        const KEYS: usize = 8192;
        const TOUCHES: usize = 1_000_000;
        let keys: Vec<PreparedPipelineKey> = (0..KEYS)
            .map(|index| {
                let mut key = test_key("shader-like source");
                key.entries = [format!("vs_{index}"), format!("ps_{index}")];
                key.color_formats = vec![PreparedRenderTargetFormat::Rgba8Unorm];
                key
            })
            .collect();
        // One deterministic pseudo-random key order shared by both rounds.
        let mut state = 0x1234_5678_9abc_def0u64;
        let order: Vec<usize> = (0..TOUCHES)
            .map(|_| {
                state = state
                    .wrapping_mul(6_364_136_223_846_793_005)
                    .wrapping_add(1_442_695_040_888_963_407);
                (state >> 33) as usize % KEYS
            })
            .collect();

        let mut before_rounds = Vec::with_capacity(3);
        for _ in 0..3 {
            let table = Mutex::new(StampMapModel::default());
            for key in &keys {
                table
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .touch(key);
            }
            let start = Instant::now();
            for &index in &order {
                let mut table = table.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                table.touch(black_box(&keys[index]));
            }
            before_rounds.push(start.elapsed().as_secs_f64());
        }

        let mut after_rounds = Vec::with_capacity(3);
        for _ in 0..3 {
            let clock = AtomicU64::new(0);
            let stamps: Vec<AtomicU64> = (0..KEYS).map(|_| AtomicU64::new(0)).collect();
            let start = Instant::now();
            for &index in &order {
                let stamp = clock.fetch_add(1, Ordering::Relaxed);
                stamps[black_box(index)].store(stamp, Ordering::Relaxed);
            }
            after_rounds.push(start.elapsed().as_secs_f64());
        }

        let before = median(&mut before_rounds);
        let after = median(&mut after_rounds);
        let ns_per_touch = |seconds: f64| seconds * 1e9 / TOUCHES as f64;
        eprintln!(
            "prepared recency refresh microbench ({TOUCHES} touches over {KEYS} keys): \
             before (global mutex + full-key stamp-map hash) {:.1} ns/touch; \
             after (relaxed atomic stamp on the cached value) {:.1} ns/touch; \
             {:.1}x faster",
            ns_per_touch(before),
            ns_per_touch(after),
            before / after
        );
        assert!(
            after < before,
            "the atomic stamp must beat the locked hash lookup"
        );
    }

    #[test]
    fn prepared_key_hash_is_content_addressed_not_allocation_keyed() {
        // `test_key` allocates a fresh `Arc<str>` per call: equal text must
        // hash equally, distinct text must not, because the key's `Hash`
        // consumes the content id instead of the source string.
        let first = test_key("kernel void a() {}");
        let second = test_key("kernel void a() {}");
        assert_eq!(first, second);
        assert_eq!(prepared_key_hash(&first), prepared_key_hash(&second));
        assert_ne!(
            prepared_key_hash(&first),
            prepared_key_hash(&test_key("kernel void b() {}"))
        );
    }

    #[test]
    fn shared_pipeline_gate_is_off_by_default() {
        assert!(!shared_pipeline_cache_enabled_from(None));
        assert!(!shared_pipeline_cache_enabled_from(Some("0")));
        assert!(shared_pipeline_cache_enabled_from(Some("1")));
    }

    #[test]
    fn weak_share_compiles_once_for_equal_keys_and_promotes_twice() {
        let share: WeakShare<u32, String> = WeakShare::new();
        let builds = std::cell::Cell::new(0);
        let build = |key: u32| {
            builds.set(builds.get() + 1);
            std::sync::Arc::new(format!("pipeline-{key}"))
        };
        // First description: miss, one compile, publish.
        assert!(share.get(&7).is_none());
        let first = build(7);
        share.put(7, &first);
        // Two later consumers with equal arguments share that one result.
        let second = share.get(&7).expect("shared");
        let third = share.get(&7).expect("shared");
        assert!(std::sync::Arc::ptr_eq(&first, &second));
        assert!(std::sync::Arc::ptr_eq(&first, &third));
        assert_eq!(builds.get(), 1, "one compile for equal arguments");
        // A differing argument misses.
        assert!(share.get(&8).is_none());
        assert_eq!(builds.get(), 1);
        let (hits, misses, pruned) = share.stats();
        assert_eq!((hits, misses, pruned), (2, 2, 0));
    }

    #[test]
    fn weak_share_prunes_only_dead_slots() {
        let share: WeakShare<u32, String> = WeakShare::new();
        let live = std::sync::Arc::new("live".to_string());
        share.put(1, &live);
        {
            let dead = std::sync::Arc::new("dead".to_string());
            share.put(2, &dead);
        } // the parent releases the second value
        assert_eq!(share.len(), 2);
        assert!(share.get(&2).is_none(), "dead slot misses");
        assert_eq!(share.len(), 1, "only the dead slot is pruned");
        assert!(share.get(&1).is_some(), "live slot retained");
        assert_eq!(share.stats().2, 1);
    }

    #[test]
    fn lazy_rect_list_variant_is_dropped_with_its_parent() {
        // The prepared state of a lazily created rectangle-list pipeline is
        // the lazy variant: it must be released with the pipeline entry that
        // owns it, never retained by the sharing table.
        let share: WeakShare<u32, String> = WeakShare::new();
        let parent = std::sync::Arc::new("rect-list-prepared".to_string());
        share.put(42, &parent);
        assert!(share.get(&42).is_some());
        drop(parent);
        assert!(share.get(&42).is_none(), "released with its parent");
        assert_eq!(share.len(), 0, "no leak in the sharing table");
    }
}

#[cfg(test)]
mod selected_shard_retry_tests {
    use super::*;
    use std::cell::Cell;

    #[test]
    fn bounded_retry_acquires_immediately_without_extra_attempts() {
        let attempts = Cell::new(0);
        let acquired = try_acquire_with_bounded_retry(|| {
            attempts.set(attempts.get() + 1);
            Some(7u32)
        });
        assert_eq!(acquired, Some(7));
        assert_eq!(attempts.get(), 1);
    }

    #[test]
    fn bounded_retry_absorbs_transient_contention_within_budget() {
        let attempts = Cell::new(0);
        let acquired = try_acquire_with_bounded_retry(|| {
            let attempt = attempts.get() + 1;
            attempts.set(attempt);
            (attempt >= 3).then_some(attempt)
        });
        assert_eq!(acquired, Some(3));
        assert_eq!(attempts.get(), 3);
    }

    #[test]
    fn bounded_retry_exhausts_exactly_the_budget_then_gives_up() {
        let attempts = Cell::new(0);
        let acquired: Option<u32> = try_acquire_with_bounded_retry(|| {
            attempts.set(attempts.get() + 1);
            None
        });
        assert_eq!(acquired, None);
        assert_eq!(attempts.get(), SELECTED_SHARD_MAX_TRY_ATTEMPTS);
    }

    #[test]
    fn retry_delays_are_monotonic_and_total_stays_bounded() {
        let delays: Vec<std::time::Duration> = (0..SELECTED_SHARD_MAX_TRY_ATTEMPTS - 1)
            .map(selected_shard_retry_delay)
            .collect();
        assert!(
            delays.windows(2).all(|pair| pair[0] <= pair[1]),
            "delays must not shrink: {delays:?}"
        );
        let total: std::time::Duration = delays.iter().sum();
        assert!(
            total <= std::time::Duration::from_millis(4),
            "worst-case added latency before compile-from-source must stay \
             a few milliseconds, got {total:?}"
        );
        assert!(
            delays.iter().all(|delay| *delay <= std::time::Duration::from_micros(800)),
            "single retry sleep must stay capped: {delays:?}"
        );
    }
}

#[cfg(test)]
mod rotating_shard_probe_tests {
    use super::*;

    /// Distinct valid MSL per tag (a baked-in scalar keeps the compiled
    /// pipeline distinct, so neither the prepared cache, the singleflight
    /// registry, nor Metal's own pipeline-state cache can satisfy a later
    /// probe from an earlier one).
    fn probe_msl(tag: u32) -> String {
        // Per-process salt in a comment: Metal's driver-level cache
        // persists across processes keyed by source text, so unsalted
        // reruns of this probe would measure cache hits, not compiles.
        static SALT: std::sync::OnceLock<String> = std::sync::OnceLock::new();
        let salt = SALT.get_or_init(|| {
            format!(
                "{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_nanos())
                    .unwrap_or(0)
            )
        });
        let scale = 1.0f32 + tag as f32 * 0.001;
        format!(
            "// rotating-shard probe salt {salt} tag {tag}\n\
             #include <metal_stdlib>\nusing namespace metal;\n\
             struct VsOut {{ float4 position [[position]]; float4 color; }};\n\
             vertex VsOut probe_vs(const device float4 *positions [[buffer(0)]], \
             const device float4 *colors [[buffer(1)]], uint vid [[vertex_id]]) \
             {{ VsOut out; out.position = positions[vid]; out.color = colors[vid]; \
             return out; }}\n\
             fragment float4 probe_ps(VsOut in [[stage_in]]) \
             {{ return in.color * {scale:.4}; }}"
        )
    }

    fn median_ms(mut samples: Vec<f64>) -> f64 {
        samples.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        if samples.is_empty() {
            return f64::NAN;
        }
        samples[samples.len() / 2]
    }

    /// Hardware micro-probe for the MacBox-style rotating last-hit shard
    /// search feasibility question (see the shard-selection comment on the
    /// render build in this file): `MTLBinaryArchive` exposes no
    /// search-only/contains operation -- the protocol is add/serialize
    /// only -- so the only way to learn "is this pipeline in shard S"
    /// without the in-tree prepared cache is a creation attempt. In
    /// strict mode (`FailOnBinaryArchiveMiss`) a creation attempt against
    /// a shard that does not hold the pipeline errors instead of
    /// compiling, which is the candidate probe operation for rotation.
    /// This probe times that miss attempt (one empty attached shard,
    /// fail-on-miss on: every attempt must error) against the normal
    /// single-shard build of an equivalent distinct pipeline
    /// (fail-on-miss off: every attempt must succeed, compiling from
    /// source). Both paths pay the same always-on MSL library compile in
    /// `prepare_render_pipeline`, so the difference isolates Metal's
    /// pipeline-state creation step. Rotating probes are only worth
    /// building in if a miss attempt is far cheaper than a compile; if
    /// they cost about the same, up to 8 probes per new pipeline would
    /// multiply creation attempts for the common true-miss case and the
    /// rotation design stays rejected. Timing only -- no timing
    /// assertion, so it cannot flake on a loaded machine.
    #[test]
    #[ignore = "hardware timing probe; run explicitly with --ignored --nocapture"]
    fn fail_on_miss_probe_cost_vs_compile_on_hardware() {
        let Ok(gpu) = NativeCompute::new() else {
            eprintln!("skipping rotating-shard probe: no Metal device");
            return;
        };
        let dir = std::env::temp_dir().join(format!(
            "xenora-rotating-shard-probe-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock after epoch")
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let path = dir.join("shard-00.metallib");
        gpu.attach_binary_archives_from_paths(std::slice::from_ref(&path))
            .expect("attach one empty shard");

        const TIMED: u32 = 16;
        let run_mode = |fail_on_miss: bool, tag_base: u32| -> Vec<f64> {
            gpu.set_fail_on_binary_archive_miss(fail_on_miss);
            // Untimed warm-up so first-touch driver state is not charged
            // to either mode.
            for warm in 0..2u32 {
                let desc = PreparedPipelineDesc::single_rgba8(
                    probe_msl(tag_base + 500 + warm),
                    "probe_vs",
                    "probe_ps",
                );
                let result = gpu.prepare_render_pipeline(&desc);
                if fail_on_miss {
                    assert!(result.is_err(), "warm-up probe must miss: {result:?}");
                } else {
                    assert!(result.is_ok(), "warm-up build must succeed: {result:?}");
                }
            }
            let mut samples_ms = Vec::with_capacity(TIMED as usize);
            for i in 0..TIMED {
                let desc = PreparedPipelineDesc::single_rgba8(
                    probe_msl(tag_base + i),
                    "probe_vs",
                    "probe_ps",
                );
                let start = std::time::Instant::now();
                let result = gpu.prepare_render_pipeline(&desc);
                samples_ms.push(start.elapsed().as_secs_f64() * 1000.0);
                if fail_on_miss {
                    assert!(
                        result.is_err(),
                        "empty-shard probe {i} must miss: {result:?}"
                    );
                } else {
                    assert!(result.is_ok(), "normal build {i} must succeed: {result:?}");
                }
            }
            samples_ms
        };

        // Fail-on-miss probes first, on tags no other mode has built, so
        // Metal's own pipeline cache cannot turn a probe into a hit.
        let probe = run_mode(true, 0);
        let normal = run_mode(false, 1000);
        gpu.set_fail_on_binary_archive_miss(false);
        // Third mode: the shared MSL library compile alone, on its own
        // tags. Subtracting its median from both totals above estimates
        // the creation step each mode actually adds (miss-probe creation
        // vs compile-from-source creation), which is the ratio a
        // rotating design multiplies.
        let compile_options = compile_options().expect("compile options");
        let mut compile_only = Vec::with_capacity(TIMED as usize);
        for warm in 0..2u32 {
            let _ = gpu
                .compile_library(&probe_msl(2500 + warm), &compile_options)
                .expect("warm-up library compile");
        }
        for i in 0..TIMED {
            let start = std::time::Instant::now();
            let _ = gpu
                .compile_library(&probe_msl(2000 + i), &compile_options)
                .expect("library compile");
            compile_only.push(start.elapsed().as_secs_f64() * 1000.0);
        }
        let probe_median = median_ms(probe.clone());
        let normal_median = median_ms(normal.clone());
        let probe_mean: f64 = probe.iter().sum::<f64>() / probe.len() as f64;
        let normal_mean: f64 = normal.iter().sum::<f64>() / normal.len() as f64;
        let compile_median = median_ms(compile_only);
        let probe_creation = probe_median - compile_median;
        let normal_creation = normal_median - compile_median;
        eprintln!(
            "rotating-shard probe (n={TIMED} each, one empty shard, \
             prepare_render_pipeline total incl. shared MSL compile): \
             fail-on-miss probe median {probe_median:.3} ms mean {probe_mean:.3} ms | \
             normal build median {normal_median:.3} ms mean {normal_mean:.3} ms | \
             probe/normal median ratio {:.3}",
            probe_median / normal_median
        );
        eprintln!(
            "rotating-shard probe decomposition: MSL compile only median \
             {compile_median:.3} ms | estimated creation step: fail-on-miss \
             probe {probe_creation:.3} ms vs compile-from-source \
             {normal_creation:.3} ms (creation ratio {:.3})",
            probe_creation / normal_creation
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod probe_hit_harvest_tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    /// The harvest gate: only a miss-build harvests. A probe hit already
    /// found the functions in the selected shard, so it must skip the
    /// redundant `addRenderPipelineFunctions`; the pre-existing gates
    /// (creation failed, strict fail-on-miss) still suppress the harvest
    /// on their own. A contended shard no longer suppresses it: the
    /// source build runs outside the shard lock and the harvest is a
    /// fresh try-lock, which skips itself while the shard stays contended.
    #[test]
    fn only_miss_build_harvests() {
        // Miss-build that searched its shard: harvest.
        assert!(selected_attempt_needs_harvest(true, false, Some(0)));
        // Probe hit: skip, even though every other gate passes.
        assert!(!selected_attempt_needs_harvest(true, true, Some(0)));
        // Creation failed: never harvest (harvest must not poison the shard).
        assert!(!selected_attempt_needs_harvest(false, false, Some(0)));
        // Strict fail-on-miss mode (`harvest_shard == None`): never harvest.
        assert!(!selected_attempt_needs_harvest(true, false, None));
        // Contended probe (nothing searched): harvest is still attempted
        // after the outside-lock source build, via its own try-lock.
        assert!(selected_attempt_needs_harvest(true, false, Some(0)));
        // Combined negatives stay negative.
        assert!(!selected_attempt_needs_harvest(false, true, None));
    }

    /// On hardware: the first prepare of a pipeline miss-builds and
    /// harvests exactly once into the one attached shard; clearing the
    /// prepared cache and preparing again must take the probe-hit path
    /// (the shard now holds the functions) and must not harvest again.
    #[test]
    fn probe_hit_prepare_does_not_reharvest_on_hardware() {
        let Ok(gpu) = NativeCompute::new() else {
            eprintln!("skipping probe-hit harvest test: no Metal device");
            return;
        };
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!(
            "xenora-probe-hit-harvest-{}-{nanos}-{n}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let path = dir.join("shard-00.metallib");
        gpu.attach_binary_archives_from_paths(std::slice::from_ref(&path))
            .expect("attach one empty shard");
        gpu.set_fail_on_binary_archive_miss(false);

        // Per-process/per-run salt so Metal's cross-process driver cache
        // cannot satisfy either prepare from an earlier run's compile.
        let msl = format!(
            "// probe-hit harvest salt {}-{nanos}-{n}\n\
             #include <metal_stdlib>\nusing namespace metal;\n\
             struct VsOut {{ float4 position [[position]]; float4 color; }};\n\
             vertex VsOut probe_hit_vs(const device float4 *positions [[buffer(0)]], \
             const device float4 *colors [[buffer(1)]], uint vid [[vertex_id]]) \
             {{ VsOut out; out.position = positions[vid]; out.color = colors[vid]; \
             return out; }}\n\
             fragment float4 probe_hit_ps(VsOut in [[stage_in]]) {{ return in.color; }}",
            std::process::id()
        );
        let desc = PreparedPipelineDesc::single_rgba8(msl, "probe_hit_vs", "probe_hit_ps");

        gpu.prepare_render_pipeline(&desc)
            .expect("first prepare (miss-build) must succeed");
        let after_first = gpu
            .binary_archive_stats()
            .expect("archive stats present after first prepare")
            .recorded_functions;
        assert_eq!(
            after_first, 1,
            "miss-build must harvest exactly once into the empty shard"
        );

        gpu.clear_prepared_pipeline_cache();
        gpu.prepare_render_pipeline(&desc)
            .expect("second prepare (probe hit) must succeed");
        let after_second = gpu
            .binary_archive_stats()
            .expect("archive stats present after second prepare")
            .recorded_functions;
        assert_eq!(
            after_second, after_first,
            "probe hit must skip the redundant harvest"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
