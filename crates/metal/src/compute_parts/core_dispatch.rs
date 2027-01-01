use std::sync::Condvar;

// ---- Singleflight (shared by library, compute-pipeline, and render-pipeline builds) ----
//
// One leader per key runs `compile` while followers for the same key wait on
// the leader's slot and then share its outcome. This removes duplicate
// compilation of identical work without holding any cache lock across a
// compile: the registry lock is taken only to register/join and to remove
// the entry, and the slot lock is taken only to publish/wait. Lock order is
// therefore flat -- registry, then (after it is dropped) slot, then (after
// that is dropped) registry again; no two of these locks are ever held at
// once, and no cache lock is held while waiting or compiling. Distinct keys
// proceed in parallel; Metal bounds how many compilation tasks actually run
// at once (`MTLDevice.maximumConcurrentCompilationTaskCount`, already
// maximized in `NativeCompute::new` unless opted out).

/// Cloneable snapshot of a [`MetalError`] for sharing with singleflight
/// followers. `MetalError` itself is not `Clone` (it owns `detail`), so the
/// leader publishes this snapshot and every participant rebuilds its own
/// `MetalError` from the same `operation`/`detail` strings.
#[derive(Clone)]
struct SharedMetalError {
    operation: &'static str,
    detail: String,
}

impl SharedMetalError {
    fn from_metal_error(error: &MetalError) -> Self {
        Self {
            operation: error.operation,
            detail: error.detail.clone(),
        }
    }

    fn into_metal_error(self) -> MetalError {
        MetalError::new(self.operation, self.detail)
    }
}

/// How [`singleflight`] reacts when the registry mutex is poisoned.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SingleflightPoison {
    /// Recover the registry with `PoisonError::into_inner` and singleflight
    /// normally. Matches the `compute_pipelines`/`render_pipelines` policy.
    Recover,
    /// Skip the registry and run `compile` uncached, exactly once, on this
    /// thread. Matches the `libraries` policy of distrusting a poisoned map.
    CompileUncached,
}

struct SingleflightState<V> {
    result: Option<Result<V, SharedMetalError>>,
    /// Threads currently waiting for `result`; maintained for test
    /// synchronization (see `waiter_count`).
    waiters: usize,
}

/// One in-flight compilation's outcome slot, shared by its leader and
/// followers via `Arc`. The first published result wins; followers clone it.
struct SingleflightSlot<V> {
    state: Mutex<SingleflightState<V>>,
    ready: Condvar,
}

impl<V> SingleflightSlot<V> {
    fn new() -> Self {
        Self {
            state: Mutex::new(SingleflightState {
                result: None,
                waiters: 0,
            }),
            ready: Condvar::new(),
        }
    }

    /// Publish the outcome and wake every follower. A second publish is
    /// ignored so a late guard can never overwrite a real result.
    fn publish(&self, result: Result<V, SharedMetalError>) {
        {
            let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            if state.result.is_none() {
                state.result = Some(result);
            }
        }
        self.ready.notify_all();
    }

    #[cfg(test)]
    fn waiter_count(&self) -> usize {
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .waiters
    }
}

impl<V: Clone> SingleflightSlot<V> {
    /// Block until the leader publishes, without holding any cache lock.
    fn wait_for_result(&self) -> Result<V, SharedMetalError> {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        state.waiters = state.waiters.saturating_add(1);
        loop {
            if let Some(result) = &state.result {
                let result = result.clone();
                state.waiters = state.waiters.saturating_sub(1);
                return result;
            }
            state = self
                .ready
                .wait(state)
                .unwrap_or_else(PoisonError::into_inner);
        }
    }
}

/// Remove `slot` from the registry if it is still the registered entry.
/// Matches by identity, so it can never remove a successor's entry.
fn remove_singleflight_entry<K, V>(
    in_flight: &Mutex<HashMap<K, Arc<SingleflightSlot<V>>>>,
    slot: &Arc<SingleflightSlot<V>>,
) {
    let mut map = in_flight.lock().unwrap_or_else(PoisonError::into_inner);
    map.retain(|_, candidate| !Arc::ptr_eq(candidate, slot));
}

/// Safety net for the leader: if the compile closure unwinds (panics)
/// before publishing, followers must still wake and the registry entry must
/// still be removed. On the normal path `completed` is set before the entry
/// is removed explicitly and this drop is a no-op. With `panic = abort`
/// there is no unwinding and no cleanup is possible; the process is exiting
/// anyway, so no thread can be left waiting on a dead leader in-process.
struct SingleflightLeaderGuard<'a, K, V> {
    in_flight: &'a Mutex<HashMap<K, Arc<SingleflightSlot<V>>>>,
    slot: Arc<SingleflightSlot<V>>,
    completed: bool,
}

impl<K, V> Drop for SingleflightLeaderGuard<'_, K, V> {
    fn drop(&mut self) {
        if self.completed {
            return;
        }
        self.slot.publish(Err(SharedMetalError {
            operation: "singleflight",
            detail: "compile leader panicked before publishing a result".to_string(),
        }));
        remove_singleflight_entry(self.in_flight, &self.slot);
    }
}

/// Register `key` in `map` or join the existing entry. Returns the slot and
/// whether this caller is the leader that must run `compile`.
fn register_singleflight<K, V>(
    map: &mut HashMap<K, Arc<SingleflightSlot<V>>>,
    key: K,
) -> (Arc<SingleflightSlot<V>>, bool)
where
    K: Eq + std::hash::Hash,
{
    match map.entry(key) {
        std::collections::hash_map::Entry::Occupied(entry) => (Arc::clone(entry.get()), false),
        std::collections::hash_map::Entry::Vacant(entry) => {
            let slot = Arc::new(SingleflightSlot::new());
            entry.insert(Arc::clone(&slot));
            (slot, true)
        }
    }
}

/// Run `compile` once per key among concurrent callers; followers for the
/// same key wait (holding no locks) and share the leader's result or error.
/// Returns the value and whether this caller led. The registry entry is
/// removed on every exit path (success, error, and leader panic via
/// [`SingleflightLeaderGuard`]); this is deduplication of concurrent work,
/// not a cache -- a call arriving after removal compiles again unless the
/// caller's own cache (populated inside `compile`, before publishing) hits.
fn singleflight<K, V, F>(
    in_flight: &Mutex<HashMap<K, Arc<SingleflightSlot<V>>>>,
    key: K,
    compile: F,
    poison_policy: SingleflightPoison,
) -> Result<(V, bool), MetalError>
where
    K: Eq + std::hash::Hash + Send,
    V: Clone + Send,
    F: FnOnce() -> Result<V, MetalError>,
{
    let (slot, is_leader) = match in_flight.lock() {
        Ok(mut map) => register_singleflight(&mut map, key),
        Err(poisoned) => match poison_policy {
            SingleflightPoison::Recover => {
                let mut map = poisoned.into_inner();
                register_singleflight(&mut map, key)
            }
            SingleflightPoison::CompileUncached => {
                return compile().map(|value| (value, true));
            }
        },
    };

    if !is_leader {
        return slot
            .wait_for_result()
            .map(|value| (value, false))
            .map_err(SharedMetalError::into_metal_error);
    }

    let mut guard = SingleflightLeaderGuard {
        in_flight,
        slot: Arc::clone(&slot),
        completed: false,
    };
    let shared = match compile() {
        Ok(value) => Ok(value),
        Err(error) => Err(SharedMetalError::from_metal_error(&error)),
    };
    slot.publish(match &shared {
        Ok(value) => Ok(value.clone()),
        Err(error) => Err(error.clone()),
    });
    guard.completed = true;
    remove_singleflight_entry(in_flight, &slot);
    drop(guard);
    shared
        .map(|value| (value, true))
        .map_err(SharedMetalError::into_metal_error)
}

/// Process-wide singleflight registry for hashed library compiles, keyed by
/// (device registry id, content id). Entries exist only while a leader
/// compiles; the hashed in-memory/disk caches in `archive.rs` are the
/// persistent stores. Mirrors `library_in_flight` for the legacy key path.
fn hashed_library_in_flight(
) -> &'static Mutex<HashMap<(u64, crate::archive::LibraryCacheId), Arc<SingleflightSlot<CachedLibrary>>>>
{
    static REGISTRY: std::sync::OnceLock<
        Mutex<HashMap<(u64, crate::archive::LibraryCacheId), Arc<SingleflightSlot<CachedLibrary>>>>,
    > = std::sync::OnceLock::new();
    REGISTRY.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Share the disk probe and compile across frame and compute callers. A
/// previous leader may have retired between the fast lookup and election.
pub(crate) fn resolve_hashed_library(
    key: (u64, crate::archive::LibraryCacheId),
    resolve: impl FnOnce() -> Result<CachedLibrary, MetalError>,
) -> Result<CachedLibrary, MetalError> {
    if let Some(hit) = crate::archive::hashed_library_memory_hit(key.0, &key.1) {
        return Ok(hit);
    }
    singleflight(
        hashed_library_in_flight(),
        key,
        || {
            if let Some(hit) = crate::archive::hashed_library_memory_hit(key.0, &key.1) {
                return Ok(hit);
            }
            resolve()
        },
        SingleflightPoison::CompileUncached,
    )
    .map(|(library, _)| library)
}

/// Latched one-time log for persisted-library store failures (see the hashed
/// leader in `compile_library`): the failure is counted in
/// `LibraryCacheStats::disk_store_failures`, and this keeps a systematically
/// failing cache directory from logging on every cold compile.
static LIBRARY_PERSIST_FAILURE_LOGGED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Upper bound on memoized entry-point handles. A handle retains its library,
/// so this is a memory bound as well as a count bound; the oldest entry is
/// evicted first, which only loses memoization because every holder keeps its
/// own reference.
const MAX_CACHED_FUNCTIONS: usize = 256;

/// Key of one memoized entry-point handle: the device (function objects
/// belong to one device), the library's content id, and the entry point name.
type FunctionKey = (u64, crate::archive::LibraryCacheId, Box<str>);

/// Whether one [`FunctionHandleCache::get`] was served from the cache.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FunctionLookup {
    Hit,
    Miss,
}

/// Memoized `MTLFunction` handles and their lookup counters.
///
/// `MTLFunction` objects are immutable and thread-safe, and a compiled
/// library's function table never changes, so a handle for one entry point
/// is valid for every pipeline created from the same library content on the
/// same device. Only successful lookups are stored: a missing entry point
/// stays an error on every call, and no caller descriptor, pipeline
/// configuration or validation decision is ever cached here. Pipeline
/// reflection (threadgroup limits, stage bindings, argument info) is already
/// memoized with the pipeline object itself in `compute_pipelines`.
pub(crate) struct FunctionHandleCache {
    entries: HashMap<FunctionKey, Retained<ProtocolObject<dyn MTLFunction>>>,
    /// Insertion order for the bounded eviction above.
    order: VecDeque<FunctionKey>,
    hits: AtomicUsize,
    misses: AtomicUsize,
}

impl FunctionHandleCache {
    fn new() -> Self {
        Self {
            entries: HashMap::new(),
            order: VecDeque::new(),
            hits: AtomicUsize::new(0),
            misses: AtomicUsize::new(0),
        }
    }

    /// Return the memoized handle for `key`, counting the hit, or count the
    /// miss and return `None` so the caller can run the lookup without
    /// holding this cache's lock.
    fn get(&self, key: &FunctionKey) -> Option<Retained<ProtocolObject<dyn MTLFunction>>> {
        match self.entries.get(key) {
            Some(function) => {
                self.hits.fetch_add(1, Ordering::Relaxed);
                Some(Retained::clone(function))
            }
            None => {
                self.misses.fetch_add(1, Ordering::Relaxed);
                None
            }
        }
    }

    /// Memoize `function` under `key` and return the handle now stored. A
    /// concurrent caller may have inserted an equivalent handle first, which
    /// is harmless because handles for one key are interchangeable.
    fn insert(
        &mut self,
        key: FunctionKey,
        function: Retained<ProtocolObject<dyn MTLFunction>>,
    ) -> Retained<ProtocolObject<dyn MTLFunction>> {
        if let Some(existing) = self.entries.get(&key) {
            return Retained::clone(existing);
        }
        if self.entries.len() >= MAX_CACHED_FUNCTIONS
            && let Some(oldest) = self.order.pop_front()
        {
            self.entries.remove(&oldest);
        }
        self.entries.insert(key.clone(), Retained::clone(&function));
        self.order.push_back(key);
        function
    }
}

/// Process-wide function-handle cache (see [`FunctionHandleCache`]).
fn function_handles() -> &'static Mutex<FunctionHandleCache> {
    static CACHE: std::sync::OnceLock<Mutex<FunctionHandleCache>> = std::sync::OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(FunctionHandleCache::new()))
}

/// Snapshot of the function-handle cache counters (process-global, shared by
/// every device context and test).
#[cfg(test)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct FunctionCacheStats {
    hits: usize,
    misses: usize,
}

#[cfg(test)]
fn function_cache_stats() -> FunctionCacheStats {
    let cache = function_handles()
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    FunctionCacheStats {
        hits: cache.hits.load(Ordering::Relaxed),
        misses: cache.misses.load(Ordering::Relaxed),
    }
}

/// Identity of a cached compute pipeline: the same triple
/// [`NativeCompute::prepare_compute_pipeline`] has always matched on
/// (`CachedPipeline`'s fields). Full source and entry text, never a hash.
/// This is the singleflight key; the pipeline cache additionally stores a
/// content id so it can reject mismatches before comparing the text.
#[derive(Clone, PartialEq, Eq, Hash)]
struct ComputePipelineKey {
    source: Box<str>,
    entry: Box<str>,
    shader_validation: bool,
}

/// Bounded least-recently-used cache whose lookup checks a stored content id
/// before the full key comparison.
///
/// The compute-pipeline cache matches on whole MSL source text (up to 64 KiB
/// per entry), so comparing that text against every cached entry on every
/// dispatch is the expensive part of a lookup. Each entry therefore also
/// stores a content id derived from the same bytes: a lookup rejects an entry
/// with one integer compare when the id differs, and only an id match runs the
/// caller's full equality check. A hash collision costs one extra full
/// compare, never a wrong hit.
struct ContentIdLru<T> {
    /// Least recently used first.
    entries: VecDeque<(u64, T)>,
    capacity: usize,
}

impl<T> ContentIdLru<T> {
    fn new(capacity: usize) -> Self {
        debug_assert!(capacity > 0, "an LRU needs room for at least one entry");
        Self {
            entries: VecDeque::new(),
            capacity,
        }
    }

    /// Look up an entry by content id and full match, moving a hit to the
    /// most-recently-used end. The id alone is never trusted: `matches` runs
    /// after it and decides the hit.
    fn get<M>(&mut self, content_id: u64, matches: M) -> Option<&T>
    where
        M: Fn(&T) -> bool,
    {
        let index = self
            .entries
            .iter()
            .position(|(stored_id, value)| *stored_id == content_id && matches(value))?;
        let hit = self.entries.remove(index)?;
        self.entries.push_back(hit);
        self.entries.back().map(|(_, value)| value)
    }

    /// Insert at the most-recently-used end, evicting the least recently used
    /// entry first when already at capacity.
    fn insert(&mut self, content_id: u64, value: T) {
        if self.entries.len() >= self.capacity {
            self.entries.pop_front();
        }
        self.entries.push_back((content_id, value));
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.entries.len()
    }
}

/// Content id of a compute-pipeline identity: a fast non-cryptographic hash
/// of the source, entry and validation flag, stored beside each cached
/// pipeline so lookups can reject mismatches before comparing MSL text (see
/// [`ContentIdLru`]).
fn compute_pipeline_content_id(source: &str, entry: &str, shader_validation: bool) -> u64 {
    let validation = [u8::from(shader_validation)];
    crate::archive::fnv1a_64(&[source.as_bytes(), entry.as_bytes(), &validation])
}

/// Library content id for `source` under `options`: `precomputed` when the
/// caller already derived it from the same source and options, otherwise one
/// pass over the source. `None` when `options` carries state the digest does
/// not capture, which keeps the legacy full-source key path (see
/// [`library_options_cache_eligible`](crate::archive::library_options_cache_eligible)).
fn hashed_library_id(
    source: &str,
    options: &MTLCompileOptions,
    precomputed: Option<crate::archive::LibraryCacheId>,
) -> Option<crate::archive::LibraryCacheId> {
    if !crate::archive::library_options_cache_eligible(options) {
        return None;
    }
    Some(
        precomputed.unwrap_or_else(|| {
            derive_library_id(crate::archive::msl_content_hasher(source), options)
        }),
    )
}

/// Derive a library content id from an already-hashed source. Counted in
/// tests ([`LIBRARY_ID_DERIVATIONS`]) so the warm path can prove it reuses a
/// caller's id instead of hashing the same source and options twice.
fn derive_library_id(
    content_hasher: crate::archive::Sha256,
    options: &MTLCompileOptions,
) -> crate::archive::LibraryCacheId {
    #[cfg(test)]
    LIBRARY_ID_DERIVATIONS.fetch_add(1, Ordering::Relaxed);
    crate::archive::library_cache_id_from_hasher(content_hasher, options)
}

/// Number of library content ids derived from a source hash in test builds.
#[cfg(test)]
static LIBRARY_ID_DERIVATIONS: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

impl NativeCompute {
    fn run_profiled_words(
        &self,
        source: &str,
        entry: &str,
        input: &[u32],
        group_width: Option<usize>,
    ) -> Result<RunProfile, MetalError> {
        validate_words(source, entry, input)?;
        autoreleasepool(|_| self.run_sized(source, entry, ComputeInput::Words(input), group_width))
    }

    fn run(
        &self,
        source: &str,
        entry: &str,
        input: ComputeInput<'_>,
    ) -> Result<RunProfile, MetalError> {
        self.run_sized(source, entry, input, None)
    }

    /// [`Self::run`] with an optional explicit threadgroup width; `None` keeps
    /// the default sizing.
    fn run_sized(
        &self,
        source: &str,
        entry: &str,
        input: ComputeInput<'_>,
        group_width: Option<usize>,
    ) -> Result<RunProfile, MetalError> {
        let host_start = self.begin_submission();
        self.wait(self.submit_sized(source, entry, input, group_width, None, host_start)?)
    }

    fn submit_sized(
        &self,
        source: &str,
        entry: &str,
        input: ComputeInput<'_>,
        group_width: Option<usize>,
        gate: Option<&ProtocolObject<dyn MTLSharedEvent>>,
        host_start: Instant,
    ) -> Result<Submission<'_>, MetalError> {
        self.submissions().check_capacity()?;
        let (pipeline, limit, library_seconds, pipeline_seconds) =
            self.prepare_compute_pipeline_with_limit(source, entry)?;

        let width = match group_width {
            Some(width) if (1..=limit).contains(&width) => width,
            Some(width) => {
                return Err(MetalError::new(
                    "threadgroup width",
                    format!("expected a nonzero width at most {limit}, got {width}"),
                ));
            }
            None => MAX_THREADS_PER_GROUP.min(input.len()).min(limit),
        };
        if width == 0 || input.len().div_ceil(width) > MAX_GROUPS {
            return Err(MetalError::new(
                "dispatch bounds",
                "device or pipeline would require too many groups",
            ));
        }
        Self::validate_dispatch_counts(checked_threadgroups(input.len(), width)?, 0, 0, 0)?;

        let flat = matches!(input, ComputeInput::FlatWords(_));
        let output_word_count = input.len() * if flat { 4 } else { 1 };
        let byte_len = output_word_count * size_of::<u32>();
        if byte_len > self.device.maxBufferLength() {
            return Err(MetalError::new(
                "buffer bounds",
                "fixture exceeds device buffer limit",
            ));
        }
        let alloc_start = Instant::now();
        let mut pool = self
            .buffer_pool
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let mut input_buffer = match input {
            ComputeInput::Words(words)
            | ComputeInput::WordsZeroed(words)
            | ComputeInput::FlatWords(words) => Some(pool.acquire(&self.device, words)?),
            ComputeInput::SampledTexture { coords, .. } => {
                Some(pool.acquire(&self.device, coords)?)
            }
            ComputeInput::WordsImage { words, .. }
            | ComputeInput::WordsImageStore { words, .. }
            | ComputeInput::WordsSampled { words, .. } => Some(pool.acquire(&self.device, words)?),
            ComputeInput::Texture(..) => None,
        };
        // `words` becomes the profile's readback destination, which the
        // retire path overwrites in full before it can be observed (and
        // drops unread on error), so it need not be initialized here. The
        // GPU-side buffer is filled directly in shared storage: one write
        // pass, no throwaway host vector and no host->device copy of the
        // poison/zero pattern (a pool miss also skips newBufferWithBytes).
        let words = Vec::with_capacity(output_word_count);
        let fill = if flat || matches!(input, ComputeInput::WordsZeroed(_)) {
            0
        } else {
            0xA5A5_A5A5
        };
        let output_buffer = match pool.acquire_filled(&self.device, byte_len, fill) {
            Ok(buffer) => buffer,
            Err(error) => {
                if let Some(input) = input_buffer.take() {
                    pool.release(input);
                }
                return Err(error);
            }
        };
        let alloc_seconds = alloc_start.elapsed().as_secs_f64();
        drop(pool);
        let mut table = self.submissions();
        if let Err(error) = table.check_capacity() {
            drop(table);
            self.recycle_buffers(vec![RetiredBuffers {
                inputs: vec![input_buffer],
                outputs: vec![output_buffer],
            }]);
            return Err(error);
        }
        let id = table.next_id;
        table.next_id = match id.checked_add(1) {
            Some(next) => next,
            None => {
                drop(table);
                self.recycle_buffers(vec![RetiredBuffers {
                    inputs: vec![input_buffer],
                    outputs: vec![output_buffer],
                }]);
                return Err(MetalError::new("submission", "submission ids exhausted"));
            }
        };
        let encode_start = Instant::now();
        let command = match self.queue.commandBufferWithUnretainedReferences() {
            Some(command) => command,
            None => {
                drop(table);
                self.recycle_buffers(vec![RetiredBuffers {
                    inputs: vec![input_buffer],
                    outputs: vec![output_buffer],
                }]);
                return Err(MetalError::new(
                    "commandBuffer",
                    "command buffer creation failed",
                ));
            }
        };
        if let Some(gate) = gate {
            // Deliberately not CPU-held before encoding, unlike the
            // timeline/presentation/fence waits: this gate's handle is
            // vended to the caller only after this submit returns, so
            // no one can open it while this call runs and holding for
            // it here would deadlock. Opening the gate later than
            // Metal's ~5 s GPU event-wait window can therefore still
            // fail this buffer; closing that needs deferred commit
            // (hold the uncommitted buffer until the gate opens), not
            // a CPU hold inside this submission call.
            command.encodeWaitForEvent_value(gate.as_ref(), 1);
        }
        let encoder = match command.computeCommandEncoder() {
            Some(encoder) => encoder,
            None => {
                drop(table);
                self.recycle_buffers(vec![RetiredBuffers {
                    inputs: vec![input_buffer],
                    outputs: vec![output_buffer],
                }]);
                return Err(MetalError::new(
                    "computeCommandEncoder",
                    "compute encoder creation failed",
                ));
            }
        };
        encoder.setComputePipelineState(&pipeline);
        // SAFETY: All resources are live, initialized, and were allocated by
        // this device. The kernel uses one input at index zero and writes the
        // separate output buffer at index one. Both buffer offsets are zero.
        unsafe {
            match input {
                ComputeInput::Texture(texture, _) => {
                    encoder.setTexture_atIndex(Some(texture), 0);
                }
                ComputeInput::SampledTexture {
                    texture, sampler, ..
                } => {
                    encoder.setTexture_atIndex(Some(texture), 0);
                    encoder.setSamplerState_atIndex(Some(sampler), 0);
                }
                ComputeInput::WordsImage { texture, .. } => {
                    encoder.setTexture_atIndex(Some(texture), 0);
                }
                ComputeInput::WordsImageStore { texture, fault, .. } => {
                    encoder.setTexture_atIndex(Some(texture), 0);
                    encoder.setBuffer_offset_atIndex(Some(fault), 0, 2);
                }
                ComputeInput::WordsSampled {
                    texture,
                    sampler,
                    fault,
                    ..
                } => {
                    encoder.setTexture_atIndex(Some(texture), 0);
                    encoder.setSamplerState_atIndex(Some(sampler), 0);
                    encoder.setBuffer_offset_atIndex(Some(fault), 0, 2);
                }
                ComputeInput::Words(..)
                | ComputeInput::WordsZeroed(..)
                | ComputeInput::FlatWords(..) => {}
            }
            if let Some(buffer) = input_buffer.as_deref() {
                encoder.setBuffer_offset_atIndex(Some(buffer), 0, 0);
            }
            encoder.setBuffer_offset_atIndex(Some(&output_buffer), 0, 1);
        }
        encoder.dispatchThreads_threadsPerThreadgroup(size(input.len()), size(width));
        encoder.endEncoding();
        let encode_seconds = encode_start.elapsed().as_secs_f64();
        let (texture, sampler, fault) = match input {
            ComputeInput::FlatWords(_) => (None, None, None),
            ComputeInput::Texture(texture, _) => (Some(texture.retain()), None, None),
            ComputeInput::SampledTexture {
                texture, sampler, ..
            } => (Some(texture.retain()), Some(sampler.retain()), None),
            ComputeInput::WordsImage { texture, .. } => (Some(texture.retain()), None, None),
            ComputeInput::WordsImageStore { texture, fault, .. } => {
                (Some(texture.retain()), None, Some(fault.retain()))
            }
            ComputeInput::WordsSampled {
                texture,
                sampler,
                fault,
                ..
            } => (
                Some(texture.retain()),
                Some(sampler.retain()),
                Some(fault.retain()),
            ),
            ComputeInput::Words(_) | ComputeInput::WordsZeroed(_) => (None, None, None),
        };
        let resources = InFlightResources {
            command,
            _pipelines: vec![pipeline],
            _inputs: vec![input_buffer],
            outputs: vec![output_buffer],
            _texture: texture,
            _sampler: sampler,
            _fault: fault,
            gate: gate.map(Message::retain),
            word_counts: vec![output_word_count],
            output_slots: Vec::new(),
        };
        let commit_start = Instant::now();
        resources.command.commit();
        let commit_seconds = commit_start.elapsed().as_secs_f64();
        let committed_host_seconds = crate::timeline::mach_host_seconds();
        table.entries.insert(
            id,
            SubmissionEntry {
                resources: Some(resources),
                result: Ok(SubmissionResult::Single(RunProfile {
                    library_seconds,
                    pipeline_seconds,
                    gpu_seconds: 0.0,
                    gpu_start_delay_seconds: 0.0,
                    host_seconds: 0.0,
                    alloc_seconds,
                    encode_seconds,
                    commit_seconds,
                    wait_seconds: 0.0,
                    readback_seconds: 0.0,
                    output: words,
                })),
                host_start,
                committed_host_seconds,
                command_count: 1,
                abandoned: false,
                waiting: false,
            },
        );
        Ok(Submission { context: self, id })
    }

    /// Persisted-library directory for this context, derived from the first
    /// attached shard's save path (`<shard parent>/libraries`; see
    /// `library_cache_dir_from_save_path` in `archive.rs`). `None` when no
    /// shard paths are attached or the `XENORA_LIBRARY_CACHE=0` kill switch
    /// is on -- the hashed in-memory cache then carries warm hits alone.
    fn library_cache_dir(&self) -> Option<std::path::PathBuf> {
        if crate::archive::library_disk_cache_disabled() {
            return None;
        }
        let save_paths = self
            .binary_archive_save_paths
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let first = save_paths.first()?;
        crate::archive::library_cache_dir_from_save_path(first)
    }

    fn compile_library(
        &self,
        source: &str,
        options: &MTLCompileOptions,
    ) -> Result<CachedLibrary, MetalError> {
        self.compile_library_with_content(source, options, None)
    }

    /// [`Self::compile_library`] with a caller-supplied
    /// [`msl_content_hasher`](crate::archive::msl_content_hasher) state for
    /// `source`, so a caller that already hashed the source (the
    /// prepared-pipeline path) does not hash it again for the library id.
    fn compile_library_with_content(
        &self,
        source: &str,
        options: &MTLCompileOptions,
        content_hasher: Option<crate::archive::Sha256>,
    ) -> Result<CachedLibrary, MetalError> {
        let library_id = content_hasher
            .filter(|_| crate::archive::library_options_cache_eligible(options))
            .map(|hasher| derive_library_id(hasher, options));
        self.compile_library_with_id(source, options, library_id)
    }

    /// [`Self::compile_library_with_content`] with the library content id
    /// already resolved (`None` for the legacy full-source path), so a caller
    /// that derived the id for its own key does not derive it a second time.
    fn compile_library_with_id(
        &self,
        source: &str,
        options: &MTLCompileOptions,
        library_id: Option<crate::archive::LibraryCacheId>,
    ) -> Result<CachedLibrary, MetalError> {
        // Two memoization shapes, chosen by option eligibility (see
        // `library_options_cache_eligible` in `archive.rs`):
        //
        // Hashed path (the sole in-tree `compile_options` factory): a
        // streaming SHA-256 content id over the borrowed source -- no source
        // clone into any key. Warm hits never touch the serial
        // library-compile gate: the hashed in-memory cache answers first,
        // then a verified persisted metallib under the binary-archive root.
        // Only a true cold miss (no memory hit, no disk hit) compiles, under
        // the serial gate, singleflighted on the content id.
        //
        // Legacy path (exotic options the digest does not capture):
        // `LibraryCacheKey` full-source memoization exactly as before.
        //
        // The cache lock is held only to look up or insert on both paths.
        // Concurrent misses on the same key are singleflighted: one leader
        // compiles (holding no lock) and inserts into the cache before
        // publishing, so followers and the next caller share that one
        // library instead of compiling duplicates. A poisoned legacy cache
        // lock compiles uncached rather than trusting the map, exactly as
        // before; a poisoned registry likewise bypasses singleflight.
        let hashed_id = hashed_library_id(source, options, library_id);
        let device_registry_id = self.device.registryID();
        let make_key = || LibraryCacheKey {
            source: source.into(),
            math_mode: options.mathMode(),
            math_floating_point_functions: options.mathFloatingPointFunctions(),
        };
        let hashed_registry_key = hashed_id.map(|id| (device_registry_id, id));
        let legacy_key = if hashed_registry_key.is_none() {
            Some(make_key())
        } else {
            None
        };
        // Optional async library compilation, gated by
        // `XENORA_METAL_ASYNC_COMPILE=1` (read once per process; the default
        // keeps the synchronous call below unchanged). When enabled, the
        // singleflight leader starts
        // `newLibraryWithSource:options:completionHandler:` and blocks on a
        // condvar exactly as it would block inside the synchronous call, so
        // followers still share one compile and no lock is held meanwhile.
        //
        // The wait is bounded at 120 s, unlike the synchronous call: a
        // handler that has not fired by then is presumed lost (there is no
        // cancellation API), so the leader logs and falls back to the
        // synchronous compile on this thread rather than hanging forever.
        // The handler holds only a `Weak` to the slot, so a late completion
        // after a fallback is a no-op and cannot overwrite the result.
        struct AsyncLibrarySlot {
            result: Mutex<Option<Result<CachedLibrary, String>>>,
            ready: Condvar,
        }

        impl AsyncLibrarySlot {
            fn publish(&self, result: Result<CachedLibrary, String>) {
                {
                    let mut state = self.result.lock().unwrap_or_else(PoisonError::into_inner);
                    if state.is_none() {
                        *state = Some(result);
                    }
                }
                self.ready.notify_all();
            }

            fn wait(&self, timeout: std::time::Duration) -> Option<Result<CachedLibrary, String>> {
                let mut state = self.result.lock().unwrap_or_else(PoisonError::into_inner);
                let deadline = Instant::now() + timeout;
                loop {
                    if state.is_some() {
                        return state.take();
                    }
                    let now = Instant::now();
                    if now >= deadline {
                        return None;
                    }
                    state = self
                        .ready
                        .wait_timeout(state, deadline - now)
                        .unwrap_or_else(PoisonError::into_inner)
                        .0;
                }
            }
        }

        fn async_library_compile_enabled() -> bool {
            static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
            *ENABLED.get_or_init(|| {
                std::env::var_os("XENORA_METAL_ASYNC_COMPILE").is_some_and(|value| value == "1")
            })
        }

        let compile_sync = |uncached_source: &str| {
            self.device
                .newLibraryWithSource_options_error(
                    &NSString::from_str(uncached_source),
                    Some(options),
                )
                .map_err(|error| {
                    MetalError::new(
                        "newLibraryWithSource",
                        error.localizedDescription().to_string(),
                    )
                })
        };
        let compile = |uncached_source: &str| {
            if !async_library_compile_enabled() {
                return compile_sync(uncached_source);
            }
            use block2::RcBlock;
            use objc2_foundation::NSError;

            let slot = Arc::new(AsyncLibrarySlot {
                result: Mutex::new(None),
                ready: Condvar::new(),
            });
            let handler_slot = Arc::downgrade(&slot);
            let handler = RcBlock::new(
                move |library: *mut ProtocolObject<dyn MTLLibrary>, error: *mut NSError| {
                    let Some(slot) = handler_slot.upgrade() else {
                        return;
                    };
                    // SAFETY: Metal invokes the handler once, with a valid
                    // library pointer xor a valid error pointer (handler
                    // parameters are borrowed/autoreleased under ARC
                    // convention). `Retained::retain` adds our own reference
                    // either way; the error text is copied to a Rust `String`
                    // before the pointer's validity window ends.
                    let outcome = if !error.is_null() {
                        Err(unsafe { &*error }.localizedDescription().to_string())
                    } else if library.is_null() {
                        Err("completion handler returned no library and no error".to_string())
                    } else {
                        match unsafe { Retained::retain(library) } {
                            Some(library) => Ok(library),
                            None => Err("completion handler returned a null library".to_string()),
                        }
                    };
                    slot.publish(outcome);
                },
            );
            // SAFETY: `handler` matches `MTLNewLibraryCompletionHandler`
            // exactly and captures only a `Weak<AsyncLibrarySlot>`. Metal
            // copies and retains the block until it invokes it (the same
            // pattern as `addPresentedHandler` in presentation.rs). The
            // source and options are borrowed only for this call; the
            // synchronous path passes the same values.
            unsafe {
                self.device.newLibraryWithSource_options_completionHandler(
                    &NSString::from_str(uncached_source),
                    Some(options),
                    RcBlock::as_ptr(&handler),
                )
            };
            match slot.wait(std::time::Duration::from_secs(120)) {
                Some(Ok(library)) => Ok(library),
                Some(Err(detail)) => Err(MetalError::new("newLibraryWithSource", detail)),
                None => {
                    eprintln!(
                        "xenora-metal: XENORA_METAL_ASYNC_COMPILE async library compilation \
                         did not complete within 120s; falling back to synchronous \
                         newLibraryWithSource"
                    );
                    compile_sync(uncached_source)
                }
            }
        };
        // Legacy warm lookup, only on the legacy path: hashed-path keys live
        // in the hashed caches above and never reach this map.
        if let Some(key) = &legacy_key {
            match self.libraries.lock() {
                Ok(cache) => {
                    if let Some(hit) = cache.get(key) {
                        return Ok(Retained::clone(hit));
                    }
                }
                // Cache lock poisoned: compile uncached, still under the
                // serial library-compile gate (a miss either way).
                Err(_) => return crate::archive::with_serial_library_compile(|| compile(source)),
            }
        }
        let library = if let Some(registry_key) = hashed_registry_key {
            // Only the leader probes disk, then runs the cold
            // compile under the serial gate -- fail-closed, exactly as the
            // legacy leader below -- memoizes by content id, and persists a
            // metallib best-effort before publishing, so followers share the
            // compile and later processes skip it entirely. Persist runs
            // outside the serial gate: it adds already-compiled functions to
            // a fresh archive and writes a file, the same unguarded posture
            // as pipeline harvest; the gate covers the source compile whose
            // parallel form was measured to return damaged libraries.
            let id = registry_key.1;
            resolve_hashed_library(
                registry_key,
                || {
                    if let Some(cache_dir) = self.library_cache_dir()
                        && let crate::archive::CachedLibraryLoad::Hit(library) =
                            crate::archive::load_cached_library(&self.device, &cache_dir, &id)
                    {
                        crate::archive::store_hashed_library(
                            device_registry_id,
                            &id,
                            &library,
                        );
                        return Ok(library);
                    }
                    let library =
                        crate::archive::with_serial_library_compile(|| compile(source))?;
                    crate::archive::store_hashed_library(
                        device_registry_id,
                        &id,
                        &library,
                    );
                    if let Some(cache_dir) = self.library_cache_dir()
                        && let Err(error) = crate::archive::persist_library_metallib(
                            &self.device,
                            &library,
                            &crate::archive::library_metallib_path(&cache_dir, &id),
                            &crate::archive::library_manifest_path(&cache_dir, &id),
                        )
                        && !LIBRARY_PERSIST_FAILURE_LOGGED.swap(true, Ordering::SeqCst)
                    {
                        eprintln!(
                            "xenora-metal: persisted library cache store failed: {error} \
                             (library still served and memoized in memory)"
                        );
                    }
                    Ok(library)
                },
            )?
        } else {
            let key = legacy_key.expect("legacy path always builds its key");
            let (library, _leader) = singleflight(
                &self.library_in_flight,
                key,
                || {
                    // Singleflight leader on a library-cache miss: the actual
                    // Metal library compile runs under the bounded compile
                    // semaphore (see `with_serial_library_compile` in
                    // archive.rs) so distinct misses can overlap up to the
                    // permit count, while cache hits and same-key followers
                    // never take the gate.
                    let library =
                        crate::archive::with_serial_library_compile(|| compile(source))?;
                    match self.libraries.lock() {
                        Ok(mut cache) => {
                            // Count bound plus a byte budget over the live
                            // key sources (recomputed under this lock hold,
                            // so it cannot desync); over budget the library
                            // is returned uncached exactly as at the count
                            // bound.
                            let room = cache.len() < MAX_CACHED_LIBRARIES
                                && cache
                                    .keys()
                                    .map(|held| held.source.len())
                                    .sum::<usize>()
                                    <= MAX_CACHED_LIBRARY_SOURCE_BYTES
                                        .saturating_sub(source.len());
                            Ok(match cache.entry(make_key()) {
                                std::collections::hash_map::Entry::Occupied(entry) => {
                                    Retained::clone(entry.into_mut())
                                }
                                std::collections::hash_map::Entry::Vacant(entry) if room => {
                                    Retained::clone(entry.insert(library))
                                }
                                std::collections::hash_map::Entry::Vacant(_) => library,
                            })
                        }
                        Err(_) => Ok(library),
                    }
                },
                SingleflightPoison::CompileUncached,
            )?;
            library
        };
        Ok(library)
    }

    /// Memoized `find_function` for content-addressed libraries.
    ///
    /// `library_id` must identify `library`'s content (see
    /// `crate::archive::library_cache_id`); the device registry id is part of
    /// the key because `MTLFunction` handles belong to one device. Errors are
    /// never memoized.
    pub(crate) fn cached_function(
        &self,
        library: &ProtocolObject<dyn MTLLibrary>,
        library_id: crate::archive::LibraryCacheId,
        entry: &str,
    ) -> Result<Retained<ProtocolObject<dyn MTLFunction>>, MetalError> {
        self.cached_function_lookup(library, library_id, entry)
            .map(|(function, _)| function)
    }

    /// Memoized [`find_function`] when `library_id` identifies the library's
    /// content; a direct lookup otherwise. Options the content id does not
    /// capture (macros, install name) can change a library's function table,
    /// so a caller without an id bypasses the handle cache rather than risk a
    /// false hit. Only the immutable function handle is cached; validation
    /// of the caller's pipeline descriptor stays on every request.
    pub(crate) fn function_for_library(
        &self,
        library: &ProtocolObject<dyn MTLLibrary>,
        library_id: Option<crate::archive::LibraryCacheId>,
        entry: &str,
    ) -> Result<Retained<ProtocolObject<dyn MTLFunction>>, MetalError> {
        match library_id {
            Some(id) => self.cached_function(library, id, entry),
            None => find_function(library, entry),
        }
    }

    /// [`Self::cached_function`], also reporting whether the cache answered,
    /// so tests can prove reuse without depending on process-global counters.
    fn cached_function_lookup(
        &self,
        library: &ProtocolObject<dyn MTLLibrary>,
        library_id: crate::archive::LibraryCacheId,
        entry: &str,
    ) -> Result<(Retained<ProtocolObject<dyn MTLFunction>>, FunctionLookup), MetalError> {
        let key = (
            self.device.registryID(),
            library_id,
            Box::<str>::from(entry),
        );
        let memoized = function_handles()
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&key);
        if let Some(function) = memoized {
            return Ok((function, FunctionLookup::Hit));
        }
        // The Metal lookup runs without the cache lock. Errors (a missing
        // entry point) are returned untouched and never memoized.
        let function = find_function(library, entry)?;
        let stored = function_handles()
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(key, function);
        Ok((stored, FunctionLookup::Miss))
    }

    pub(crate) fn prepare_compute_pipeline(
        &self,
        source: &str,
        entry: &str,
    ) -> Result<(ComputePipeline, f64, f64), MetalError> {
        let (pipeline, _group_width_limit, library_seconds, pipeline_seconds) =
            self.prepare_compute_pipeline_with_limit(source, entry)?;
        Ok((pipeline, library_seconds, pipeline_seconds))
    }

    /// [`Self::prepare_compute_pipeline`], also returning the pipeline's
    /// threadgroup width limit. The limit is queried once when a pipeline is
    /// built and stored with it, so a dispatch (cache hit or singleflight
    /// follower) never re-queries the device and pipeline.
    pub(crate) fn prepare_compute_pipeline_with_limit(
        &self,
        source: &str,
        entry: &str,
    ) -> Result<(ComputePipeline, usize, f64, f64), MetalError> {
        let shader_validation = crate::archive::current_shader_validation();
        let content_id = compute_pipeline_content_id(source, entry, shader_validation);
        // Device identity is fixed by this context. All misses use the same
        // compile options (safe math, precise functions, default language,
        // no macros) and unspecialized functions. Any configurable options
        // must become part of the key before they are used here.
        //
        // The cache lock is held only for the lookup/touch below and for the
        // insert/evict inside the leader closure. Compilation and pipeline
        // creation run lock-free: concurrent requests for the same key are
        // singleflighted onto one build, and different keys build in
        // parallel (bounded inside Metal by
        // `maximumConcurrentCompilationTaskCount`).
        {
            let mut cache = self
                .compute_pipelines
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            // The content id rejects most entries with one integer compare;
            // only an id match pays for the full MSL-text comparison.
            if let Some(cached) = cache.get(content_id, |cached| {
                cached.source.as_ref() == source
                    && cached.entry.as_ref() == entry
                    && cached.shader_validation == shader_validation
            }) {
                return Ok((
                    cached.pipeline.clone(),
                    cached.group_width_limit,
                    0.0,
                    0.0,
                ));
            }
        }

        let key = ComputePipelineKey {
            source: source.into(),
            entry: entry.into(),
            shader_validation,
        };
        let ((pipeline, group_width_limit, library_seconds, pipeline_seconds), leader) = singleflight(
            &self.compute_pipeline_in_flight,
            key,
            || -> Result<(ComputePipeline, usize, f64, f64), MetalError> {
                let options = compile_options()?;
                let library_start = Instant::now();
                // Hash the source once and derive the library content id from
                // that one state: it keys the function-handle cache below, and
                // the library compile reuses it instead of hashing the same
                // source and options a second time.
                let library_id =
                    derive_library_id(crate::archive::msl_content_hasher(source), &options);
                let library = self.compile_library_with_id(source, &options, Some(library_id))?;
                let library_seconds = library_start.elapsed().as_secs_f64();
                let function = if crate::archive::library_options_cache_eligible(&options) {
                    self.cached_function(&library, library_id, entry)?
                } else {
                    // Options the content id does not capture (macros, install
                    // name) can change the function table, so they bypass the
                    // handle cache instead of risking a false hit.
                    find_function(&library, entry)?
                };
                let pipeline_start = Instant::now();
                let pipeline = {
                    let mut archive_guard = self
                        .binary_archives
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner);
                    if archive_guard.is_empty() {
                        // No archives attached: do not hold the archive lock
                        // across creation.
                        drop(archive_guard);
                        // Binary-archive trace (XENORA_BINARY_ARCHIVE_TRACE=1):
                        // archive=- / attached=0 marks this creation as
                        // touching no archive, so even an overlap with a
                        // serialize interval on another thread is benign.
                        let mut archive_trace = crate::archive::BinaryArchiveTraceGuard::begin(
                            "compute_create",
                            "-",
                            "attached=0",
                        );
                        let created = self
                            .device
                            .newComputePipelineStateWithFunction_error(&function)
                            .map_err(|error| {
                                MetalError::new(
                                    "newComputePipelineStateWithFunction",
                                    error.localizedDescription().to_string(),
                                )
                            });
                        if created.is_err() {
                            archive_trace.set_outcome("err");
                        }
                        let created = created?;
                        archive_trace.set_outcome("ok");
                        drop(archive_trace);
                        created
                    } else {
                        if archive_guard
                            .iter()
                            .any(|archive| archive.shader_validation() != shader_validation)
                        {
                            return Err(MetalError::new(
                                "prepare_compute_pipeline",
                                "attached binary archive validation mode does not match MTL_SHADER_VALIDATION",
                            ));
                        }
                        // Search the same shard we harvest into. A cache
                        // miss must not materialize unrelated archives.
                        let shard = crate::archive::shard_index(
                            crate::archive::fnv1a_64(&[source.as_bytes(), entry.as_bytes()]),
                            archive_guard.len(),
                        );
                        // Binary-archive trace (XENORA_BINARY_ARCHIVE_TRACE=1):
                        // starts just before the archive-searching creation
                        // and is dropped after harvest/autosave, spanning
                        // exactly the archive-guard-held section. Nested
                        // add_compute/serialize_to_url intervals on this
                        // thread are expected; any such interval from
                        // another thread overlapping this one (for the same
                        // archive pointer) would mean the guard was not held.
                        let mut archive_trace = crate::archive::BinaryArchiveTraceGuard::begin(
                            "compute_create",
                            crate::archive::archive_trace_identities(&archive_guard[..]),
                            format!("attached={} harvest_shard={shard}", archive_guard.len()),
                        );
                        let built = crate::archive::PipelineBinaryArchive::compile_compute_pipeline_with_archives(
                            &self.device,
                            &function,
                            &mut archive_guard[shard..=shard],
                        );
                        if built.is_err() {
                            archive_trace.set_outcome("err");
                        }
                        let built = built?;
                        archive_guard[shard].add_compute_function(&function)?;
                        self.maybe_autosave_shard(&mut archive_guard[..], shard);
                        archive_trace.set_outcome("ok");
                        drop(archive_trace);
                        built
                    }
                };
                let pipeline_seconds = pipeline_start.elapsed().as_secs_f64();
                if shader_validation {
                    verify_shader_validation(&pipeline)?;
                }
                // Query the limits once for this immutable pipeline and keep
                // the result with the cache entry, so every later dispatch
                // reuses it.
                let group_width_limit = self.pipeline_group_width_limit(&pipeline);

                // Bound owned key text to 1 MiB. A valid oversized key can run
                // uncached, so this budget does not alter source or entry validation.
                // Eviction is unchanged: at capacity the least-recently-used
                // front entry is dropped before the new back entry is pushed.
                if entry.len() <= MAX_SOURCE_BYTES.saturating_sub(source.len()) {
                    let mut cache = self
                        .compute_pipelines
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner);
                    cache.insert(
                        content_id,
                        CachedPipeline {
                            source: source.into(),
                            entry: entry.into(),
                            shader_validation,
                            group_width_limit,
                            pipeline: pipeline.clone(),
                        },
                    );
                }
                Ok((pipeline, group_width_limit, library_seconds, pipeline_seconds))
            },
            SingleflightPoison::Recover,
        )?;
        // Followers reuse the leader's pipeline exactly like a cache hit
        // under the old serialized lock, including zeroed stage timings.
        Ok(if leader {
            (pipeline, group_width_limit, library_seconds, pipeline_seconds)
        } else {
            (pipeline, group_width_limit, 0.0, 0.0)
        })
    }

    /// Threadgroup width limit for `pipeline`. Callers that already went
    /// through [`Self::prepare_compute_pipeline_with_limit`] use the limit it
    /// returns; this remains for callers that only hold the pipeline.
    fn pipeline_group_width_limit(
        &self,
        pipeline: &ProtocolObject<dyn MTLComputePipelineState>,
    ) -> usize {
        self.device
            .maxThreadsPerThreadgroup()
            .width
            .min(pipeline.maxTotalThreadsPerThreadgroup())
    }

    pub(crate) fn run_resident_words(
        &self,
        source: &str,
        entry: &str,
        input: &ProtocolObject<dyn MTLBuffer>,
        output: &ProtocolObject<dyn MTLBuffer>,
        word_count: usize,
        residency_set: &ProtocolObject<dyn MTLResidencySet>,
    ) -> Result<(), MetalError> {
        if word_count == 0 || word_count > MAX_GRID_WORDS {
            return Err(MetalError::new(
                "grid bounds",
                format!("expected 1 to {MAX_GRID_WORDS} resident compute words"),
            ));
        }
        validate_source(source, &[entry])?;
        let required_bytes = word_count
            .checked_mul(size_of::<u32>())
            .ok_or_else(|| MetalError::new("buffer bounds", "word count byte size overflow"))?;
        if input.length() < required_bytes || output.length() < required_bytes {
            return Err(MetalError::new(
                "buffer bounds",
                "resident input or output buffer is smaller than the dispatched word count",
            ));
        }
        let (pipeline, width_limit, _, _) =
            self.prepare_compute_pipeline_with_limit(source, entry)?;
        let group_width = word_count
            .min(MAX_THREADS_PER_GROUP)
            .min(width_limit)
            .max(1);
        Self::validate_dispatch_counts(
            checked_threadgroups(word_count, group_width)?,
            0,
            0,
            0,
        )?;

        autoreleasepool(|_| {
            // Unretained references: the borrowed input/output buffers and
            // residency set stay alive for this call and complete_command
            // waits before returning, so no references need retaining.
            let command = self
                .queue
                .commandBufferWithUnretainedReferences()
                .ok_or_else(|| MetalError::new("commandBuffer", "failed to create buffer"))?;
            // Selector availability is a property of the Metal runtime, not
            // of this command buffer; resolve it once per process instead
            // of an respondsToSelector: round trip per dispatch.
            static SUPPORTS_RESIDENCY_SET: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
            let supports_residency_set = *SUPPORTS_RESIDENCY_SET
                .get_or_init(|| command.respondsToSelector(sel!(useResidencySet:)));
            if !supports_residency_set {
                return Err(MetalError::new(
                    MetalError::RESIDENCY_UNAVAILABLE,
                    "MTLCommandBuffer lacks useResidencySet:",
                ));
            }
            command.useResidencySet(residency_set);

            let encoder = command.computeCommandEncoder().ok_or_else(|| {
                MetalError::new("computeCommandEncoder", "failed to create compute encoder")
            })?;
            encoder.setComputePipelineState(&pipeline);
            // SAFETY: Input and output buffers stay retained on this thread until
            // complete_command waits for GPU completion; indices 0 and 1 match the
            // trusted MSL fixture ABI and neither slice aliases.
            unsafe {
                encoder.setBuffer_offset_atIndex(Some(input), 0, 0);
                encoder.setBuffer_offset_atIndex(Some(output), 0, 1);
            }
            encoder.dispatchThreads_threadsPerThreadgroup(size(word_count), size(group_width));
            encoder.endEncoding();
            complete_command(&command)
        })
    }
}

#[cfg(test)]
mod singleflight_tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    type TestMap = Mutex<HashMap<String, Arc<SingleflightSlot<String>>>>;

    /// Spin (bounded) until some thread is recorded as waiting on `key`'s
    /// slot, so leader closures can release deterministically once a real
    /// follower has joined -- no sleeps, no timing races.
    fn wait_for_waiter(map: &TestMap, key: &str) {
        for _ in 0..10_000_000 {
            let slot = {
                let guard = map.lock().unwrap_or_else(PoisonError::into_inner);
                guard.get(key).map(Arc::clone)
            };
            if slot.is_some_and(|slot| slot.waiter_count() > 0) {
                return;
            }
            std::thread::yield_now();
        }
        panic!("no follower waiter appeared for key {key}");
    }

    fn wait_for_calls(calls: &AtomicUsize, expected: usize) {
        for _ in 0..10_000_000 {
            if calls.load(Ordering::SeqCst) >= expected {
                return;
            }
            std::thread::yield_now();
        }
        panic!("compile closure did not start");
    }

    #[test]
    fn leader_compiles_once_and_followers_share_the_value() {
        let map = Arc::new(Mutex::new(HashMap::new()));
        let calls = Arc::new(AtomicUsize::new(0));
        let follower_calls = Arc::new(AtomicUsize::new(0));

        let leader_map = Arc::clone(&map);
        let leader_calls = Arc::clone(&calls);
        let leader = std::thread::spawn(move || {
            singleflight(
                &leader_map,
                "key".to_string(),
                || {
                    leader_calls.fetch_add(1, Ordering::SeqCst);
                    wait_for_waiter(&leader_map, "key");
                    Ok("compiled".to_string())
                },
                SingleflightPoison::Recover,
            )
        });
        wait_for_calls(&calls, 1);

        let follower_map = Arc::clone(&map);
        let follower_counter = Arc::clone(&follower_calls);
        let follower = std::thread::spawn(move || {
            singleflight(
                &follower_map,
                "key".to_string(),
                || {
                    follower_counter.fetch_add(1, Ordering::SeqCst);
                    Ok("follower-compiled".to_string())
                },
                SingleflightPoison::Recover,
            )
        });

        let (leader_value, leader_flag) = leader
            .join()
            .expect("leader thread panicked")
            .expect("leader singleflight failed");
        let (follower_value, follower_flag) = follower
            .join()
            .expect("follower thread panicked")
            .expect("follower singleflight failed");
        assert_eq!(leader_value, "compiled");
        assert_eq!(follower_value, "compiled");
        assert!(leader_flag);
        assert!(!follower_flag);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(follower_calls.load(Ordering::SeqCst), 0);
        assert!(
            map.lock()
                .unwrap_or_else(PoisonError::into_inner)
                .is_empty()
        );
    }

    #[test]
    fn leader_error_is_shared_with_followers() {
        let map = Arc::new(Mutex::new(HashMap::new()));
        let calls = Arc::new(AtomicUsize::new(0));

        let leader_map = Arc::clone(&map);
        let leader_calls = Arc::clone(&calls);
        let leader = std::thread::spawn(move || {
            singleflight(
                &leader_map,
                "key".to_string(),
                || {
                    leader_calls.fetch_add(1, Ordering::SeqCst);
                    wait_for_waiter(&leader_map, "key");
                    Err(MetalError::new("syntheticCompile", "synthetic failure"))
                },
                SingleflightPoison::Recover,
            )
        });
        wait_for_calls(&calls, 1);

        let follower_map = Arc::clone(&map);
        let follower = std::thread::spawn(move || {
            singleflight(
                &follower_map,
                "key".to_string(),
                || Ok("follower-compiled".to_string()),
                SingleflightPoison::Recover,
            )
        });

        let leader_error = leader
            .join()
            .expect("leader thread panicked")
            .expect_err("leader must fail");
        let follower_error = follower
            .join()
            .expect("follower thread panicked")
            .expect_err("follower must share the leader error");
        assert_eq!(leader_error.operation, "syntheticCompile");
        assert_eq!(leader_error.detail, "synthetic failure");
        assert_eq!(follower_error.operation, leader_error.operation);
        assert_eq!(follower_error.detail, leader_error.detail);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(
            map.lock()
                .unwrap_or_else(PoisonError::into_inner)
                .is_empty()
        );
    }

    #[test]
    fn entry_removed_after_completion_and_keys_are_independent() {
        let map: TestMap = Mutex::new(HashMap::new());
        let calls = Arc::new(AtomicUsize::new(0));
        let compile = |calls: &AtomicUsize| -> Result<String, MetalError> {
            calls.fetch_add(1, Ordering::SeqCst);
            Ok("value".to_string())
        };
        // Same key sequentially: singleflight is not a cache, so the second
        // call compiles again after the first entry was removed.
        let (first, _) = singleflight(
            &map,
            "a".to_string(),
            || compile(&calls),
            SingleflightPoison::Recover,
        )
        .expect("first call failed");
        let (second, _) = singleflight(
            &map,
            "a".to_string(),
            || compile(&calls),
            SingleflightPoison::Recover,
        )
        .expect("second call failed");
        let (other, _) = singleflight(
            &map,
            "b".to_string(),
            || compile(&calls),
            SingleflightPoison::Recover,
        )
        .expect("other-key call failed");
        assert_eq!(first, "value");
        assert_eq!(second, "value");
        assert_eq!(other, "value");
        assert_eq!(calls.load(Ordering::SeqCst), 3);
        assert!(
            map.lock()
                .unwrap_or_else(PoisonError::into_inner)
                .is_empty()
        );
    }

    #[test]
    fn leader_panic_wakes_followers_and_removes_the_entry() {
        let map = Arc::new(Mutex::new(HashMap::new()));
        let calls = Arc::new(AtomicUsize::new(0));

        let leader_map = Arc::clone(&map);
        let leader_calls = Arc::clone(&calls);
        let leader = std::thread::spawn(move || {
            singleflight(
                &leader_map,
                "key".to_string(),
                || -> Result<String, MetalError> {
                    leader_calls.fetch_add(1, Ordering::SeqCst);
                    wait_for_waiter(&leader_map, "key");
                    panic!("synthetic leader panic");
                },
                SingleflightPoison::Recover,
            )
        });
        wait_for_calls(&calls, 1);

        let follower_map = Arc::clone(&map);
        let follower = std::thread::spawn(move || {
            singleflight(
                &follower_map,
                "key".to_string(),
                || Ok("follower-compiled".to_string()),
                SingleflightPoison::Recover,
            )
        });

        assert!(leader.join().is_err(), "leader panic must propagate");
        let follower_error = follower
            .join()
            .expect("follower thread panicked")
            .expect_err("follower must get the leader-panic error, not hang");
        assert_eq!(follower_error.operation, "singleflight");
        assert!(
            follower_error.detail.contains("panicked"),
            "{follower_error}"
        );
        assert!(
            map.lock()
                .unwrap_or_else(PoisonError::into_inner)
                .is_empty()
        );
    }

    #[test]
    fn poisoned_registry_recovers_or_bypasses_per_policy() {
        // Poison in place: panic while holding the registry lock (caught so
        // the test thread survives).
        let recover_map: TestMap = Mutex::new(HashMap::new());
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = recover_map.lock().expect("lock before poisoning");
            panic!("synthetic poisoning panic");
        }));
        assert!(recover_map.is_poisoned());
        let (value, leader) = singleflight(
            &recover_map,
            "key".to_string(),
            || Ok("recovered".to_string()),
            SingleflightPoison::Recover,
        )
        .expect("recovered singleflight failed");
        assert_eq!(value, "recovered");
        assert!(leader);

        let bypass_map: TestMap = Mutex::new(HashMap::new());
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = bypass_map.lock().expect("lock before poisoning");
            panic!("synthetic poisoning panic");
        }));
        assert!(bypass_map.is_poisoned());
        let (value, leader) = singleflight(
            &bypass_map,
            "key".to_string(),
            || Ok("bypassed".to_string()),
            SingleflightPoison::CompileUncached,
        )
        .expect("bypass singleflight failed");
        assert_eq!(value, "bypassed");
        assert!(leader);
        // Bypass never registers, so the map stays empty once recovered.
        assert!(
            bypass_map
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .is_empty()
        );
    }

    /// Cold compile persists a metallib under the attached shards' parent
    /// directory, the next call on the same context is a hashed-memory hit
    /// (same object, no source-key clone, no serial gate), and a fresh
    /// context still produces correct results through the same source. The
    /// disk-load path itself is proven in the `archive` module tests, which
    /// call the persist/load pair directly (an in-process second context
    /// would legitimately be served by the process-wide hashed memory cache
    /// before ever reaching disk).
    #[cfg(all(target_arch = "aarch64", target_os = "macos"))]
    #[test]
    fn hashed_library_cold_persists_and_memory_hit_skips_compile() {
        let Ok(ctx) = NativeCompute::new() else {
            return;
        };
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock after epoch")
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "xenora-libcache-{}-{unique}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let shard_path = dir.join("shard-00.metallib");
        ctx.attach_binary_archives_from_paths(std::slice::from_ref(&shard_path))
            .expect("attach archive from path");
        let source = format!(
            "#include <metal_stdlib>\nusing namespace metal;\n// libcache {unique}\n\
             kernel void libcache_k(device const uint *input [[buffer(0)]], \
             device uint *output [[buffer(1)]], \
             uint index [[thread_position_in_grid]]) \
             {{ output[index] = input[index] ^ 0x5a5a5a5au; }}"
        );
        let options = compile_options().expect("compile options");
        assert!(
            crate::archive::library_options_cache_eligible(&options),
            "sole-factory options must be hashed-path eligible"
        );
        let stats_before = crate::archive::library_cache_stats();
        let cold_start = Instant::now();
        let library = ctx.compile_library(&source, &options).expect("cold compile");
        let cold_seconds = cold_start.elapsed().as_secs_f64();
        let stats_after_cold = crate::archive::library_cache_stats();
        // The counter is process-global and sibling tests persist
        // concurrently, so the invariant is "at least one new store",
        // not an exact delta.
        assert!(
            stats_after_cold.disk_stores >= stats_before.disk_stores + 1,
            "cold compile persisted a metallib (before={}, after={})",
            stats_before.disk_stores,
            stats_after_cold.disk_stores
        );
        let cache_dir = dir.join(crate::archive::LIBRARY_CACHE_DIR_NAME);
        let persisted: Vec<_> = std::fs::read_dir(&cache_dir)
            .expect("library cache dir exists")
            .filter_map(|entry| entry.ok().map(|e| e.file_name().to_string_lossy().into_owned()))
            .collect();
        assert!(
            persisted.iter().any(|name| name.ends_with(".metallib")),
            "persisted metallib present: {persisted:?}"
        );
        assert!(
            persisted.iter().any(|name| name.ends_with(".funcs")),
            "persisted manifest present: {persisted:?}"
        );

        let warm_start = Instant::now();
        let warm = ctx.compile_library(&source, &options).expect("warm compile");
        let warm_seconds = warm_start.elapsed().as_secs_f64();
        assert!(
            std::ptr::eq(
                Retained::as_ptr(&library),
                Retained::as_ptr(&warm)
            ),
            "hashed-memory hit returns the memoized library object"
        );
        let stats_after_warm = crate::archive::library_cache_stats();
        // Process-global counters shared with parallel sibling tests:
        // assert lower bounds (the ptr-eq above is the exact proof).
        assert!(
            stats_after_warm.memory_hits >= stats_after_cold.memory_hits + 1,
            "warm call counted as a hashed-memory hit"
        );
        assert!(
            stats_after_warm.disk_stores >= stats_after_cold.disk_stores,
            "warm call did not recompile or re-persist"
        );
        eprintln!(
            "libcache timings: cold={cold_seconds:.6}s hashed-memory-warm={warm_seconds:.6}s \
             (hash of {} source bytes included; no source clone, no serial gate)"
            , source.len()
        );

        // Fresh context, same attached root: correct results end to end.
        let cold_ctx = NativeCompute::new().expect("second Metal context should open");
        cold_ctx
            .attach_binary_archives_from_paths(std::slice::from_ref(&shard_path))
            .expect("attach archive from path");
        let inputs = [1u32, 2, 3, 4];
        let expected: Vec<u32> = inputs.iter().map(|v| v ^ 0x5a5a_5a5a).collect();
        assert_eq!(
            cold_ctx
                .run_words(&source, "libcache_k", &inputs)
                .expect("run from fresh context"),
            expected
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Options the digest does not capture (here: an install name) stay on
    /// the legacy full-source key path and still compile and memoize.
    #[cfg(all(target_arch = "aarch64", target_os = "macos"))]
    #[test]
    fn ineligible_options_keep_legacy_library_path() {
        let Ok(ctx) = NativeCompute::new() else {
            return;
        };
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock after epoch")
            .as_nanos();
        let source = format!(
            "#include <metal_stdlib>\nusing namespace metal;\n// libcache legacy {unique}\n\
             kernel void libcache_legacy_k(device const uint *input [[buffer(0)]], \
             device uint *output [[buffer(1)]], \
             uint index [[thread_position_in_grid]]) \
             {{ output[index] = input[index] ^ 0x5a5a5a5au; }}"
        );
        let options = compile_options().expect("compile options");
        options.setInstallName(Some(&NSString::from_str("@loader_path/libcache.dylib")));
        assert!(
            !crate::archive::library_options_cache_eligible(&options),
            "install-name options must be ineligible for the hashed path"
        );
        let first = ctx.compile_library(&source, &options).expect("legacy compile");
        let second = ctx.compile_library(&source, &options).expect("legacy warm compile");
        assert!(
            std::ptr::eq(Retained::as_ptr(&first), Retained::as_ptr(&second)),
            "legacy cache memoizes the ineligible-options library"
        );
    }

    /// A repeated request for one (library content, entry point) is served
    /// from the handle cache, while a different entry point is looked up on
    /// its own and a missing one is validated (and rejected) on every call:
    /// only immutable, input-independent metadata is cached.
    #[cfg(all(target_arch = "aarch64", target_os = "macos"))]
    #[test]
    fn compute_function_cache_hits_but_never_caches_validation() {
        let Ok(ctx) = NativeCompute::new() else {
            return;
        };
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock after epoch")
            .as_nanos();
        let source = format!(
            "#include <metal_stdlib>\nusing namespace metal;\n// fncache {unique}\n\
             kernel void fncache_k(device const uint *input [[buffer(0)]], \
             device uint *output [[buffer(1)]], \
             uint index [[thread_position_in_grid]]) \
             {{ output[index] = input[index] + 1u; }}\n\
             kernel void fncache_other(device const uint *input [[buffer(0)]], \
             device uint *output [[buffer(1)]], \
             uint index [[thread_position_in_grid]]) \
             {{ output[index] = input[index] ^ 2u; }}"
        );
        let options = compile_options().expect("compile options");
        assert!(
            crate::archive::library_options_cache_eligible(&options),
            "sole-factory options must be content-id eligible"
        );
        let library = ctx
            .compile_library(&source, &options)
            .expect("compile library");
        let id = crate::archive::library_cache_id(&source, &options);

        let before = function_cache_stats();
        let (first, outcome) = ctx
            .cached_function_lookup(&library, id, "fncache_k")
            .expect("first lookup");
        assert_eq!(outcome, FunctionLookup::Miss, "first request is a miss");
        let after_first = function_cache_stats();
        assert!(
            after_first.misses >= before.misses + 1,
            "first request counted as a cache miss"
        );
        let (second, outcome) = ctx
            .cached_function_lookup(&library, id, "fncache_k")
            .expect("second lookup");
        assert_eq!(outcome, FunctionLookup::Hit, "second request is a hit");
        let after_second = function_cache_stats();
        assert!(
            after_second.hits >= after_first.hits + 1,
            "second request counted as a cache hit"
        );
        assert!(
            std::ptr::eq(Retained::as_ptr(&first), Retained::as_ptr(&second)),
            "the same entry point returns the memoized handle"
        );

        // A different entry point is a different key, not the first handle.
        let (other, outcome) = ctx
            .cached_function_lookup(&library, id, "fncache_other")
            .expect("other entry");
        assert_eq!(outcome, FunctionLookup::Miss, "other entry is a miss");
        assert!(
            !std::ptr::eq(Retained::as_ptr(&first), Retained::as_ptr(&other)),
            "distinct entry points get distinct handles"
        );

        // A missing entry point fails on every call and leaves no entry
        // behind: the error is a validation outcome, not cached metadata.
        for attempt in 0..2 {
            let Err(error) = ctx.cached_function_lookup(&library, id, "fncache_missing") else {
                panic!("attempt {attempt}: missing entry must fail");
            };
            assert!(
                error.detail.contains("fncache_missing"),
                "attempt {attempt}: {error:?}"
            );
        }
        let cache = function_handles()
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        assert!(
            !cache.entries.contains_key(&(
                ctx.device.registryID(),
                id,
                Box::<str>::from("fncache_missing")
            )),
            "a failed lookup leaves no cache entry"
        );
        drop(cache);

        // The real prepare path still validates per descriptor: the same
        // entry reuses one pipeline, a different entry gets its own, and a
        // missing entry is rejected.
        let (pipeline_a, _, _) = ctx
            .prepare_compute_pipeline(&source, "fncache_k")
            .expect("prepare k");
        let (again_a, _, _) = ctx
            .prepare_compute_pipeline(&source, "fncache_k")
            .expect("prepare k again");
        let (pipeline_b, _, _) = ctx
            .prepare_compute_pipeline(&source, "fncache_other")
            .expect("prepare other");
        assert!(
            std::ptr::eq(Retained::as_ptr(&pipeline_a), Retained::as_ptr(&again_a)),
            "the same descriptor reuses the cached pipeline"
        );
        assert!(
            !std::ptr::eq(Retained::as_ptr(&pipeline_a), Retained::as_ptr(&pipeline_b)),
            "a different descriptor builds a distinct pipeline"
        );
        assert!(
            ctx.prepare_compute_pipeline(&source, "fncache_missing")
                .is_err(),
            "a missing entry is still rejected end to end"
        );
    }
}

#[cfg(test)]
mod function_cache_tests {
    use super::*;

    /// The render-path helper reuses one immutable handle per (device,
    /// library content, entry point): the second request is counted as a
    /// hit. A missing entry point fails on every call and is never stored,
    /// and a caller without a content id bypasses the cache entirely.
    #[cfg(all(target_arch = "aarch64", target_os = "macos"))]
    #[test]
    fn repeated_lookups_hit_and_missing_entries_are_not_cached() {
        let Ok(ctx) = NativeCompute::new() else {
            return;
        };
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock after epoch")
            .as_nanos();
        let source = format!(
            "#include <metal_stdlib>\nusing namespace metal;\n// route {unique}\n\
             kernel void route_k(device const uint *input [[buffer(0)]], \
             device uint *output [[buffer(1)]], \
             uint index [[thread_position_in_grid]]) \
             {{ output[index] = input[index] + 1u; }}\n\
             kernel void route_other(device const uint *input [[buffer(0)]], \
             device uint *output [[buffer(1)]], \
             uint index [[thread_position_in_grid]]) \
             {{ output[index] = input[index] ^ 2u; }}"
        );
        let options = compile_options().expect("compile options");
        let library = ctx
            .compile_library(&source, &options)
            .expect("compile library");
        let id = crate::archive::library_cache_id(&source, &options);

        let before = function_cache_stats();
        let first = ctx
            .function_for_library(&library, Some(id), "route_k")
            .expect("first lookup");
        let after_first = function_cache_stats();
        assert!(
            after_first.misses >= before.misses + 1,
            "first lookup is a counted miss"
        );
        let second = ctx
            .function_for_library(&library, Some(id), "route_k")
            .expect("second lookup");
        let after_second = function_cache_stats();
        assert!(
            after_second.hits >= after_first.hits + 1,
            "second lookup is a counted hit"
        );
        assert!(
            std::ptr::eq(Retained::as_ptr(&first), Retained::as_ptr(&second)),
            "the same entry point returns the memoized handle"
        );

        // A missing entry fails on every attempt and leaves no entry behind.
        for attempt in 0..2 {
            assert!(
                ctx.function_for_library(&library, Some(id), "route_missing")
                    .is_err(),
                "attempt {attempt}: missing entry must fail"
            );
        }
        assert!(
            !function_handles()
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .entries
                .contains_key(&(
                    ctx.device.registryID(),
                    id,
                    Box::<str>::from("route_missing")
                )),
            "a failed lookup leaves no cache entry"
        );

        // Without a content id the lookup is direct and never memoized.
        ctx.function_for_library(&library, None, "route_other")
            .expect("direct lookup");
        assert!(
            !function_handles()
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .entries
                .contains_key(&(
                    ctx.device.registryID(),
                    id,
                    Box::<str>::from("route_other")
                )),
            "an id-less lookup bypasses the cache"
        );
    }
}

#[cfg(test)]
mod library_id_tests {
    use super::*;

    #[test]
    fn hashed_library_failure_leaves_the_key_retryable() {
        let options = compile_options().expect("compile options");
        let id = crate::archive::library_cache_id("retryable library probe", &options);
        for reason in ["first failure", "retry failure"] {
            let result = resolve_hashed_library((u64::MAX, id), || {
                Err(MetalError::new("library probe", reason))
            });
            assert!(matches!(result, Err(error) if error.detail == reason));
        }
    }

    fn derivations() -> usize {
        LIBRARY_ID_DERIVATIONS.load(Ordering::Relaxed)
    }

    /// The prepared path hashes the source once and derives the library
    /// content id from that state; the compile path reuses the id instead of
    /// finalizing the same hash again. A caller without an id still derives
    /// it exactly once. The derivation count is the measurement: before this
    /// change the prepared path derived the id twice per request (once for
    /// the function-handle key, once inside the library compile).
    #[test]
    fn precomputed_library_id_is_reused_instead_of_rehashed() {
        let options = compile_options().expect("compile options");
        assert!(
            crate::archive::library_options_cache_eligible(&options),
            "sole-factory options must be hashed-path eligible"
        );
        let source = "#include <metal_stdlib>\nusing namespace metal;\n\
                      kernel void id_once_k(device uint *out [[buffer(0)]]) { out[0] = 1u; }";
        // Independent expectation: the one-shot archive id.
        let expected = crate::archive::library_cache_id(source, &options);

        // The former prepared path derived the id twice from the same state;
        // both derivations produce the identical id, so the second was waste.
        let hasher = crate::archive::msl_content_hasher(source);
        let first = crate::archive::library_cache_id_from_hasher(hasher.clone(), &options);
        let second = crate::archive::library_cache_id_from_hasher(hasher, &options);
        assert_eq!(first, second, "the duplicate derivation was redundant");
        assert_eq!(first, expected);

        let before = derivations();
        // What the prepared path does now: hash once, derive once...
        let prepared = derive_library_id(crate::archive::msl_content_hasher(source), &options);
        // ...and what the compile path does with the id.
        let reused = hashed_library_id(source, &options, Some(prepared));
        assert_eq!(prepared, expected);
        assert_eq!(reused, Some(expected));
        assert_eq!(
            derivations() - before,
            1,
            "a precomputed id must be reused, not re-derived"
        );

        // No precomputed id (plain `compile_library`): one derivation, same id.
        assert_eq!(hashed_library_id(source, &options, None), Some(expected));
        assert_eq!(
            derivations() - before,
            2,
            "a cold id is derived exactly once per request"
        );
    }
}

#[cfg(test)]
mod content_id_lru_tests {
    use super::*;

    #[derive(Debug)]
    struct Entry {
        text: String,
        value: usize,
    }

    fn entry(text: impl Into<String>, value: usize) -> Entry {
        Entry {
            text: text.into(),
            value,
        }
    }

    /// A frame can request more distinct compute pipelines than the old bound
    /// of 16. With the frame-sized bound all of them stay resident, so a
    /// repeat request is a hit instead of an eviction and rebuild.
    #[test]
    fn frame_sized_capacity_keeps_pipelines_past_the_old_bound_resident() {
        assert!(
            MAX_CACHED_PIPELINES > 16,
            "the bound must exceed the old 16-entry LRU"
        );
        let mut cache = ContentIdLru::new(MAX_CACHED_PIPELINES);
        let entries: Vec<(u64, Entry)> = (0..17)
            .map(|i| (i as u64, entry(format!("kernel {i}"), i)))
            .collect();
        for (id, value) in &entries {
            cache.insert(*id, entry(value.text.clone(), value.value));
        }
        assert_eq!(cache.len(), 17, "nothing is evicted below the new bound");
        // Repeat the very first pipeline: a 16-entry LRU evicted it after
        // inserting the seventeenth.
        let first = cache
            .get(0, |cached| cached.text == "kernel 0")
            .expect("the first pipeline is still resident");
        assert_eq!(first.value, 0);
        // Every request is a hit.
        for (id, value) in &entries {
            let hit = cache
                .get(*id, |cached| cached.text == value.text)
                .expect("resident");
            assert_eq!(hit.value, value.value);
        }
    }

    /// The content id only filters: a colliding id still runs the full match,
    /// and a true hit refreshes recency so the next insert evicts the actual
    /// least recently used entry.
    #[test]
    fn content_id_never_replaces_the_full_match_and_hits_refresh_recency() {
        let mut cache = ContentIdLru::new(2);
        cache.insert(7, entry("alpha", 1));
        cache.insert(8, entry("beta", 2));
        assert!(
            cache.get(7, |cached| cached.text == "beta").is_none(),
            "same id but different text must not hit"
        );
        assert!(
            cache.get(9, |cached| cached.text == "alpha").is_none(),
            "same text but different id must not hit"
        );
        // Touch alpha so beta becomes the least recently used entry.
        assert_eq!(
            cache
                .get(7, |cached| cached.text == "alpha")
                .map(|cached| cached.value),
            Some(1)
        );
        cache.insert(9, entry("gamma", 3));
        assert_eq!(cache.len(), 2);
        assert!(
            cache.get(8, |cached| cached.text == "beta").is_none(),
            "beta was the least recently used entry and was evicted"
        );
        assert!(
            cache.get(7, |cached| cached.text == "alpha").is_some(),
            "touched alpha survived"
        );
        assert!(cache.get(9, |cached| cached.text == "gamma").is_some());
    }
}
