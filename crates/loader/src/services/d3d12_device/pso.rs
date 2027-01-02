/// Slot 86: the console `CreatePipelineState` variant that takes a
/// `{SIZE_T Size; const void *pPipelineStateSubobjectStream;}` descriptor.
///
/// Pipeline creation is record-and-defer, following larp's
/// `pipeline.rs`/`object.rs`: a structurally readable stream with a known
/// pipeline IID always yields a handle. When the bounded frontend can
/// translate the VS/PS pair into an executable Metal pipeline it does so
/// synchronously and returns that pipeline; every other accepted shape
/// (mesh/amplification or single-stage streams, containers the frontend
/// does not admit, fixed-function state the backend cannot execute, a
/// missing backend) returns a deferred handle instead of rejecting. A
/// deferred handle is a `DxilPipeline` object with a null graphics
/// handle — the existing uncompiled-pipeline machinery: it answers
/// QueryInterface for every pipeline IID and releases cleanly, but it has
/// no executable program, so binding it on a list (`ListDxilPipeline`)
/// fails loudly rather than drawing with a phantom pipeline. Creation
/// precedence mirrors larp's `hand_out`: null descriptor first
/// (`E_INVALIDARG`, output untouched), then the IID check, then the
/// null-output probe (`S_FALSE`). One deliberate deviation is kept: the
/// unknown-IID path writes a null handle before returning
/// `E_NOINTERFACE`, as Xenora's entry-zeroing contract and larp's own
/// `answer` both do; every `E_INVALIDARG` path leaves the output untouched.

/// `S_FALSE`: a null-output probe with a known IID and a valid descriptor
/// (larp `object.rs` `hand_out`).
const PIPELINE_S_FALSE: u64 = 1;
/// `E_POINTER`: a null output on an interface the caller did not ask about,
/// or an unwritable output (larp `object.rs` `answer`).
const PIPELINE_E_POINTER: u64 = 0x8000_4003;

/// Allocate a deferred (recorded but uncompiled) pipeline object and hand
/// it out at `out`: a `DxilPipeline` COM object wrapping a null graphics
/// handle, parented to the creating device. This is the existing
/// uncompiled-pipeline machinery the provisioned-DXIL path already uses:
/// `Release` is a no-op for it, QueryInterface answers all four pipeline
/// IIDs, and `ListDxilPipeline` recognises the kind but fails loudly (no
/// provisioned DXIL id, no compiled program) instead of binding a phantom
/// pipeline, so draws against a deferred handle drop/fail at bind exactly
/// as draws against a pipeline that was never compiled do today. Every
/// allocation also registers the handle as permanently refused in the
/// retry-on-bind registry (`SLOT86_RETRY_ON_BIND` below), overwriting any
/// stale entry from a released object whose guest address was reused; the
/// native-failure site upgrades its entry to a retryable snapshot after a
/// successful allocation. Returns `S_OK`, `E_INVALIDARG` (device not
/// live), or `E_OUTOFMEMORY` (device reference count exhausted / object
/// capacity; the output is left untouched on those two, matching larp's
/// failure paths).
fn allocate_deferred_pipeline(
    objects: &Mutex<Objects>,
    vt: &[u64],
    device: u64,
    out: u64,
    m: &mut GuestMemory,
    reason: &'static str,
) -> Result<u64, ExitReason> {
    let allocated = {
        let mut o = objects.lock().map_err(|_| FAULT)?;
        let Some(entry) = o.0.get(&device).filter(|x| x.kind == Kind::Device) else {
            return Ok(INVALID);
        };
        if entry.references == u32::MAX {
            return Ok(OUT_OF_MEMORY);
        }
        allocate(
            m,
            &mut o,
            Kind::DxilPipeline,
            GraphicsHandle::NULL,
            Some(device),
            vt,
        )
    };
    match allocated {
        Ok(Some(ptr)) => {
            m.write_u64(out, ptr).map_err(ExitReason::MemoryFault)?;
            slot86_register_deferred_refused(objects, ptr, reason);
            if std::env::var_os("XENORA_SLOT86_TRACE").is_some() {
                eprintln!(
                    "[SLOT86-DEFERRED] handle={ptr:#x} reason={reason}; draws fail loudly at bind"
                );
            }
            // The deferred path used to reach no milestone call site, so a
            // boot run consisting only of deferrals printed no live counters
            // at all. The milestone itself is throttled; this just gives it
            // a call site on the path that actually runs.
            slot86_live_milestone();
            Ok(0)
        }
        Ok(None) => Ok(OUT_OF_MEMORY),
        Err(error) => Err(error),
    }
}

// PHOENIX_COMPUTE_BATCH_V8: slot 62 is the six-argument extended compute
// creator, not the four-argument graphics stream method. The descriptor
// prefix is snapshotted and a deferred handle recorded (below); no native
// compute program is compiled at creation.
// SLOT86_NUMERIC_CACHE: memoize the numeric-container extraction in the
// slot-86 ingestion loop. The guest enumerates tens of thousands of PSO
// attempts (35,100 prepared in the PE boot) over only a few hundred
// distinct shader containers, and every attempt re-ran container parsing,
// XDAT census and code unpacking for both stages before any state gate
// was reached. The extraction is a pure function of (stage, container
// bytes) -- it reads no guest memory, no live backend and no env opt-in
// -- so a SHA-256 content key is sound, following the V44 plan-cache
// precedent in `phoenix_v44_parts/plan_cache.rs`. The cache holds
// `Arc<[PhoenixV3Program]>`, so a hit is one refcount bump instead of a
// deep clone of every program. Admission borrows the selected prefix
// without truncating the cached program. Only
// the extraction result is cached:
// container admission (V36/V33B acceptance), `phoenix_v70_capture_slot86`
// and native compilation still run per attempt, and failures of native
// creation are never memoized (a backend installed later must be able to
// turn an earlier unsupported attempt into a success). Bounded by
// charged bytes (below), with the entry cap kept as a secondary guard
// against many tiny entries: on insertion the least recently used
// entries (`Lru::pop_lru`) are evicted until the new entry fits,
// replacing the former stop-inserting at the cap. An evicted entry is simply recomputed on its next attempt.
const SLOT86_NUMERIC_CACHE_MAX: usize = 4096;
const SLOT86_NUMERIC_CACHE_BYTE_BUDGET: usize = crate::graphics::GRAPHICS_CACHE_LIMIT;

struct Slot86NumericCache {
    map: crate::graphics::Lru<
        Vec<u8>,
        (
            usize,
            Result<Arc<[crate::cci::PhoenixV3Program]>, &'static str>,
        ),
    >,
    /// Summed charged bytes of all entries (key + value, see
    /// `slot86_numeric_cache_entry_bytes`); maintained on every
    /// insert/replace/evict so the budget check is O(1).
    charge: crate::graphics::GraphicsCacheCharge,
    bytes: usize,
}

static SLOT86_NUMERIC_CACHE: Mutex<Slot86NumericCache> = Mutex::new(Slot86NumericCache {
    map: crate::graphics::Lru::new(),
    charge: crate::graphics::GraphicsCacheCharge::new(),
    bytes: 0,
});

fn slot86_numeric_cache_value_bytes(
    value: &Result<Arc<[crate::cci::PhoenixV3Program]>, &'static str>,
) -> usize {
    match value {
        Err(_) => std::mem::size_of::<&'static str>(),
        Ok(programs) => {
            // Charge the shared allocation's payload once per entry; the
            // Arc control block is a fixed per-entry cost.
            let mut total = std::mem::size_of::<Arc<[crate::cci::PhoenixV3Program]>>();
            for program in programs.iter() {
                total = total
                    .saturating_add(std::mem::size_of_val(program))
                    .saturating_add(program.code.len())
                    .saturating_add(std::mem::size_of_val(program.record.roots.as_slice()))
                    .saturating_add(std::mem::size_of_val(program.record.used.as_slice()));
            }
            total
        }
    }
}

fn slot86_numeric_cache_entry_bytes(
    key: &[u8],
    value: &Result<Arc<[crate::cci::PhoenixV3Program]>, &'static str>,
) -> usize {
    key.len()
        .saturating_add(slot86_numeric_cache_value_bytes(value))
}

/// SHA-256 of `(stage, blob)` for the numeric-cache and authored-parse
/// memo keys: stage name, `0`, blob length (`u64` LE), then the blob
/// bytes -- exactly the byte sequence the former copy-then-hash key
/// built, so the digest is bit-identical. The hasher is fed streaming
/// (`graphics_cache_digest_parts`) instead of copying the blob into a
/// key buffer first. Computed once per stage blob in the ingestion
/// loop and reused for both caches (see `slot86_create_pipeline_state`).
fn slot86_stage_blob_digest(stage: crate::cci::ShaderStage, blob: &[u8]) -> Vec<u8> {
    let length = (blob.len() as u64).to_le_bytes();
    crate::graphics::graphics_cache_digest_parts(&[stage.name().as_bytes(), &[0], &length, blob])
}

fn slot86_numeric_cache_key(stage: crate::cci::ShaderStage, blob: &[u8]) -> Vec<u8> {
    slot86_stage_blob_digest(stage, blob)
}

fn slot86_numeric_cache_get(
    key: &[u8],
) -> Option<Result<Arc<[crate::cci::PhoenixV3Program]>, &'static str>> {
    match SLOT86_NUMERIC_CACHE.lock() {
        Ok(mut cache) => cache.map.get(key).map(|(_, value)| value.clone()),
        Err(_) => None,
    }
}

fn slot86_numeric_cache_put(
    key: Vec<u8>,
    value: Result<Arc<[crate::cci::PhoenixV3Program]>, &'static str>,
) {
    let entry_bytes = slot86_numeric_cache_entry_bytes(&key, &value);
    // An entry that alone exceeds the budget is never cached (and must
    // not evict useful entries trying to fit); its callers still get
    // the freshly computed result, exactly as a cache miss.
    if entry_bytes > SLOT86_NUMERIC_CACHE_BYTE_BUDGET {
        return;
    }
    if let Ok(mut cache) = SLOT86_NUMERIC_CACHE.lock() {
        if let Some((old_bytes, _)) = cache.map.remove(&key) {
            cache.bytes = cache.bytes.saturating_sub(old_bytes);
        }
        loop {
            let next = cache.bytes.saturating_add(entry_bytes);
            if cache.map.len() < SLOT86_NUMERIC_CACHE_MAX && cache.charge.resize(next) {
                break;
            }
            let Some((_, (evicted_bytes, _))) = cache.map.pop_lru() else {
                cache.charge.resize(0);
                return;
            };
            cache.bytes -= evicted_bytes;
        }
        cache.map.insert(key, (entry_bytes, value));
        cache.bytes = cache.bytes.saturating_add(entry_bytes);
    }
}

fn slot86_extract_numeric_cached(
    blob: &[u8],
    expected: crate::cci::ShaderStage,
) -> Result<Arc<[crate::cci::PhoenixV3Program]>, &'static str> {
    let key = slot86_stage_blob_digest(expected, blob);
    slot86_extract_numeric_cached_with_key(blob, expected, &key)
}

/// `slot86_extract_numeric_cached` with the `(stage, blob)` digest
/// already computed by the caller (the ingestion loop computes it once
/// and shares it with the authored-parse memo).
fn slot86_extract_numeric_cached_with_key(
    blob: &[u8],
    expected: crate::cci::ShaderStage,
    key: &[u8],
) -> Result<Arc<[crate::cci::PhoenixV3Program]>, &'static str> {
    if let Some(cached) = slot86_numeric_cache_get(key) {
        return cached;
    }
    let result: Result<Arc<[crate::cci::PhoenixV3Program]>, &'static str> =
        crate::cci::phoenix_v3_extract_numeric_programs(blob, expected).map(Arc::from);
    slot86_numeric_cache_put(key.to_vec(), result.clone());
    result
}

// SLOT86_AUTHORED_PARSE_MEMO: memoize `ConsoleShader::parse`
// outcomes by content key. Guest containers here are numeric XDAT:
// the authored (DXIL) parser runs per shader per creation -- tens
// of thousands of PSO creations over a few hundred distinct
// containers -- before the numeric-cached fallback above ever
// runs. `ConsoleShader::parse` (`cci.rs:710`) is a pure function of
// `(bytes, expected)` -- it calls only `DxbcContainer::parse`,
// `DxilEnvelope::parse`, `XbchRecord::parse`, `parse_xr2s` and
// `FssmMetadata::parse` on its inputs, and `cci.rs` contains no
// `std::env`, filesystem, clock, randomness or static state -- so
// identical `(stage, blob)` always yields the same outcome, and
// remembering it is semantically transparent (always-on, no env
// gate). A success borrows the caller's blob (`ConsoleShader<'a>`),
// so the memo stores an owned form (native code as `Cow::Owned`)
// and a hit returns a clone of it, skipping the parse itself.
// The key reuses `slot86_numeric_cache_key` (stage + length + blob,
// digest via `graphics_cache_digest`): the same content addressing
// as the numeric cache. On a failure hit the caller feeds a
// synthesized `Err` into the exact branch a real parse failure takes
// (numeric fallback, then the trace-only diagnostics), so the only
// observable difference is the error text in the trace-gated line
// that names the original parse error. Bounded exactly like the
// numeric cache: an entry cap plus a charged byte budget, evicting
// least-recently-used keys until the new entry fits; an evicted
// outcome is simply recomputed on its next attempt, and a poisoned
// lock degrades to a miss, as in `slot86_numeric_cache_get`.
const SLOT86_AUTHORED_PARSE_MAX: usize = 4096;
const SLOT86_AUTHORED_PARSE_BYTE_BUDGET: usize = crate::graphics::GRAPHICS_CACHE_LIMIT;

/// One remembered authored-parse outcome. A success owns its native
/// code so it can outlive the blob it was parsed from.
#[derive(Clone)]
enum Slot86AuthoredParse {
    Failed,
    Parsed(Box<crate::cci::ConsoleShader<'static>>),
}

fn slot86_authored_parse_value_bytes(value: &Slot86AuthoredParse) -> usize {
    match value {
        Slot86AuthoredParse::Failed => 0,
        Slot86AuthoredParse::Parsed(shader) => {
            let mut total = std::mem::size_of_val(&**shader);
            for program in &shader.native {
                total = total.saturating_add(program.code.len());
            }
            total.saturating_add(
                shader
                    .entry_tags
                    .len()
                    .saturating_mul(std::mem::size_of::<[u8; 4]>()),
            )
        }
    }
}

/// Owned form of a parsed shader: every borrowed native program is
/// copied so the value can live in the process-wide memo.
fn slot86_console_shader_into_owned(
    shader: crate::cci::ConsoleShader<'_>,
) -> crate::cci::ConsoleShader<'static> {
    crate::cci::ConsoleShader {
        stage: shader.stage,
        shader_model: shader.shader_model,
        dxil_version: shader.dxil_version,
        metadata: shader.metadata,
        native: shader
            .native
            .into_iter()
            .map(|program| crate::cci::NativeProgram {
                stage: program.stage,
                code: std::borrow::Cow::Owned(program.code.into_owned()),
            })
            .collect(),
        entry_tags: shader.entry_tags,
    }
}

struct Slot86AuthoredParseMemo {
    set: crate::graphics::Lru<Vec<u8>, Slot86AuthoredParse>,
    /// Summed charged bytes (key plus value, see
    /// `slot86_authored_parse_value_bytes`) of all remembered
    /// outcomes; maintained on every insert/replace/evict so the
    /// budget check is O(1).
    bytes: usize,
}

impl Slot86AuthoredParseMemo {
    const fn new() -> Self {
        Self {
            set: crate::graphics::Lru::new(),
            bytes: 0,
        }
    }

    fn contains(&self, key: &[u8]) -> bool {
        // `Lru::contains_key` borrows the key: the digest is already a
        // slice, so a lookup needs no `to_vec` copy.
        self.set.contains_key(key)
    }

    fn get(&self, key: &[u8]) -> Option<Slot86AuthoredParse> {
        self.set.peek(key).cloned()
    }

    fn insert_failure(&mut self, key: Vec<u8>) {
        self.insert_value_capped(
            key,
            Slot86AuthoredParse::Failed,
            SLOT86_AUTHORED_PARSE_MAX,
            SLOT86_AUTHORED_PARSE_BYTE_BUDGET,
        );
    }

    fn insert_success(&mut self, key: Vec<u8>, shader: crate::cci::ConsoleShader<'static>) {
        self.insert_value_capped(
            key,
            Slot86AuthoredParse::Parsed(Box::new(shader)),
            SLOT86_AUTHORED_PARSE_MAX,
            SLOT86_AUTHORED_PARSE_BYTE_BUDGET,
        );
    }

    /// Failure-only insert with explicit bounds, used by the cap tests.
    fn insert_capped(&mut self, key: Vec<u8>, max_entries: usize, byte_budget: usize) {
        self.insert_value_capped(key, Slot86AuthoredParse::Failed, max_entries, byte_budget);
    }

    fn insert_value_capped(
        &mut self,
        key: Vec<u8>,
        value: Slot86AuthoredParse,
        max_entries: usize,
        byte_budget: usize,
    ) {
        let entry_bytes = key
            .len()
            .saturating_add(slot86_authored_parse_value_bytes(&value));
        // An entry that alone exceeds the budget is never remembered
        // (and must not evict useful entries trying to fit), and a
        // zero entry cap remembers nothing; the caller still gets
        // the freshly computed outcome either way.
        if entry_bytes > byte_budget || max_entries == 0 {
            return;
        }
        if let Some(old) = self.set.remove(&key) {
            self.bytes = self.bytes.saturating_sub(
                key.len()
                    .saturating_add(slot86_authored_parse_value_bytes(&old)),
            );
        }
        while self.set.len() >= max_entries || self.bytes.saturating_add(entry_bytes) > byte_budget
        {
            let Some((evicted, old)) = self.set.pop_lru() else {
                break;
            };
            self.bytes = self.bytes.saturating_sub(
                evicted
                    .len()
                    .saturating_add(slot86_authored_parse_value_bytes(&old)),
            );
        }
        self.bytes = self.bytes.saturating_add(entry_bytes);
        self.set.insert(key, value);
    }
}

static SLOT86_AUTHORED_PARSE_MEMO: Mutex<Slot86AuthoredParseMemo> =
    Mutex::new(Slot86AuthoredParseMemo::new());

fn slot86_authored_parse_memo_get(key: &[u8]) -> Option<Slot86AuthoredParse> {
    match SLOT86_AUTHORED_PARSE_MEMO.lock() {
        Ok(memo) => memo.get(key),
        Err(_) => None,
    }
}

/// Whether this exact `(stage, blob)` is remembered as a failed parse.
fn slot86_authored_parse_failure_contains(key: &[u8]) -> bool {
    matches!(
        slot86_authored_parse_memo_get(key),
        Some(Slot86AuthoredParse::Failed)
    )
}

fn slot86_authored_parse_remember_failure(key: Vec<u8>) {
    if let Ok(mut memo) = SLOT86_AUTHORED_PARSE_MEMO.lock() {
        memo.insert_failure(key);
    }
}

fn slot86_authored_parse_remember_success(
    key: Vec<u8>,
    shader: crate::cci::ConsoleShader<'static>,
) {
    if let Ok(mut memo) = SLOT86_AUTHORED_PARSE_MEMO.lock() {
        memo.insert_success(key, shader);
    }
}

/// Runs the authored parse unless this exact `(stage, blob)` already
/// has a remembered outcome: a failure returns a synthesized `Err`
/// (see the cache comment above for why that is transparent) and a
/// success returns the memoized owned clone instead of re-parsing.
fn slot86_console_shader_parse_memoized<'a>(
    blob: &'a [u8],
    expected: crate::cci::ShaderStage,
    parse: impl FnOnce(
        &'a [u8],
        crate::cci::ShaderStage,
    ) -> Result<crate::cci::ConsoleShader<'a>, crate::cci::CciError>,
) -> Result<crate::cci::ConsoleShader<'a>, crate::cci::CciError> {
    let key = slot86_stage_blob_digest(expected, blob);
    slot86_console_shader_parse_memoized_with_key(blob, expected, &key, parse)
}

/// `slot86_console_shader_parse_memoized` with the `(stage, blob)`
/// digest already computed by the caller (shared with the numeric
/// cache lookup in the ingestion loop).
fn slot86_console_shader_parse_memoized_with_key<'a>(
    blob: &'a [u8],
    expected: crate::cci::ShaderStage,
    key: &[u8],
    parse: impl FnOnce(
        &'a [u8],
        crate::cci::ShaderStage,
    ) -> Result<crate::cci::ConsoleShader<'a>, crate::cci::CciError>,
) -> Result<crate::cci::ConsoleShader<'a>, crate::cci::CciError> {
    match slot86_authored_parse_memo_get(key) {
        Some(Slot86AuthoredParse::Failed) => {
            return Err(crate::cci::CciError::Unsupported(
                "authored parse failed for identical (stage, blob); memoized failure",
            ));
        }
        // The memo owns its bytes, so the `'static` shader coerces to
        // the caller's blob lifetime.
        Some(Slot86AuthoredParse::Parsed(shader)) => return Ok(*shader),
        None => {}
    }
    let result = parse(blob, expected);
    match &result {
        Ok(shader) => {
            let owned = slot86_console_shader_into_owned(shader.clone());
            slot86_authored_parse_remember_success(key.to_vec(), owned);
        }
        Err(_) => slot86_authored_parse_remember_failure(key.to_vec()),
    }
    result
}

// SLOT86_PIPELINE_CACHE: exact-content dedup of successfully created
// native pipelines. A guest creating the same (vertex, pixel, state)
// pipeline repeatedly re-ran the full synchronous native compile per
// attempt (tens of thousands of times in the PE boot). The create below
// is a pure function of the content key -- device, final vertex/pixel
// code, the derived `PipelineSpec`, the numeric census records, and the
// root/depth/stencil inputs of the selected backend path -- so an
// identical repeat can reuse the already-created pipeline instead of
// recompiling. Reuse is by COM AddRef on the existing pipeline object
// (same guest pointer returned, reference count incremented under the
// Objects lock), never by handing out a second COM object over the same
// graphics handle: the latter would let the first duplicate's final
// Release destroy the shared pipeline under the second. Sharing one
// COM object keeps Release/destroy exactly-once. Only pipelines whose
// COM allocation succeeded are inserted, and failures are never
// memoized (a backend installed later must be able to turn an earlier
// unsupported attempt into a success, as with the numeric cache above).
// A stale entry (its object was finally released and destroyed) is
// detected at lookup by kind/handle/parent verification under the
// Objects lock and falls through to a fresh native creation. Bounded
// by charged bytes (below), with the entry cap kept as a secondary
// guard: on insertion the least recently used entries
// (`Lru::pop_lru`) are evicted until the new entry fits, replacing the
// former stop-inserting at the cap. Eviction
// only drops this dedup pointer; it never releases the COM object,
// whose lifetime is governed by the guest's references.
const SLOT86_PIPELINE_CACHE_MAX: usize = 4096;
const SLOT86_PIPELINE_CACHE_BYTE_BUDGET: usize = crate::graphics::GRAPHICS_CACHE_LIMIT;

#[derive(Clone)]
struct Slot86PipelineCacheEntry {
    pointer: u64,
    handle: GraphicsHandle,
}

struct Slot86PipelineCache {
    map: crate::graphics::Lru<Vec<u8>, (usize, Slot86PipelineCacheEntry)>,
    /// Summed charged bytes of all entries (key + entry, see
    /// `slot86_pipeline_cache_entry_bytes`); maintained on every
    /// insert/replace/evict so the budget check is O(1).
    charge: crate::graphics::GraphicsCacheCharge,
    bytes: usize,
}

static SLOT86_PIPELINE_CACHE: Mutex<Slot86PipelineCache> = Mutex::new(Slot86PipelineCache {
    map: crate::graphics::Lru::new(),
    charge: crate::graphics::GraphicsCacheCharge::new(),
    bytes: 0,
});

fn slot86_pipeline_cache_entry_bytes(key: &[u8], entry: &Slot86PipelineCacheEntry) -> usize {
    key.len().saturating_add(std::mem::size_of_val(entry))
}

fn slot86_pipeline_cache_get(key: &[u8]) -> Option<Slot86PipelineCacheEntry> {
    match SLOT86_PIPELINE_CACHE.lock() {
        Ok(mut cache) => cache.map.get(key).map(|(_, entry)| entry.clone()),
        Err(_) => None,
    }
}

fn slot86_pipeline_cache_put(key: Vec<u8>, entry: Slot86PipelineCacheEntry) {
    let entry_bytes = slot86_pipeline_cache_entry_bytes(&key, &entry);
    // An entry that alone exceeds the budget is never cached (and must
    // not evict useful entries trying to fit); creation still succeeds
    // uncached, exactly as a cache miss.
    if entry_bytes > SLOT86_PIPELINE_CACHE_BYTE_BUDGET {
        return;
    }
    if let Ok(mut cache) = SLOT86_PIPELINE_CACHE.lock() {
        if let Some((old_bytes, _)) = cache.map.remove(&key) {
            cache.bytes = cache.bytes.saturating_sub(old_bytes);
        }
        loop {
            let next = cache.bytes.saturating_add(entry_bytes);
            if cache.map.len() < SLOT86_PIPELINE_CACHE_MAX && cache.charge.resize(next) {
                break;
            }
            let Some((_, (evicted_bytes, _))) = cache.map.pop_lru() else {
                cache.charge.resize(0);
                return;
            };
            cache.bytes -= evicted_bytes;
        }
        cache.map.insert(key, (entry_bytes, entry));
        cache.bytes = cache.bytes.saturating_add(entry_bytes);
    }
}

// SLOT86_SINGLE_FLIGHT: coalesce identical in-flight pipeline creations.
// Two guest threads creating the same (vertex, pixel, state) pipeline at
// once both miss the exact-content cache above and both run the full
// native compile -- duplicate Metal work on the same content, competing
// for the bounded compile permits. The first thread becomes the leader
// and compiles; an identical requester waits for the leader and then
// takes the exact-content cache hit (AddRef of the leader's COM object,
// the only sharing shape the cache's ownership contract allows). The
// flight is keyed by the same content key as the cache; the map is only
// consulted after a cache miss, so the default hot path (a hit) never
// touches it. A leader that fails removes the flight and wakes its
// followers, which retry (and one becomes the next leader), so a failure
// never strands a wait. The guard's Drop runs on panic unwind too.

struct Slot86Flight {
    done: Mutex<bool>,
    released: std::sync::Condvar,
}

impl Slot86Flight {
    fn wait(&self) {
        let mut done = self.done.lock().unwrap_or_else(|e| e.into_inner());
        while !*done {
            done = self.released.wait(done).unwrap_or_else(|e| e.into_inner());
        }
    }
}

enum Slot86FlightTicket {
    Leader(Slot86FlightGuard),
    Follower(Arc<Slot86Flight>),
}

struct Slot86FlightGuard {
    key: Vec<u8>,
    flight: Arc<Slot86Flight>,
}

impl Drop for Slot86FlightGuard {
    fn drop(&mut self) {
        if let Ok(mut flights) = SLOT86_FLIGHTS.lock() {
            if flights
                .get(&self.key)
                .is_some_and(|flight| Arc::ptr_eq(flight, &self.flight))
            {
                flights.remove(&self.key);
            }
        }
        let mut done = self.flight.done.lock().unwrap_or_else(|e| e.into_inner());
        *done = true;
        drop(done);
        self.flight.released.notify_all();
    }
}

static SLOT86_FLIGHTS: Mutex<BTreeMap<Vec<u8>, Arc<Slot86Flight>>> = Mutex::new(BTreeMap::new());

fn slot86_flight_enter(key: &[u8]) -> Slot86FlightTicket {
    let mut flights = SLOT86_FLIGHTS.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(flight) = flights.get(key) {
        return Slot86FlightTicket::Follower(Arc::clone(flight));
    }
    let flight = Arc::new(Slot86Flight {
        done: Mutex::new(false),
        released: std::sync::Condvar::new(),
    });
    flights.insert(key.to_vec(), Arc::clone(&flight));
    Slot86FlightTicket::Leader(Slot86FlightGuard {
        key: key.to_vec(),
        flight,
    })
}

/// Reuses the exact-content cache entry for `key` by COM AddRef under
/// the Objects lock. `Ok(None)` covers a miss, a stale entry, a full
/// object table or an exhausted reference count -- every case falls
/// through to a fresh creation exactly as a plain miss did.
fn slot86_pipeline_cache_reuse(
    objects: &Mutex<Objects>,
    key: &[u8],
    parent: u64,
) -> Result<Option<Slot86PipelineCacheEntry>, ExitReason> {
    let Some(entry) = slot86_pipeline_cache_get(key) else {
        return Ok(None);
    };
    let mut o = objects.lock().map_err(|_| FAULT)?;
    let reused = o.0.len() < PHOENIX_CXXIII_MAX_COM_OBJECTS
        && match o.0.get_mut(&entry.pointer) {
            Some(obj)
                if obj.kind == Kind::Rdna2Pipeline
                    && obj.handle == entry.handle
                    && obj.parent == Some(parent) =>
            {
                match obj.references.checked_add(1) {
                    Some(next) => {
                        obj.references = next;
                        true
                    }
                    None => false,
                }
            }
            _ => false,
        };
    Ok(reused.then_some(entry))
}

// SLOT86_EARLY_OUTCOME_MEMO (D3D12 audit #2a): exact-repeat shortcut
// at the top of `slot86_create_pipeline_state`. The exact-content
// pipeline cache further below can only be reached after the caller
// has copied both shader containers out of guest memory, hashed
// them, run the authored/numeric parses, copied the input layout and
// derived a `PipelineSpec` -- and the many deferred outcomes return
// before that cache is ever consulted, so every repeated attempt in
// a guest enumeration (tens of thousands of creations over a few
// hundred distinct streams) re-paid all of it. This memo is keyed by
// a SHA-256 over the raw pipeline-stream bytes (which carry every
// subobject, including shader pointer/length pairs), the device
// token (services-state identity, guest device pointer, live device
// graphics handle) and the outcome-affecting env-branch bits (see
// `slot86_early_env_bits`). An exact repeat AddRefs the very same COM
// object the first attempt handed out -- deferred or compiled --
// and skips the shader blob copies, their hashes, the container
// parses, the layout copy and the spec derivation entirely. The raw
// stream copy above stays (it is small, and the stream parse plus
// the null-output probe still run before the lookup, preserving
// creation precedence).
//
// Fail-closed rules, each falling through to the existing path:
// a missing/exhausted device, a poisoned cache lock, an entry whose
// object no longer validates (kind/parent/handle/reference count),
// and any dependency-fingerprint mismatch. Two dependencies the
// later outcome sites actually read are fingerprinted cheaply and
// re-verified on a hit: the input-layout bytes (re-read and digested
// -- bounded, see `slot86_early_layout_fp`) for outcomes at/after
// the layout copy, and the root-signature resolution (absent /
// live-with-handle / present-but-not-live) for outcomes at/after
// root resolution. Outcomes before those stages record no
// fingerprint for the stage they never reached. The one trust the
// audit's exact-repeat definition keeps is the pointed-to shader
// container bytes themselves: the stream bytes name them by
// pointer and length, and a hit does not re-read them (that re-read
// is exactly the blob copy/hash this memo exists to skip); semantic
// name strings read only by the V48 fetch link are in the same
// pointed-to class. One outcome class is deliberately excluded:
// a native-compilation failure is never memoized (its outcome
// depends on live backend state the key cannot capture; a backend
// installed later must turn a repeat into a synchronous compile,
// as with the caches above). Bounded like the exact cache: 4096
// entries plus
// a charged byte budget, evicting least-recently-used keys;
// eviction only drops the dedup pointer, never
// releases the COM object.
const SLOT86_EARLY_MEMO_MAX: usize = 4096;
const SLOT86_EARLY_MEMO_BYTE_BUDGET: usize = crate::graphics::GRAPHICS_CACHE_LIMIT;

/// Entry cap for the early-outcome memo, overridable so one binary can be
/// sized against a measured working set (`XENORA_SLOT86_EARLY_MEMO_MAX`).
/// The byte budget above is the other bound; at roughly 150 charged bytes
/// per entry it admits well over a million entries, so the entry cap is
/// what evicts in practice.
fn slot86_early_memo_max() -> usize {
    static MAX: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *MAX.get_or_init(|| {
        std::env::var("XENORA_SLOT86_EARLY_MEMO_MAX")
            .ok()
            .and_then(|value| value.trim().parse().ok())
            .unwrap_or(SLOT86_EARLY_MEMO_MAX)
    })
}
/// Input layouts past this many 32-byte elements are never
/// fingerprinted (and their outcomes never memoized past the layout
/// stage): the fingerprint re-read must stay far cheaper than the
/// shader blob copies it replaces.
const SLOT86_EARLY_LAYOUT_MAX_ELEMENTS: u32 = 256;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Slot86EarlyRootFp {
    /// Stream carries no root signature, or a null one.
    Absent,
    /// Stream names a root signature that resolves, for this device,
    /// to this live graphics handle.
    Live(GraphicsHandle),
    /// Stream names a root signature pointer that does not resolve
    /// to a live object of this device.
    NotLive(u64),
}

#[derive(Clone)]
struct Slot86EarlyMemoEntry {
    pointer: u64,
    /// Graphics handle when the stored outcome was a compiled
    /// pipeline; `NULL` when it was deferred at store time. A
    /// deferred entry whose object was later promoted in place on
    /// bind (kind `DxilPipeline` -> `Rdna2Pipeline`, handle set)
    /// still validates; a compiled entry requires the same handle.
    handle: GraphicsHandle,
    /// `None`: the stored outcome never reached root resolution.
    /// `Some(fp)`: a hit requires the current resolution to match.
    root: Option<Slot86EarlyRootFp>,
    /// `None`: the stored outcome never reached the layout copy.
    /// `Some(digest)`: a hit requires the current layout digest to
    /// match (see `slot86_early_layout_fp`).
    layout: Option<Vec<u8>>,
    /// Used-pipeline identity for entries stored at the compiled /
    /// exact-cache-hit sites, replayed on a hit exactly as those
    /// sites note it today; deferred entries carry `None` (their
    /// first attempt already noted it where applicable).
    used_digest: Option<[u8; 32]>,
}

struct Slot86EarlyMemoCache {
    map: crate::graphics::Lru<Vec<u8>, (usize, Slot86EarlyMemoEntry)>,
    charge: crate::graphics::GraphicsCacheCharge,
    bytes: usize,
}

static SLOT86_EARLY_MEMO: Mutex<Slot86EarlyMemoCache> = Mutex::new(Slot86EarlyMemoCache {
    map: crate::graphics::Lru::new(),
    charge: crate::graphics::GraphicsCacheCharge::new(),
    bytes: 0,
});

fn slot86_early_memo_entry_bytes(key: &[u8], entry: &Slot86EarlyMemoEntry) -> usize {
    key.len()
        .saturating_add(std::mem::size_of_val(entry))
        .saturating_add(entry.layout.as_ref().map_or(0, Vec::len))
}

fn slot86_early_memo_get(key: &[u8]) -> Option<Slot86EarlyMemoEntry> {
    match SLOT86_EARLY_MEMO.lock() {
        Ok(mut cache) => cache.map.get(key).map(|(_, entry)| entry.clone()),
        Err(_) => None,
    }
}

fn slot86_early_memo_put(key: Vec<u8>, entry: Slot86EarlyMemoEntry) {
    note_slot86_early_key(&key);
    slot86_early_memo_put_capped(
        key,
        entry,
        slot86_early_memo_max(),
        SLOT86_EARLY_MEMO_BYTE_BUDGET,
    );
}

/// Distinct early-memo keys ever stored (first eight key bytes, bounded),
/// so a run log can separate a genuinely large pipeline working set from a
/// retry loop over a small one: with the memo's entry cap below the working
/// set, both look like misses in the hit counter alone. Diagnostic only.
static SLOT86_EARLY_UNIQUE_KEYS: Mutex<Option<std::collections::BTreeSet<u64>>> = Mutex::new(None);

fn note_slot86_early_key(key: &[u8]) {
    const CAP: usize = 262_144;
    let digest = {
        let mut eight = [0u8; 8];
        let take = key.len().min(8);
        eight[..take].copy_from_slice(&key[..take]);
        u64::from_le_bytes(eight)
    };
    if let Ok(mut keys) = SLOT86_EARLY_UNIQUE_KEYS.lock() {
        let keys = keys.get_or_insert_with(std::collections::BTreeSet::new);
        if keys.len() < CAP {
            keys.insert(digest);
        }
    }
}

fn slot86_early_unique_keys() -> usize {
    SLOT86_EARLY_UNIQUE_KEYS
        .lock()
        .ok()
        .and_then(|keys| keys.as_ref().map(std::collections::BTreeSet::len))
        .unwrap_or(0)
}

fn slot86_early_memo_put_capped(
    key: Vec<u8>,
    entry: Slot86EarlyMemoEntry,
    max_entries: usize,
    byte_budget: usize,
) {
    if let Ok(mut cache) = SLOT86_EARLY_MEMO.lock() {
        slot86_early_memo_put_into(&mut cache, key, entry, max_entries, byte_budget);
    }
}

fn slot86_early_memo_put_into(
    cache: &mut Slot86EarlyMemoCache,
    key: Vec<u8>,
    entry: Slot86EarlyMemoEntry,
    max_entries: usize,
    byte_budget: usize,
) {
    let entry_bytes = slot86_early_memo_entry_bytes(&key, &entry);
    // An entry that alone exceeds the budget is never cached (and
    // must not evict useful entries trying to fit); creation still
    // succeeds uncached, exactly as a cache miss.
    if entry_bytes > byte_budget || max_entries == 0 {
        return;
    }
    if let Some((old_bytes, _)) = cache.map.remove(&key) {
        cache.bytes = cache.bytes.saturating_sub(old_bytes);
    }
    loop {
        let next = cache.bytes.saturating_add(entry_bytes);
        if cache.map.len() < max_entries && cache.charge.resize(next) {
            break;
        }
        let Some((_, (evicted_bytes, _))) = cache.map.pop_lru() else {
            cache.charge.resize(0);
            return;
        };
        cache.bytes -= evicted_bytes;
    }
    cache.map.insert(key, (entry_bytes, entry));
    cache.bytes = cache.bytes.saturating_add(entry_bytes);
}

/// Lazy-compile decision for one raw env value: opt-in only
/// (`XENORA_LAZY_PSO_COMPILE=1`). The wave-two default flip was
/// evaluated and NOT taken: synchronous creation is load-bearing
/// for the creation-time pipeline-cache hit and the early-memo
/// compiled-entry paths, and the executable-pipeline contract test
/// outside this file (`slot86_creates_only_executable_pipelines` in
/// `tests_tail.rs`) pins a backend-installed creation to an
/// executable handle -- flipping the default here would break
/// coverage this file cannot update. The creation-cost wins that
/// are safe (deferred compile key, used-only prewarm, terminal
/// refusals) apply under either setting.
fn slot86_lazy_pso_compile_from(var: Option<std::ffi::OsString>) -> bool {
    var.is_some_and(|v| v == "1")
}

/// Effective lazy-compile opt-in. Snapshot once for the process:
/// the lazy branch below has always read it through a `OnceLock`,
/// so a mid-process env change cannot change that branch -- the
/// memo key must capture the value the branch actually uses, hence
/// the shared snapshot here rather than a fresh env read.
fn slot86_lazy_pso_compile() -> bool {
    static LAZY_PSO: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *LAZY_PSO
        .get_or_init(|| slot86_lazy_pso_compile_from(std::env::var_os("XENORA_LAZY_PSO_COMPILE")))
}

/// Outcome-affecting env-branch bits for the early memo key, in a
/// fixed order: `XENORA_PHOENIX_V36_GRAPHICS`,
/// `XENORA_PHOENIX_V36_6_FORMATS`, `XENORA_PHOENIX_V48_FETCH`
/// (the three branch reads in `slot86_create_pipeline_state`),
/// plus `XENORA_PHOENIX_V44_EXPLICIT` (compile-branch selection
/// inside the V36 creation call), `XENORA_PHOENIX_V36_8_ATTACHMENTS`
/// (depth-admission branch inside spec derivation) and the
/// effective lazy-compile bit (snapshotted once, above). The first
/// five use the same live `== "1"` reads as their branch sites --
/// capture is per attempt, so a changed value splits the key from
/// the previous attempt's entry. Trace-only envs are excluded:
/// they cannot change the handed-out object.
fn slot86_early_env_bits() -> [u8; 6] {
    let bit = |name: &str| u8::from(std::env::var_os(name).is_some_and(|v| v == "1"));
    [
        bit("XENORA_PHOENIX_V36_GRAPHICS"),
        bit("XENORA_PHOENIX_V36_6_FORMATS"),
        bit("XENORA_PHOENIX_V48_FETCH"),
        bit("XENORA_PHOENIX_V44_EXPLICIT"),
        bit("XENORA_PHOENIX_V36_8_ATTACHMENTS"),
        u8::from(slot86_lazy_pso_compile()),
    ]
}

fn slot86_early_memo_key(
    state_token: usize,
    device_ptr: u64,
    dev_handle: GraphicsHandle,
    raw: &[u8],
    env_bits: &[u8],
) -> Vec<u8> {
    let state_token = (state_token as u64).to_le_bytes();
    let device_ptr = device_ptr.to_le_bytes();
    let dev_handle = dev_handle.to_u64().to_le_bytes();
    let raw_length = (raw.len() as u64).to_le_bytes();
    crate::graphics::graphics_cache_digest_parts(&[
        b"slot86-early-outcome-v1",
        &state_token,
        &device_ptr,
        &dev_handle,
        &raw_length,
        raw,
        env_bits,
    ])
}

/// Memo key for this attempt, or `None` (fall through to the
/// existing path) when the device does not currently resolve to a
/// live, non-exhausted device object.
fn slot86_early_memo_key_for(
    state: &ServicesState,
    objects: &Mutex<Objects>,
    device_ptr: u64,
    raw: &[u8],
) -> Option<Vec<u8>> {
    let dev_handle = {
        let objects = objects.lock().ok()?;
        objects
            .0
            .get(&device_ptr)
            .filter(|x| x.kind == Kind::Device && x.references != u32::MAX)?
            .handle
    };
    Some(slot86_early_memo_key(
        std::ptr::addr_of!(*state) as usize,
        device_ptr,
        dev_handle,
        raw,
        &slot86_early_env_bits(),
    ))
}

/// Digest of the pointed-to input-layout element bytes, or `None`
/// when the layout does not resolve, exceeds the bounded re-read,
/// or cannot be read -- every `None` is a memo miss / no-store.
fn slot86_early_layout_fp(
    m: &GuestMemory,
    parsed: &crate::pipeline_stream::PipelineStream,
) -> Option<Vec<u8>> {
    let layout = parsed.input_layout().ok()?;
    if layout.count > SLOT86_EARLY_LAYOUT_MAX_ELEMENTS {
        return None;
    }
    let mut bytes = vec![0u8; layout.count as usize * 32];
    if layout.count > 0 {
        m.read_bytes(layout.pointer, &mut bytes).ok()?;
    }
    slot86_early_layout_fp_from_bytes(layout.count, &bytes)
}

/// Layout fingerprint over bytes the creation attempt already read
/// for element parsing (wave two): the former store sites re-read
/// the layout from guest memory and allocated a second buffer per
/// creation to arrive at the same digest. `None` past the same
/// bounded element count `slot86_early_layout_fp` enforces.
fn slot86_early_layout_fp_from_bytes(count: u32, bytes: &[u8]) -> Option<Vec<u8>> {
    if count > SLOT86_EARLY_LAYOUT_MAX_ELEMENTS {
        return None;
    }
    let count = (count as u64).to_le_bytes();
    Some(crate::graphics::graphics_cache_digest_parts(&[
        &count, bytes,
    ]))
}

/// Root-resolution fingerprint from an already-resolved root
/// handle (`None` = the stream's pointer did not resolve), for
/// store sites that resolved it themselves.
fn slot86_early_root_fp_resolved(
    parsed: &crate::pipeline_stream::PipelineStream,
    resolved: Option<GraphicsHandle>,
) -> Slot86EarlyRootFp {
    match (parsed.root_signature(), resolved) {
        (None | Some(0), _) => Slot86EarlyRootFp::Absent,
        (Some(_), Some(handle)) => Slot86EarlyRootFp::Live(handle),
        (Some(pointer), None) => Slot86EarlyRootFp::NotLive(pointer),
    }
}

/// Root-resolution fingerprint computed fresh under an already-held
/// Objects lock, mirroring the resolution in
/// `slot86_create_pipeline_state`.
fn slot86_early_root_fp_current(
    objects: &Objects,
    device_ptr: u64,
    parsed: &crate::pipeline_stream::PipelineStream,
) -> Slot86EarlyRootFp {
    match parsed.root_signature() {
        None | Some(0) => Slot86EarlyRootFp::Absent,
        Some(pointer) => match objects
            .0
            .get(&pointer)
            .filter(|object| {
                matches!(object.kind, Kind::RootSignature | Kind::EmptyRoot)
                    && object.parent == Some(device_ptr)
            })
            .map(|object| object.handle)
        {
            Some(handle) => Slot86EarlyRootFp::Live(handle),
            None => Slot86EarlyRootFp::NotLive(pointer),
        },
    }
}

/// Records a deferred outcome in the early memo and returns the
/// allocation result unchanged. Only an `Ok(0)` (a handle was
/// written to `out`) is remembered, and only when every required
/// fingerprint was captured (`Some(None)` = required but
/// unavailable: skip the store). `None` at either fingerprint
/// parameter means the outcome never reached that stage.
#[allow(clippy::too_many_arguments)]
fn slot86_early_memo_remember_deferred(
    key: &Option<Vec<u8>>,
    out: u64,
    m: &GuestMemory,
    result: Result<u64, ExitReason>,
    root: Option<Option<Slot86EarlyRootFp>>,
    layout: Option<Option<Vec<u8>>>,
) -> Result<u64, ExitReason> {
    if result == Ok(0) {
        let required_missing = matches!(root, Some(None)) || matches!(layout, Some(None));
        let root_fp = match root {
            None => None,
            Some(fp) => fp,
        };
        let layout_fp = match layout {
            None => None,
            Some(fp) => fp,
        };
        if !required_missing {
            if let (Some(key), Ok(pointer)) = (key, m.read_u64(out)) {
                if pointer != 0 {
                    slot86_early_memo_put(
                        key.clone(),
                        Slot86EarlyMemoEntry {
                            pointer,
                            handle: GraphicsHandle::NULL,
                            root: root_fp,
                            layout: layout_fp,
                            used_digest: None,
                        },
                    );
                }
            }
        }
    }
    result
}

/// Exact-repeat lookup: on a validated hit, AddRefs the stored
/// object under the Objects lock (the lock is dropped before the
/// guest write, as at the exact-cache site), writes its pointer to
/// `out`, replays its used-pipeline note if any, and returns
/// `Ok(true)`. Every miss -- no entry, fingerprint mismatch, stale
/// or mismatched object, exhausted reference count -- returns
/// `Ok(false)` so the caller falls through to the existing path.
fn slot86_early_memo_try_hit(
    objects: &Mutex<Objects>,
    key: &[u8],
    device_ptr: u64,
    parsed: &crate::pipeline_stream::PipelineStream,
    m: &mut GuestMemory,
    out: u64,
) -> Result<bool, ExitReason> {
    let Some(entry) = slot86_early_memo_get(key) else {
        return Ok(false);
    };
    if let Some(required) = &entry.layout {
        if slot86_early_layout_fp(m, parsed).as_ref() != Some(required) {
            return Ok(false);
        }
    }
    let bumped = {
        let mut o = objects.lock().map_err(|_| FAULT)?;
        if let Some(required) = entry.root {
            if slot86_early_root_fp_current(&o, device_ptr, parsed) != required {
                return Ok(false);
            }
        }
        o.0.len() < PHOENIX_CXXIII_MAX_COM_OBJECTS
            && match o.0.get_mut(&entry.pointer) {
                Some(obj)
                    if obj.parent == Some(device_ptr)
                        && if entry.handle != GraphicsHandle::NULL {
                            obj.kind == Kind::Rdna2Pipeline && obj.handle == entry.handle
                        } else {
                            (obj.kind == Kind::DxilPipeline && obj.handle == GraphicsHandle::NULL)
                                || obj.kind == Kind::Rdna2Pipeline
                        } =>
                {
                    match obj.references.checked_add(1) {
                        Some(next) => {
                            obj.references = next;
                            true
                        }
                        None => false,
                    }
                }
                _ => false,
            }
    };
    if !bumped {
        return Ok(false);
    }
    m.write_u64(out, entry.pointer)
        .map_err(ExitReason::MemoryFault)?;
    if let Some(digest) = entry.used_digest {
        slot86_note_used_digest(digest);
    }
    Ok(true)
}

/// Version byte prepended to every v2 PSO content key (pipeline
/// cache, compile dedup, and the used-pipelines identity). Version 1
/// copied the raw vertex/pixel codes into each key preimage and
/// appended `format!("{abi:?}")` to the ABI encoding; version 2
/// composes keys from per-stage SHA-256 code digests plus the
/// small-field encodings below (the field-for-field ABI encoding is
/// complete for the current `GraphicsAbi`, so the Debug tail was
/// redundant; bump this byte whenever `GraphicsAbi` or `PipelineSpec`
/// gains a field the encoders below do not yet cover). The equality
/// relation is unchanged -- identical inputs still produce identical
/// keys and distinct inputs still differ (up to SHA-256 collision,
/// the same trust the v1 outer digest already required) -- but the
/// key bytes themselves change: in-process caches simply miss once,
/// and persisted used-pipeline digests from v1 no longer match (the
/// priority hint is lost fail-open; the file is rewritten under the
/// v2 domain). This does not touch the bake/classification BLAKE3
/// domain, which hashes the raw guest container.
const SLOT86_PSO_KEY_VERSION: u8 = 2;

/// SHA-256 of one derived stage code, computed once per creation and
/// shared by the pipeline-cache key, the compile-dedup key, and the
/// used-pipelines identity -- replacing three copies of the code
/// bytes (and two further full SHA-256 passes over them) with one
/// pass and two 32-byte digests.
fn slot86_code_digest(code: &[u8]) -> Vec<u8> {
    crate::graphics::graphics_cache_digest(code)
}

// Consecutive state variants can share either linked stage. A weak hint
// keeps no shader bytes alive and requires no cross-thread cache lock.
thread_local! {
    static SLOT86_LAST_SNAPSHOT: std::cell::RefCell<std::sync::Weak<Slot86DeferredRetrySnapshot>> =
        const { std::cell::RefCell::new(std::sync::Weak::new()) };
}

fn slot86_matching_digests(vertex: &[u8], pixel: &[u8]) -> (Option<Vec<u8>>, Option<Vec<u8>>) {
    let Some(last) = SLOT86_LAST_SNAPSHOT.with_borrow(std::sync::Weak::upgrade) else {
        return (None, None);
    };
    (
        (last.vertex_code.as_slice() == vertex).then(|| last.vertex_code_digest.clone()),
        (last.pixel_code.as_slice() == pixel).then(|| last.pixel_code_digest.clone()),
    )
}

fn slot86_pso_cache_u32(key: &mut Vec<u8>, value: u32) {
    key.extend_from_slice(&value.to_le_bytes());
}

fn slot86_pso_cache_usize(key: &mut Vec<u8>, value: usize) {
    key.extend_from_slice(&(value as u64).to_le_bytes());
}

fn slot86_pso_cache_bytes(key: &mut Vec<u8>, bytes: &[u8]) {
    slot86_pso_cache_usize(key, bytes.len());
    key.extend_from_slice(bytes);
}

fn slot86_pso_cache_bool(key: &mut Vec<u8>, value: bool) {
    key.push(u8::from(value));
}

// Record encoding mirrors `phoenix_v44_cache_record` in
// `phoenix_v44_parts/plan_cache.rs` field-for-field.
fn slot86_pso_cache_record(key: &mut Vec<u8>, record: &crate::cci::NativeRecordCensus) {
    slot86_pso_cache_bytes(key, record.slot.as_bytes());
    slot86_pso_cache_usize(key, record.code_offset);
    slot86_pso_cache_usize(key, record.code_size);
    slot86_pso_cache_bool(key, record.wave32);
    slot86_pso_cache_u32(key, record.root_count);
    slot86_pso_cache_u32(key, record.resource_count);
    slot86_pso_cache_usize(key, record.roots.len());
    for r in &record.roots {
        slot86_pso_cache_u32(key, r.kind);
        slot86_pso_cache_u32(key, r.table_offset_dwords);
        slot86_pso_cache_u32(key, r.words);
        slot86_pso_cache_u32(key, r.register);
        key.push(r.user_data);
        key.push(r.root_slot);
    }
    slot86_pso_cache_usize(key, record.used.len());
    for u in &record.used {
        key.push(u.kind);
        key.push(u.root_kind);
        slot86_pso_cache_u32(key, u.table_offset_dwords);
        slot86_pso_cache_u32(key, u.register);
        slot86_pso_cache_u32(key, u.stride);
        key.push(u.descriptor_words);
        key.push(u.user_data);
        key.push(u.root_slot);
    }
    slot86_pso_cache_u32(key, record.vgprs);
}

// ABI encoding mirrors `phoenix_v44_cache_abi` in
// `phoenix_v44_parts/plan_cache.rs` field-for-field (all eight
// `GraphicsAbi` fields). The former derived-`Debug` tail is gone in
// key version 2 (see `SLOT86_PSO_KEY_VERSION`): bump that byte when
// `GraphicsAbi` gains a field so a new field cannot silently collide.
fn slot86_pso_cache_abi(key: &mut Vec<u8>, abi: &xenora_shader::GraphicsAbi) {
    use xenora_shader::{InputRate, VertexFormat};
    slot86_pso_cache_usize(key, abi.vertex_buffers.len());
    for b in &abi.vertex_buffers {
        key.push(b.slot);
        slot86_pso_cache_u32(key, b.stride);
        key.push(match b.step_rate {
            InputRate::PerVertex => 0,
            InputRate::PerInstance => 1,
        });
    }
    slot86_pso_cache_usize(key, abi.vertex_attributes.len());
    for a in &abi.vertex_attributes {
        key.push(a.vgpr);
        key.push(a.buffer);
        slot86_pso_cache_u32(key, a.offset);
        key.push(match a.format {
            VertexFormat::Float32 => 0,
            VertexFormat::Float32x2 => 1,
            VertexFormat::Float32x3 => 2,
            VertexFormat::Float32x4 => 3,
            VertexFormat::Uint32 => 4,
            VertexFormat::Uint32x2 => 5,
            VertexFormat::Uint32x3 => 6,
            VertexFormat::Uint32x4 => 7,
            VertexFormat::Unorm8x4 => 8,
            VertexFormat::Uint8x4 => 9,
            VertexFormat::Snorm8x4 => 10,
            VertexFormat::Sint8x4 => 11,
        });
    }
    slot86_pso_cache_usize(key, abi.constant_buffers.len());
    for c in &abi.constant_buffers {
        key.push(c.slot);
        slot86_pso_cache_u32(key, c.size);
    }
    slot86_pso_cache_usize(key, abi.scalar_constants.len());
    for c in &abi.scalar_constants {
        key.push(c.sgpr);
        key.push(c.slot);
        slot86_pso_cache_u32(key, c.word);
    }
    slot86_pso_cache_usize(key, abi.scalar_buffers.len());
    for b in &abi.scalar_buffers {
        key.push(b.sgpr);
        key.push(b.slot);
    }
    slot86_pso_cache_bytes(key, &abi.indexed_cbvs);
    slot86_pso_cache_usize(key, abi.texture_bindings.len());
    for t in &abi.texture_bindings {
        key.push(t.resource);
        key.push(t.sampler);
        key.push(t.texture);
        key.push(t.sampler_index);
    }
    slot86_pso_cache_usize(key, abi.descriptor_origin_slots.len());
    for &(a, b, c) in &abi.descriptor_origin_slots {
        key.push(a);
        key.push(b);
        key.push(c);
    }
}

fn slot86_pso_cache_spec(key: &mut Vec<u8>, spec: &crate::graphics_pipeline::PipelineSpec) {
    slot86_pso_cache_abi(key, &spec.abi);
    key.push(spec.render_targets.count);
    for format in spec.render_targets.formats {
        slot86_pso_cache_u32(key, format);
    }
    slot86_pso_cache_u32(key, spec.sample.count);
    slot86_pso_cache_u32(key, spec.sample.quality);
    slot86_pso_cache_u32(key, spec.sample_mask);
    slot86_pso_cache_u32(key, spec.topology.raw());
    let r = &spec.rasterizer;
    key.push(r.fill_mode);
    key.push(r.cull_mode);
    slot86_pso_cache_bool(key, r.front_counter_clockwise);
    slot86_pso_cache_u32(key, r.depth_bias.cast_unsigned());
    slot86_pso_cache_u32(key, r.depth_bias_clamp.to_bits());
    slot86_pso_cache_u32(key, r.slope_scaled_depth_bias.to_bits());
    slot86_pso_cache_bool(key, r.depth_clip_enable);
    slot86_pso_cache_bool(key, r.multisample_enable);
    slot86_pso_cache_bool(key, r.antialiased_line_enable);
    slot86_pso_cache_u32(key, r.forced_sample_count);
    key.push(r.conservative_raster);
    let b = &spec.blend;
    slot86_pso_cache_bool(key, b.alpha_to_coverage);
    slot86_pso_cache_bool(key, b.independent_blend);
    for t in &b.targets {
        slot86_pso_cache_bool(key, t.blend_enable);
        slot86_pso_cache_bool(key, t.logic_op_enable);
        key.push(t.src_blend);
        key.push(t.dest_blend);
        key.push(t.blend_op);
        key.push(t.blend_op_alpha);
        key.push(t.logic_op);
        key.push(t.write_mask);
    }
    slot86_pso_cache_u32(key, spec.depth_format);
}

/// `slot86_pso_cache_spec` as standalone bytes. Creation encodes the
/// same spec into the pipeline cache key and (on a hit or success) the
/// used-pipelines identity; the two former call sites each re-encoded
/// every ABI vector, so the encoding is now done once per attempt and
/// shared. Byte-identical to the former inline encoding by
/// construction (same writer, same field order).
fn slot86_pso_cache_spec_bytes(spec: &crate::graphics_pipeline::PipelineSpec) -> Vec<u8> {
    let mut key = Vec::new();
    slot86_pso_cache_spec(&mut key, spec);
    key
}

/// Numeric census records as they appear in both content keys:
/// length prefix, then one `slot86_pso_cache_record` per program.
/// Shared like `slot86_pso_cache_spec_bytes`.
fn slot86_pso_cache_records_bytes(numeric: &[crate::cci::PhoenixV3Program]) -> Vec<u8> {
    let mut key = Vec::new();
    slot86_pso_cache_usize(&mut key, numeric.len());
    for program in numeric {
        slot86_pso_cache_record(&mut key, &program.record);
    }
    key
}

/// Keep the single-program extraction alive even if another creation evicts it.
/// The admitted length is local to this attempt, just like Vec::truncate.
struct Slot86AdmittedProgram {
    programs: Arc<[crate::cci::PhoenixV3Program]>,
    len: usize,
}

impl Slot86AdmittedProgram {
    fn code(&self) -> &[u8] {
        let code = &self.programs[0].code;
        &code[..self.len.min(code.len())]
    }
}

fn slot86_record_only(program: &crate::cci::PhoenixV3Program) -> crate::cci::PhoenixV3Program {
    crate::cci::PhoenixV3Program {
        record: program.record.clone(),
        code: Vec::new(),
    }
}

/// Exact content key for the native creation selected below, or `None`
/// when that selection would not create a pipeline at all (the V36
/// branch's env/root/depth gates), so a cache hit can never turn an
/// attempt that fails today into a success. The branch conditions
/// mirror the `native_outcome` selection in
/// `slot86_create_pipeline_state` exactly.
fn slot86_pipeline_cache_key(
    state_token: usize,
    device: GraphicsHandle,
    vertex_digest: &[u8],
    pixel_digest: &[u8],
    numeric: &[crate::cci::PhoenixV3Program],
    spec_bytes: &[u8],
    records_bytes: &[u8],
    v36_root: Option<GraphicsHandle>,
    depth_stencil: Option<([u32; 2], [u32; 7])>,
) -> Option<Vec<u8>> {
    let path: u8 = if numeric.len() == 2 && numeric.iter().any(|p| !p.record.wave32) {
        if std::env::var_os("XENORA_PHOENIX_V36_GRAPHICS").is_some_and(|v| v == "1")
            && numeric.iter().all(|p| !p.record.wave32)
            && v36_root.is_some()
            && depth_stencil.is_some()
        {
            2
        } else {
            return None;
        }
    } else if numeric.len() == 2 && numeric.iter().any(|p| !p.record.roots.is_empty()) {
        1
    } else {
        0
    };
    let mut key = Vec::new();
    key.push(SLOT86_PSO_KEY_VERSION);
    slot86_pso_cache_usize(&mut key, state_token);
    key.extend_from_slice(&device.to_u64().to_le_bytes());
    slot86_pso_cache_bytes(&mut key, vertex_digest);
    slot86_pso_cache_bytes(&mut key, pixel_digest);
    key.extend_from_slice(spec_bytes);
    key.push(path);
    key.extend_from_slice(records_bytes);
    if path == 2 {
        key.extend_from_slice(&v36_root.unwrap().to_u64().to_le_bytes());
        let (depth, stencil) = depth_stencil.unwrap();
        for value in depth.iter().chain(stencil.iter()) {
            slot86_pso_cache_u32(&mut key, *value);
        }
    }
    Some(crate::graphics::graphics_cache_digest(&key))
}

/// SLOT86_COMPILE_DEDUP: shed-only dedup key for background prewarm
/// compiles, covering exactly the inputs the selected compile branch
/// consumes -- not the whole guest `PipelineSpec`. The full-spec
/// `slot86_pipeline_cache_key` above is the interchangeability key
/// (sync reuse returns the very same COM object, promotion memoizes
/// under it), so it must keep splitting on every field that reaches
/// the stored entry. This key has the weaker job of deciding whether
/// a creation-time background compile would merely duplicate an
/// already-compiled pipeline: branch-selected consumed inputs only.
///
/// Measured motivation (wr102 log): 50,133 successful native
/// creations (`[PHOENIX-V44-PSO]`) over 50,496 deferred guest
/// creations spanning 116 distinct (VS, PS) census pairs, 283
/// distinct (fetch-ABI, color-format) tuples, and 14 root
/// signatures; 46,263 of 50,132 consecutive creation pairs share
/// the identical fetch ABI and color. The full-spec key splits
/// those repeats on fields the compile never reads: sample
/// quality/mask (V44 gates them to constants), rasterizer fields
/// (gated to constants, or unconsumed cull/front-face), topology
/// and depth/stencil words on the V44 branch (stored in the entry
/// plan, never passed to its compiler), render-target formats
/// beyond the active count, and blend targets/fields beyond each
/// active attachment's consumed bytes (`attachment_blend`). Each
/// repeat therefore re-ran a full compile at creation, parked its
/// handle, and fed `[SLOT86-PARKED-EVICT]` (46,043 lines) against
/// 5 promotions.
///
/// Shedding by this key cannot change semantics: it gates only
/// creation-time (non-priority) prewarm enqueues in
/// `slot86_prewarm_try_enqueue`. A shed handle keeps its snapshot;
/// its first bind enqueues on the priority lane (which bypasses
/// the succeeded memo) and compiles fresh from its own snapshot,
/// exactly as a never-prewarmed handle does today. Priority,
/// screen, and used-pipeline enqueues are exempt from the shed;
/// failures are never recorded. Branch selection mirrors
/// `slot86_pipeline_cache_key` and, for path 2, the V44-explicit
/// opt-in inside `phoenix_v36_create_graphics_pipeline` (env read
/// at creation, as that key already does for the V36 env gate; the
/// envs are process-static in practice).
fn slot86_compile_dedup_key(
    state_token: usize,
    device: GraphicsHandle,
    vertex_digest: &[u8],
    pixel_digest: &[u8],
    spec: &crate::graphics_pipeline::PipelineSpec,
    numeric: &[crate::cci::PhoenixV3Program],
    v36_root: Option<GraphicsHandle>,
    depth_stencil: Option<([u32; 2], [u32; 7])>,
) -> Option<Vec<u8>> {
    let path: u8 = if numeric.len() == 2 && numeric.iter().any(|p| !p.record.wave32) {
        if !(std::env::var_os("XENORA_PHOENIX_V36_GRAPHICS").is_some_and(|v| v == "1")
            && numeric.iter().all(|p| !p.record.wave32)
            && v36_root.is_some()
            && depth_stencil.is_some())
        {
            return None;
        }
        2
    } else if numeric.len() == 2 && numeric.iter().any(|p| !p.record.roots.is_empty()) {
        1
    } else {
        0
    };
    let mut key = Vec::new();
    key.push(SLOT86_PSO_KEY_VERSION);
    slot86_pso_cache_usize(&mut key, state_token);
    key.extend_from_slice(&device.to_u64().to_le_bytes());
    key.push(path);
    slot86_pso_cache_bytes(&mut key, vertex_digest);
    slot86_pso_cache_bytes(&mut key, pixel_digest);
    match path {
        2 => {
            // Both V36 sub-branches consume the census records (plan
            // derivation / direct-root selection) and the root
            // signature; keep the root handle (14 distinct root
            // objects in the wr102 run, so it barely splits).
            slot86_pso_cache_usize(&mut key, numeric.len());
            for program in numeric {
                slot86_pso_cache_record(&mut key, &program.record);
            }
            key.extend_from_slice(&v36_root.unwrap().to_u64().to_le_bytes());
            slot86_pso_cache_abi(&mut key, &spec.abi);
            // Mirrors the branch in `phoenix_v36_create_graphics_pipeline`:
            // the opt-in covers vertex-buffer shapes, and an extended ABI
            // (textures, scalars or constant buffers) is routed to V44
            // regardless of the opt-in because V36 cannot compile it.
            let v44_branch = !spec.abi.scalar_constants.is_empty()
                || !spec.abi.scalar_buffers.is_empty()
                || !spec.abi.constant_buffers.is_empty()
                || !spec.abi.texture_bindings.is_empty()
                || (std::env::var_os("XENORA_PHOENIX_V44_EXPLICIT")
                    .is_some_and(|v| v == "1")
                    && !spec.abi.vertex_buffers.is_empty());
            slot86_pso_cache_bool(&mut key, v44_branch);
            if !v44_branch {
                // The generic V36 compiler takes the topology; the
                // V44 compiler does not (it is only stored in the
                // entry plan, which a bind-time compile rebuilds).
                slot86_pso_cache_u32(&mut key, spec.topology.raw());
            }
            slot86_pso_cache_usize(&mut key, spec.render_targets.active().len());
            for (index, format) in spec.render_targets.active().iter().enumerate() {
                slot86_pso_cache_u32(&mut key, *format);
                match crate::graphics_pipeline::attachment_blend(&spec.blend, index) {
                    Some(bytes) => {
                        key.push(1);
                        key.extend_from_slice(&bytes);
                    }
                    None => key.push(0),
                }
            }
            slot86_pso_cache_u32(&mut key, spec.depth_format);
        }
        1 => {
            // V27 direct: derived ABI + plan are a function of the
            // base ABI and both census records (see
            // `phoenix_v27_create_direct_pipeline`).
            slot86_pso_cache_abi(&mut key, &spec.abi);
            slot86_pso_cache_usize(&mut key, numeric.len());
            for program in numeric {
                slot86_pso_cache_record(&mut key, &program.record);
            }
        }
        _ => {
            // `create_rdna2_pipeline_from_native` consumes only the
            // device, both codes, and the ABI; the census records
            // are not inputs to it.
            slot86_pso_cache_abi(&mut key, &spec.abi);
        }
    }
    Some(crate::graphics::graphics_cache_digest(&key))
}

// SLOT86_RETRY_ON_BIND: first-use retry of a deferred pipeline, adapted
// from larp `pipeline/make.rs` `ready()`. Larp never drops a merely-still-
// being-made pipeline without asking again (its `ready` waits within a
// shared 500 ms-per-frame budget, with lasting -- compute/bake -- pipelines
// protected past that budget by a banked wait, and unbounded watchdog-fed
// waits where the title's watchdog is fed). Xenora has no title-frame
// counter reachable here, so "being made" is tracked by the retry
// registry's `in_flight` claim: a deferred snapshot is queued for
// background prewarm compilation at creation (`SLOT86_PREWARM_POOL`
// below), and a pipeline that reached native compilation at creation
// and was refused there (no backend installed yet, a transient backend
// refusal, an env gate off at creation) keeps an owned snapshot of
// every input that compilation selection needs. Binding it on a list
// promotes a landed prewarm compile, or -- when no compile is in
// flight yet -- queues the snapshot on the prewarm priority lane from
// the binding thread and returns `RefusedRecent`, so the caller's
// bounded wait in `dxil.rs` polls for the worker's result instead of
// this thread compiling. No native compilation ever runs on the
// binding (guest) thread in this path: peer evidence (Palmetto §15)
// ties synchronous host PSO creation on title threads to a frozen or
// stalled running graph, and Xenora's compiles additionally queue
// behind the bounded PSO compile gate (`with_bounded_pso_compile` in
// `graphics/pipelines.rs`; its pure-translation phase is
// bounded-parallel, while the Metal library compile on a cache miss
// and archive-miss pipeline builds stay serialized/bounded inside
// `xenora-metal`) plus the graphics lock, so an inline compile at
// first bind could park the title thread for the whole queue ahead of
// it. The wait-with-budget at
// first bind lives in `dxil.rs` (10 s grace/lasting/screen, 25/10 ms
// tightened ordinary waits), where the deadline is already per-class.
// Success promotes the same COM object in place to
// `Rdna2Pipeline` (exactly-once Release/destroy keep working) and binds
// normally; failure drops the bind exactly as today, with the reason in
// the drop trace. Shapes that never reached a compilable (code, spec)
// pair -- single-stage/mesh streams, containers the frontend does not
// admit, rejected layout/state, compute descriptors (no executable
// compute pipeline path exists to retry into) -- are permanently refused
// and never retry, mirroring larp's made-as-`None` (refused) vs not-yet-
// made distinction. The dedup cache above is preserved: a successful
// retry is inserted under its creation cache key, and failures are never
// memoized there. One ownership limit is kept from that cache's contract:
// a retry always compiles a fresh native pipeline for its own COM object
// instead of borrowing a cached identical pipeline's graphics handle,
// because two COM objects over one handle would let the first final
// Release destroy the pipeline under the second.
use std::time::{Duration, Instant};

/// Per-pipeline timestamp guard: after a failed retry compile (on a
/// prewarm worker), binds within this interval drop without queueing
/// a new compile (larp's same-frame `SkipInFlight` for a pipeline that
/// just missed its budgeted wait). The first bind retry is never
/// guarded -- creation's failure does not start the guard. This guard
/// is now the only bind-side pacing for retry compiles: the former
/// shared 500 ms/window budget (and lasting bank) gated inline
/// compiles on the binding thread, and with compiles moved to the
/// prewarm pool the per-bind stall is bounded by the `dxil.rs` wait
/// budgets instead, while worker throughput is naturally bounded by
/// the pool size and the bounded compile gates downstream (loader
/// permits for translation, serial library compile on miss, miss-build
/// permits for driver compiles).
const SLOT86_RETRY_GUARD: Duration = Duration::from_millis(250);
/// Lasting classification follows larp `lasting()` in
/// `pipeline/make.rs`: a compute pipeline, or a pipeline one of whose
/// shaders is a bake pixel shader. The class still matters for the
/// `dxil.rs` bind-wait budget (lasting binds keep the long wait) and
/// for parked-handle eviction exemption below; it no longer draws on
/// a retry-spend bank, because no retry compile runs on the binding
/// thread any more. See `slot86_retry_is_lasting` for the hash-domain
/// caveat that applies to the bake half of the test.
/// Larp `BAKE_PIXEL_SHADERS` (`draw.rs`): the pixel shaders of the
/// title's one-time decoration bake, env-BRDF/area-light/hair phase LUT
/// integration, and decoration blends. Values are the first eight bytes
/// of each container's BLAKE3, exactly as larp records `Shader.hash`
/// (the first 16 hex digits of `blake3::hash(container)`; here as the
/// big-endian `u64` those hex digits spell, matching the first eight
/// digest bytes).
const SLOT86_BAKE_PIXEL_SHADERS: [u64; 12] = [
    // PS_BakeDecorations_*
    0xc0a7_fe77_b186_2e10,
    0x0d15_75a3_96df_e513,
    0xb7cf_d8dd_a91e_bb6b,
    0x2809_67ad_158c_ee0b,
    // PS_DecorationBlend_*
    0xfcee_6129_43c0_08e0,
    0xd126_bcae_5d5d_8d26,
    // One-time env BRDF / area light / hair phase LUT integration.
    0xa467_d848_ace5_810d,
    0x8992_ac65_c3b6_b5eb,
    0xf9b6_e272_8e06_28b0,
    0x1b86_ffad_d1d7_0850,
    0x8919_e24c_5ce2_816a,
    0x2a0d_503b_a053_2798,
];

/// Whether the first eight BLAKE3 bytes of a pixel container name one
/// of the bake shaders above.
fn slot86_bake_pixel_hash(first_eight: &[u8; 8]) -> bool {
    SLOT86_BAKE_PIXEL_SHADERS.contains(&u64::from_be_bytes(*first_eight))
}

/// Larp's `lasting()` classification for a retry snapshot:
/// `is_compute_descriptor || pixel container is a bake shader`.
///
/// Hash-domain caveat, load-bearing: larp's constants above are BLAKE3
/// over the raw guest shader *container* bytes. Xenora has no bake
/// detection of its own, and neither of its existing shader identities
/// lives in that domain: the pipeline cache key above is exact content
/// bytes (no hash at all), and `phoenix_v70_identity` is a
/// `DefaultHasher` (SipHash) over the frontend-derived vertex+pixel
/// *code* pair, kept for diagnostics only. The loader does depend on
/// `sha2`, but SHA-256 is a different domain again and would never match
/// these constants. Nor would hashing this snapshot's `pixel_code`
/// under any algorithm: that is the frontend-extracted native program,
/// not the container larp hashes. So the classification hashes the raw
/// guest pixel container blob with the small local BLAKE3 below (no new
/// dependency; `slot86_blake3` is pinned by known-answer tests against
/// the reference crate's vectors, and should be replaced if a `blake3`
/// dependency is ever admitted). The match then holds exactly when the
/// container bytes Xenora read from the guest stream are the bytes
/// larp hashed -- the same guest subobject payload in both loaders --
/// and the classification is otherwise simply false (ordinary 500 ms
/// path), never a false lasting positive.
fn slot86_retry_is_lasting(is_compute_descriptor: bool, pixel_container: &[u8]) -> bool {
    if is_compute_descriptor {
        return true;
    }
    let hash = slot86_blake3(pixel_container);
    let mut first_eight = [0u8; 8];
    first_eight.copy_from_slice(&hash[..8]);
    slot86_bake_pixel_hash(&first_eight)
}

// SLOT86_LASTING_MEMO: memoize the bake half of `slot86_retry_is_lasting`
// by the pixel container's `(stage, blob)` SHA-256 digest (the step-1
// digest the ingestion loop already computed for the numeric/authored
// caches, so the memo key costs no extra hash pass). The enumeration
// re-creates the same few hundred containers tens of thousands of
// times; without the memo every creation paid a full BLAKE3 over the
// raw pixel container before the sharing-map peek could even be
// consulted. Bounded at 1024 entries; eviction removes the
// lexicographically-first *non-lasting* entry and never a lasting
// one (there are at most twelve bake containers, plus compute
// descriptors memoized under their pixel digest), so a memo miss in
// the eviction fallback below can never lose a lasting=true: a true
// entry, once recorded, is retained. A poisoned lock degrades to a
// plain recompute, exactly as the numeric cache treats its lock.
const SLOT86_LASTING_MEMO_MAX: usize = 1024;

static SLOT86_LASTING_MEMO: Mutex<BTreeMap<Vec<u8>, bool>> = Mutex::new(BTreeMap::new());

fn slot86_lasting_memo_get(digest: &[u8]) -> Option<bool> {
    match SLOT86_LASTING_MEMO.lock() {
        Ok(memo) => memo.get(digest).copied(),
        Err(_) => None,
    }
}

/// `slot86_retry_is_lasting` memoized by `pixel_digest` (the SHA-256
/// `(stage, blob)` digest of the pixel container, when the caller has
/// one). The classification itself is unchanged and still hashes the
/// raw container with BLAKE3 on a memo miss -- the digest is only the
/// memo key, never a lasting-domain input.
fn slot86_retry_is_lasting_memoized(
    is_compute_descriptor: bool,
    pixel_container: &[u8],
    pixel_digest: Option<&[u8]>,
) -> bool {
    if is_compute_descriptor {
        return true;
    }
    let Some(digest) = pixel_digest else {
        return slot86_retry_is_lasting(false, pixel_container);
    };
    if let Some(lasting) = slot86_lasting_memo_get(digest) {
        return lasting;
    }
    let lasting = slot86_retry_is_lasting(false, pixel_container);
    if let Ok(mut memo) = SLOT86_LASTING_MEMO.lock() {
        if !memo.contains_key(digest) {
            while memo.len() >= SLOT86_LASTING_MEMO_MAX {
                let victim = memo
                    .iter()
                    .find(|(_, value)| !**value)
                    .map(|(key, _)| key.clone());
                match victim {
                    Some(key) => {
                        memo.remove(&key);
                    }
                    // Every entry is lasting (unreachable in
                    // practice: at most twelve bake containers);
                    // fall back to plain lexicographic eviction.
                    None => {
                        memo.pop_first();
                    }
                }
            }
            memo.insert(digest.to_vec(), lasting);
        }
    }
    lasting
}

/// Screen/fullscreen-pass classification for a retry snapshot
/// (macbox `screen` lane, pipeline research P1-4): a graphics
/// pipeline that is presented full-screen -- it has a vertex shader,
/// declares no vertex input layout, attaches no depth, and is not a
/// mesh/amplification pipeline. These passes sit on the present path:
/// the render thread blocks on their first bind, so they must never
/// be burst-tightened to the short bind waits ordinary pipelines get
/// after startup grace (see `dxil_bind_wait_budget` in `dxil.rs`,
/// where the screen class keeps the lasting long wait), and their
/// background prewarm runs on a dedicated normal-QoS worker ahead of
/// the priority lane (see SLOT86_PREWARM_POOL below) instead of
/// behind UTILITY-QoS creation-only compiles -- a UTILITY compile the
/// render thread waits on is a priority inversion.
///
/// The test is deliberately conjunctive and structural: any vertex
/// input element (an input-layout subobject with a non-zero element
/// count, or a derived spec carrying vertex buffers/attributes), any
/// depth format, a mesh/amplification subobject, or a missing vertex
/// shader each disqualify the pipeline. A false negative only loses
/// the exemption; a false positive would let an ordinary pipeline
/// park a bind for the long wait. The pixel shader is not required
/// here: the classification describes the pass shape, and both
/// snapshot sites are in any case only reachable for vertex+pixel
/// streams (mesh and single-stage streams return earlier).
fn slot86_retry_is_screen(
    has_vertex_shader: bool,
    is_mesh: bool,
    has_vertex_input_layout: bool,
    depth_format: u32,
) -> bool {
    has_vertex_shader && !is_mesh && !has_vertex_input_layout && depth_format == 0
}

// SLOT86_BLAKE3: the unkeyed BLAKE3 compression/tree construction from
// the BLAKE3 specification, restricted to one-shot hashing of a byte
// slice (the only shape the bake classification needs). Larp computes
// the same function with the `blake3` crate; Xenora's loader has no
// such dependency and this file must not grow one for a first-eight-
// bytes classification, so the construction is spelled out here and
// pinned by known-answer tests in `pso_tests` (including empty,
// single-block, chunk-boundary, and multi-chunk tree inputs).
const SLOT86_B3_IV: [u32; 8] = [
    0x6A09_E667,
    0xBB67_AE85,
    0x3C6E_F372,
    0xA54F_F53A,
    0x510E_527F,
    0x9B05_688C,
    0x1F83_D9AB,
    0x5BE0_CD19,
];
const SLOT86_B3_MSG_SCHEDULE: [[usize; 16]; 7] = [
    [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15],
    [2, 6, 3, 10, 7, 0, 4, 13, 1, 11, 12, 5, 9, 14, 15, 8],
    [3, 4, 10, 12, 13, 2, 7, 14, 6, 5, 9, 0, 11, 15, 8, 1],
    [10, 7, 12, 9, 14, 3, 13, 15, 4, 0, 11, 2, 5, 8, 1, 6],
    [12, 13, 9, 11, 15, 10, 14, 8, 7, 2, 5, 3, 0, 1, 6, 4],
    [9, 14, 11, 5, 8, 12, 15, 1, 13, 3, 0, 10, 2, 6, 4, 7],
    [11, 15, 5, 0, 1, 9, 8, 6, 14, 10, 2, 12, 3, 4, 7, 13],
];
const SLOT86_B3_CHUNK_START: u32 = 1 << 0;
const SLOT86_B3_CHUNK_END: u32 = 1 << 1;
const SLOT86_B3_PARENT: u32 = 1 << 2;
const SLOT86_B3_ROOT: u32 = 1 << 3;

fn slot86_b3_g(state: &mut [u32; 16], a: usize, b: usize, c: usize, d: usize, x: u32, y: u32) {
    state[a] = state[a].wrapping_add(state[b]).wrapping_add(x);
    state[d] = (state[d] ^ state[a]).rotate_right(16);
    state[c] = state[c].wrapping_add(state[d]);
    state[b] = (state[b] ^ state[c]).rotate_right(12);
    state[a] = state[a].wrapping_add(state[b]).wrapping_add(y);
    state[d] = (state[d] ^ state[a]).rotate_right(8);
    state[c] = state[c].wrapping_add(state[d]);
    state[b] = (state[b] ^ state[c]).rotate_right(7);
}

/// BLAKE3 compress; returns all sixteen output words. The chaining
/// value is the first eight (`state[i] ^ state[i + 8]`).
fn slot86_b3_compress(
    cv: &[u32; 8],
    block: &[u8; 64],
    counter: u64,
    block_len: u32,
    flags: u32,
) -> [u32; 16] {
    let mut msg = [0u32; 16];
    for (i, word) in msg.iter_mut().enumerate() {
        *word = u32::from_le_bytes([
            block[4 * i],
            block[4 * i + 1],
            block[4 * i + 2],
            block[4 * i + 3],
        ]);
    }
    let mut state = [
        cv[0],
        cv[1],
        cv[2],
        cv[3],
        cv[4],
        cv[5],
        cv[6],
        cv[7],
        SLOT86_B3_IV[0],
        SLOT86_B3_IV[1],
        SLOT86_B3_IV[2],
        SLOT86_B3_IV[3],
        counter as u32,
        (counter >> 32) as u32,
        block_len,
        flags,
    ];
    for schedule in SLOT86_B3_MSG_SCHEDULE {
        slot86_b3_g(&mut state, 0, 4, 8, 12, msg[schedule[0]], msg[schedule[1]]);
        slot86_b3_g(&mut state, 1, 5, 9, 13, msg[schedule[2]], msg[schedule[3]]);
        slot86_b3_g(&mut state, 2, 6, 10, 14, msg[schedule[4]], msg[schedule[5]]);
        slot86_b3_g(&mut state, 3, 7, 11, 15, msg[schedule[6]], msg[schedule[7]]);
        slot86_b3_g(&mut state, 0, 5, 10, 15, msg[schedule[8]], msg[schedule[9]]);
        slot86_b3_g(
            &mut state,
            1,
            6,
            11,
            12,
            msg[schedule[10]],
            msg[schedule[11]],
        );
        slot86_b3_g(
            &mut state,
            2,
            7,
            8,
            13,
            msg[schedule[12]],
            msg[schedule[13]],
        );
        slot86_b3_g(
            &mut state,
            3,
            4,
            9,
            14,
            msg[schedule[14]],
            msg[schedule[15]],
        );
    }
    let mut out = [0u32; 16];
    for i in 0..8 {
        out[i] = state[i] ^ state[i + 8];
        out[i + 8] = state[i + 8] ^ cv[i];
    }
    out
}

fn slot86_b3_words_to_bytes(words: &[u32; 8]) -> [u8; 32] {
    let mut bytes = [0u8; 32];
    for (i, word) in words.iter().enumerate() {
        bytes[4 * i..4 * i + 4].copy_from_slice(&word.to_le_bytes());
    }
    bytes
}

/// One chunk or parent node just before the ROOT choice: a chaining
/// value normally, or root output bytes when flagged ROOT.
struct Slot86B3Output {
    input_cv: [u32; 8],
    block: [u8; 64],
    block_len: u32,
    counter: u64,
    flags: u32,
}

impl Slot86B3Output {
    fn chaining_value(&self) -> [u8; 32] {
        let out = slot86_b3_compress(
            &self.input_cv,
            &self.block,
            self.counter,
            self.block_len,
            self.flags,
        );
        slot86_b3_words_to_bytes(out[..8].try_into().expect("eight-word prefix"))
    }

    fn root_hash(&self) -> [u8; 32] {
        // Only a zero-counter node reaches root position (a lone chunk,
        // or a parent node), matching the reference construction.
        debug_assert_eq!(self.counter, 0);
        let out = slot86_b3_compress(
            &self.input_cv,
            &self.block,
            self.counter,
            self.block_len,
            self.flags | SLOT86_B3_ROOT,
        );
        slot86_b3_words_to_bytes(out[..8].try_into().expect("eight-word prefix"))
    }
}

/// Output of one chunk of at most 1024 bytes (an empty chunk is a
/// single zero block of length zero).
fn slot86_b3_chunk_output(chunk: &[u8], counter: u64) -> Slot86B3Output {
    debug_assert!(chunk.len() <= 1024);
    let mut cv = SLOT86_B3_IV;
    let block_count = ((chunk.len() + 63) / 64).max(1);
    for i in 0..block_count {
        let start = i * 64;
        let slice = &chunk[start..(start + 64).min(chunk.len())];
        let mut block = [0u8; 64];
        block[..slice.len()].copy_from_slice(slice);
        let mut flags = 0;
        if i == 0 {
            flags |= SLOT86_B3_CHUNK_START;
        }
        if i + 1 == block_count {
            flags |= SLOT86_B3_CHUNK_END;
            return Slot86B3Output {
                input_cv: cv,
                block,
                block_len: slice.len() as u32,
                counter,
                flags,
            };
        }
        let out = slot86_b3_compress(&cv, &block, counter, 64, flags);
        cv = out[..8].try_into().expect("eight-word prefix");
    }
    unreachable!("block_count is at least one")
}

/// Output of the parent node over two child chaining values.
fn slot86_b3_parent_output(left: &[u8; 32], right: &[u8; 32]) -> Slot86B3Output {
    let mut block = [0u8; 64];
    block[..32].copy_from_slice(left);
    block[32..].copy_from_slice(right);
    Slot86B3Output {
        input_cv: SLOT86_B3_IV,
        block,
        block_len: 64,
        counter: 0,
        flags: SLOT86_B3_PARENT,
    }
}

/// Unkeyed BLAKE3 of `input` (32 bytes). Completed chunks are merged
/// as a binary counter (the reference construction): a finished chunk
/// merges with the stack top while the completed-chunk count is even,
/// and finalisation folds the remaining stack under the last chunk's
/// output, which becomes the root parent. `slot86_b3_chunk_output`'s
/// empty-input case is covered by the single-chunk path.
pub(crate) fn slot86_blake3(input: &[u8]) -> [u8; 32] {
    if input.len() <= 1024 {
        return slot86_b3_chunk_output(input, 0).root_hash();
    }
    let chunk_count = (input.len() + 1023) / 1024;
    let mut stack: Vec<[u8; 32]> = Vec::new();
    for idx in 0..chunk_count - 1 {
        let chunk = &input[idx * 1024..(idx + 1) * 1024];
        let mut new_cv = slot86_b3_chunk_output(chunk, idx as u64).chaining_value();
        let mut total_chunks = idx as u64 + 1;
        while total_chunks & 1 == 0 {
            let left = stack
                .pop()
                .expect("an even completed-chunk count has a subtree to merge");
            new_cv = slot86_b3_parent_output(&left, &new_cv).chaining_value();
            total_chunks >>= 1;
        }
        stack.push(new_cv);
    }
    let last = &input[(chunk_count - 1) * 1024..];
    let mut output = slot86_b3_chunk_output(last, (chunk_count - 1) as u64);
    while let Some(left) = stack.pop() {
        let right = output.chaining_value();
        output = slot86_b3_parent_output(&left, &right);
    }
    output.root_hash()
}
/// Cap on recorded deferred handles awaiting a bind decision; at the cap
/// new handles are not recorded (their binds drop as today), following
/// the cache precedents above. Entries are overwritten by pointer on
/// every deferred allocation, so a reused guest address never inherits a
/// released object's classification.
const SLOT86_DEFERRED_RETRY_MAX: usize = 262_144;

/// Bound on parked-undrawn prewarm handles (SLOT86_PREWARM_POOL):
/// entries whose background compile landed (`prewarmed`) but which no
/// bind has consumed yet. Each such entry pins a live native pipeline
/// (loader `rdna2_pipelines` entry, Metal state, archive copy) for the
/// process life until first bind, and creation enumerates far more
/// pipelines than any run draws from, so without a bound that pinned
/// set grows with total creations. 4096 matches the neighbouring
/// pipeline/numeric cache caps (`SLOT86_PIPELINE_CACHE_MAX`,
/// `SLOT86_NUMERIC_CACHE_MAX`): large enough that a run's drawn working
/// set parks without eviction churn, small enough that never-drawn
/// enumeration excess is reclaimed instead of retained. Screen-class,
/// lasting, and used-pipeline entries are exempt (see
/// `slot86_evict_excess_parked`) and do not count toward the bound.
const SLOT86_PARKED_MAX: usize = 4096;

/// Monotonic insertion sequence assigned when a prewarm handle parks,
/// giving parked entries their eviction age order. Process-lifetime;
/// wrap is unreachable at any realizable park count, and a wrapped
/// duplicate sequence would only make eviction between the tied
/// entries arbitrary, never incorrect.
static SLOT86_PARKED_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

#[derive(Clone)]
struct Slot86DeferredRetrySnapshot {
    device_ptr: u64,
    dev_handle: GraphicsHandle,
    vertex_code: Arc<Vec<u8>>,
    pixel_code: Arc<Vec<u8>>,
    spec: crate::graphics_pipeline::PipelineSpec,
    numeric: Vec<crate::cci::PhoenixV3Program>,
    v36_root: Option<GraphicsHandle>,
    depth_stencil: Option<([u32; 2], [u32; 7])>,
    cache_key: Option<Vec<u8>>,
    /// Shed-only prewarm dedup key (`slot86_compile_dedup_key`):
    /// branch-consumed compile inputs only. Gates creation-time
    /// background compiles (`active_cache_keys` /
    /// `succeeded_cache_keys`); never used for COM-object reuse,
    /// snapshot sharing, or the used-pipelines identity, which all
    /// keep the exact `cache_key`/stable identity. Deferred: filled
    /// by `slot86_snapshot_dedup_key` on first enqueue (first bind or
    /// a priority/screen creation enqueue), so ordinary creation
    /// never encodes the spec or hashes a second content key for a
    /// pipeline nobody may ever bind. The per-stage code digests it
    /// needs are already computed once at creation for the exact
    /// cache key and are stored below, so the deferred derivation
    /// costs no re-hash of the shader codes.
    compile_key: std::sync::OnceLock<Option<Vec<u8>>>,
    /// `ServicesState` address token the compile-dedup key embeds
    /// (see `slot86_compile_dedup_key`); a scalar stored at snapshot
    /// build so the deferred key derivation needs nothing else.
    state_token: usize,
    /// Per-stage SHA-256 digests of the derived codes, computed
    /// once at creation and shared by the exact cache key; stored
    /// here for the deferred compile-dedup key.
    vertex_code_digest: Vec<u8>,
    pixel_code_digest: Vec<u8>,
    /// BLAKE3 used-pipelines identity (`slot86_used_digest_parts`),
    /// computed once when the snapshot is built and carried here so
    /// lock-free readers (registration priority, promotion recording,
    /// parked eviction) never rebuild the identity or re-hash the
    /// codes. The sharing-map entry carries the same copy as its
    /// single source for the lasting class (see
    /// `Slot86SharedSnapshot`); this field is that copy in the
    /// snapshot. There is deliberately no `lasting` bool here.
    used_digest: [u8; 32],
    /// Memo key for the lasting classification: the pixel container's
    /// `(stage, blob)` SHA-256 digest from the ingestion loop. Lets
    /// `slot86_snapshot_is_lasting` recompute the class from
    /// `SLOT86_LASTING_MEMO` after the sharing entry is evicted,
    /// without retaining the raw container.
    lasting_key: Option<Vec<u8>>,
    /// Screen/fullscreen-pass class (`slot86_retry_is_screen`):
    /// exempt from burst-tightened bind waits in `dxil.rs` and queued
    /// on the dedicated screen prewarm lane, ahead of the priority
    /// lane. Classified once at snapshot creation from the parsed
    /// stream and the derived spec.
    screen: bool,
}

/// Prewarm dedup key for a snapshot: the compile-input key when the
/// branch selection produced one, else the exact cache key (the
/// pre-existing behavior for shapes with no compile key). The
/// compile-input key is derived on first use (see the `compile_key`
/// field): this is the first-enqueue / job-completion path, never
/// plain creation, so the encoding + digest pass is paid only for
/// snapshots that actually reach a background compile.
fn slot86_snapshot_dedup_key(snapshot: &Slot86DeferredRetrySnapshot) -> Option<&Vec<u8>> {
    let state_token = snapshot.state_token;
    let dev_handle = snapshot.dev_handle;
    let vertex_digest = &snapshot.vertex_code_digest;
    let pixel_digest = &snapshot.pixel_code_digest;
    let spec = &snapshot.spec;
    let numeric = &snapshot.numeric;
    let v36_root = snapshot.v36_root;
    let depth_stencil = snapshot.depth_stencil;
    snapshot
        .compile_key
        .get_or_init(|| {
            slot86_compile_dedup_key(
                state_token,
                dev_handle,
                vertex_digest,
                pixel_digest,
                spec,
                numeric,
                v36_root,
                depth_stencil,
            )
        })
        .as_ref()
        .or(snapshot.cache_key.as_ref())
}

struct Slot86DeferredRetryEntry {
    /// Why this handle was recorded. Every production reason is a string
    /// literal, so the entry stores the static slice instead of a heap
    /// `String`: registration runs once per deferred creation (tens of
    /// thousands per boot), and the refused placeholder is immediately
    /// upgraded to the retry entry, which used to allocate a second
    /// `String` and drop the first.
    reason: &'static str,
    /// Terminal compile refusal (wave-two): a deterministic refusal
    /// (or the attempt cap, see `slot86_terminal_refusal_for`) was
    /// already recorded for this pipeline handle, with its error
    /// text. Binds answer `RefusedPermanent` from this replay
    /// without queueing another compile, however much time has
    /// passed -- the former 250 ms guard alone re-attempted a
    /// refused pipeline on every later bind (one pipeline logged
    /// 1,024+ refused compiles). Transient refusals (no pipeline
    /// compiler configured yet) never land here before the cap, so
    /// a backend installed later can still turn the handle.
    terminal_refusal: Option<String>,
    // Arc-shared by cache key: lazy creation records one snapshot per
    // distinct pipeline content, not per guest handle (151k creates
    // would otherwise clone shader bytes per handle).
    snapshot: Option<Arc<Slot86DeferredRetrySnapshot>>,
    last_failure: Option<Instant>,
    // A background prewarm compile that already succeeded (see
    // SLOT86_PREWARM_POOL below): the finished native handle is parked
    // here and the next bind promotes it in place instead of compiling.
    // `in_flight` is the worker claim while a prewarm compile (queued
    // at creation or at first bind) is compiling this entry.
    prewarmed: Option<GraphicsHandle>,
    /// Park order of `prewarmed` (SLOT86_PARKED_SEQ at park time);
    /// `None` whenever nothing is parked. Cleared when a bind takes
    /// the parked handle for promotion, and by construction on entry
    /// overwrite (address reuse), so eviction only ever sees entries
    /// still parked-undrawn.
    parked_seq: Option<u64>,
    in_flight: bool,
    attempts: u32,
    /// When a bind first observed this entry's compile in flight (or the
    /// bind itself queued it): the guest-visible pipeline-miss wait
    /// start. Folded into the hitch counters when the wait resolves
    /// (a promotion or an observed failure), then cleared.
    wait_started: Option<Instant>,
    /// When the in-flight compile was claimed: claim-to-parked latency,
    /// folded into the compile-time counters on completion. Cleared with
    /// the claim.
    claimed_at: Option<Instant>,
}

/// `(objects-table identity, guest pipeline pointer)`: the table identity
/// keeps entries from unrelated `ServicesState`s (tests run several in one
/// process) from colliding on the same guest address.
type Slot86DeferredRetryKey = (usize, u64);

static SLOT86_DEFERRED_RETRIES: Mutex<BTreeMap<Slot86DeferredRetryKey, Slot86DeferredRetryEntry>> =
    Mutex::new(BTreeMap::new());

/// Boot-volume counters for the slot-86 creation burst, printed once
/// per finish-time flush (`slot86_flush_used_pipelines`) so a run log
/// proves how many creation attempts the guest enumeration made and
/// how the early memo / snapshot sharing absorbed them -- counts that
/// were previously only estimable from code comments. Diagnostic
/// only: increments are relaxed atomics on paths that already run,
/// and no counter feeds any decision.
static SLOT86_CREATION_ATTEMPTS: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);
static SLOT86_EARLY_MEMO_HITS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static SLOT86_DEFERRED_REGISTRATIONS: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);
static SLOT86_SHARING_HITS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static SLOT86_SHARING_MISSES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// Registrations whose pipeline identity was not encodable (no cache key),
/// so the sharing map could neither coalesce nor dedup them.
static SLOT86_SHARING_NO_KEY: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// Exact-content pipeline cache hits (reuse by AddRef, no compile).
static SLOT86_PIPELINE_CACHE_HITS: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);
/// Deferred handles promoted at bind from a landed background compile.
static SLOT86_PREWARM_PROMOTIONS: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);
/// Creation requests that reused an already-handed-out deferred COM
/// object for identical pipeline content instead of allocating another
/// (SLOT86_DEFERRED_REUSE). Diagnostic; feeds no decision.
static SLOT86_DEFERRED_REUSES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// Real native pipeline compiles started (synchronous creation path and
/// background prewarm workers alike) -- the "actual compiler
/// invocations" counter, as opposed to guest requests or cache hits.
static SLOT86_COMPILER_INVOCATIONS: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

// SLOT86_HITCH_STATS: pipeline-path hitch accounting for the periodic
// `[SLOT86-LIVE]` milestone and the finish-time `[SLOT86-CREATION-COUNTS]`
// line. Every counter is a relaxed atomic updated on a path that already
// runs; nothing here feeds a decision, and the live line's throttle is a
// single atomic load when it is not due (no lock on the hot path).
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};

/// Nanoseconds spent inside native pipeline compiles (synchronous
/// creation and prewarm workers), their count, and the worst one.
static SLOT86_HITCH_COMPILE_NS: AtomicU64 = AtomicU64::new(0);
static SLOT86_HITCH_COMPILE_MAX_NS: AtomicU64 = AtomicU64::new(0);
static SLOT86_HITCH_COMPILE_COUNT: AtomicU64 = AtomicU64::new(0);
static SLOT86_HITCH_COMPILE_FAILURES: AtomicU64 = AtomicU64::new(0);
/// Binds that arrived while a compile for their pipeline was in flight
/// (pipeline-miss stalls), the wait they accumulated, the worst one, and
/// the subset that resolved in a failure instead of a promotion.
static SLOT86_HITCH_BIND_WAITS: AtomicU64 = AtomicU64::new(0);
static SLOT86_HITCH_BIND_WAIT_NS: AtomicU64 = AtomicU64::new(0);
static SLOT86_HITCH_BIND_WAIT_MAX_NS: AtomicU64 = AtomicU64::new(0);
static SLOT86_HITCH_BIND_WAIT_FAILED: AtomicU64 = AtomicU64::new(0);
static SLOT86_HITCH_BIND_WAIT_FAILED_NS: AtomicU64 = AtomicU64::new(0);
/// Prewarm compiles that landed a parked handle (warm from the guest's
/// point of view: the bind promotes instead of compiling).
static SLOT86_HITCH_PREWARM_LANDED: AtomicU64 = AtomicU64::new(0);

/// Minimum spacing of the live milestone line.
const SLOT86_LIVE_INTERVAL_MS: u64 = 5_000;

fn slot86_now_ms() -> u64 {
    static START: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
    let start = START.get_or_init(Instant::now);
    start.elapsed().as_millis().min(u128::from(u64::MAX)) as u64
}

fn slot86_ns_of(elapsed: Duration) -> u64 {
    elapsed.as_nanos().min(u128::from(u64::MAX)) as u64
}

fn slot86_hitch_record_compile(elapsed: Duration, succeeded: bool) {
    let ns = slot86_ns_of(elapsed);
    SLOT86_HITCH_COMPILE_NS.fetch_add(ns, AtomicOrdering::Relaxed);
    SLOT86_HITCH_COMPILE_MAX_NS.fetch_max(ns, AtomicOrdering::Relaxed);
    SLOT86_HITCH_COMPILE_COUNT.fetch_add(1, AtomicOrdering::Relaxed);
    if !succeeded {
        SLOT86_HITCH_COMPILE_FAILURES.fetch_add(1, AtomicOrdering::Relaxed);
    }
}

fn slot86_hitch_record_bind_wait(elapsed: Duration, resolved: bool) {
    let ns = slot86_ns_of(elapsed);
    SLOT86_HITCH_BIND_WAIT_NS.fetch_add(ns, AtomicOrdering::Relaxed);
    SLOT86_HITCH_BIND_WAIT_MAX_NS.fetch_max(ns, AtomicOrdering::Relaxed);
    if !resolved {
        SLOT86_HITCH_BIND_WAIT_FAILED.fetch_add(1, AtomicOrdering::Relaxed);
        SLOT86_HITCH_BIND_WAIT_FAILED_NS.fetch_add(ns, AtomicOrdering::Relaxed);
    }
}

/// Whether the live milestone is due. Pure so the throttle is testable.
fn slot86_live_due(last_ms: u64, now_ms: u64) -> bool {
    now_ms.saturating_sub(last_ms) >= SLOT86_LIVE_INTERVAL_MS
}

/// One live view of the pipeline path, read from atomics (plus the two
/// registries at print cadence only).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Slot86LiveSnapshot {
    guest_requests: u64,
    compiler_invocations: u64,
    early_memo_hits: u64,
    pipeline_cache_hits: u64,
    prewarm_promotions: u64,
    compile_ns: u64,
    compile_max_ns: u64,
    compile_failures: u64,
    bind_waits: u64,
    bind_wait_ns: u64,
    bind_wait_max_ns: u64,
    bind_wait_failed: u64,
    bind_wait_failed_ns: u64,
    /// Binds that stopped blocking because the shared per-present wait
    /// allowance was spent (see `dxil_bind_wait_allowance`).
    wait_allowance_exhausted: u64,
    prewarm_landed: u64,
    gate_waits: u64,
    gate_wait_ns: u64,
    gate_hold_ns: u64,
    gate_hold_max_ns: u64,
    queued: usize,
    bind_queued: usize,
    priority_queued: usize,
    screen_queued: usize,
    parked: usize,
}

/// Warm/cold split, guest's point of view: a warm bind resolves from an
/// already-compiled pipeline (any cache or a landed prewarm), a cold one
/// starts a native compiler invocation.
fn slot86_live_warm_hits(snapshot: &Slot86LiveSnapshot) -> u64 {
    snapshot.early_memo_hits + snapshot.pipeline_cache_hits + snapshot.prewarm_promotions
}

fn slot86_live_snapshot() -> Slot86LiveSnapshot {
    let (queued, bind_queued, priority_queued, screen_queued) =
        SLOT86_PREWARM_INNER.lock().map_or((0, 0, 0, 0), |inner| {
            (
                inner.queue.len(),
                inner.bind_queue.len(),
                inner.priority_queue.len(),
                inner.screen_queue.len(),
            )
        });
    let parked = SLOT86_DEFERRED_RETRIES.lock().map_or(0, |retries| {
        retries
            .values()
            .filter(|entry| entry.prewarmed.is_some())
            .count()
    });
    let (gate_waits, gate_wait_ns, gate_hold_ns, gate_hold_max_ns) =
        crate::graphics::pso_compile_gate_stats();
    Slot86LiveSnapshot {
        guest_requests: SLOT86_CREATION_ATTEMPTS.load(AtomicOrdering::Relaxed),
        compiler_invocations: SLOT86_COMPILER_INVOCATIONS.load(AtomicOrdering::Relaxed),
        early_memo_hits: SLOT86_EARLY_MEMO_HITS.load(AtomicOrdering::Relaxed),
        pipeline_cache_hits: SLOT86_PIPELINE_CACHE_HITS.load(AtomicOrdering::Relaxed),
        prewarm_promotions: SLOT86_PREWARM_PROMOTIONS.load(AtomicOrdering::Relaxed),
        compile_ns: SLOT86_HITCH_COMPILE_NS.load(AtomicOrdering::Relaxed),
        compile_max_ns: SLOT86_HITCH_COMPILE_MAX_NS.load(AtomicOrdering::Relaxed),
        compile_failures: SLOT86_HITCH_COMPILE_FAILURES.load(AtomicOrdering::Relaxed),
        bind_waits: SLOT86_HITCH_BIND_WAITS.load(AtomicOrdering::Relaxed),
        bind_wait_ns: SLOT86_HITCH_BIND_WAIT_NS.load(AtomicOrdering::Relaxed),
        bind_wait_max_ns: SLOT86_HITCH_BIND_WAIT_MAX_NS.load(AtomicOrdering::Relaxed),
        bind_wait_failed: SLOT86_HITCH_BIND_WAIT_FAILED.load(AtomicOrdering::Relaxed),
        bind_wait_failed_ns: SLOT86_HITCH_BIND_WAIT_FAILED_NS.load(AtomicOrdering::Relaxed),
        wait_allowance_exhausted: dxil_bind_wait_allowance_exhausted(),
        prewarm_landed: SLOT86_HITCH_PREWARM_LANDED.load(AtomicOrdering::Relaxed),
        gate_waits,
        gate_wait_ns,
        gate_hold_ns,
        gate_hold_max_ns,
        queued,
        bind_queued,
        priority_queued,
        screen_queued,
        parked,
    }
}

fn slot86_live_ms(ns: u64) -> u64 {
    ns / 1_000_000
}

fn slot86_live_line(snapshot: &Slot86LiveSnapshot) -> String {
    format!(
        "[SLOT86-LIVE] requests={} compiles={} warm={} (early_memo={} pipeline_cache={} prewarm_promotions={}) compile_ms={} compile_max_ms={} compile_failures={} bind_waits={} bind_wait_ms={} bind_wait_max_ms={} bind_wait_failed={} bind_wait_failed_ms={} wait_allowance_exhausted={} prewarm_landed={} gate_waits={} gate_wait_ms={} gate_hold_ms={} gate_hold_max_ms={} queued={} bind_queued={} priority_queued={} screen_queued={} parked={} unique_early_keys={}",
        snapshot.guest_requests,
        snapshot.compiler_invocations,
        slot86_live_warm_hits(snapshot),
        snapshot.early_memo_hits,
        snapshot.pipeline_cache_hits,
        snapshot.prewarm_promotions,
        slot86_live_ms(snapshot.compile_ns),
        slot86_live_ms(snapshot.compile_max_ns),
        snapshot.compile_failures,
        snapshot.bind_waits,
        slot86_live_ms(snapshot.bind_wait_ns),
        slot86_live_ms(snapshot.bind_wait_max_ns),
        snapshot.bind_wait_failed,
        slot86_live_ms(snapshot.bind_wait_failed_ns),
        snapshot.wait_allowance_exhausted,
        snapshot.prewarm_landed,
        snapshot.gate_waits,
        slot86_live_ms(snapshot.gate_wait_ns),
        slot86_live_ms(snapshot.gate_hold_ns),
        slot86_live_ms(snapshot.gate_hold_max_ns),
        snapshot.queued,
        snapshot.bind_queued,
        snapshot.priority_queued,
        snapshot.screen_queued,
        snapshot.parked,
        slot86_early_unique_keys(),
    )
}

/// Prints the live milestone at most once per `SLOT86_LIVE_INTERVAL_MS`
/// when `XENORA_SLOT86_TRACE` is set. Not due: one atomic load and an
/// already-initialized env latch, no lock. Due: the two registries are
/// sampled briefly (never across a compile) and the line is formatted.
fn slot86_live_milestone() {
    static TRACE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    if !*TRACE.get_or_init(|| std::env::var_os("XENORA_SLOT86_TRACE").is_some()) {
        return;
    }
    let now = slot86_now_ms();
    let last = SLOT86_LAST_LIVE_MS.load(AtomicOrdering::Relaxed);
    if !slot86_live_due(last, now) {
        return;
    }
    if SLOT86_LAST_LIVE_MS
        .compare_exchange(last, now, AtomicOrdering::Relaxed, AtomicOrdering::Relaxed)
        .is_err()
    {
        return;
    }
    eprintln!("{}", slot86_live_line(&slot86_live_snapshot()));
}

/// Last live-line timestamp (ms, see `slot86_now_ms`); 0 before the
/// first print. The first print therefore happens 5 s into the process
/// (or at the first pipeline event after that), not at the first event.
static SLOT86_LAST_LIVE_MS: AtomicU64 = AtomicU64::new(0);

fn slot86_deferred_retry_key(objects: &Mutex<Objects>, pipeline: u64) -> Slot86DeferredRetryKey {
    (std::ptr::addr_of!(*objects) as usize, pipeline)
}

/// The graphics context each objects table's snapshots compile against,
/// remembered when a retryable snapshot is registered so a parked
/// prewarm handle orphaned by an entry overwrite (address reuse) can be
/// destroyed by `slot86_register_deferred_refused`, which never sees the
/// `ServicesState`. Bounded by the number of objects tables ever used
/// for slot 86 creation, like the retry registry itself.
static SLOT86_GRAPHICS_BY_OBJECTS: Mutex<
    BTreeMap<usize, Arc<Mutex<crate::graphics::GraphicsContext>>>,
> = Mutex::new(BTreeMap::new());

fn slot86_destroy_parked_handle(
    graphics: &Arc<Mutex<crate::graphics::GraphicsContext>>,
    handle: GraphicsHandle,
) {
    let _ = graphics
        .lock()
        .map(|mut g| g.destroy_rdna2_pipeline(handle));
}

/// Remember the graphics context for one objects table. Registration
/// runs per deferred creation (tens of thousands per boot) against a
/// table whose context never changes, so an already-remembered
/// identical `Arc` skips the clone and the BTreeMap reinsertion; a
/// different context for the same table address replaces it, as the
/// unconditional insert did.
fn slot86_remember_graphics(
    objects_addr: usize,
    graphics: &Arc<Mutex<crate::graphics::GraphicsContext>>,
) {
    if let Ok(mut by_objects) = SLOT86_GRAPHICS_BY_OBJECTS.lock() {
        if by_objects
            .get(&objects_addr)
            .is_none_or(|existing| !Arc::ptr_eq(existing, graphics))
        {
            by_objects.insert(objects_addr, Arc::clone(graphics));
        }
    }
}

fn slot86_register_deferred_refused(objects: &Mutex<Objects>, pipeline: u64, reason: &'static str) {
    let orphaned = {
        let Ok(mut retries) = SLOT86_DEFERRED_RETRIES.lock() else {
            return;
        };
        let key = slot86_deferred_retry_key(objects, pipeline);
        if retries.len() < SLOT86_DEFERRED_RETRY_MAX || retries.contains_key(&key) {
            retries
                .insert(
                    key,
                    Slot86DeferredRetryEntry {
                        reason,
                        terminal_refusal: None,
                        snapshot: None,
                        last_failure: None,
                        prewarmed: None,
                        parked_seq: None,
                        in_flight: false,
                        attempts: 0,
                        wait_started: None,
                        claimed_at: None,
                    },
                )
                .and_then(|old| old.prewarmed)
        } else {
            None
        }
    };
    // A prewarm that finished for the previous object at this address
    // parked a live native pipeline no bind will ever consume now;
    // destroy it instead of leaking it. A prewarm still in flight for
    // the old snapshot destroys its own result on completion (its
    // snapshot no longer matches this entry).
    if let Some(handle) = orphaned {
        let objects_addr = std::ptr::addr_of!(*objects) as usize;
        let graphics = SLOT86_GRAPHICS_BY_OBJECTS
            .lock()
            .ok()
            .and_then(|by_objects| by_objects.get(&objects_addr).cloned());
        if let Some(graphics) = graphics {
            slot86_destroy_parked_handle(&graphics, handle);
        }
    }
}

/// One sharing-map entry: the shared snapshot plus the two digests /
/// classes registration computes once per distinct pipeline content.
/// This entry is the single source for the lasting class
/// (`slot86_snapshot_is_lasting` peeks here first); the snapshot
/// carries a copy of `used_digest` for lock-free readers, and
/// `lasting_key` (in the snapshot) reaches the lasting memo after
/// this entry is evicted.
#[derive(Clone)]
struct Slot86SharedSnapshot {
    snapshot: Arc<Slot86DeferredRetrySnapshot>,
    used_digest: [u8; 32],
    lasting: bool,
    /// First deferred COM object handed out for this content, if any
    /// (SLOT86_DEFERRED_REUSE). A later creation of the same content
    /// AddRefs it instead of allocating another `DxilPipeline` object,
    /// exactly as the compiled-pipeline cache path reuses its object.
    /// Validated against the retry entry's snapshot identity before use,
    /// so a released/promoted object or a reused guest address falls
    /// through to a fresh allocation.
    deferred: Option<u64>,
}

/// Snapshots shared by pipeline-cache key: lazy creation records one
/// snapshot per distinct pipeline content, not per guest handle, so a
/// 151k-create enumeration clones shader bytes once per distinct combo.
static SLOT86_RETRY_SNAPSHOT_SHARING: Mutex<crate::graphics::Lru<Vec<u8>, Slot86SharedSnapshot>> =
    Mutex::new(crate::graphics::Lru::new());

/// Short-lock peek at the sharing map: clones the entry's `Arc` (and
/// copies the small fields) without building a snapshot, cloning
/// codes, or hashing anything. `slot86_register_deferred_retry`
/// consults this before building, so a sharing hit costs no snapshot
/// construction at all. The lookup counts as a use for LRU retention.
/// When `deferred` is given, a hit also records it as the entry's
/// reusable COM object.
fn slot86_sharing_peek(cache_key: &[u8], deferred: Option<u64>) -> Option<Slot86SharedSnapshot> {
    let mut sharing = SLOT86_RETRY_SNAPSHOT_SHARING
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let entry = sharing.get_mut(cache_key)?;
    if let Some(deferred) = deferred {
        entry.deferred = Some(deferred);
    }
    Some(entry.clone())
}

/// Reuses the deferred COM object already handed out for this pipeline
/// content (SLOT86_DEFERRED_REUSE), AddRef'ing it and writing it to
/// `out`. Returns true on reuse; false falls through to the existing
/// native-compile/allocation path. The retry entry for the candidate
/// must still own the sharing entry's exact snapshot `Arc`, which rules
/// out a released or promoted object and a guest address reused for
/// different content. Lock order: sharing (peek, dropped), retry
/// registry (dropped), Objects -- never nested.
fn slot86_reuse_deferred_pipeline(
    objects: &Mutex<Objects>,
    device: u64,
    cache_key: Option<&Vec<u8>>,
    m: &mut GuestMemory,
    out: u64,
) -> Result<bool, ExitReason> {
    let Some(cache_key) = cache_key else {
        return Ok(false);
    };
    let Some(shared) = slot86_sharing_peek(cache_key, None) else {
        return Ok(false);
    };
    let Some(deferred) = shared.deferred else {
        return Ok(false);
    };
    let retry_matches = SLOT86_DEFERRED_RETRIES
        .lock()
        .map(|retries| {
            retries
                .get(&slot86_deferred_retry_key(objects, deferred))
                .is_some_and(|entry| {
                    entry.terminal_refusal.is_none()
                        && entry
                            .snapshot
                            .as_ref()
                            .is_some_and(|current| Arc::ptr_eq(current, &shared.snapshot))
                })
        })
        .unwrap_or(false);
    if !retry_matches {
        return Ok(false);
    }
    {
        let mut o = objects.lock().map_err(|_| FAULT)?;
        if o.0.len() >= PHOENIX_CXXIII_MAX_COM_OBJECTS {
            return Ok(false);
        }
        let Some(object) = o.0.get_mut(&deferred) else {
            return Ok(false);
        };
        if object.parent != Some(device)
            || object.kind != Kind::DxilPipeline
            || object.handle != GraphicsHandle::NULL
            || object.references == u32::MAX
        {
            return Ok(false);
        }
        object.references += 1;
    }
    m.write_u64(out, deferred)
        .map_err(ExitReason::MemoryFault)?;
    Ok(true)
}

/// The lasting class of a recorded snapshot, single-sourced from the
/// sharing-map entry. When that entry is gone (cap eviction, or a
/// snapshot that never had a cache key), the class is recomputed from
/// the lasting memo by the snapshot's `lasting_key` pixel digest; a
/// memo miss there reads as non-lasting, which is exact for every
/// snapshot whose lasting entry was ever recorded because true memo
/// entries are never evicted (see `SLOT86_LASTING_MEMO`). Callers
/// must not hold the sharing or memo locks (the registry-locked bind
/// path in `dxil.rs` nests retries -> sharing/memo; no path takes
/// those locks and then the registry lock, so the order is sound).
fn slot86_snapshot_is_lasting(snapshot: &Slot86DeferredRetrySnapshot) -> bool {
    if let Some(cache_key) = &snapshot.cache_key {
        if let Some(entry) = slot86_sharing_peek(cache_key, None) {
            return entry.lasting;
        }
    }
    snapshot
        .lasting_key
        .as_deref()
        .and_then(slot86_lasting_memo_get)
        .unwrap_or(false)
}

/// Borrowed inputs for one deferred-retry snapshot, so registration
/// can peek the sharing map before paying for the owned snapshot:
/// on a hit none of these are cloned, hashed, or even read beyond the
/// cache key. On a miss `slot86_build_snapshot` materializes the
/// snapshot (and its digests) outside every lock.
struct Slot86SnapshotParts<'a> {
    device_ptr: u64,
    dev_handle: GraphicsHandle,
    vertex_code: &'a [u8],
    pixel_code: &'a [u8],
    spec: &'a crate::graphics_pipeline::PipelineSpec,
    numeric: &'a [crate::cci::PhoenixV3Program],
    v36_root: Option<GraphicsHandle>,
    depth_stencil: Option<([u32; 2], [u32; 7])>,
    /// Spec and census-record encodings the creation attempt already
    /// produced for its pipeline cache key (pso.rs:5621-5622). The
    /// snapshot's used-pipeline identity hashes exactly these bytes, so
    /// re-encoding them here would repeat two allocations and the
    /// whole ABI/record walk for every distinct deferred pipeline.
    spec_bytes: &'a [u8],
    records_bytes: &'a [u8],
    cache_key: Option<&'a Vec<u8>>,
    /// `ServicesState` token for the snapshot's deferred
    /// compile-dedup key (see the snapshot's `compile_key` field);
    /// creation derives no compile key from it.
    state_token: usize,
    screen: bool,
    is_compute_descriptor: bool,
    /// Raw guest pixel container, read only on a sharing miss (the
    /// lasting memo key is `pixel_digest`; the container itself is
    /// hashed with BLAKE3 only when the memo misses too).
    pixel_container: &'a [u8],
    /// `(stage, blob)` SHA-256 of the pixel container from the
    /// ingestion loop, when the caller has one.
    pixel_digest: Option<&'a [u8]>,
    /// Per-stage SHA-256 digests of the derived codes, shared with
    /// the pipeline/compile keys.
    vertex_code_digest: &'a [u8],
    pixel_code_digest: &'a [u8],
}

// Distinct pipeline states often retain the same linked stage. Index live
// copies by the already computed code digest. Weak<Vec<_>> lets the byte
// buffer go with the last snapshot, even if its slot is never reused.
// Keep a small set per bucket so alternating stages with the same index
// can both stay shared. The most recently used entry is checked first.
type Slot86CodeBucket = [std::sync::Weak<Vec<u8>>; 4];

fn slot86_shared_code(code: &[u8], digest: &[u8]) -> Arc<Vec<u8>> {
    const SLOTS: usize = 4096;
    static INDEX: [Mutex<Slot86CodeBucket>; SLOTS] =
        [const { Mutex::new([const { std::sync::Weak::new() }; 4]) }; SLOTS];
    let [a, b, ..] = digest else {
        return Arc::new(code.to_vec());
    };
    let index = usize::from(u16::from_le_bytes([*a, *b])) % SLOTS;
    let mut slot = INDEX[index].lock().unwrap_or_else(|e| e.into_inner());
    slot86_reuse_bucket(&mut slot, code)
}

fn slot86_reuse_bucket(bucket: &mut Slot86CodeBucket, code: &[u8]) -> Arc<Vec<u8>> {
    let mut replace = bucket.len() - 1;
    for i in 0..bucket.len() {
        match bucket[i].upgrade() {
            Some(existing) if existing.as_slice() == code => {
                bucket[..=i].rotate_right(1);
                return existing;
            }
            None => replace = replace.min(i),
            _ => {}
        }
    }
    let owned = Arc::new(code.to_vec());
    bucket[..=replace].rotate_right(1);
    bucket[0] = Arc::downgrade(&owned);
    owned
}

/// Materializes the owned snapshot from borrowed parts, computing the
/// used digest and the (memoized) lasting class outside any lock.
/// Returns the snapshot with both values; the caller decides whether
/// to share it (cache-key entry) or keep it private (no cache key).
fn slot86_build_snapshot(
    parts: &Slot86SnapshotParts<'_>,
) -> (Arc<Slot86DeferredRetrySnapshot>, [u8; 32], bool) {
    let used_digest = slot86_used_digest_parts(
        parts.vertex_code_digest,
        parts.pixel_code_digest,
        parts.spec_bytes,
        parts.records_bytes,
        parts.depth_stencil,
    );
    let lasting = slot86_retry_is_lasting_memoized(
        parts.is_compute_descriptor,
        parts.pixel_container,
        parts.pixel_digest,
    );
    let snapshot = Arc::new(Slot86DeferredRetrySnapshot {
        device_ptr: parts.device_ptr,
        dev_handle: parts.dev_handle,
        vertex_code: slot86_shared_code(parts.vertex_code, parts.vertex_code_digest),
        pixel_code: slot86_shared_code(parts.pixel_code, parts.pixel_code_digest),
        spec: parts.spec.clone(),
        // Snapshot retention: retry compile and used-identity read
        // only `record`; the extracted `code` bytes are a third live
        // copy of the same shader bytes held for the process life in
        // the sharing map. Build each retained program with an empty
        // code vec instead of cloning the code and dropping it, so
        // the build copies the census record only.
        numeric: parts.numeric.iter().map(slot86_record_only).collect(),
        v36_root: parts.v36_root,
        depth_stencil: parts.depth_stencil,
        cache_key: parts.cache_key.cloned(),
        compile_key: std::sync::OnceLock::new(),
        state_token: parts.state_token,
        vertex_code_digest: parts.vertex_code_digest.to_vec(),
        pixel_code_digest: parts.pixel_code_digest.to_vec(),
        used_digest,
        lasting_key: parts.pixel_digest.map(|digest| digest.to_vec()),
        screen: parts.screen,
    });
    SLOT86_LAST_SNAPSHOT.set(Arc::downgrade(&snapshot));
    (snapshot, used_digest, lasting)
}

/// Used-only prewarm decision for one raw env value: default ON
/// (wave two), opt out with `XENORA_PSO_PREWARM_USED_ONLY=0`. The
/// creation-time head start for never-drawn enumeration pipelines
/// was measured pure waste (22,504 parked-evicted undrawn handles
/// against 6 bind promotions in one run); first bind still enqueues
/// on the priority lane, and screen/previously-used snapshots
/// bypass this gate, so no drawn pipeline loses its head start.
fn slot86_prewarm_used_only_from(var: Option<std::ffi::OsString>) -> bool {
    !var.is_some_and(|v| v == "0")
}

/// `XENORA_PSO_PREWARM_USED_ONLY` gate for creation-time prewarm
/// (see `slot86_register_deferred_retry`): latched once per process.
fn slot86_prewarm_used_only() -> bool {
    static USED_ONLY: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *USED_ONLY.get_or_init(|| {
        slot86_prewarm_used_only_from(std::env::var_os("XENORA_PSO_PREWARM_USED_ONLY"))
    })
}

fn slot86_register_deferred_retry(
    objects: &Mutex<Objects>,
    pipeline: u64,
    parts: &Slot86SnapshotParts<'_>,
    reason: &'static str,
    graphics: &Arc<Mutex<crate::graphics::GraphicsContext>>,
    // Terminal refusal already determined for this handle (the
    // native-failure creation site passes a deterministic creation
    // error through `slot86_terminal_refusal_for`); `None` for an
    // ordinary retryable registration. A terminal entry never
    // enqueues a creation prewarm: its one compile already ran.
    terminal_refusal: Option<String>,
) {
    SLOT86_DEFERRED_REGISTRATIONS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let terminal = terminal_refusal.is_some();
    // Peek-first sharing: a hit clones only the shared `Arc` out of a
    // short lock -- no snapshot is built, no codes are cloned, and no
    // BLAKE3 runs. A miss builds the snapshot and computes its digests
    // outside every lock, then inserts with `or_insert` (a racing
    // registration that inserted first wins, as before, and the
    // just-built duplicate is dropped).
    let shared = match parts
        .cache_key
        .and_then(|cache_key| slot86_sharing_peek(cache_key, Some(pipeline)))
    {
        Some(entry) => {
            SLOT86_SHARING_HITS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            entry.snapshot
        }
        None => {
            let (built, used_digest, lasting) = slot86_build_snapshot(parts);
            match parts.cache_key {
                Some(cache_key) => {
                    SLOT86_SHARING_MISSES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    let mut sharing = SLOT86_RETRY_SNAPSHOT_SHARING
                        .lock()
                        .unwrap_or_else(|e| e.into_inner());
                    // Retention bound: the sharing map lives for the
                    // process life and each entry pins multiple copies
                    // of the shader bytes (measured multi-GiB at 50k
                    // distinct pipelines). Cap distinct snapshots;
                    // LRU eviction only drops the shared Arc reference --
                    // retry entries and in-flight prewarm jobs keep
                    // their own clones and compile unaffected.
                    const SLOT86_SHARING_MAX: usize = 8192;
                    if let Some(existing) = sharing.get_mut(cache_key) {
                        existing.deferred = Some(pipeline);
                        Arc::clone(&existing.snapshot)
                    } else {
                        while sharing.len() >= SLOT86_SHARING_MAX {
                            sharing.pop_lru();
                        }
                        let snapshot = Arc::clone(&built);
                        sharing.insert(
                            cache_key.clone(),
                            Slot86SharedSnapshot {
                                snapshot: built,
                                used_digest,
                                lasting,
                                deferred: Some(pipeline),
                            },
                        );
                        snapshot
                    }
                }
                None => {
                    SLOT86_SHARING_NO_KEY.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    built
                }
            }
        }
    };
    // Cross-handle terminal memo (SLOT86_TERMINAL_MEMO): a terminal
    // refusal determined at registration (the creation native-failure
    // site computes it at attempt 0, so `Some` there implies a
    // deterministic refusal) is remembered under this snapshot's dedup
    // key, so the next distinct handle for the same content
    // terminalizes at its first enqueue instead of recompiling. The key
    // is derived only on this failure path -- ordinary registrations
    // keep the wave-two deferred derivation.
    if let Some(reason) = &terminal_refusal {
        if let Some(key) = slot86_snapshot_dedup_key(&shared).cloned() {
            slot86_terminal_memo_record(key, reason.clone());
        }
    }
    slot86_remember_graphics(std::ptr::addr_of!(*objects) as usize, graphics);
    let recorded = {
        let Ok(mut retries) = SLOT86_DEFERRED_RETRIES.lock() else {
            return;
        };
        let key = slot86_deferred_retry_key(objects, pipeline);
        if retries.len() < SLOT86_DEFERRED_RETRY_MAX || retries.contains_key(&key) {
            let value = shared.clone();
            let orphaned = retries
                .insert(
                    key,
                    Slot86DeferredRetryEntry {
                        reason,
                        terminal_refusal,
                        snapshot: Some(value),
                        last_failure: None,
                        prewarmed: None,
                        parked_seq: None,
                        in_flight: false,
                        attempts: 0,
                        wait_started: None,
                        claimed_at: None,
                    },
                )
                .and_then(|old| old.prewarmed);
            (true, orphaned)
        } else {
            (false, None)
        }
    };
    if let Some(handle) = recorded.1 {
        slot86_destroy_parked_handle(graphics, handle);
    }
    // Lazy and terminal registrations never enqueue here. Skip the
    // used-pipeline list lock and first-use file load for those entries.
    if recorded.0 && !terminal && !slot86_lazy_pso_compile() {
        // SLOT86_PREWARM_POOL: queue this snapshot for background
        // compilation now, at creation, instead of leaving the whole
        // compile to whichever bind first asks for the pipeline on the
        // guest thread. Best-effort: a full queue or a duplicate of an
        // already-queued compile leaves the entry unclaimed for a
        // bind-requested priority enqueue (see
        // `slot86_retry_deferred_on_bind`). A pipeline whose cache
        // key a previous run (or this one) bound successfully is queued
        // on the priority lane instead (SLOT86_USED_PIPELINES below):
        // creation enumerates far more pipelines than any run draws
        // from, so previously drawn work must not sit behind
        // never-drawn creations in the normal lane. Screen-class
        // snapshots are priority too: `slot86_prewarm_try_enqueue`
        // routes them to the dedicated screen lane (falling back to
        // this priority lane when no dedicated worker is running).
        let priority = shared.screen || slot86_used_pipelines_contains_digest(&shared.used_digest);
        // Used-only gate (default ON, wave two; opt out with
        // `XENORA_PSO_PREWARM_USED_ONLY=0`): guest enumeration creates
        // ~50k deferred pipelines of which a run draws from only a
        // handful (v76: 26,610 registrations, 6 bind promotions, 22,504
        // parked-evicted undrawn -- >=144s of serial compile churn
        // before first present). Only screen/previously-used snapshots
        // prewarm at creation; every other snapshot stays unclaimed in
        // its retry entry and is enqueued on the priority lane by its
        // first bind (`slot86_retry_deferred_on_bind`), exactly like a
        // shed enqueue.
        if priority || !slot86_prewarm_used_only() {
            slot86_prewarm_try_enqueue(objects, pipeline, shared, graphics, priority, false);
        }
    }
}

// SLOT86_USED_PIPELINES: cross-run record of pipeline cache keys that a
// run actually bound successfully (promoted at first bind by
// `slot86_retry_deferred_on_bind`), most-recent-first, capped at 8192
// entries. At deferred-snapshot registration a key in this list queues
// on the prewarm priority lane (see `slot86_register_deferred_retry`),
// so pipelines a previous run drew from compile ahead of pipelines
// that were only ever created. The Metal drawn summary
// (`drawn-summary.txt`, written by the CLI's binary-archive session
// from `NativeCompute::drawn_pipeline_key_hashes`) is not reachable
// from this file: it stores truncated u64 hashes in the Metal
// prepared-pipeline key domain, which cannot be matched against the
// loader's exact-content cache keys, and its directory identity needs
// Metal-only inputs (device name, Apple GPU family, latched shader
// validation) the loader does not have. So the used list keeps its own
// small file, one BLAKE3 hex digest per line of the STABLE pipeline
// identity (`slot86_used_digest_parts` below: code digests, spec,
// numeric census records, depth/stencil -- explicitly NOT the dedup
// cache key, which embeds the per-process `state_token` and runtime
// device handle and would never match across runs). Recording is
// throttled (a dirty counter flushed at most about once a second after
// 64 changes, and after 10 s with any change), so first-bind and
// creation paths never rewrite the whole file synchronously per
// pipeline; the in-memory list is authoritative within the run.
// beside the binary archives: in `XENORA_BINARY_ARCHIVE_DIR` when set
// (absolute only, mirroring the archive session; that directory also
// holds `drawn-summary.txt`), else under
// `~/Library/Caches/local.xenora.Xenora/metal-binary-archives/` (the
// `macos_cache_directory` pattern in `output_path.rs`, beside the
// per-identity archive subdirectories). Writes are atomic (temporary
// beside the target, then rename, as the drawn summary does) and
// fail-open: a lost record only means ordinary-lane prewarm next run.
// `XENORA_PSO_PREWARM=0` disables the list with the pool: nothing is
// loaded, checked, recorded, or written.
const SLOT86_USED_PIPELINES_MAX: usize = 8192;
const SLOT86_FIRST_BINDS_MAX: usize = 128;
const SLOT86_USED_PIPELINES_FILE: &str = "pso-used-pipelines.txt";

struct Slot86UsedPipelines {
    // Keep last run's startup order stable while recording this run.
    previous_first: VecDeque<[u8; 32]>,
    first: VecDeque<[u8; 32]>,
    /// Most-recent-first order; the persisted file order.
    order: VecDeque<[u8; 32]>,
    set: std::collections::BTreeSet<[u8; 32]>,
    loaded: bool,
    /// Order changes not yet flushed to the file (throttled writer).
    unsaved: usize,
    last_save: Option<Instant>,
    /// When the current unsaved batch's first change was noted; the
    /// 10-second flush rule measures from here, including before the
    /// first flush of a run (see `slot86_used_flush_due`).
    first_unsaved_at: Option<Instant>,
}

static SLOT86_USED_PIPELINES: Mutex<Slot86UsedPipelines> = Mutex::new(Slot86UsedPipelines {
    previous_first: VecDeque::new(),
    first: VecDeque::new(),
    order: VecDeque::new(),
    set: std::collections::BTreeSet::new(),
    loaded: false,
    unsaved: 0,
    last_save: None,
    first_unsaved_at: None,
});

fn slot86_used_hex(digest: &[u8; 32]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut text = String::with_capacity(64);
    for byte in digest {
        text.push(HEX[(byte >> 4) as usize] as char);
        text.push(HEX[(byte & 0xf) as usize] as char);
    }
    text
}

fn slot86_used_parse_hex(line: &str) -> Option<[u8; 32]> {
    let bytes = line.as_bytes();
    if bytes.len() != 64 {
        return None;
    }
    let nibble = |byte: u8| -> Option<u8> {
        match byte {
            b'0'..=b'9' => Some(byte - b'0'),
            b'a'..=b'f' => Some(byte - b'a' + 10),
            b'A'..=b'F' => Some(byte - b'A' + 10),
            _ => None,
        }
    };
    let mut digest = [0u8; 32];
    for (index, pair) in bytes.chunks_exact(2).enumerate() {
        digest[index] = (nibble(pair[0])? << 4) | nibble(pair[1])?;
    }
    Some(digest)
}

impl Slot86UsedPipelines {
    fn new() -> Self {
        Self {
            previous_first: VecDeque::new(),
            first: VecDeque::new(),
            order: VecDeque::new(),
            set: std::collections::BTreeSet::new(),
            loaded: false,
            unsaved: 0,
            last_save: None,
            first_unsaved_at: None,
        }
    }

    /// Moves `digest` to the most-recent front (inserting and evicting
    /// the least-recent entry past the cap when new). Returns whether
    /// the order changed, i.e. whether the file needs a rewrite.
    fn note(&mut self, digest: [u8; 32]) -> bool {
        let early = self.first.len() < SLOT86_FIRST_BINDS_MAX && !self.first.contains(&digest);
        if early {
            self.first.push_back(digest);
        }
        if self.set.contains(&digest) {
            if self.order.front() == Some(&digest) {
                return early;
            }
            if let Some(at) = self.order.iter().position(|held| *held == digest) {
                self.order.remove(at);
            }
            self.order.push_front(digest);
            return true;
        }
        self.set.insert(digest);
        self.order.push_front(digest);
        if self.order.len() > SLOT86_USED_PIPELINES_MAX {
            if let Some(evicted) = self.order.pop_back() {
                self.set.remove(&evicted);
            }
        }
        true
    }
}

fn slot86_used_pipelines_path() -> Option<std::path::PathBuf> {
    // Unit tests exercise save/load on explicit paths; the global
    // wrappers must not read or write a developer's real cache during
    // `cargo test` (the in-memory list still operates under test).
    #[cfg(test)]
    {
        return None;
    }
    #[cfg(not(test))]
    {
        if let Some(raw) = std::env::var_os("XENORA_BINARY_ARCHIVE_DIR") {
            let dir = std::path::PathBuf::from(raw);
            if !dir.is_absolute() {
                return None;
            }
            return Some(dir.join(SLOT86_USED_PIPELINES_FILE));
        }
        let home = std::path::PathBuf::from(std::env::var_os("HOME")?);
        let cache = crate::output_path::macos_cache_directory(&home).ok()?;
        Some(
            cache
                .join("metal-binary-archives")
                .join(SLOT86_USED_PIPELINES_FILE),
        )
    }
}

#[cfg(test)]
fn slot86_used_load(path: &std::path::Path) -> VecDeque<[u8; 32]> {
    slot86_load_hints(path, &mut VecDeque::new())
}

fn slot86_load_hints(path: &std::path::Path, first: &mut VecDeque<[u8; 32]>) -> VecDeque<[u8; 32]> {
    use std::io::BufRead as _;
    let mut order = VecDeque::new();
    let Ok(file) = std::fs::File::open(path) else {
        return order;
    };
    let mut seen = std::collections::BTreeSet::new();
    // The file is most-recent-first and we only ever write the capped
    // list, so scanning is bounded well past the cap for stray lines.
    for line in std::io::BufReader::new(std::io::Read::take(file, 1 << 20))
        .lines()
        .take(SLOT86_USED_PIPELINES_MAX * 2)
    {
        let Ok(line) = line else { break };
        if let Some(hex) = line.strip_prefix("# first ")
            && first.len() < SLOT86_FIRST_BINDS_MAX
            && let Some(digest) = slot86_used_parse_hex(hex)
            && !first.contains(&digest)
        {
            first.push_back(digest);
        }
        let Some(digest) = slot86_used_parse_hex(line.trim()) else {
            continue;
        };
        if seen.insert(digest) {
            order.push_back(digest);
            if order.len() >= SLOT86_USED_PIPELINES_MAX {
                break;
            }
        }
    }
    order
}

fn slot86_used_save(path: &std::path::Path, order: &VecDeque<[u8; 32]>, first: &VecDeque<[u8;32]>) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    let mut text = String::with_capacity(order.len() * 65 + 128);
    text.push_str("# pso used pipelines v2: BLAKE3(used identity) hex, most-recent-first\n");
    // Older readers skip comments. Publish both lists in one atomic rename.
    for digest in first {
        text.push_str("# first ");
        text.push_str(&slot86_used_hex(digest));
        text.push('\n');
    }
    for digest in order {
        text.push_str(&slot86_used_hex(digest));
        text.push('\n');
    }
    let tmp_path = path.with_extension(format!("tmp-{}", std::process::id()));
    let written = std::fs::write(&tmp_path, &text).and_then(|()| std::fs::rename(&tmp_path, path));
    if written.is_err() {
        let _ = std::fs::remove_file(&tmp_path);
    }
    written
}

fn slot86_used_ensure_loaded(used: &mut Slot86UsedPipelines) {
    if used.loaded {
        return;
    }
    used.loaded = true;
    let Some(path) = slot86_used_pipelines_path() else {
        return;
    };
    for digest in slot86_load_hints(&path, &mut used.previous_first) {
        if used.set.insert(digest) {
            used.order.push_back(digest);
        }
    }
}

/// Stable cross-run pipeline identity digest for the used list:
/// BLAKE3 over the key-version byte, the per-stage SHA-256 code
/// digests, the derived `PipelineSpec`, numeric census records, and
/// depth/stencil state -- the same content encodings the dedup cache
/// key uses, minus its per-process parts (`state_token` = address of
/// `ServicesState`, runtime device handle, V36 root handle). Those
/// change every run, so a persisted digest of the dedup key would
/// never match next run. A false positive here only earns a pipeline
/// the priority lane (a scheduling hint), never a wrong pipeline: the
/// compile itself still runs from the snapshot. Computed once per
/// distinct pipeline (at snapshot build, or at a creation-time
/// success) and carried in the snapshot / sharing entry thereafter,
/// so register, bind, and evict paths never rebuild it. Version 2
/// domain (see `SLOT86_PSO_KEY_VERSION`): v1 persisted digests do not
/// match and simply never hit.
fn slot86_used_digest_parts(
    vertex_digest: &[u8],
    pixel_digest: &[u8],
    spec_bytes: &[u8],
    records_bytes: &[u8],
    depth_stencil: Option<([u32; 2], [u32; 7])>,
) -> [u8; 32] {
    let mut key = Vec::new();
    key.push(SLOT86_PSO_KEY_VERSION);
    slot86_pso_cache_bytes(&mut key, vertex_digest);
    slot86_pso_cache_bytes(&mut key, pixel_digest);
    key.extend_from_slice(spec_bytes);
    key.extend_from_slice(records_bytes);
    match depth_stencil {
        Some((depth, stencil)) => {
            key.push(1);
            for value in depth.iter().chain(stencil.iter()) {
                slot86_pso_cache_u32(&mut key, *value);
            }
        }
        None => key.push(0),
    }
    slot86_blake3(&key)
}

/// Whether this pipeline (by its precomputed used digest) was bound
/// successfully by this or a previous run. Loads the persisted list
/// on first use; a missing or unreadable file simply yields an empty
/// list.
fn slot86_used_pipelines_contains_digest(digest: &[u8; 32]) -> bool {
    if !slot86_prewarm_enabled() {
        return false;
    }
    let mut used = SLOT86_USED_PIPELINES
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    slot86_used_ensure_loaded(&mut used);
    used.set.contains(digest) || used.previous_first.contains(digest)
}

/// Position of `digest` in a most-recent-first used list: `0` is the most
/// recently bound pipeline. Pure so the priority-lane ordering test can
/// pin it against a synthetic list. `None` (absent) is the common case for
/// pipelines this run has never bound.
fn slot86_used_rank_in(order: &VecDeque<[u8; 32]>, digest: &[u8; 32]) -> Option<usize> {
    order.iter().position(|held| held == digest)
}

/// [`slot86_used_rank_in`] over the process-wide list, loading the
/// persisted file on first use. A missing or unreadable file leaves the
/// list empty. Startup binds precede the recency list.
fn slot86_used_rank(digest: &[u8; 32]) -> Option<usize> {
    if !slot86_prewarm_enabled() {
        return None;
    }
    let mut used = SLOT86_USED_PIPELINES
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    slot86_used_ensure_loaded(&mut used);
    used.rank(digest)
}

impl Slot86UsedPipelines {
    fn rank(&self, digest: &[u8; 32]) -> Option<usize> {
        slot86_used_rank_in(&self.previous_first, digest).or_else(|| {
            slot86_used_rank_in(&self.order, digest).map(|rank| self.previous_first.len() + rank)
        })
    }
}

/// Whether the throttled writer should flush at `now`: at least 64
/// changes pending and (no save yet this run, or at least a second
/// since the last), or any change pending for at least 10 s measured
/// from the batch's first change. The first-flush case matters: a run
/// that binds only a handful of pipelines (wr114 recorded five) never
/// reached 64 changes, and the previous `last_save`-`None` branch
/// ignored elapsed time entirely, so no flush ever fired and the file
/// stayed absent -- the 10 s rule now measures from
/// `first_unsaved_at` whether or not a save has happened yet.
fn slot86_used_flush_due(used: &Slot86UsedPipelines, now: Instant) -> bool {
    if used.unsaved == 0 {
        return false;
    }
    let since_last = used.last_save.and_then(|at| now.checked_duration_since(at));
    let since_first = used
        .first_unsaved_at
        .and_then(|at| now.checked_duration_since(at));
    (used.unsaved >= 64 && since_last.is_none_or(|elapsed| elapsed >= Duration::from_secs(1)))
        || since_first.is_some_and(|elapsed| elapsed >= Duration::from_secs(10))
}

/// Flushes the used list to `path` when changes are pending, resetting
/// the dirty batch on success. Returns whether a write happened; a
/// failure keeps the dirty batch for a later retry.
fn slot86_flush_used_to(used: &mut Slot86UsedPipelines, path: &std::path::Path) -> bool {
    if used.unsaved == 0 {
        return false;
    }
    if slot86_used_save(path, &used.order, &used.first).is_ok() {
        used.unsaved = 0;
        used.last_save = Some(Instant::now());
        used.first_unsaved_at = None;
        true
    } else {
        false
    }
}

/// Finish-time flush of the used-pipeline list: writes any pending
/// changes unconditionally, ignoring the mid-run throttle. Called by
/// the CLI binary-archive session at `finish` (and its `Drop`
/// backstop) so the cross-run priority hint persists even when a run
/// bound fewer pipelines than the throttle's 64-change threshold.
/// Best-effort and idempotent: with nothing pending (or the prewarm
/// pool disabled, which records nothing) it writes nothing. A write
/// (or a failed write, which keeps the pending batch) logs one line
/// so a run log proves the hint persisted without inspecting the file.
pub fn slot86_flush_used_pipelines() {
    use std::sync::atomic::Ordering::Relaxed;
    let guest_pso_requests = SLOT86_CREATION_ATTEMPTS.load(Relaxed);
    let early_memo_hits = SLOT86_EARLY_MEMO_HITS.load(Relaxed);
    let pipeline_cache_hits = SLOT86_PIPELINE_CACHE_HITS.load(Relaxed);
    let prewarm_promotions = SLOT86_PREWARM_PROMOTIONS.load(Relaxed);
    let unique_native_pipelines = SLOT86_PIPELINE_CACHE
        .lock()
        .map_or(0, |cache| cache.map.len());
    eprintln!(
        "[SLOT86-CREATION-COUNTS] guest_pso_requests={guest_pso_requests} unique_native_pipelines={unique_native_pipelines} compiler_invocations={} cache_hits={} early_memo_hits={early_memo_hits} pipeline_cache_hits={pipeline_cache_hits} prewarm_promotions={prewarm_promotions} deferred_registrations={} deferred_reuses={} sharing_hits={} sharing_misses={} sharing_no_key={} compile_ms={} compile_max_ms={} compile_failures={} bind_waits={} bind_wait_ms={} bind_wait_max_ms={} bind_wait_failed={} bind_wait_failed_ms={} wait_allowance_exhausted={} prewarm_landed={}",
        SLOT86_COMPILER_INVOCATIONS.load(Relaxed),
        early_memo_hits + pipeline_cache_hits + prewarm_promotions,
        SLOT86_DEFERRED_REGISTRATIONS.load(Relaxed),
        SLOT86_DEFERRED_REUSES.load(Relaxed),
        SLOT86_SHARING_HITS.load(Relaxed),
        SLOT86_SHARING_MISSES.load(Relaxed),
        SLOT86_SHARING_NO_KEY.load(Relaxed),
        slot86_live_ms(SLOT86_HITCH_COMPILE_NS.load(Relaxed)),
        slot86_live_ms(SLOT86_HITCH_COMPILE_MAX_NS.load(Relaxed)),
        SLOT86_HITCH_COMPILE_FAILURES.load(Relaxed),
        SLOT86_HITCH_BIND_WAITS.load(Relaxed),
        slot86_live_ms(SLOT86_HITCH_BIND_WAIT_NS.load(Relaxed)),
        slot86_live_ms(SLOT86_HITCH_BIND_WAIT_MAX_NS.load(Relaxed)),
        SLOT86_HITCH_BIND_WAIT_FAILED.load(Relaxed),
        slot86_live_ms(SLOT86_HITCH_BIND_WAIT_FAILED_NS.load(Relaxed)),
        dxil_bind_wait_allowance_exhausted(),
        SLOT86_HITCH_PREWARM_LANDED.load(Relaxed),
    );
    if !slot86_prewarm_enabled() {
        return;
    }
    let mut used = SLOT86_USED_PIPELINES
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    slot86_used_ensure_loaded(&mut used);
    if let Some(path) = slot86_used_pipelines_path() {
        let pending = used.unsaved;
        if slot86_flush_used_to(&mut used, &path) {
            eprintln!(
                "[SLOT86-USED-FLUSH] flushed pending={pending} total={} path={}",
                used.order.len(),
                path.display()
            );
        } else if pending > 0 {
            eprintln!(
                "[SLOT86-USED-FLUSH] write failed pending={pending} retained path={}",
                path.display()
            );
        }
    }
}

/// Records a pipeline identity as most-recently used. Persistence is
/// throttled (see `slot86_used_flush_due`) -- never a whole-file
/// rewrite per bind. Best-effort: a persistence failure keeps the
/// dirty counter and never affects the caller.
fn slot86_note_used_digest(digest: [u8; 32]) {
    if !slot86_prewarm_enabled() {
        return;
    }
    let mut used = SLOT86_USED_PIPELINES
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    slot86_used_ensure_loaded(&mut used);
    if !used.note(digest) {
        return;
    }
    if used.unsaved == 0 {
        used.first_unsaved_at = Some(Instant::now());
    }
    used.unsaved += 1;
    if slot86_used_flush_due(&used, Instant::now())
        && let Some(path) = slot86_used_pipelines_path()
    {
        let _ = slot86_flush_used_to(&mut used, &path);
    }
}

// SLOT86_PREWARM_POOL: background prewarm of deferred snapshots.
//
// Measured shape: a run presenting ~1340 frames at ~2.5-3 fps with
// ~13 ms GPU time -- each new pipeline bound for the first time paid a
// synchronous native compile on the guest thread (~400 ms frame
// interval), because lazy creation recorded the snapshot but only the
// bind-time retry compiled it. Creation now queues the snapshot here
// (from `slot86_register_deferred_retry`, the single recording point
// for both the lazy and the native-failure sites) and a bounded worker
// pool compiles it ahead of first use on UTILITY-QoS host threads (the
// `tasks.rs` `apply_host_qos` pattern), never on the guest thread.
//
// Thread-safety is the existing retry registry's: enqueueing claims the
// entry (`in_flight = true`, `attempts += 1`) exactly as the former
// inline bind retry did, so a bind arriving mid-compile sees
// `RefusedRecent` and the `dxil.rs` waiting loop polls for the outcome
// within its existing deadline. The worker needs only owned handles --
// the shared snapshot and an `Arc` clone of the state's graphics
// context -- so no worker ever touches the Objects table or borrows
// `ServicesState`/`Mutex` references across threads. On success it
// parks the finished handle in the entry (`prewarmed`); the bind that
// consumes it re-validates the device and object and promotes/destroys
// exactly as the former inline path did. On failure (including a
// caught backend panic) it records the failure timestamp and clears
// the claim exactly like a bind failure (`slot86_note_retry_failure`),
// so the timestamp guard and no-retry-storm behaviour are unchanged.
// A completion whose snapshot
// no longer matches the entry (the guest released the handle and its
// address was reused meanwhile) destroys its orphaned pipeline instead
// of writing into the new object's entry.
//
// Bounds: workers = `min(available_parallelism - 2, 6)`, floor 2 (the
// workers compile through the ordinary frontend/Metal pipeline path:
// the pure-CPU translation phase parallelizes up to the loader's
// bounded permits, Metal library compiles on a cache miss stay serial
// (fail-closed converter-analogue gate in `xenora-metal`), pipeline
// builds that miss the binary archive take a bounded semaphore, and
// archive hits stay unthrottled -- see the gate note in
// `graphics/pipelines.rs`; six caps the RAM of concurrent compiles), a
// 512-job queue per lane, and at most one queued/running
// compile per pipeline-cache key (the enumeration creates the same
// content many times; distinct handles sharing a key queue their own
// compile at bind once the active key frees). Past the first success
// for a key, creation-time enqueues shed entirely (the key is
// remembered in `succeeded_cache_keys`): a duplicate handle cannot
// reuse the parked handle, so re-compiling it at creation only feeds
// parked eviction; bind-requested enqueues still compile. When the relevant lane
// is full the entry is left unclaimed, so shedding prewarm work
// degrades to a loud bind drop and a later bind retry rather than
// blocking creation. Parked-undrawn retention
// past landing is bounded separately at `SLOT86_PARKED_MAX` by
// `slot86_evict_excess_parked` (oldest-first, screen/lasting/used
// exempt). `XENORA_PSO_PREWARM=0`
// disables the pool entirely: creation enqueues nothing and
// bind-requested enqueues shed, so deferred binds drop loudly and
// retry at later binds instead of ever compiling on the guest thread.
//
// Priority lanes: the queue is three lanes popped in order
// bind-waited, priority (used-hint), creation-only. Jobs for pipelines
// already requested at bind (the waiting loop in `dxil.rs` re-enters
// `slot86_retry_deferred_on_bind`, which promotes its still-queued job to
// the bind-waited lane) jump ahead of used-hint and creation-only jobs,
// and used-hint jobs (whose cache key a previous run bound successfully,
// SLOT86_USED_PIPELINES above) jump ahead of creation-only ones, instead
// of a drawn pipeline's compile sitting behind hundreds of never-drawn
// creations while the bind waits out its bounded budget. Promotion only
// moves an already-admitted job between lanes; claims, dedup, and
// shedding of new enqueues are unchanged.
//
// Priority-lane QoS: a UTILITY worker that pops a priority-lane job
// promotes itself to DEFAULT QoS for that compile, then demotes back
// to UTILITY (see `slot86_prewarm_worker_loop`). A bind-waited compile
// is latency-critical by definition -- the guest thread is blocked
// poll-waiting on it inside its bounded budget (`dxil.rs`
// `DXIL_BIND_WAIT_LONG`, 10 s for grace/screen/lasting binds) -- so
// serving it at UTILITY while the waiter sleeps is a priority
// inversion, the same defect the screen lane below fixes by
// dedication. Promotion is preferred over a dedicated priority
// worker here because it keeps the whole 2-6 UTILITY pool available
// to a priority burst (one dedicated thread would serialize it
// behind a single compile, the accepted cost only for the handful
// of screen passes), needs no extra thread, condvar, or availability
// fallback, and the demotion keeps later creation-only jobs on that
// pooled thread at UTILITY. It is default-on with no env gate of its
// own: `crate::tasks::apply_host_qos` already honors
// `XENORA_HOST_QOS=0` (and is a no-op off macOS ARM64), so the global
// host-QoS opt-out still applies.
//
// Screen lane: screen/fullscreen-class snapshots
// (`slot86_retry_is_screen`, the present-path passes) get a third,
// front-most lane served by one dedicated worker
// (`xenora-pso-screen`) at normal (DEFAULT) QoS instead of UTILITY.
// The render thread blocks on a screen pipeline's first bind, so a
// UTILITY compile it waits on is a priority inversion, and the
// deep creation-only queue must never sit ahead of it. The lane has
// its own condvar (a shared one could wake a UTILITY worker that
// cannot take the job and strand it), and the UTILITY workers never
// pop it: dedication is exclusive. If the dedicated thread fails to
// spawn, screen jobs fall back to the priority lane
// (`SLOT86_SCREEN_WORKER_AVAILABLE` stays false) and are compiled by
// the ordinary pool, and a panic in the dedicated worker's job
// completion is caught, its claim released like an ordinary failure,
// and the loop continues, so the single worker cannot strand its
// lane. A screen compile queued behind one already running on the
// dedicated worker is the accepted cost of that exclusivity; there
// are only a handful of screen passes. `slot86_prewarm_pop_front`
// (the UTILITY lanes) is unchanged in what it pops; the screen lane
// is popped only by `slot86_prewarm_pop_screen`.
//
// Lifecycle: workers are spawned lazily on first enqueue, are named
// `xenora-pso-prewarm`, and park on a condvar when idle. They are
// deliberately detached and never joined: the pool is process-lifetime
// state (like the retry registry it feeds), there is no owner whose
// drop could run a shutdown, and process exit simply abandons the
// parked threads. Dropping queued jobs mid-compile is unnecessary
// because every job owns its inputs (`Arc` snapshot + graphicsArc).
const SLOT86_PREWARM_WORKERS_MIN: usize = 2;
const SLOT86_PREWARM_WORKERS_MAX: usize = 6;
const SLOT86_PREWARM_QUEUE_MAX: usize = 512;
/// Cap on remembered successfully-compiled cache keys (see
/// `succeeded_cache_keys` below); matches the snapshot-sharing cap.
const SLOT86_PREWARM_SUCCEEDED_MAX: usize = 8192;

/// Normal QoS for the dedicated screen worker, and for a UTILITY
/// worker promoted for one priority-lane compile (see the
/// SLOT86_PREWARM_POOL priority-lane QoS note): Apple's
/// `QOS_CLASS_DEFAULT` (`<sys/qos.h>`, 0x15), mirroring the
/// BACKGROUND/UTILITY raw values `tasks.rs` spells out for
/// `apply_host_qos`. Local to this file so the screen lane needs no
/// change outside `pso.rs`; on non-macOS hosts `apply_host_qos` is a
/// no-op and the value is unused.
const SLOT86_QOS_CLASS_DEFAULT: u32 = 0x15;

/// Set when the dedicated screen worker thread was spawned; screen
/// snapshots queue on the screen lane only while this holds, and on
/// the priority lane otherwise (see the SLOT86_PREWARM_POOL screen
/// lane note above).
static SLOT86_SCREEN_WORKER_AVAILABLE: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Worker count for `parallelism` logical cores:
/// `min(parallelism - 2, 6)`, floored at 2 so a small machine still
/// gets a pipelined pool. Two cores are left for the guest thread and
/// host runtime; six caps concurrent-compile RAM.
fn slot86_prewarm_worker_count_for(parallelism: usize) -> usize {
    parallelism
        .saturating_sub(2)
        .clamp(SLOT86_PREWARM_WORKERS_MIN, SLOT86_PREWARM_WORKERS_MAX)
}

fn slot86_prewarm_worker_count() -> usize {
    let parallelism = std::thread::available_parallelism()
        .map_or(SLOT86_PREWARM_WORKERS_MIN, |count| count.get());
    slot86_prewarm_worker_count_for(parallelism)
}

struct Slot86PrewarmJob {
    key: Slot86DeferredRetryKey,
    snapshot: Arc<Slot86DeferredRetrySnapshot>,
    graphics: Arc<Mutex<crate::graphics::GraphicsContext>>,
    /// Startup or recency rank at enqueue time (`None` when absent, which
    /// includes a missing/unreadable list file). Orders priority work
    /// and the speculative tail of the screen lane.
    used_rank: Option<usize>,
}

/// Per-worker scratch for the prewarm loop. One belongs to each worker OS
/// thread for its lifetime, so a worker owns the compile-descriptor key of
/// the job it is running instead of allocating (and re-deriving) a fresh
/// copy per job. `present` distinguishes "no key" from an empty key, which
/// the dedup maps would otherwise conflate.
#[derive(Default)]
struct Slot86PrewarmScratch {
    dedup_key_buffer: Vec<u8>,
    present: bool,
}

impl Slot86PrewarmScratch {
    /// Copies `key` into the worker's buffer, reusing its capacity.
    fn set_dedup_key(&mut self, key: Option<&Vec<u8>>) {
        self.dedup_key_buffer.clear();
        match key {
            Some(key) => {
                self.dedup_key_buffer.extend_from_slice(key);
                self.present = true;
            }
            None => self.present = false,
        }
    }

    fn dedup_key(&self) -> Option<&[u8]> {
        self.present.then(|| self.dedup_key_buffer.as_slice())
    }
}

// Only speculative jobs use byte count as a compile-cost estimate. Keep
// bind order and persisted use rank independent of shader size.
fn slot86_push_largest_first<T>(queue: &mut VecDeque<T>, job: T, bytes: impl Fn(&T) -> usize) {
    let size = bytes(&job);
    let at = queue.partition_point(|queued| bytes(queued) >= size);
    queue.insert(at, job);
}

#[test]
fn speculative_prebuild_preserves_fifo_for_equal_sizes() {
    let mut queue = VecDeque::new();
    for job in [(3, 'a'), (1, 'b'), (3, 'c'), (5, 'd')] {
        slot86_push_largest_first(&mut queue, job, |job| job.0);
    }
    assert_eq!(queue, [(5, 'd'), (3, 'a'), (3, 'c'), (1, 'b')]);
}

struct Slot86PrewarmInner {
    /// Creation-only prewarm jobs, largest combined shader size first.
    queue: VecDeque<Slot86PrewarmJob>,
    /// Bind-requested jobs: a bind is blocked on these right now (the
    /// waiting loop in `dxil.rs`), FIFO in bind order. Popped before
    /// `priority_queue`, because a bind-waited compile is the next
    /// pipeline the guest actually needs, while a priority entry may
    /// only be a speculative used-pipeline hint.
    bind_queue: VecDeque<Slot86PrewarmJob>,
    /// Used-pipeline hint and other bind-requested jobs, ordered by the
    /// persisted startup and recency ranks, then largest first.
    priority_queue: VecDeque<Slot86PrewarmJob>,
    /// Prefix of the screen queue promoted by live binds, in bind order.
    screen_requested: usize,
    /// Screen-class jobs, live binds first, then by used rank. Only the
    /// dedicated screen worker pops this lane (see
    /// `slot86_prewarm_pop_screen`); the UTILITY workers never do.
    screen_queue: VecDeque<Slot86PrewarmJob>,
    /// Cache keys with a queued or running compile, for dedup.
    active_cache_keys: BTreeMap<Vec<u8>, ()>,
    /// Cache keys whose background compile already succeeded once
    /// this process. A later duplicate handle with such a key cannot
    /// reuse the parked handle (two COM objects over one handle would
    /// let the first final Release destroy it under the second), so
    /// its creation-time compile is only a head start that parked
    /// eviction usually destroys unused -- measured in record 80:
    /// 46,042 `[SLOT86-PARKED-EVICT]` lines against 2 promotions, over
    /// ~50k creations spanning only ~124 distinct VS/PS signature
    /// pairs. Creation-time (non-priority) enqueues for these keys
    /// shed here; a real bind still enqueues on the priority lane
    /// (`priority == true` bypasses this memo) and compiles fresh for
    /// its own COM object. Failures are never recorded: a transient
    /// refusal (no backend yet) must not suppress later attempts.
    succeeded_cache_keys: BTreeMap<Vec<u8>, ()>,
}

static SLOT86_PREWARM_INNER: Mutex<Slot86PrewarmInner> = Mutex::new(Slot86PrewarmInner {
    queue: VecDeque::new(),
    bind_queue: VecDeque::new(),
    priority_queue: VecDeque::new(),
    screen_requested: 0,
    screen_queue: VecDeque::new(),
    active_cache_keys: BTreeMap::new(),
    succeeded_cache_keys: BTreeMap::new(),
});

/// Which queue a prewarm job should come from next (see
/// `slot86_prewarm_pop_front`). `bool` is the QoS-promotion class:
/// bind-waited and priority-lane jobs are latency-critical, normal-lane
/// jobs are speculative.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Slot86PrewarmLane {
    Bind,
    Priority,
    Normal,
}

/// Lane precedence given each lane's depth, in fifo order: a bind is
/// blocked on the first lane, a used-pipeline hint or creation-priority
/// job on the second, speculative creation on the last. Pure so the
/// ordering is pinned without building jobs.
fn slot86_prewarm_next_lane(
    bind: usize,
    priority: usize,
    normal: usize,
) -> Option<(Slot86PrewarmLane, bool)> {
    if bind > 0 {
        Some((Slot86PrewarmLane::Bind, true))
    } else if priority > 0 {
        Some((Slot86PrewarmLane::Priority, true))
    } else if normal > 0 {
        Some((Slot86PrewarmLane::Normal, false))
    } else {
        None
    }
}

/// Lower startup/recency rank wins. Equal ranks defer to the size estimate.
fn slot86_priority_yields(queued_rank: Option<usize>, rank: Option<usize>) -> bool {
    match (queued_rank, rank) {
        (Some(queued_rank), Some(rank)) => queued_rank > rank,
        (None, Some(_)) => true,
        _ => false,
    }
}

impl Slot86PrewarmJob {
    fn weight(&self) -> usize {
        self.snapshot.vertex_code.len().saturating_add(self.snapshot.pixel_code.len())
    }

    fn yields_to(&self, other: &Self) -> bool {
        slot86_priority_yields(self.used_rank, other.used_rank)
            || (self.used_rank == other.used_rank && self.weight() < other.weight())
    }
}

fn slot86_priority_push(
    queue: &mut VecDeque<Slot86PrewarmJob>,
    job: Slot86PrewarmJob,
) {
    let at = queue.partition_point(|queued| !queued.yields_to(&job));
    queue.insert(at, job);
}

/// Pops the next UTILITY-pool job: bind-waited lane first, then the
/// used-hint priority lane, then the normal lane. The screen lane is
/// deliberately not popped here; it belongs exclusively to the
/// dedicated screen worker. The returned flag is the popped job's
/// priority origin (`true` = bind or priority lane) so the worker can
/// promote its QoS for exactly that compile (see the SLOT86_PREWARM_POOL
/// priority-lane QoS note).
fn slot86_prewarm_pop_front(inner: &mut Slot86PrewarmInner) -> Option<(Slot86PrewarmJob, bool)> {
    let (lane, prioritized) = slot86_prewarm_next_lane(
        inner.bind_queue.len(),
        inner.priority_queue.len(),
        inner.queue.len(),
    )?;
    let job = match lane {
        Slot86PrewarmLane::Bind => inner.bind_queue.pop_front(),
        Slot86PrewarmLane::Priority => inner.priority_queue.pop_front(),
        Slot86PrewarmLane::Normal => inner.queue.pop_front(),
    }?;
    Some((job, prioritized))
}

fn slot86_push_screen(inner: &mut Slot86PrewarmInner, job: Slot86PrewarmJob, bind: bool) {
    if bind {
        inner.screen_queue.insert(inner.screen_requested, job);
        inner.screen_requested += 1;
    } else {
        let at = inner
            .screen_queue
            .iter()
            .enumerate()
            .skip(inner.screen_requested)
            .find(|(_, queued)| queued.yields_to(&job))
            .map_or(inner.screen_queue.len(), |(at, _)| at);
        inner.screen_queue.insert(at, job);
    }
}

/// Pops the next screen-lane job (dedicated worker only).
fn slot86_prewarm_pop_screen(inner: &mut Slot86PrewarmInner) -> Option<Slot86PrewarmJob> {
    let job = inner.screen_queue.pop_front()?;
    inner.screen_requested = inner.screen_requested.saturating_sub(1);
    Some(job)
}

fn slot86_promote_screen(inner: &mut Slot86PrewarmInner, key: &Slot86DeferredRetryKey) -> bool {
    let Some(at) = inner.screen_queue.iter().position(|job| job.key == *key) else {
        return false;
    };
    if at >= inner.screen_requested {
        // Keep earlier binds ahead and preserve rank order in the remaining tail.
        if at != inner.screen_requested {
            let job = inner.screen_queue.remove(at).expect("position found above");
            inner.screen_queue.insert(inner.screen_requested, job);
        }
        inner.screen_requested += 1;
    }
    true
}

/// Moves `key`'s queued job to the back of the bind-waited lane (bind
/// order preserved: the first bind to promote is the first served).
/// Returns false when no queued job matches (already running or never
/// queued); the entry's `in_flight` claim is untouched either way.
fn slot86_prewarm_promote_in(inner: &mut Slot86PrewarmInner, key: &Slot86DeferredRetryKey) -> bool {
    if inner.bind_queue.iter().any(|job| job.key == *key) {
        return false;
    }
    let job = inner
        .queue
        .iter()
        .position(|job| job.key == *key)
        .and_then(|at| inner.queue.remove(at))
        .or_else(|| {
            inner
                .priority_queue
                .iter()
                .position(|job| job.key == *key)
                .and_then(|at| inner.priority_queue.remove(at))
        });
    let Some(job) = job else {
        return false;
    };
    inner.bind_queue.push_back(job);
    true
}

/// Promotes `key`'s queued prewarm job so waiting binds reach it
/// before creation-only work queued ahead of it. A no-op when the job
/// is already running (the bind waiting loop already waits on that
/// compile) or was never admitted. Locks only the pool inner; the
/// caller must not hold the retry registry across this call, keeping
/// the pool-inner-then-registry lock order.
fn slot86_prewarm_promote(key: &Slot86DeferredRetryKey) {
    let (promoted, screen_queued) = {
        let mut inner = SLOT86_PREWARM_INNER
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let screen_queued = slot86_promote_screen(&mut inner, key);
        let promoted = !screen_queued && slot86_prewarm_promote_in(&mut inner, key);
        (promoted, screen_queued)
    };
    if promoted {
        SLOT86_PREWARM_CV.notify_one();
    }
    if screen_queued {
        // Already on the front-most lane; just make sure the
        // dedicated worker is awake to take it.
        SLOT86_PREWARM_SCREEN_CV.notify_one();
    }
}
static SLOT86_PREWARM_CV: std::sync::Condvar = std::sync::Condvar::new();
/// Screen lane's own condvar, so a screen enqueue wakes only the
/// dedicated worker (a shared condvar could wake a UTILITY worker
/// that cannot pop the screen lane and strand the job).
static SLOT86_PREWARM_SCREEN_CV: std::sync::Condvar = std::sync::Condvar::new();
static SLOT86_PREWARM_STARTED: std::sync::OnceLock<()> = std::sync::OnceLock::new();

fn slot86_prewarm_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| !std::env::var_os("XENORA_PSO_PREWARM").is_some_and(|v| v == "0"))
}

// Prime only the existing exact-content parser memos. Guest registration
// still supplies both stages, state, and all pair-wise admission checks.
fn slot86_prime_shader(blob: &[u8]) -> bool {
    use crate::cci::ShaderStage::{Pixel, Vertex};
    for stage in [Vertex, Pixel] {
        if let Ok(shader) = crate::cci::ConsoleShader::parse(blob, stage) {
            slot86_authored_parse_remember_success(
                slot86_stage_blob_digest(stage, blob),
                slot86_console_shader_into_owned(shader),
            );
            return true;
        }
        if let Ok(programs) = crate::cci::phoenix_v3_extract_numeric_programs(blob, stage)
            && programs.len() == 1
        {
            let key = slot86_stage_blob_digest(stage, blob);
            slot86_authored_parse_remember_failure(key.clone());
            slot86_numeric_cache_put(key, Ok(Arc::from(programs)));
            return true;
        }
    }
    false
}

fn slot86_start_discovery() {
    static STARTED: std::sync::OnceLock<()> = std::sync::OnceLock::new();
    STARTED.get_or_init(|| {
        if cfg!(test) || !slot86_prewarm_enabled() {
            return;
        }
        let Some(path) = std::env::var_os("XENORA_SHADER_ARCHIVE").map(std::path::PathBuf::from) else {
            return;
        };
        if !path.is_absolute() {
            eprintln!("[SLOT86] XENORA_SHADER_ARCHIVE requires an absolute path");
            return;
        }
        let spawned = std::thread::Builder::new().name("xenora-shader-discovery".into()).spawn(move || {
            crate::tasks::apply_host_qos(crate::tasks::QOS_CLASS_UTILITY);
            if !path.is_file() {
                eprintln!("[SLOT86] shader archive must be a regular file");
                return;
            }
            let result = std::fs::File::open(path).and_then(|file| {
                let size = file.metadata()?.len();
                discover_shader_containers(std::io::Read::take(file, size), slot86_prime_shader)
            });
            match result {
                Ok(index) => eprintln!("[SLOT86] archive unique shader hints={}", index.len()),
                Err(error) => eprintln!("[SLOT86] shader archive scan failed: {error}"),
            }
        });
        if let Err(error) = spawned {
            eprintln!("[SLOT86] shader discovery worker failed: {error}");
        }
    });
}

fn slot86_prewarm_ensure_pool() {
    SLOT86_PREWARM_STARTED.get_or_init(|| {
        for _ in 0..slot86_prewarm_worker_count() {
            let spawned = std::thread::Builder::new()
                .name("xenora-pso-prewarm".into())
                .spawn(|| {
                    crate::tasks::apply_host_qos(crate::tasks::QOS_CLASS_UTILITY);
                    slot86_prewarm_worker_loop(false);
                });
            if spawned.is_err() {
                // A smaller (or empty) pool still serves binds whose
                // compiles were queued before the failure; binds whose
                // enqueue is shed drop loudly at the caller instead of
                // compiling on the guest thread.
                break;
            }
        }
        // One dedicated screen worker at normal QoS, on top of the
        // UTILITY pool: screen compiles run ahead of the priority
        // lane and never at UTILITY while the render thread waits on
        // them. Attempted even when a UTILITY spawn failed above; on
        // failure `SLOT86_SCREEN_WORKER_AVAILABLE` stays false and
        // screen jobs fall back to the priority lane.
        let spawned = std::thread::Builder::new()
            .name("xenora-pso-screen".into())
            .spawn(|| {
                crate::tasks::apply_host_qos(SLOT86_QOS_CLASS_DEFAULT);
                slot86_prewarm_worker_loop(true);
            });
        SLOT86_SCREEN_WORKER_AVAILABLE.store(spawned.is_ok(), std::sync::atomic::Ordering::Relaxed);
    });
}

/// Claims the retry entry for `pipeline` and queues its snapshot for
/// background compilation. `priority` marks a used-pipeline hint (the
/// cache key was bound successfully before; see SLOT86_USED_PIPELINES)
/// and `bind_waited` marks a bind blocked on this compile right now;
/// the latter takes the front-most bind-waited lane. A
/// screen-class snapshot (`snapshot.screen`) instead takes the
/// dedicated screen lane when that worker is running -- ahead of
/// both -- and the bind/priority lane when it is not.
/// Returns false
/// (entry left unclaimed, so the bind drops loudly / retries at a
/// later bind) when prewarm is disabled, the target lane is full, or
/// the same
/// cache key is already queued/running for another handle. Lock order
/// is pool-inner then retry-registry; the worker never holds both at
/// once.
fn slot86_prewarm_try_enqueue(
    objects: &Mutex<Objects>,
    pipeline: u64,
    snapshot: Arc<Slot86DeferredRetrySnapshot>,
    graphics: &Arc<Mutex<crate::graphics::GraphicsContext>>,
    priority: bool,
    bind_waited: bool,
) -> bool {
    if !slot86_prewarm_enabled() {
        return false;
    }
    slot86_prewarm_ensure_pool();
    let key = slot86_deferred_retry_key(objects, pipeline);
    // Screen snapshots go to the dedicated worker's lane when it is
    // running; otherwise they join the priority lane (the caller
    // already passes `priority` for them, and it is forced here so a
    // future caller cannot strand one in the normal lane).
    let screen_lane = snapshot.screen
        && SLOT86_SCREEN_WORKER_AVAILABLE.load(std::sync::atomic::Ordering::Relaxed);
    let priority = priority || snapshot.screen;
    // Recency of this pipeline in the persisted used list, resolved
    // before the pool lock so the used-list lock is never nested inside
    // it. With no hints, speculative work runs largest first.
    let priority_rank = if priority && !bind_waited {
        slot86_used_rank(&snapshot.used_digest)
    } else {
        None
    };
    // First use derives the deferred compile-dedup key (memoized in
    // the snapshot); resolving it before the pool lock keeps the
    // one-time encoding/digest out of the enqueue lock holder.
    let dedup_key = slot86_snapshot_dedup_key(&snapshot);
    // Cross-handle terminal memo (SLOT86_TERMINAL_MEMO): this content
    // already refused deterministically under another handle. Terminalize
    // this entry in place and shed the enqueue -- no compile is queued
    // or run; the bind drops with the recorded reason (loudly, via the
    // terminal replay in `slot86_retry_deferred_on_bind`). Only an
    // unclaimed entry still holding this exact snapshot is terminalized;
    // an in-flight or prewarmed entry falls through to the ordinary
    // claim logic below. Runs before the pool lock, and the memo lock is
    // released before the registry lock is taken.
    if let Some(memo_key) = dedup_key {
        if let Some(reason) = slot86_terminal_memo_get(memo_key) {
            let terminalized = {
                let Ok(mut retries) = SLOT86_DEFERRED_RETRIES.lock() else {
                    return false;
                };
                let Some(entry) = retries.get_mut(&key) else {
                    return false;
                };
                let matches = entry
                    .snapshot
                    .as_ref()
                    .is_some_and(|current| Arc::ptr_eq(current, &snapshot));
                if matches
                    && !entry.in_flight
                    && entry.prewarmed.is_none()
                    && entry.terminal_refusal.is_none()
                {
                    entry.terminal_refusal = Some(reason);
                    entry.last_failure = Some(Instant::now());
                    true
                } else {
                    false
                }
            };
            if terminalized {
                return false;
            }
        }
    }
    let mut inner = SLOT86_PREWARM_INNER
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let lane_full = if screen_lane {
        inner.screen_queue.len() >= SLOT86_PREWARM_QUEUE_MAX
    } else if bind_waited {
        inner.bind_queue.len() >= SLOT86_PREWARM_QUEUE_MAX
    } else if priority {
        inner.priority_queue.len() >= SLOT86_PREWARM_QUEUE_MAX
    } else {
        inner.queue.len() >= SLOT86_PREWARM_QUEUE_MAX
    };
    if lane_full {
        return false;
    }
    if let Some(dedup_key) = dedup_key {
        if inner.active_cache_keys.contains_key(dedup_key) {
            return false;
        }
        // Duplicate of an already-successfully-compiled key: shed the
        // creation-time head start (see `succeeded_cache_keys`).
        // Priority/screen enqueues are exempt: bind-requested work
        // must compile for its own handle regardless.
        if !priority && inner.succeeded_cache_keys.contains_key(dedup_key) {
            return false;
        }
    }
    {
        let Ok(mut retries) = SLOT86_DEFERRED_RETRIES.lock() else {
            return false;
        };
        let claimed = retries.get_mut(&key).is_some_and(|entry| {
            if entry.in_flight
                || entry.terminal_refusal.is_some()
                || !entry
                    .snapshot
                    .as_ref()
                    .is_some_and(|current| Arc::ptr_eq(current, &snapshot))
            {
                return false;
            }
            entry.in_flight = true;
            entry.attempts += 1;
            entry.claimed_at = Some(Instant::now());
            if bind_waited {
                // A bind is blocked on this compile: its wait clock
                // starts now if an earlier bind did not already start it.
                SLOT86_HITCH_BIND_WAITS.fetch_add(1, AtomicOrdering::Relaxed);
                entry.wait_started.get_or_insert_with(Instant::now);
            }
            true
        });
        if !claimed {
            return false;
        }
    }
    if let Some(dedup_key) = dedup_key {
        inner.active_cache_keys.insert(dedup_key.clone(), ());
    }
    let job = Slot86PrewarmJob {
        key,
        snapshot,
        graphics: Arc::clone(graphics),
        used_rank: priority_rank,
    };
    if screen_lane {
        slot86_push_screen(&mut inner, job, bind_waited);
    } else if bind_waited {
        inner.bind_queue.push_back(job);
    } else if priority {
        slot86_priority_push(&mut inner.priority_queue, job);
    } else {
        slot86_push_largest_first(&mut inner.queue, job, Slot86PrewarmJob::weight);
    }
    drop(inner);
    if screen_lane {
        SLOT86_PREWARM_SCREEN_CV.notify_one();
    } else {
        SLOT86_PREWARM_CV.notify_one();
    }
    slot86_live_milestone();
    true
}

/// UTILITY pool workers (`screen_only == false`, popping the
/// priority/normal lanes) and the dedicated screen worker
/// (`screen_only == true`, popping only the screen lane on its own
/// condvar) share this loop and the job completion below.
fn slot86_prewarm_worker_loop(screen_only: bool) {
    // Owned by this worker for its lifetime: the compile-descriptor key of
    // the job it is running survives an unwind, so the panic path below can
    // release the pool claim without re-deriving it from the snapshot.
    let mut scratch = Slot86PrewarmScratch::default();
    loop {
        let (job, priority_lane) = {
            let mut inner = SLOT86_PREWARM_INNER
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            loop {
                // The screen lane is normalized to `false`: its
                // dedicated worker already runs at DEFAULT QoS and
                // must never be re-set by the priority promotion.
                let popped = if screen_only {
                    slot86_prewarm_pop_screen(&mut inner).map(|job| (job, false))
                } else {
                    slot86_prewarm_pop_front(&mut inner)
                };
                if let Some(popped) = popped {
                    break popped;
                }
                inner = if screen_only {
                    SLOT86_PREWARM_SCREEN_CV
                        .wait(inner)
                        .unwrap_or_else(|e| e.into_inner())
                } else {
                    SLOT86_PREWARM_CV
                        .wait(inner)
                        .unwrap_or_else(|e| e.into_inner())
                };
            }
        };
        // Priority-lane promotion (see the SLOT86_PREWARM_POOL note):
        // this UTILITY worker serves the bind-waited compile at
        // DEFAULT QoS instead of UTILITY while the guest thread
        // poll-waits on it. Demoted back to UTILITY after the job
        // below, on both the success and panic paths, so pooled
        // creation-only work keeps UTILITY placement. Default-on;
        // `apply_host_qos` honors `XENORA_HOST_QOS=0`.
        if priority_lane {
            crate::tasks::apply_host_qos(SLOT86_QOS_CLASS_DEFAULT);
        }
        // The screen worker is the screen lane's only consumer: a
        // panic here must not kill it and strand every queued screen
        // job with its claim held. Release the claim exactly like an
        // ordinary failure (timestamp guard set) and keep looping.
        // (Backend panics are already caught inside the job; this
        // guards only the completion bookkeeping.)
        let key = job.key;
        scratch.set_dedup_key(slot86_snapshot_dedup_key(&job.snapshot));
        if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            slot86_prewarm_run_job(job, &mut scratch)
        }))
        .is_err()
        {
            slot86_note_retry_failure(key, Instant::now());
            if let Some(dedup_key) = scratch.dedup_key() {
                let mut inner = SLOT86_PREWARM_INNER
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                inner.active_cache_keys.remove(dedup_key);
            }
            if std::env::var_os("XENORA_SLOT86_TRACE").is_some() {
                eprintln!(
                    "[SLOT86-PREWARM] pipeline={:#x} background compilation panicked outside the backend; claim released",
                    key.1
                );
            }
        }
        if priority_lane {
            // Reached on the ordinary-completion and caught-panic
            // paths alike: restore this pooled thread to UTILITY so
            // the promotion above never leaks into later
            // creation-only jobs (or its condvar wait).
            crate::tasks::apply_host_qos(crate::tasks::QOS_CLASS_UTILITY);
        }
    }
}

fn slot86_prewarm_run_job(job: Slot86PrewarmJob, scratch: &mut Slot86PrewarmScratch) {
    // A panicking backend must not shrink the pool or strand the
    // claim: record it as an ordinary compilation failure below.
    let compiled = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        slot86_compile_with_graphics(&job.graphics, &job.snapshot)
    })) {
        Ok(result) => result,
        Err(_) => Err(GraphicsError::Unsupported("prewarm compilation panicked")),
    };
    let failed = compiled.is_err();
    let mut parked_now = false;
    let mut orphaned = None;
    // Cross-handle terminal memo (SLOT86_TERMINAL_MEMO): the worker's own
    // scratch already holds the dedup key (copied once when the job was
    // popped), so a deterministic refusal can be recorded under it after
    // the registry lock drops without re-deriving or cloning it here.
    let mut memo_record: Option<(Vec<u8>, String)> = None;
    if let Ok(mut retries) = SLOT86_DEFERRED_RETRIES.lock() {
        let matched = retries.get_mut(&job.key).is_some_and(|entry| {
            entry.in_flight
                && entry
                    .snapshot
                    .as_ref()
                    .is_some_and(|current| Arc::ptr_eq(current, &job.snapshot))
        });
        if matched {
            let entry = retries.get_mut(&job.key).expect("matched above");
            entry.in_flight = false;
            let claimed_at = entry.claimed_at.take();
            if let Ok(handle) = compiled {
                entry.prewarmed = Some(handle);
                entry.parked_seq =
                    Some(SLOT86_PARKED_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1);
                parked_now = true;
                SLOT86_HITCH_PREWARM_LANDED.fetch_add(1, AtomicOrdering::Relaxed);
                if let Some(claimed_at) = claimed_at {
                    slot86_hitch_record_compile(claimed_at.elapsed(), true);
                }
            } else if let Err(error) = &compiled {
                entry.last_failure = Some(Instant::now());
                if let Some(claimed_at) = claimed_at {
                    slot86_hitch_record_compile(claimed_at.elapsed(), false);
                }
                if let Some(started) = entry.wait_started.take() {
                    slot86_hitch_record_bind_wait(started.elapsed(), false);
                }
                // Terminal caching (wave two): a deterministic
                // refusal, or a transient-class refusal at the
                // attempt cap, is remembered with its reason and
                // never compiled again for this handle.
                entry.terminal_refusal = slot86_terminal_refusal_for(error, entry.attempts);
                if let (Some(reason), Some(key)) = (
                    slot86_terminal_memo_reason_for(error, entry.attempts),
                    scratch.dedup_key(),
                ) {
                    memo_record = Some((key.to_vec(), reason));
                }
            }
        } else if let Ok(handle) = compiled {
            orphaned = Some(handle);
        }
    } else if let Ok(handle) = compiled {
        orphaned = Some(handle);
    }
    if let Some(handle) = orphaned {
        slot86_destroy_parked_handle(&job.graphics, handle);
    }
    if let Some((key, reason)) = memo_record {
        slot86_terminal_memo_record(key, reason);
    }
    if parked_now {
        slot86_evict_excess_parked();
    }
    if failed && std::env::var_os("XENORA_SLOT86_TRACE").is_some() {
        // The error text is the whole point: without it a compile failure is
        // indistinguishable from a guard refusal, and the list whose draws it
        // suppresses stays black with no stated cause. Record: 79 logged
        // "background compilation refused" for one pipeline 1,024+ times and
        // every draw in that list was dropped.
        let reason = match &compiled {
            Ok(_) => String::new(),
            Err(err) => format!("err={err:?}"),
        };
        eprintln!(
            "[SLOT86-PREWARM] pipeline={:#x} background compilation failed; recorded for guard/terminal replay, no unrecorded retry {reason}",
            job.key.1
        );
    }
    if let Some(dedup_key) = scratch.dedup_key() {
        let mut inner = SLOT86_PREWARM_INNER
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        inner.active_cache_keys.remove(dedup_key);
        if !failed {
            while inner.succeeded_cache_keys.len() >= SLOT86_PREWARM_SUCCEEDED_MAX
                && !inner.succeeded_cache_keys.contains_key(dedup_key)
            {
                inner.succeeded_cache_keys.pop_first();
            }
            inner.succeeded_cache_keys.insert(dedup_key.to_vec(), ());
        }
    }
    slot86_live_milestone();
}

/// Reclaims excess parked-undrawn prewarm handles
/// (`SLOT86_PARKED_MAX`), oldest park first. Called after a prewarm
/// landing parks its handle (`slot86_prewarm_run_job`), with no
/// registry/pool/graphics lock held. Eviction destroys the parked
/// handle via `slot86_destroy_parked_handle` -- whose
/// `destroy_rdna2_pipeline` drops the loader `rdna2_pipelines` entry
/// (and with it the pinned Metal state) when present; a
/// parked-undrawn handle is by construction bound in no command list,
/// so that removal applies -- and drops the retry entry.
///
/// Exempt entries are never counted and never evicted: screen-class
/// (`snapshot.screen`, present-path passes), lasting
/// (`slot86_snapshot_is_lasting`: the sharing-map entry's class,
/// recomputed from the lasting memo only when that entry is gone),
/// and used-pipeline snapshots
/// (`slot86_used_pipelines_contains_digest`, bound successfully by
/// this or a previous run). The bound therefore applies to the
/// evictable parked-undrawn population; exempt classes are expected
/// small by construction, and if one ever grew past the bound it
/// would be retained rather than evicted here.
///
/// Next bind of an evicted handle: the retry entry is gone, so
/// `slot86_retry_deferred_on_bind` takes its existing
/// `RefusedPermanent("no retry snapshot recorded")` path and the
/// caller drops the bind loudly, exactly as for a deferred pipeline
/// that was never recorded -- no phantom draw, and no silent
/// recompile. The guest must recreate the pipeline state to obtain a
/// fresh handle/snapshot if it still needs that pipeline.
///
/// Lock discipline: the retries lock is held only to collect
/// candidates and to re-validate-then-remove; the lasting/used
/// checks (sharing-map and memo peeks, used-list lookup),
/// graphics-context lookup, and destroy all run with it dropped. A
/// candidate whose entry was promoted, overwritten, or already
/// evicted meanwhile fails re-validation (park sequence/handle and
/// snapshot identity must still match, and it must still be
/// parked-undrawn) and is skipped. A candidate with no known
/// graphics context is likewise retained parked rather than dropped
/// pointer-less; registration records that context before any park,
/// so this is a belt-and-braces guard only. On a poisoned registry
/// lock the pass is skipped, matching the registration sites.
fn slot86_evict_excess_parked() {
    // Collect every parked-undrawn entry under the registry lock, then
    // drop it: the lasting class now lives in the sharing map / memo
    // (peeked without the registry lock held) and the used check is a
    // plain set lookup by the snapshot's carried digest.
    let mut candidates: Vec<(
        u64,
        Slot86DeferredRetryKey,
        GraphicsHandle,
        Arc<Slot86DeferredRetrySnapshot>,
    )> = {
        let Ok(retries) = SLOT86_DEFERRED_RETRIES.lock() else {
            return;
        };
        retries
            .iter()
            .filter_map(|(key, entry)| {
                let seq = entry.parked_seq?;
                let handle = entry.prewarmed?;
                if entry.in_flight {
                    return None;
                }
                let snapshot = entry.snapshot.as_ref()?;
                Some((seq, *key, handle, Arc::clone(snapshot)))
            })
            .collect()
    };
    let evictable = candidates
        .iter()
        .filter(|(_, _, _, snapshot)| !snapshot.screen && !slot86_snapshot_is_lasting(snapshot))
        .count();
    let excess = evictable.saturating_sub(SLOT86_PARKED_MAX);
    if excess == 0 {
        return;
    }
    candidates.sort_by_key(|(seq, ..)| *seq);
    let mut evicted = 0usize;
    for (seq, key, handle, snapshot) in candidates {
        if evicted >= excess {
            break;
        }
        if snapshot.screen || slot86_snapshot_is_lasting(&snapshot) {
            continue;
        }
        if slot86_used_pipelines_contains_digest(&snapshot.used_digest) {
            continue;
        }
        let graphics = {
            let Ok(by_objects) = SLOT86_GRAPHICS_BY_OBJECTS.lock() else {
                continue;
            };
            by_objects.get(&key.0).cloned()
        };
        let Some(graphics) = graphics else {
            continue;
        };
        let removed = {
            let Ok(mut retries) = SLOT86_DEFERRED_RETRIES.lock() else {
                break;
            };
            let still_parked = retries.get(&key).is_some_and(|entry| {
                !entry.in_flight
                    && entry.parked_seq == Some(seq)
                    && entry.prewarmed == Some(handle)
                    && entry
                        .snapshot
                        .as_ref()
                        .is_some_and(|current| Arc::ptr_eq(current, &snapshot))
            });
            if still_parked {
                // PHOENIX_V84: an undrawn pipeline whose prewarm result
                // lands beyond the parked-undrawn bound keeps its retry
                // entry and snapshot; only the compiled handle is released.
                // Removing the whole entry made the guest's next bind of
                // that pipeline a permanent refusal ("no retry snapshot
                // recorded"), which suppressed the list and dropped its
                // draws -- measured: 1991 `[SLOT86-PARKED-EVICT]` lines and
                // a `[PHOENIX-RECT] draw-dropped-suppressed` in record 73.
                // With the snapshot retained, the next bind re-queues a
                // compile (a binary-archive hit, the archive is enabled) and
                // the pipeline stays recoverable instead of becoming a
                // permanent hole. The bound this pass exists for -- live
                // parked handles -- is still enforced, because the handle
                // is destroyed and cleared here.
                if let Some(entry) = retries.get_mut(&key) {
                    entry.prewarmed = None;
                    entry.parked_seq = None;
                }
            }
            still_parked
        };
        if removed {
            slot86_destroy_parked_handle(&graphics, handle);
            evicted += 1;
            if std::env::var_os("XENORA_SLOT86_TRACE").is_some() {
                eprintln!(
                    "[SLOT86-PARKED-EVICT] pipeline={:#x} parked_seq={seq} released compiled handle beyond bound {SLOT86_PARKED_MAX}; retry snapshot kept so the next bind re-queues a compile",
                    key.1
                );
            }
        }
    }
}

fn slot86_retry_guard_allows(last_failure: Option<Instant>, now: Instant) -> bool {
    last_failure.is_none_or(|last| now.duration_since(last) >= SLOT86_RETRY_GUARD)
}

/// Compile attempts (admitted prewarm enqueues) after which even a
/// transient-class refusal is terminalized for this handle: the
/// guard-paced retry loop otherwise re-compiles a refused pipeline
/// forever (1,024+ compiles logged for one pipeline). Two-strike
/// quarantine in spirit, with the counting done on real compiles
/// only -- shed enqueues never increment `attempts`, so a first bind
/// behind a full lane does not burn the budget.
const SLOT86_TERMINAL_MAX_ATTEMPTS: u32 = 3;

/// Whether a compile refusal may still turn into a success without
/// any input change: no pipeline compiler is configured yet (a
/// backend installed later satisfies the same snapshot -- the
/// creation and bind tests pin this), or the V36 env gate is off
/// (env reads are live at compile time). Everything else a compile
/// refuses on -- ABI validation, shader translation, Metal pipeline
/// preparation, a dead device generation, a backend panic on these
/// inputs -- is a pure function of the snapshot (and process-static
/// env for the remaining gates), so re-compiling the same snapshot
/// can only refuse again.
fn slot86_compile_refusal_is_transient(error: &GraphicsError) -> bool {
    match error {
        GraphicsError::Unsupported(
            "no explicit-ABI RDNA2 pipeline compiler is configured"
            | "V36 Wave64 graphics not enabled or mixed stage widths",
        ) => true,
        _ => false,
    }
}

/// Terminal refusal to record for a failed compile, or `None` to
/// keep the handle on the guard-paced retry path. Deterministic
/// refusals terminalize on the first attempt; transient-class
/// refusals terminalize once `attempts` admitted compiles have
/// failed, bounding every handle's compile count in-run.
fn slot86_terminal_refusal_for(error: &GraphicsError, attempts: u32) -> Option<String> {
    if slot86_compile_refusal_is_transient(error) && attempts < SLOT86_TERMINAL_MAX_ATTEMPTS {
        None
    } else if slot86_compile_refusal_is_transient(error) {
        Some(format!(
            "refused after {attempts} attempts (transient-class, quarantined): {error:?}"
        ))
    } else {
        Some(format!("{error:?}"))
    }
}

// SLOT86_TERMINAL_MEMO: cross-handle memo of *deterministic* compile
// refusals, keyed by the compile-dedup key (`slot86_snapshot_dedup_key`:
// branch-consumed compile inputs only). The per-handle terminal refusal
// above stops one guest handle recompiling forever, but a guest
// enumeration creates tens of thousands of distinct handles over a few
// hundred distinct pipeline contents: every new handle for an already
// refused content used to pay a fresh full compile (archive probe,
// source build, refusal) at its first bind before its own terminal
// refusal landed. A deterministic refusal is a pure function of the
// snapshot inputs the dedup key covers (see
// `slot86_compile_refusal_is_transient`), so remembering it by that key
// and terminalizing a later handle at its first enqueue -- without
// queueing or running any compile -- changes only the cost, never the
// outcome: the bind still drops loudly with the recorded reason. Two
// exclusions keep the memo fail-closed:
// - Transient-class refusals are never recorded (a backend installed
//   later, or the V36 env gate flipped on, must still be able to turn a
//   repeat -- and a new handle -- into a success, exactly as the early
//   memo and caches above never memoize native failures). The
//   attempt-capped quarantine likewise stays per-handle.
// - A handle whose snapshot no longer matches the entry the memo would
//   terminalize (address reuse) is left untouched.
// Bounded like the neighbouring memos (4096 entries, `pop_first`
// eviction); a poisoned lock degrades to a plain compile.
const SLOT86_TERMINAL_MEMO_MAX: usize = 4096;

static SLOT86_TERMINAL_MEMO: Mutex<BTreeMap<Vec<u8>, String>> = Mutex::new(BTreeMap::new());

fn slot86_terminal_memo_get(key: &[u8]) -> Option<String> {
    match SLOT86_TERMINAL_MEMO.lock() {
        Ok(memo) => memo.get(key).cloned(),
        Err(_) => None,
    }
}

fn slot86_terminal_memo_record(key: Vec<u8>, reason: String) {
    if let Ok(mut memo) = SLOT86_TERMINAL_MEMO.lock() {
        if !memo.contains_key(&key) {
            while memo.len() >= SLOT86_TERMINAL_MEMO_MAX {
                memo.pop_first();
            }
        }
        memo.insert(key, reason);
    }
}

/// The refusal worth remembering across handles for one failed compile,
/// or `None`: only a deterministic (non-transient) refusal qualifies,
/// and for those `slot86_terminal_refusal_for` always returns the
/// reason (at any attempt count).
fn slot86_terminal_memo_reason_for(error: &GraphicsError, attempts: u32) -> Option<String> {
    if slot86_compile_refusal_is_transient(error) {
        None
    } else {
        slot86_terminal_refusal_for(error, attempts)
    }
}

/// What a bind of a deferred pipeline decided (`ListDxilPipeline`).
/// `BudgetExhausted` is retained for the `dxil.rs` waiting loop's
/// outcome contract even though the bind path no longer constructs
/// it: compiles are off-thread now, so the binding thread's stall is
/// bounded by that loop's own per-class wait budget, not by a retry
/// spend budget here.
#[allow(dead_code)]
#[derive(Debug)]
enum Slot86RetryOutcome {
    Promoted(GraphicsHandle),
    RefusedPermanent(String),
    RefusedRecent,
    BudgetExhausted,
    Failed(String),
}

/// The compile itself, over an owned graphics-context lock so a
/// prewarm worker (which holds only an `Arc` clone, never a borrowed
/// `ServicesState`) runs exactly the creation-time branch selection,
/// env/root/depth gates included, evaluated now. This is the only
/// retry-compile entry point and it runs solely on host prewarm
/// workers -- never on a guest/bind thread. The graphics lock is held
/// for the compile, as before; no Objects lock is taken here.
fn slot86_compile_with_graphics(
    graphics: &Mutex<crate::graphics::GraphicsContext>,
    snapshot: &Slot86DeferredRetrySnapshot,
) -> Result<GraphicsHandle, GraphicsError> {
    SLOT86_COMPILER_INVOCATIONS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let started = Instant::now();
    let result = slot86_compile_with_graphics_inner(graphics, snapshot);
    slot86_hitch_record_compile(started.elapsed(), result.is_ok());
    result
}

fn slot86_compile_with_graphics_inner(
    graphics: &Mutex<crate::graphics::GraphicsContext>,
    snapshot: &Slot86DeferredRetrySnapshot,
) -> Result<GraphicsHandle, GraphicsError> {
    let numeric = &snapshot.numeric;
    let v36 = numeric.len() == 2 && numeric.iter().any(|p| !p.record.wave32);
    let v27 = !v36 && numeric.len() == 2 && numeric.iter().any(|p| !p.record.roots.is_empty());
    if !v36 && !v27 {
        // SLOT86_OFF_LOCK_COMPILE: the common native path snapshots under the
        // context lock, compiles and prepares on the owned snapshot, then
        // re-acquires to publish (see `create_rdna2_pipeline_off_lock`).
        return crate::graphics::GraphicsContext::create_rdna2_pipeline_off_lock(
            graphics,
            snapshot.dev_handle,
            &snapshot.vertex_code,
            &snapshot.pixel_code,
            &snapshot.spec.abi,
        );
    }
    let mut g = graphics
        .lock()
        .map_err(|_| GraphicsError::Unsupported("graphics lock poisoned"))?;
    let result = if v36 {
        if !std::env::var_os("XENORA_PHOENIX_V36_GRAPHICS").is_some_and(|v| v == "1")
            || numeric.iter().any(|p| p.record.wave32)
        {
            Err(GraphicsError::Unsupported(
                "V36 Wave64 graphics not enabled or mixed stage widths",
            ))
        } else if let Some(root) = snapshot.v36_root {
            match snapshot.depth_stencil {
                Some((depth, stencil)) => g.phoenix_v36_create_graphics_pipeline(
                    snapshot.dev_handle,
                    &snapshot.vertex_code,
                    &snapshot.pixel_code,
                    &numeric[0].record,
                    &numeric[1].record,
                    root,
                    &snapshot.spec,
                    depth,
                    stencil,
                ),
                None => Err(GraphicsError::Unsupported(
                    "V46 invalid depth/stencil state",
                )),
            }
        } else {
            Err(GraphicsError::Unsupported(
                "V36 direct root signature missing",
            ))
        }
    } else {
        g.phoenix_v27_create_direct_pipeline(
            snapshot.dev_handle,
            &snapshot.vertex_code,
            &snapshot.pixel_code,
            &numeric[0].record,
            &numeric[1].record,
            &snapshot.spec.abi,
        )
    };
    // SLOT86_PREPARE_ON_WORKER: build the prepared state here, on the prewarm
    // worker and under the graphics lock this compile already holds, so the
    // first draw consumes it instead of paying the Metal pipeline build on the
    // draw thread. (The native path above prepares off-lock inside
    // `create_rdna2_pipeline_off_lock`.) Fail-open: a prepare error leaves the
    // handle exactly as uncompiled as before -- the draw path re-prepares from
    // the same stored descriptor and reports the error there.
    if let Ok(handle) = &result
        && let Err(error) = g.prepare_rdna2_pipeline(*handle)
        && std::env::var_os("XENORA_SLOT86_TRACE").is_some()
    {
        eprintln!(
            "[SLOT86-PREWARM] pipeline={:#x} prepare on worker failed: {error:?}; draw will retry",
            handle.to_u64()
        );
    }
    result
}

fn slot86_note_retry_failure(key: Slot86DeferredRetryKey, at: Instant) {
    if let Ok(mut retries) = SLOT86_DEFERRED_RETRIES.lock() {
        if let Some(entry) = retries.get_mut(&key) {
            entry.in_flight = false;
            entry.last_failure = Some(at);
        }
    }
}

/// Screen-class pending-compile handoff after a bind wait (in
/// `dxil.rs`) exhausts its long screen budget without a promotion:
/// clear the entry's timestamp guard -- a screen pass's next bind
/// must be free to retry immediately, not be refused for the guard
/// remainder -- and queue its snapshot on the prewarm lanes again
/// (the screen lane when the dedicated worker is running, via
/// `slot86_prewarm_try_enqueue`) so the compile continues in the
/// background and the next bind can promote it. Returns whether a
/// background compile was queued. Non-screen entries are untouched
/// (guard and claim state exactly as before), as is a screen entry
/// already in flight or holding a landed prewarm. The bind that
/// exhausted its wait still drops for that recording -- binding a
/// phantom pipeline would draw wrong, not merely late -- but the
/// pipeline itself stays queued for its next bind instead of being
/// stranded by the guard, and the caller counts the drop loudly.
fn slot86_requeue_screen_after_pending_drop(
    state: &ServicesState,
    objects: &Mutex<Objects>,
    pipeline: u64,
) -> bool {
    let key = slot86_deferred_retry_key(objects, pipeline);
    let snapshot = {
        let Ok(mut retries) = SLOT86_DEFERRED_RETRIES.lock() else {
            return false;
        };
        let Some(entry) = retries.get_mut(&key) else {
            return false;
        };
        let Some(snapshot) = entry.snapshot.clone() else {
            return false;
        };
        if !snapshot.screen || entry.terminal_refusal.is_some() {
            return false;
        }
        entry.last_failure = None;
        if entry.in_flight || entry.prewarmed.is_some() {
            return false;
        }
        snapshot
    };
    slot86_prewarm_try_enqueue(objects, pipeline, snapshot, &state.graphics, true, true)
}

/// First-use retry for the deferred pipeline bound at `pipeline` on a list
/// of `device_ptr` (larp `ready`): unless the pipeline is permanently
/// refused, a compilation is already in flight on a prewarm worker
/// (see `SLOT86_PREWARM_POOL`), or the timestamp guard still covers
/// its last failure, this either promotes a prewarm compile that
/// already landed -- promoting its still-queued job to the prewarm
/// priority lane when a worker has not picked it up yet -- or queues
/// the snapshot for a background compile on the priority lane (the
/// enqueue itself claims the entry) and returns `RefusedRecent` so
/// the caller's bounded wait in `dxil.rs` polls for the worker's
/// result within its per-class budget. No native compilation ever
/// runs on this (guest/binding) thread: the former inline fallback
/// compiled synchronously here, behind the graphics lock and the
/// bounded compile gates, which is exactly the title-thread stall peer
/// research ties to a frozen running graph. On promotion the object
/// becomes `Rdna2Pipeline` in place under a fresh Objects lock and is
/// memoized in the dedup cache. The caller must not hold the
/// Objects lock. Every non-promotion outcome is a refusal to bind
/// now, never a phantom bind: the caller drops the bind (loudly, in
/// its drop trace) and a later bind retries/promotes.
fn slot86_retry_deferred_on_bind(
    state: &ServicesState,
    objects: &Mutex<Objects>,
    pipeline: u64,
    device_ptr: u64,
) -> Slot86RetryOutcome {
    let key = slot86_deferred_retry_key(objects, pipeline);
    let mut promote_queued = false;
    let claimed = {
        let mut retries = match SLOT86_DEFERRED_RETRIES.lock() {
            Ok(retries) => retries,
            Err(_) => return Slot86RetryOutcome::Failed("retry registry poisoned".into()),
        };
        let Some(entry) = retries.get_mut(&key) else {
            return Slot86RetryOutcome::RefusedPermanent("no retry snapshot recorded".into());
        };
        let Some(snapshot) = entry.snapshot.clone() else {
            return Slot86RetryOutcome::RefusedPermanent(entry.reason.to_owned());
        };
        if snapshot.device_ptr != device_ptr {
            return Slot86RetryOutcome::RefusedPermanent(
                "retry snapshot belongs to another device".into(),
            );
        }
        // Terminal refusal replay (wave two): this handle's one
        // compile already refused deterministically (or at the
        // attempt cap); answer from the recorded reason without
        // queueing, waiting out, or re-compiling anything.
        if let Some(reason) = &entry.terminal_refusal {
            if let Some(started) = entry.wait_started.take() {
                slot86_hitch_record_bind_wait(started.elapsed(), false);
            }
            return Slot86RetryOutcome::RefusedPermanent(reason.clone());
        }
        // SLOT86_PREWARM_POOL: a background compile already landed --
        // take its parked handle and promote it below (claiming the
        // entry while promoting so a concurrent bind waits rather than
        // queueing a duplicate). No compilation runs on this thread.
        if let Some(handle) = entry.prewarmed.take() {
            // Promotion consumes the park: clear its order so the
            // entry is never an eviction candidate while promoting.
            entry.parked_seq = None;
            entry.in_flight = true;
            if let Some(started) = entry.wait_started.take() {
                slot86_hitch_record_bind_wait(started.elapsed(), true);
            }
            Some((snapshot, Some(handle)))
        } else if entry.in_flight || !slot86_retry_guard_allows(entry.last_failure, Instant::now())
        {
            // A prewarm worker (or a racing bind's enqueue) is already
            // compiling this entry, or the timestamp guard after its
            // last failure still covers this bind; the caller's
            // waiting loop distinguishes the two by re-reading the
            // flag. When the claim is a still-queued prewarm job, this
            // bind is what the job was waiting for: promote it to the
            // priority lane (after the registry lock drops, keeping
            // the pool-inner lock order) so it jumps ahead of
            // creation-only work queued before it instead of leaving
            // this bind to wait behind that work.
            promote_queued = entry.in_flight;
            if entry.in_flight && entry.wait_started.is_none() {
                // A compile queued at creation is now bind-waited: start
                // its guest-visible wait clock (an enqueue from a bind
                // already started it).
                SLOT86_HITCH_BIND_WAITS.fetch_add(1, AtomicOrdering::Relaxed);
                entry.wait_started = Some(Instant::now());
            }
            None
        } else {
            // No compile in flight and no guard: do NOT claim here and
            // do NOT compile here. The snapshot is handed to
            // `slot86_prewarm_try_enqueue` below (after the verify
            // snap), which claims the entry atomically with queueing
            // the host-worker compile.
            Some((snapshot, None))
        }
    };
    let Some((snapshot, prewarmed)) = claimed else {
        if promote_queued {
            slot86_prewarm_promote(&key);
        }
        slot86_live_milestone();
        return Slot86RetryOutcome::RefusedRecent;
    };
    // Re-validate the device and the still-deferred object under a brief
    // Objects lock, dropped before any queueing/promotion (SLOT86_HOLD):
    // another thread may have released or promoted either meanwhile.
    let verified = {
        let objects = objects.lock().unwrap_or_else(|e| e.into_inner());
        objects.0.get(&pipeline).is_some_and(|obj| {
            obj.kind == Kind::DxilPipeline
                && obj.handle == GraphicsHandle::NULL
                && obj.dxil_pipeline.is_none()
                && obj.parent == Some(device_ptr)
        }) && objects
            .0
            .get(&device_ptr)
            .is_some_and(|obj| obj.kind == Kind::Device && obj.handle == snapshot.dev_handle)
    };
    if !verified {
        if let Some(handle) = prewarmed {
            let _ = state
                .graphics
                .lock()
                .map(|mut g| g.destroy_rdna2_pipeline(handle));
        }
        slot86_note_retry_failure(key, Instant::now());
        return Slot86RetryOutcome::Failed(
            "deferred pipeline or its device changed since creation".into(),
        );
    }
    if prewarmed.is_none() {
        // Bind-requested compile, off the guest thread: queue the
        // snapshot on the prewarm priority lane (screen snapshots
        // take the dedicated screen lane inside the enqueue) and let
        // the caller's bounded wait poll for the parked result. The
        // enqueue claims the entry; if it sheds (lane full, pool
        // disabled, duplicate cache key already active for another
        // handle, or a racing bind won the claim) nothing is claimed
        // by this call and a later bind retries the enqueue -- the
        // caller drops this bind loudly either way, never silently
        // and never with a phantom pipeline.
        let queued =
            slot86_prewarm_try_enqueue(objects, pipeline, snapshot, &state.graphics, true, true);
        if !queued && std::env::var_os("XENORA_SLOT86_TRACE").is_some() {
            eprintln!(
                "[SLOT86-RETRY] pipeline={pipeline:#x} bind-requested prewarm enqueue shed; bind drops, later bind retries"
            );
        }
        return Slot86RetryOutcome::RefusedRecent;
    }
    let handle = prewarmed.expect("prewarmed handle checked above");
    enum Promote {
        Installed,
        AlreadyPromoted(GraphicsHandle),
        Gone,
    }
    let promote = {
        let mut objects = objects.lock().unwrap_or_else(|e| e.into_inner());
        match objects.0.get_mut(&pipeline) {
            Some(obj)
                if obj.kind == Kind::DxilPipeline
                    && obj.handle == GraphicsHandle::NULL
                    && obj.dxil_pipeline.is_none()
                    && obj.parent == Some(device_ptr) =>
            {
                obj.kind = Kind::Rdna2Pipeline;
                obj.handle = handle;
                Promote::Installed
            }
            Some(obj)
                if obj.kind == Kind::Rdna2Pipeline
                    && obj.handle != GraphicsHandle::NULL
                    && obj.parent == Some(device_ptr) =>
            {
                Promote::AlreadyPromoted(obj.handle)
            }
            _ => Promote::Gone,
        }
    };
    let outcome = match promote {
        Promote::Installed => {
            SLOT86_PREWARM_PROMOTIONS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            if let Ok(mut retries) = SLOT86_DEFERRED_RETRIES.lock() {
                retries.remove(&key);
            }
            // Release the shared snapshot once promotion makes this
            // handle the only reference path: if the sharing map holds
            // the last Arc, drop the entry instead of retaining the
            // shader bytes for the process life.
            if let Some(cache_key) = &snapshot.cache_key {
                if let Ok(mut sharing) = SLOT86_RETRY_SNAPSHOT_SHARING.lock() {
                    let unshared = sharing
                        .get(cache_key)
                        .is_some_and(|entry| Arc::strong_count(&entry.snapshot) == 1);
                    if unshared {
                        sharing.remove(cache_key);
                    }
                }
            }
            if let Some(cache_key) = &snapshot.cache_key {
                slot86_pipeline_cache_put(
                    cache_key.clone(),
                    Slot86PipelineCacheEntry {
                        pointer: pipeline,
                        handle,
                    },
                );
            }
            // SLOT86_USED_PIPELINES: this was a successful first bind --
            // remember the stable identity across runs so its next
            // creation queues on the priority lane.
            slot86_note_used_digest(snapshot.used_digest);
            if std::env::var_os("XENORA_SLOT86_TRACE").is_some() {
                eprintln!(
                    "[SLOT86-RETRY] pipeline={pipeline:#x} promoted handle={} at first bind",
                    handle.to_u64()
                );
            }
            Slot86RetryOutcome::Promoted(handle)
        }
        Promote::AlreadyPromoted(existing) => {
            SLOT86_PREWARM_PROMOTIONS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let _ = state
                .graphics
                .lock()
                .map(|mut g| g.destroy_rdna2_pipeline(handle));
            if let Ok(mut retries) = SLOT86_DEFERRED_RETRIES.lock() {
                retries.remove(&key);
            }
            // The racing bind already promoted (and recorded) this
            // pipeline; recording again only refreshes recency.
            slot86_note_used_digest(snapshot.used_digest);
            Slot86RetryOutcome::Promoted(existing)
        }
        Promote::Gone => {
            let _ = state
                .graphics
                .lock()
                .map(|mut g| g.destroy_rdna2_pipeline(handle));
            slot86_note_retry_failure(key, Instant::now());
            Slot86RetryOutcome::Failed("pipeline object changed during retry promotion".into())
        }
    };
    slot86_live_milestone();
    outcome
}

/// Diagnostic (`XENORA_SLOT86_TRACE`): count compute-PSO attempts and how
/// many distinct `(root, container)` identities they carry. The compute
/// creator records a deferred handle per attempt and has no early-outcome
/// memo, so a boot burst that keeps allocating objects is either a long
/// enumeration of distinct pipelines or a retry loop over a few of them --
/// and only the distinct count tells the two apart. Bounded and only on
/// the trace path; it feeds no decision.
fn note_compute_pso_identity(root: u64, bytes: &[u8]) {
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Mutex, OnceLock};
    const CAP: usize = 65536;
    static ATTEMPTS: AtomicU64 = AtomicU64::new(0);
    static DISTINCT: OnceLock<Mutex<std::collections::BTreeSet<u64>>> = OnceLock::new();
    let attempt = ATTEMPTS.fetch_add(1, Ordering::Relaxed) + 1;
    let digest = {
        use std::hash::{Hash, Hasher};
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        root.hash(&mut hasher);
        bytes.hash(&mut hasher);
        hasher.finish()
    };
    let distinct = DISTINCT.get_or_init(|| Mutex::new(std::collections::BTreeSet::new()));
    let mut distinct = distinct.lock().unwrap_or_else(|e| e.into_inner());
    if distinct.len() < CAP {
        distinct.insert(digest);
    }
    if attempt == 1 || attempt % 1024 == 0 {
        eprintln!(
            "[COMPUTE-PSO-DISTINCT] attempts={attempt} distinct={} cap={CAP} bytes_last={}",
            distinct.len(),
            bytes.len()
        );
    }
}

fn phoenix_v8_compute_pso(
    objects: &Mutex<Objects>,
    vt: &[u64],
    a: &Win64Args,
    m: &mut GuestMemory,
    extended: bool,
) -> Result<u64, ExitReason> {
    // Larp precedence (`pipeline.rs` `create_compute`/`create_compute_x`,
    // `object.rs` `hand_out`): null descriptor first (`E_INVALIDARG`,
    // output untouched), then the IID check (unknown IID: `E_POINTER` for
    // a null output, else a null handle written + `E_NOINTERFACE` — the
    // one zeroed-output deviation kept, matching larp's `answer`), then
    // the null-output probe (`S_FALSE`). Root-signature liveness and the
    // extended creator's extension count are not validated (larp ignores
    // both); a valid descriptor+IID records a deferred handle (see
    // `allocate_deferred_pipeline`) instead of `E_NOTIMPL`. Deviations
    // kept: the device object is still checked, a non-null output must be
    // writable, output/input aliasing is still refused, and an unreadable
    // or oversized shader container is still `E_INVALIDARG` — Xenora
    // cannot copy what larp reads in place, and an unparseable container
    // no longer rejects (larp copies the bytes without parsing them).
    let (iid, out) = if extended {
        let Ok(iid) = a.get(4, m) else {
            return Ok(PIPELINE_E_POINTER);
        };
        let Ok(out) = a.get(5, m) else {
            return Ok(PIPELINE_E_POINTER);
        };
        (iid, out)
    } else {
        (a.r8, a.r9)
    };
    if !objects
        .lock()
        .map_err(|_| FAULT)?
        .0
        .get(&a.rcx)
        .is_some_and(|o| o.kind == Kind::Device)
    {
        return Ok(INVALID);
    }
    if a.rdx == 0 {
        return Ok(INVALID);
    }
    if out != 0 && m.check_write(out, 8).is_err() {
        return Ok(PIPELINE_E_POINTER);
    }
    // Snapshot the descriptor before writing anything; also refuse an
    // output that aliases the descriptor, IID or shader input bytes
    // (never modify the caller's inputs). A null-output probe has nothing
    // to alias, so the checks run only for a real output.
    let mut desc = [0u8; 24];
    if m.read_bytes(a.rdx, &mut desc).is_err() {
        return Ok(INVALID);
    }
    let read = |i: usize| u64::from_le_bytes(desc[i..i + 8].try_into().unwrap());
    let (root, code, size) = (read(0), read(8), read(16));
    if out != 0 {
        let disjoint = |p: u64, n: u64, q: u64, k: u64| match (p.checked_add(n), q.checked_add(k)) {
            (Some(x), Some(y)) => x <= q || y <= p,
            _ => false,
        };
        if !disjoint(out, 8, a.rcx, 8)
            || !disjoint(out, 8, a.rdx, 24)
            || (iid != 0 && !disjoint(out, 8, iid, 16))
            || (size != 0
                && (code == 0
                    || !disjoint(out, 8, code, size)
                    || (root != 0 && !disjoint(out, 8, root, 8))))
        {
            return Ok(INVALID);
        }
    }
    let iid_ok = matches!(read_iid(m, iid), Ok(Some(v)) if is_pipeline_iid(&v));
    if !iid_ok {
        if out == 0 {
            return Ok(PIPELINE_E_POINTER);
        }
        m.write_u64(out, 0).map_err(ExitReason::MemoryFault)?;
        return Ok(NO_INTERFACE);
    }
    // Copy the container when the descriptor carries one (bounds for the
    // copy only). A null/empty bytecode records an empty deferred
    // pipeline, as larp's `copy` returning `None` still hands out.
    let mut bytes = Vec::new();
    if code != 0 && size != 0 {
        if size > crate::cci::MAX_CONTAINER_BYTES as u64 {
            return Ok(INVALID);
        }
        bytes = vec![0u8; size as usize];
        if m.read_bytes(code, &mut bytes).is_err() {
            return Ok(INVALID);
        }
    }
    if std::env::var_os("XENORA_SLOT86_TRACE").is_some() {
        note_compute_pso_identity(root, &bytes);
        eprintln!(
            "[PHOENIX-V8-COMPUTE] slot={} root={root:#x} code_bytes={size} outcome=deferred",
            if extended { 62 } else { 11 }
        );
        if !bytes.is_empty() {
            for l in crate::cci::structure_lines(&bytes) {
                eprintln!("[PHOENIX-V8-COMPUTE] {l}");
            }
            crate::cci::phoenix_v8_probe_native(&bytes, crate::cci::ShaderStage::Compute, true);
        }
    }

    // V37.3: classify real compute resource requirements for the trace.
    // The handle is recorded regardless; dispatch against it fails loudly
    // at execution until compute execution exists.
    if !bytes.is_empty()
        && std::env::var_os("XENORA_PHOENIX_V37_3_RESOURCE_TRACE").is_some_and(|v| v == "1")
    {
        match crate::cci::phoenix_v3_extract_numeric_programs(
            &bytes,
            crate::cci::ShaderStage::Compute,
        ) {
            Ok(programs) => {
                for p in programs {
                    eprintln!(
                        "[PHOENIX-V37.3-COMPUTE-PLAN] stage={} wave32={} plan={:?}",
                        p.record.slot,
                        p.record.wave32,
                        p.record.phoenix_v373_resource_plan()
                    );
                }
            }
            Err(e) => eprintln!("[PHOENIX-V37.3-COMPUTE-PLAN] extraction rejected: {e}"),
        }
    }
    if out == 0 {
        return Ok(PIPELINE_S_FALSE);
    }
    allocate_deferred_pipeline(
        objects,
        vt,
        a.rcx,
        out,
        m,
        if extended {
            "compute slot 62 (extended) recorded, not compiled"
        } else {
            "compute slot 11 recorded, not compiled"
        },
    )
}

fn slot86_create_pipeline_state(
    state: &ServicesState,
    objects: &Mutex<Objects>,
    vt: &[u64],
    a: &Win64Args,
    m: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    let trace = std::env::var_os("XENORA_SLOT86_TRACE").is_some();
    // Larp precedence (`pipeline.rs` `create_stream`, `object.rs`
    // `hand_out`): null descriptor first (`E_INVALIDARG`, output
    // untouched), then the IID check (unknown IID: `E_POINTER` for a null
    // output, else a null handle written + `E_NOINTERFACE` — the one
    // zeroed-output deviation kept, matching larp's `answer`), then the
    // stream gates, then the null-output probe (`S_FALSE`, after the
    // stream parses). Size/alignment gates are larp's: any readable size
    // is walked (trailing bytes under eight are ignored by the parser);
    // only a null stream pointer or an unreadable stream rejects here.
    if a.rdx == 0 {
        if trace {
            eprintln!("[SLOT86] descriptor validation rejected: null stream descriptor");
        }
        return Ok(INVALID);
    }
    if !matches!(read_iid(m, a.r8)?, Some(v) if is_pipeline_iid(&v)) {
        if trace {
            eprintln!("[SLOT86] IID rejection: requested interface is not a pipeline-state IID");
        }
        if a.r9 == 0 {
            return Ok(PIPELINE_E_POINTER);
        }
        m.write_u64(a.r9, 0).map_err(ExitReason::MemoryFault)?;
        return Ok(NO_INTERFACE);
    }
    if a.r9 != 0 {
        m.check_write(a.r9, 8).map_err(ExitReason::MemoryFault)?;
    }
    let size = m.read_u64(a.rdx).map_err(ExitReason::MemoryFault)? as usize;
    let stream_at = m
        .read_u64(a.rdx.checked_add(8).ok_or(FAULT)?)
        .map_err(ExitReason::MemoryFault)?;
    if stream_at == 0 || !m.can_read(stream_at, size) {
        if trace {
            eprintln!(
                "[SLOT86] descriptor validation rejected: size={size} stream={stream_at:#x} (pointer or readability)"
            );
        }
        return Ok(INVALID);
    }
    if a.r9 != 0 {
        let out_end = a.r9.checked_add(8).ok_or(FAULT)?;
        let stream_end = stream_at.checked_add(size as u64).ok_or(FAULT)?;
        if a.r9 < stream_end && stream_at < out_end {
            if trace {
                eprintln!(
                    "[SLOT86] descriptor validation rejected: output pointer overlaps pipeline stream"
                );
            }
            return Ok(INVALID);
        }
    }
    let mut raw = vec![0u8; size];
    m.read_bytes(stream_at, &mut raw)
        .map_err(ExitReason::MemoryFault)?;
    let parsed = match crate::pipeline_stream::PipelineStream::parse(&raw) {
        Ok(parsed) => parsed,
        Err(error) => {
            if trace {
                eprintln!("[SLOT86] pipeline stream rejected: {error}");
            }
            return Ok(INVALID);
        }
    };

    // Probe: a known IID and a stream that parsed answer `S_FALSE`
    // without allocating or compiling (larp `hand_out`).
    if a.r9 == 0 {
        return Ok(PIPELINE_S_FALSE);
    }
    // SLOT86_EARLY_OUTCOME_MEMO: an exact repeat (identical stream
    // bytes, device token and env-branch bits) AddRefs the object
    // the first attempt handed out and skips every stage below --
    // shader blob copies/hashes and container parses, the layout
    // copy, spec derivation and any native compile. All precedence
    // above (descriptor, IID, writability/overlap, stream parse,
    // probe) has already run, so a hit cannot change any rejection
    // the existing path would produce; any uncertainty falls
    // through to the existing path unchanged.
    SLOT86_CREATION_ATTEMPTS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let early_key = slot86_early_memo_key_for(state, objects, a.rcx, &raw);
    if let Some(key) = &early_key {
        if slot86_early_memo_try_hit(objects, key, a.rcx, &parsed, m, a.r9)? {
            SLOT86_EARLY_MEMO_HITS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            if trace {
                eprintln!(
                    "[SLOT86-EARLY-MEMO] exact repeat reused existing pipeline object without re-reading shader containers"
                );
            }
            return Ok(0);
        }
    }
    // Mesh/amplification streams keep their containers only (larp's
    // shortcut: only vertex+pixel streams get host pipelines). Record a
    // deferred handle instead of rejecting.
    if parsed
        .get(crate::pipeline_stream::SubobjectKind::AmplificationShader)
        .is_some()
        || parsed
            .get(crate::pipeline_stream::SubobjectKind::MeshShader)
            .is_some()
    {
        // Counted, never silent: unlike the env-gated SLOT86-DEFERRED line
        // in allocate_deferred_pipeline, emit unconditionally on the first
        // mesh/amplification deferral and every 1024th thereafter (the
        // dxil_rect_count pattern in dxil.rs), so a run without
        // XENORA_SLOT86_TRACE still records that mesh work was dropped.
        use std::sync::atomic::{AtomicUsize, Ordering};
        static SLOT86_MESH_DEFERRED: AtomicUsize = AtomicUsize::new(0);
        let total = SLOT86_MESH_DEFERRED.fetch_add(1, Ordering::Relaxed) + 1;
        if total == 1 || total % 1024 == 0 {
            eprintln!(
                "[SLOT86-MESH-DEFERRED] mesh/amplification stream deferred container-only: no Metal mesh translator/encoder (MTLMeshRenderPipelineDescriptor path not implemented); binds drop as permanently refused total={total}"
            );
        }
        let result = allocate_deferred_pipeline(
            objects,
            vt,
            a.rcx,
            a.r9,
            m,
            "mesh/amplification stream, container-only",
        );
        return slot86_early_memo_remember_deferred(&early_key, a.r9, m, result, None, None);
    }

    slot86_start_discovery();
    let mut shaders = Vec::new();
    for (slot, expected) in [
        (
            crate::pipeline_stream::ShaderStageSlot::Vertex,
            crate::cci::ShaderStage::Vertex,
        ),
        (
            crate::pipeline_stream::ShaderStageSlot::Pixel,
            crate::cci::ShaderStage::Pixel,
        ),
    ] {
        let Some(bytecode) = parsed.shader(slot) else {
            if trace {
                eprintln!(
                    "[SLOT86] pipeline stream has no {} shader; recording deferred pipeline",
                    expected.name()
                );
            }
            let result = allocate_deferred_pipeline(
                objects,
                vt,
                a.rcx,
                a.r9,
                m,
                "single-stage (vertex-only or pixel-only) stream, container-only",
            );
            return slot86_early_memo_remember_deferred(&early_key, a.r9, m, result, None, None);
        };
        if bytecode.pointer == 0 || !(16..=1024 * 1024).contains(&bytecode.length) {
            if trace {
                eprintln!(
                    "[SLOT86] {} shader descriptor pointer={:#x} length={} is out of range; recording deferred pipeline",
                    expected.name(),
                    bytecode.pointer,
                    bytecode.length
                );
            }
            let result = allocate_deferred_pipeline(
                objects,
                vt,
                a.rcx,
                a.r9,
                m,
                "shader descriptor out of range, container-only",
            );
            return slot86_early_memo_remember_deferred(&early_key, a.r9, m, result, None, None);
        }
        let mut blob = vec![0u8; bytecode.length as usize];
        m.read_bytes(bytecode.pointer, &mut blob)
            .map_err(ExitReason::MemoryFault)?;
        shaders.push((expected, blob));
    }

    let mut console = Vec::new();
    let mut rejected = false;
    let mut admitted = Vec::new();
    // One `(stage, blob)` SHA-256 per stage container, computed here
    // and shared by the authored-parse memo, the numeric cache, and
    // (for the pixel stage) the lasting memo key -- replacing the two
    // copy-then-hash passes both caches used to pay per stage.
    let mut pixel_container_digest = None;
    for (expected, blob) in &shaders {
        let digest = slot86_stage_blob_digest(*expected, blob);
        // Numeric admission can continue directly to the next stage.
        let digest = if matches!(expected, crate::cci::ShaderStage::Pixel) {
            pixel_container_digest.insert(digest).as_slice()
        } else {
            digest.as_slice()
        };
        match slot86_console_shader_parse_memoized_with_key(
            blob,
            *expected,
            digest,
            crate::cci::ConsoleShader::parse,
        ) {
            Ok(parsed) => {
                if trace {
                    eprintln!(
                        "[SLOT86] ingested {} container model={}.{} tags={:?} native={}",
                        expected.name(),
                        parsed.shader_model_major(),
                        parsed.shader_model_minor(),
                        parsed.entry_tags,
                        parsed.native.len()
                    );
                }
                console.push(parsed);
            }
            Err(error) => {
                // PHOENIX_V42_SLOT86_RESOURCE: failure of the authored parser
                // is not a container rejection if numeric ingestion succeeds.
                match slot86_extract_numeric_cached_with_key(blob, *expected, digest) {
                    Ok(programs) if programs.len() == 1 => {
                        let program = &programs[0];
                        // PHOENIX_V70_SLOT86_CAPTURE: record the numeric program
                        // exactly as the compiler will see it (pre-relocation,
                        // pre-fetch-link), deduplicated by content hash.
                        crate::cci::phoenix_v70_capture_slot86(
                            &program.code,
                            program.record.slot,
                            &program.record,
                        );
                        // Admit the numeric container for pair-wise V36 validation only.
                        // A handle is not allocated until actual native PSO preparation succeeds.
                        if !program.record.wave32
                            && std::env::var_os("XENORA_PHOENIX_V36_GRAPHICS")
                                .is_some_and(|v| v == "1")
                            && matches!(program.record.slot, "VS" | "PS")
                        {
                            if trace {
                                eprintln!(
                                    "[PHOENIX-V42-NUMERIC] stage={} wave32={} code_bytes={} roots={} used={} candidate=V36; PSO not yet compiled",
                                    expected.name(),
                                    program.record.wave32,
                                    program.code.len(),
                                    program.record.root_count,
                                    program.record.resource_count
                                );
                            }
                            let len = program.code.len();
                            admitted.push(Slot86AdmittedProgram { programs, len });
                            continue;
                        }
                        if program.record.roots.iter().all(|r| r.kind == 1)
                            && program.record.used.iter().all(|u| u.root_kind == 1)
                        {
                            match xenora_shader::phoenix_v33b_graphics_code(
                                &program.code,
                                program.record.wave32,
                            ) {
                                Ok(code) => {
                                    let len = code.len();
                                    if trace {
                                        eprintln!(
                                            "[PHOENIX-V33B-PSO] stage={} wave32={} admitted bounded graphics code bytes={len}; pipeline not yet compiled",
                                            expected.name(),
                                            program.record.wave32
                                        );
                                    }
                                    admitted.push(Slot86AdmittedProgram { programs, len });
                                    continue;
                                }
                                Err(reason) => {
                                    if trace {
                                        eprintln!(
                                            "[PHOENIX-V33B-PSO-REJECT] stage={} {reason}",
                                            expected.name()
                                        );
                                    }
                                }
                            }
                        }
                        if trace {
                            eprintln!(
                                "[PHOENIX-V18-PSO] stage={} decoded but native root/Wave64 ABI not yet executable",
                                expected.name()
                            );
                        }
                    }
                    _ => {}
                }
                rejected = true;
                if trace {
                    eprintln!(
                        "[SLOT86] {} container not admitted ({} bytes); authored parser: {error}",
                        expected.name(),
                        blob.len()
                    );
                    for line in crate::cci::structure_lines(blob) {
                        eprintln!("[SLOT86]   {} container structure: {line}", expected.name());
                    }
                    crate::cci::phoenix_v8_probe_native(blob, *expected, false);
                    match crate::cci::phoenix_v3_extract_numeric_programs(blob, *expected) {
                        Ok(programs) => {
                            for program in programs {
                                eprintln!(
                                    "[PHOENIX-V3-NATIVE] stage={} slot={} code_bytes={} wave32={} roots={} resources={} execution=unsupported",
                                    expected.name(),
                                    program.record.slot,
                                    program.code.len(),
                                    program.record.wave32,
                                    program.record.root_count,
                                    program.record.resource_count
                                );
                            }
                        }
                        Err(reason) => eprintln!(
                            "[PHOENIX-V3-NATIVE] stage={} rejected: {reason}",
                            expected.name()
                        ),
                    }
                }
            }
        }
    }
    if rejected {
        let result = allocate_deferred_pipeline(
            objects,
            vt,
            a.rcx,
            a.r9,
            m,
            "shader container not admitted by the bounded frontend",
        );
        return slot86_early_memo_remember_deferred(&early_key, a.r9, m, result, None, None);
    }
    // Authored and numeric inputs must not silently mix different ABIs.
    let (vertex_code, pixel_code) = if admitted.len() == 2 && console.is_empty() {
        (admitted[0].code(), admitted[1].code())
    } else if console.len() == 2 && admitted.is_empty() {
        let (Some(v), Some(p)) = (
            console[0].code(crate::cci::ShaderStage::Vertex),
            console[1].code(crate::cci::ShaderStage::Pixel),
        ) else {
            let result = allocate_deferred_pipeline(
                objects,
                vt,
                a.rcx,
                a.r9,
                m,
                "authored container carries no native program",
            );
            return slot86_early_memo_remember_deferred(&early_key, a.r9, m, result, None, None);
        };
        (v, p)
    } else {
        let result = allocate_deferred_pipeline(
            objects,
            vt,
            a.rcx,
            a.r9,
            m,
            "mixed/unpaired container admission",
        );
        return slot86_early_memo_remember_deferred(&early_key, a.r9, m, result, None, None);
    };

    let mut elements = Vec::new();
    // Raw layout bytes retained from the one read below: every
    // early-memo store fingerprint in this attempt derives from
    // them instead of re-reading guest memory (wave two).
    let mut layout_raw: Option<(u32, Vec<u8>)> = None;
    match parsed.input_layout() {
        Ok(layout) => {
            if layout.count == 0 {
                layout_raw = Some((0, Vec::new()));
            }
            if layout.count > 0 {
                let mut bytes = vec![0u8; layout.count as usize * 32];
                m.read_bytes(layout.pointer, &mut bytes)
                    .map_err(ExitReason::MemoryFault)?;
                for element in bytes.chunks_exact(32) {
                    let array: [u8; 32] = element.try_into().map_err(|_| FAULT)?;
                    match crate::graphics_pipeline::InputElement::parse(&array) {
                        Ok(element) => elements.push(element),
                        Err(error) => {
                            if trace {
                                eprintln!("[SLOT86] input element rejected: {error}");
                            }
                            let early_layout =
                                slot86_early_layout_fp_from_bytes(layout.count, &bytes);
                            let result = allocate_deferred_pipeline(
                                objects,
                                vt,
                                a.rcx,
                                a.r9,
                                m,
                                "input element the frontend cannot execute",
                            );
                            return slot86_early_memo_remember_deferred(
                                &early_key,
                                a.r9,
                                m,
                                result,
                                None,
                                Some(early_layout),
                            );
                        }
                    }
                }
                layout_raw = Some((layout.count, bytes));
            }
        }
        Err(error) => {
            if trace {
                eprintln!("[SLOT86] input layout rejected: {error}");
            }
            let result = allocate_deferred_pipeline(
                objects,
                vt,
                a.rcx,
                a.r9,
                m,
                "input layout the frontend cannot execute",
            );
            return slot86_early_memo_remember_deferred(&early_key, a.r9, m, result, None, None);
        }
    }
    let mut user_sgprs = None;
    for shader in &console {
        if let Some(metadata) = shader.metadata {
            if metadata.architecture != 0x0000_1030 {
                if trace {
                    eprintln!(
                        "[SLOT86] native program names architecture {:#x}, not gfx1030",
                        metadata.architecture
                    );
                }
                let early_layout = layout_raw
                    .as_ref()
                    .and_then(|(count, bytes)| slot86_early_layout_fp_from_bytes(*count, bytes));
                let result = allocate_deferred_pipeline(
                    objects,
                    vt,
                    a.rcx,
                    a.r9,
                    m,
                    "native program architecture not gfx1030",
                );
                return slot86_early_memo_remember_deferred(
                    &early_key,
                    a.r9,
                    m,
                    result,
                    None,
                    Some(early_layout),
                );
            }
            if user_sgprs.is_some_and(|count| count != metadata.user_sgpr_count) {
                if trace {
                    eprintln!("[SLOT86] stages disagree on the user SGPR count");
                }
                let early_layout = layout_raw
                    .as_ref()
                    .and_then(|(count, bytes)| slot86_early_layout_fp_from_bytes(*count, bytes));
                let result = allocate_deferred_pipeline(
                    objects,
                    vt,
                    a.rcx,
                    a.r9,
                    m,
                    "stages disagree on user SGPR count",
                );
                return slot86_early_memo_remember_deferred(
                    &early_key,
                    a.r9,
                    m,
                    result,
                    None,
                    Some(early_layout),
                );
            }
            user_sgprs = Some(metadata.user_sgpr_count);
        }
    }
    let mut root_has_srv_sampler = false;
    let mut v36_root_signature = None;
    match parsed.root_signature() {
        None | Some(0) => {}
        Some(pointer) => {
            let root_handle = objects
                .lock()
                .map_err(|_| FAULT)?
                .0
                .get(&pointer)
                .filter(|object| {
                    matches!(object.kind, Kind::RootSignature | Kind::EmptyRoot)
                        && object.parent == Some(a.rcx)
                })
                .map(|object| object.handle);
            let Some(root_handle) = root_handle else {
                if trace {
                    eprintln!(
                        "[SLOT86] root signature {pointer:#x} is not a live object of this device"
                    );
                }
                let early_layout = layout_raw
                    .as_ref()
                    .and_then(|(count, bytes)| slot86_early_layout_fp_from_bytes(*count, bytes));
                let early_root = slot86_early_root_fp_resolved(&parsed, v36_root_signature);
                let result = allocate_deferred_pipeline(
                    objects,
                    vt,
                    a.rcx,
                    a.r9,
                    m,
                    "root signature is not a live object of this device",
                );
                return slot86_early_memo_remember_deferred(
                    &early_key,
                    a.r9,
                    m,
                    result,
                    Some(Some(early_root)),
                    Some(early_layout),
                );
            };
            v36_root_signature = Some(root_handle);
            root_has_srv_sampler = state
                .graphics
                .lock()
                .map_err(|_| FAULT)?
                .root_signature_has_srv_and_sampler(root_handle);
        }
    }
    let records = match admitted.as_slice() {
        [vertex, pixel] => Some([
            slot86_record_only(&vertex.programs[0]),
            slot86_record_only(&pixel.programs[0]),
        ]),
        _ => None,
    };
    let numeric: &[_] = records.as_ref().map_or(&[], |pair| pair.as_slice());
    let v36_pair = numeric.len() == 2 && numeric.iter().all(|p| !p.record.wave32);
    let texture_bindings = if !v36_pair && root_has_srv_sampler && user_sgprs.unwrap_or(0) == 0 {
        vec![xenora_shader::TextureBinding {
            resource: 0,
            sampler: 8,
            texture: 0,
            sampler_index: 0,
        }]
    } else {
        Vec::new()
    };
    let mut spec = match crate::graphics_pipeline::PipelineSpec::derive_with_textures_v366(
        &parsed,
        crate::cci::ShaderStage::Vertex,
        user_sgprs.unwrap_or(0),
        &elements,
        texture_bindings,
        v36_pair && std::env::var_os("XENORA_PHOENIX_V36_6_FORMATS").is_some_and(|v| v == "1"),
    ) {
        Ok(spec) => spec,
        Err(error) => {
            if trace || std::env::var_os("XENORA_PHOENIX_V36_6_FORMATS").is_some_and(|v| v == "1") {
                eprintln!("[PHOENIX-V36.7-PSO-ROUTE] v36_pair={v36_pair}");
                eprintln!(
                    "[PHOENIX-V36.6-PSO-CENSUS] rt={:?} depth={:?} samples={:?} blend={:?} rasterizer={:?} topology={:?}",
                    parsed.render_target_formats(),
                    parsed.depth_stencil_format(),
                    parsed.sample_desc(),
                    parsed.blend(),
                    parsed.rasterizer(),
                    parsed.primitive_topology()
                );
                for kind in [
                    crate::pipeline_stream::SubobjectKind::DepthStencil,
                    crate::pipeline_stream::SubobjectKind::DepthStencil1,
                ] {
                    if let Some(raw) = parsed.get(kind) {
                        eprintln!("[PHOENIX-V36.6-DEPTH-STATE] {kind:?} bytes={raw:02x?}");
                    }
                }
                eprintln!("[SLOT86] pipeline state rejected: {error}");
            }
            let early_layout = layout_raw
                .as_ref()
                .and_then(|(count, bytes)| slot86_early_layout_fp_from_bytes(*count, bytes));
            let early_root = slot86_early_root_fp_resolved(&parsed, v36_root_signature);
            let result = allocate_deferred_pipeline(
                objects,
                vt,
                a.rcx,
                a.r9,
                m,
                "fixed-function state the backend cannot execute",
            );
            return slot86_early_memo_remember_deferred(
                &early_key,
                a.r9,
                m,
                result,
                Some(Some(early_root)),
                Some(early_layout),
            );
        }
    };

    // PHOENIX_V48_VERTEX_FETCH: change only the exact numeric vertex program
    // with a fully checked, explicit fetch contract. Ordinary numeric and
    // authored shaders continue to use their existing paths.
    let mut linked_vertex = None;
    if v36_pair && std::env::var_os("XENORA_PHOENIX_V48_FETCH").is_some_and(|v| v == "1") {
        let result = (|| -> Result<Option<(Vec<u8>, xenora_shader::GraphicsAbi)>, &'static str> {
            let Some(at) = xenora_shader::phoenix_v48_fetch_call(vertex_code)? else {
                return Ok(None);
            };
            let record = &numeric[0].record;
            if record.slot != "VS" || record.wave32 {
                return Err("V48 vertex stage identity");
            }
            // The link pair is clobbered by SWAPPC; no root or descriptor
            // may supply it as a data source in the ordinary graphics ABI.
            let overlaps = |base: u8, words: u32| {
                u32::from(base) < 6 && u32::from(base).saturating_add(words) > 4
            };
            if record.roots.iter().any(|r| overlaps(r.user_data, r.words))
                || record
                    .used
                    .iter()
                    .any(|u| overlaps(u.user_data, u32::from(u.descriptor_words)))
            {
                return Err("V48 fetch link pair overlaps resource metadata");
            }
            let (_, blob) = shaders
                .iter()
                .find(|(stage, _)| *stage == crate::cci::ShaderStage::Vertex)
                .ok_or("V48 vertex container absent")?;
            let fetched = crate::cci::phoenix_v48_fetch_inputs(blob, vertex_code)?;
            let layout = parsed.input_layout().map_err(|_| "V48 input layout")?;
            if layout.count as usize != elements.len() {
                return Err("V48 input layout count");
            }
            let mut names = Vec::new();
            for i in 0..elements.len() {
                let address = layout
                    .pointer
                    .checked_add((i * 32) as u64)
                    .ok_or("V48 input element address")?;
                let name = m
                    .read_u64(address)
                    .map_err(|_| "V48 input semantic pointer")?;
                names.push(phoenix_v48_semantic(m, name)?);
            }
            let abi = phoenix_v48_remap_fetch(&spec.abi, &elements, &names, &fetched)?;
            let code = xenora_shader::phoenix_v48_link_fetch(vertex_code, at, &abi)?;
            if trace {
                eprintln!(
                    "[PHOENIX-V48-FETCH-ABI] call_offset={at:#x} inputs={} attributes={:?} executable_bytes={}",
                    fetched.len(),
                    abi.vertex_attributes,
                    code.len()
                );
            }
            Ok(Some((code, abi)))
        })();
        match result {
            Ok(Some((code, abi))) => {
                spec.abi = abi;
                linked_vertex = Some(code);
            }
            Ok(None) => {}
            Err(reason) => {
                if trace {
                    eprintln!("[PHOENIX-V48-FETCH-REJECT] {reason}");
                    xenora_shader::phoenix_v52_census_report("VS", vertex_code);
                    xenora_shader::phoenix_v52_census_report("PS", pixel_code);
                }
                let early_layout = layout_raw
                    .as_ref()
                    .and_then(|(count, bytes)| slot86_early_layout_fp_from_bytes(*count, bytes));
                let early_root = slot86_early_root_fp_resolved(&parsed, v36_root_signature);
                let result = allocate_deferred_pipeline(
                    objects,
                    vt,
                    a.rcx,
                    a.r9,
                    m,
                    "V48 vertex-fetch link rejected",
                );
                return slot86_early_memo_remember_deferred(
                    &early_key,
                    a.r9,
                    m,
                    result,
                    Some(Some(early_root)),
                    Some(early_layout),
                );
            }
        }
    }
    let vertex_code = linked_vertex.as_deref().unwrap_or(vertex_code);

    // SLOT86_HOLD: snapshot the device under a brief Objects lock, then drop
    // it before native compilation. Holding `objects` across translation
    // and Metal pipeline creation (the previous shape) stalled every other
    // object service -- FrameStatisticsX, Release, resource creation --
    // behind one pipeline's compile. This mirrors the larp split
    // (`pipeline/make.rs`): host pipelines are made without the
    // title-input lock held, and only a draw asking for that pipeline waits
    // (`ready`/`wait_for`); everything else proceeds. The executable path
    // below still blocks until the native pipeline exists and publishes no
    // handle before `create_*` succeeds. Shapes that never reach this path
    // return earlier through `allocate_deferred_pipeline`: a recorded,
    // uncompiled handle whose binds fail loudly (see that helper) rather
    // than a phantom executable pipeline. The device is re-validated under
    // a fresh Objects lock before allocation, since another guest thread
    // may release it while the compile runs unlocked.
    let dev_handle = {
        let o = objects.lock().map_err(|_| FAULT)?;
        let Some(d) = o.0.get(&a.rcx).filter(|x| x.kind == Kind::Device) else {
            if trace {
                eprintln!("[SLOT86] device validation rejected: invalid device object");
            }
            return Ok(INVALID);
        };
        if d.references == u32::MAX {
            if trace {
                eprintln!("[SLOT86] pipeline ownership rejected: device reference count exhausted");
            }
            return Ok(OUT_OF_MEMORY);
        }
        d.handle
    };
    // SLOT86_PIPELINE_CACHE: an exact-content repeat reuses the pipeline
    // object created for the identical attempt (AddRef under the Objects
    // lock; see the cache section above) instead of recompiling. The
    // cache lock is dropped before the Objects lock is taken, and no
    // graphics lock is taken on this path, so lock ordering is unchanged.
    // A stale entry, an exhausted reference count, or a full object
    // table falls through to the native creation below exactly as an
    // uncached attempt would.
    let pipeline_depth_stencil = match (
        crate::graphics_pipeline::phoenix_v368_depth_state(&parsed),
        crate::graphics_pipeline::phoenix_v371_stencil_state(&parsed),
    ) {
        (Some(depth), Some(stencil)) => Some((depth, stencil)),
        _ => None,
    };
    // At most one SHA-256 pass per derived code, shared by both content keys
    // and the used identity (key version 2; see
    // `SLOT86_PSO_KEY_VERSION`), plus the pixel container's
    // ingestion-loop stage digest as the lasting memo key.
    let (vertex_hint, pixel_hint) = slot86_matching_digests(vertex_code, pixel_code);
    let vertex_code_digest = vertex_hint.unwrap_or_else(|| slot86_code_digest(vertex_code));
    let pixel_code_digest = pixel_hint.unwrap_or_else(|| slot86_code_digest(pixel_code));
    let pixel_digest = pixel_container_digest.as_deref();
    // Encode the spec and census records once: the pipeline cache key
    // and the used-pipelines identity below both consume these exact
    // bytes, and each used to re-encode them independently.
    let spec_bytes = slot86_pso_cache_spec_bytes(&spec);
    let records_bytes = slot86_pso_cache_records_bytes(numeric);
    let pipeline_cache_key = slot86_pipeline_cache_key(
        std::ptr::addr_of!(*state) as usize,
        dev_handle,
        &vertex_code_digest,
        &pixel_code_digest,
        numeric,
        &spec_bytes,
        &records_bytes,
        v36_root_signature,
        pipeline_depth_stencil,
    );
    // SLOT86_COMPILE_DEDUP: shed-only key over the inputs the
    // selected compile branch actually consumes (see its doc). Wave
    // two: it is no longer derived at either snapshot-registration
    // site below -- the snapshot derives it on first enqueue from
    // the stored per-stage code digests, so creation (the common
    // case) pays no spec re-encoding and no second key digest.
    if let Some(key) = &pipeline_cache_key {
        if let Some(entry) = slot86_pipeline_cache_reuse(objects, key, a.rcx)? {
            SLOT86_PIPELINE_CACHE_HITS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            if trace {
                eprintln!(
                    "[SLOT86-CACHE] identical pipeline reused pointer={:#x} handle={}",
                    entry.pointer,
                    entry.handle.to_u64()
                );
            }
            m.write_u64(a.r9, entry.pointer)
                .map_err(ExitReason::MemoryFault)?;
            // SLOT86_USED_PIPELINES: binds of an already-compiled
            // pipeline never re-enter this file (the Rdna2 bind
            // path returns in dxil.rs), so a successful cache-hit
            // creation is the reachable success signal here. The
            // LRU cap bounds never-drawn pollution; writes are
            // throttled in `slot86_note_used_digest`.
            let used_digest = slot86_used_digest_parts(
                &vertex_code_digest,
                &pixel_code_digest,
                &spec_bytes,
                &records_bytes,
                pipeline_depth_stencil,
            );
            slot86_note_used_digest(used_digest);
            if let (Some(key), Some((count, bytes))) = (&early_key, &layout_raw) {
                if let Some(early_layout) = slot86_early_layout_fp_from_bytes(*count, bytes) {
                    slot86_early_memo_put(
                        key.clone(),
                        Slot86EarlyMemoEntry {
                            pointer: entry.pointer,
                            handle: entry.handle,
                            root: Some(slot86_early_root_fp_resolved(&parsed, v36_root_signature)),
                            layout: Some(early_layout),
                            used_digest: Some(used_digest),
                        },
                    );
                }
            }
            slot86_live_milestone();
            return Ok(0);
        }
    }
    // SLOT86_DEFERRED_REUSE: this exact pipeline content was already
    // handed out as a deferred COM object (a different guest stream can
    // derive the same pipeline key). Reuse it -- the deferred analogue of
    // the exact pipeline cache above -- instead of paying another COM
    // allocation during the boot enumeration. Only the lazy branch reuses
    // before compiling: in synchronous mode a compiler installed after the
    // deferred attempt must still turn this attempt into an executable
    // pipeline, so the reuse happens on the compile-failure path instead
    // (below) and a successful compile always wins.
    // The helper validates that the object is still an uncompiled
    // `DxilPipeline` on this device and that its retry entry still owns
    // this content's snapshot, so the bind/retry path is unchanged.
    if slot86_lazy_pso_compile()
        && slot86_reuse_deferred_pipeline(objects, a.rcx, pipeline_cache_key.as_ref(), m, a.r9)?
    {
        SLOT86_DEFERRED_REUSES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        slot86_live_milestone();
        return Ok(0);
    }
    // Lazy compile-on-first-bind (larp model): record the retry snapshot
    // and hand out a deferred handle immediately; the existing
    // retry-on-bind path compiles on first use. Opt in with
    // XENORA_LAZY_PSO_COMPILE=1 (see `slot86_lazy_pso_compile_from` for
    // why the synchronous default is retained). The dedup cache above
    // already returned hits for previously promoted pipelines, so
    // enumeration of mostly never-drawn pipelines costs no Metal
    // compiles.
    {
        if slot86_lazy_pso_compile() {
            let is_compute_descriptor = parsed
                .get(crate::pipeline_stream::SubobjectKind::ComputeShader)
                .is_some()
                && parsed
                    .get(crate::pipeline_stream::SubobjectKind::VertexShader)
                    .is_none()
                && parsed
                    .get(crate::pipeline_stream::SubobjectKind::PixelShader)
                    .is_none();
            let pixel_container = shaders
                .iter()
                .find(|(stage, _)| matches!(stage, crate::cci::ShaderStage::Pixel))
                .map_or(&[][..], |(_, blob)| blob.as_slice());
            // Screen class (see `slot86_retry_is_screen`): vertex
            // shader present, no vertex input (derived ABI buffers/
            // attributes and any nonzero input-layout element count
            // both disqualify), no depth format, not mesh.
            let screen = slot86_retry_is_screen(
                parsed
                    .get(crate::pipeline_stream::SubobjectKind::VertexShader)
                    .is_some(),
                parsed
                    .get(crate::pipeline_stream::SubobjectKind::MeshShader)
                    .is_some()
                    || parsed
                        .get(crate::pipeline_stream::SubobjectKind::AmplificationShader)
                        .is_some(),
                !spec.abi.vertex_buffers.is_empty()
                    || !spec.abi.vertex_attributes.is_empty()
                    || parsed.input_layout().is_ok_and(|layout| layout.count > 0),
                spec.depth_format,
            );
            // Borrowed parts only: registration peeks the sharing map
            // first, so a hit builds no snapshot and hashes nothing;
            // the lasting class is computed (memoized) only on a miss.
            // No compile-dedup key is derived here (wave two): the
            // snapshot derives it on first enqueue from the stored
            // code digests and state token.
            let parts = Slot86SnapshotParts {
                device_ptr: a.rcx,
                dev_handle,
                vertex_code,
                pixel_code,
                spec: &spec,
                numeric,
                v36_root: v36_root_signature,
                depth_stencil: pipeline_depth_stencil,
                spec_bytes: &spec_bytes,
                records_bytes: &records_bytes,
                cache_key: pipeline_cache_key.as_ref(),
                state_token: std::ptr::addr_of!(*state) as usize,
                screen,
                is_compute_descriptor,
                pixel_container,
                pixel_digest,
                vertex_code_digest: &vertex_code_digest,
                pixel_code_digest: &pixel_code_digest,
            };
            let allocated = allocate_deferred_pipeline(
                objects,
                vt,
                a.rcx,
                a.r9,
                m,
                "lazy deferred to first bind",
            );
            if allocated == Ok(0) {
                if let Ok(ptr) = m.read_u64(a.r9) {
                    if ptr != 0 {
                        slot86_register_deferred_retry(
                            objects,
                            ptr,
                            &parts,
                            "lazy deferred to first bind",
                            &state.graphics,
                            None,
                        );
                    }
                }
            }
            let early_layout = layout_raw
                .as_ref()
                .and_then(|(count, bytes)| slot86_early_layout_fp_from_bytes(*count, bytes));
            let early_root = slot86_early_root_fp_resolved(&parsed, v36_root_signature);
            return slot86_early_memo_remember_deferred(
                &early_key,
                a.r9,
                m,
                allocated,
                Some(Some(early_root)),
                Some(early_layout),
            );
        }
    }
    // SLOT86_SINGLE_FLIGHT: only reached on a pipeline-cache miss, so
    // the default hot path never touches the flight map. A follower
    // waits for the identical leader and then retries the cache: a
    // successful leader leaves a hit (AddRef of its COM object), a
    // failed one leaves nothing and this thread tries to lead next.
    let _flight_guard = match &pipeline_cache_key {
        None => None,
        Some(key) => loop {
            match slot86_flight_enter(key) {
                Slot86FlightTicket::Follower(flight) => {
                    flight.wait();
                    if let Some(entry) = slot86_pipeline_cache_reuse(objects, key, a.rcx)? {
                        SLOT86_PIPELINE_CACHE_HITS
                            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        m.write_u64(a.r9, entry.pointer)
                            .map_err(ExitReason::MemoryFault)?;
                        slot86_live_milestone();
                        return Ok(0);
                    }
                }
                Slot86FlightTicket::Leader(guard) => break Some(guard),
            }
        },
    };
    let native_outcome = {
        SLOT86_COMPILER_INVOCATIONS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let mut g = state.graphics.lock().map_err(|_| FAULT)?;
        let started = Instant::now();
        let native_result = if numeric.len() == 2 && numeric.iter().any(|p| !p.record.wave32) {
            if !std::env::var_os("XENORA_PHOENIX_V36_GRAPHICS").is_some_and(|v| v == "1")
                || numeric.iter().any(|p| p.record.wave32)
            {
                Err(GraphicsError::Unsupported(
                    "V36 Wave64 graphics not enabled or mixed stage widths",
                ))
            } else if let Some(root) = v36_root_signature {
                match (
                    crate::graphics_pipeline::phoenix_v368_depth_state(&parsed),
                    crate::graphics_pipeline::phoenix_v371_stencil_state(&parsed),
                ) {
                    (Some(depth), Some(stencil)) => g.phoenix_v36_create_graphics_pipeline(
                        dev_handle,
                        vertex_code,
                        pixel_code,
                        &numeric[0].record,
                        &numeric[1].record,
                        root,
                        &spec,
                        depth,
                        stencil,
                    ),
                    _ => Err(GraphicsError::Unsupported(
                        "V46 invalid depth/stencil state",
                    )),
                }
            } else {
                Err(GraphicsError::Unsupported(
                    "V36 direct root signature missing",
                ))
            }
        } else if numeric.len() == 2 && numeric.iter().any(|p| !p.record.roots.is_empty()) {
            g.phoenix_v27_create_direct_pipeline(
                dev_handle,
                vertex_code,
                pixel_code,
                &numeric[0].record,
                &numeric[1].record,
                &spec.abi,
            )
        } else {
            g.create_rdna2_pipeline_from_native(dev_handle, vertex_code, pixel_code, &spec.abi)
        };
        slot86_hitch_record_compile(started.elapsed(), native_result.is_ok());
        native_result
    };
    let pipeline_handle = match native_outcome {
        Ok(handle) => handle,
        Err(error) => {
            if trace {
                let phase = match &error {
                    GraphicsError::BackendError(message)
                        if message.starts_with("graphics ABI:") =>
                    {
                        "unsupported ABI"
                    }
                    GraphicsError::BackendError(message)
                        if message.starts_with("RDNA2 ABI compile:") =>
                    {
                        "shader compilation"
                    }
                    GraphicsError::BackendError(_) => "native pipeline preparation or backend",
                    GraphicsError::Unsupported(_) => "unsupported pipeline backend",
                    _ => "pipeline creation",
                };
                eprintln!("[SLOT86] {phase} rejected: {error}");
                eprintln!(
                    "[PHOENIX-V37.1-PSO-REJECT] native={error:?} vs_bytes={} ps_bytes={}",
                    vertex_code.len(),
                    pixel_code.len()
                );
            }
            // SLOT86_DEFERRED_REUSE (synchronous mode): the compile above
            // failed, so this content cannot become executable right now.
            // If an earlier attempt already handed out a deferred object for
            // the same pipeline content, AddRef it instead of allocating
            // another one. This is deliberately after the compile attempt:
            // a compiler installed since that attempt gets its chance first
            // (see the pre-lazy reuse block above).
            if slot86_reuse_deferred_pipeline(objects, a.rcx, pipeline_cache_key.as_ref(), m, a.r9)?
            {
                SLOT86_DEFERRED_REUSES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                slot86_live_milestone();
                return Ok(0);
            }
            // The graphics lock was dropped with the compile block above,
            // so recording the deferred handle here cannot nest locks.
            // SLOT86_RETRY_ON_BIND: this refusal reached a compilable
            // (code, spec) pair, so the deferred handle is retryable at
            // first bind -- upgrade its permanently-refused registration
            // (written by allocate_deferred_pipeline) with an owned
            // snapshot of every input the compilation selection needs.
            // Lasting classification (larp `lasting()`): compute, or a
            // bake pixel container. This site is reachable only for a
            // vertex+pixel stream (single-stage and mesh streams
            // returned earlier as permanently refused, and compute
            // pipelines are created through the separate compute path,
            // which records no retry snapshot), so the compute half is
            // structurally false here; it is still evaluated from the
            // parsed stream, in larp's sense (a compute subobject with
            // no vertex/pixel subobjects), so the formula stays the
            // larp formula if a compute snapshot site ever reuses it.
            // The bake half hashes the raw guest pixel container blob
            // (`shaders`), not the derived `pixel_code` -- see the
            // hash-domain caveat on `slot86_retry_is_lasting`.
            let is_compute_descriptor = parsed
                .get(crate::pipeline_stream::SubobjectKind::ComputeShader)
                .is_some()
                && parsed
                    .get(crate::pipeline_stream::SubobjectKind::VertexShader)
                    .is_none()
                && parsed
                    .get(crate::pipeline_stream::SubobjectKind::PixelShader)
                    .is_none();
            let pixel_container = shaders
                .iter()
                .find(|(stage, _)| matches!(stage, crate::cci::ShaderStage::Pixel))
                .map_or(&[][..], |(_, blob)| blob.as_slice());
            // Screen class (see `slot86_retry_is_screen`): vertex
            // shader present, no vertex input (derived ABI buffers/
            // attributes and any nonzero input-layout element count
            // both disqualify), no depth format, not mesh.
            let screen = slot86_retry_is_screen(
                parsed
                    .get(crate::pipeline_stream::SubobjectKind::VertexShader)
                    .is_some(),
                parsed
                    .get(crate::pipeline_stream::SubobjectKind::MeshShader)
                    .is_some()
                    || parsed
                        .get(crate::pipeline_stream::SubobjectKind::AmplificationShader)
                        .is_some(),
                !spec.abi.vertex_buffers.is_empty()
                    || !spec.abi.vertex_attributes.is_empty()
                    || parsed.input_layout().is_ok_and(|layout| layout.count > 0),
                spec.depth_format,
            );
            // Borrowed parts only (see the lazy site): a sharing hit
            // builds no snapshot; the lasting class is memoized by
            // the pixel stage digest and computed only on a miss.
            // No compile-dedup key is derived here (wave two).
            let parts = Slot86SnapshotParts {
                device_ptr: a.rcx,
                dev_handle,
                vertex_code,
                pixel_code,
                spec: &spec,
                numeric,
                v36_root: v36_root_signature,
                depth_stencil: pipeline_depth_stencil,
                spec_bytes: &spec_bytes,
                records_bytes: &records_bytes,
                cache_key: pipeline_cache_key.as_ref(),
                state_token: std::ptr::addr_of!(*state) as usize,
                screen,
                is_compute_descriptor,
                pixel_container,
                pixel_digest,
                vertex_code_digest: &vertex_code_digest,
                pixel_code_digest: &pixel_code_digest,
            };
            let allocated = allocate_deferred_pipeline(
                objects,
                vt,
                a.rcx,
                a.r9,
                m,
                "native pipeline preparation failed or unsupported",
            );
            if allocated == Ok(0) {
                if let Ok(ptr) = m.read_u64(a.r9) {
                    if ptr != 0 {
                        slot86_register_deferred_retry(
                            objects,
                            ptr,
                            &parts,
                            "native pipeline preparation failed or unsupported",
                            &state.graphics,
                            // Wave two: a deterministic creation
                            // refusal terminalizes this handle at
                            // registration (its one compile ran);
                            // a transient one (no compiler yet)
                            // stays retryable at first bind.
                            slot86_terminal_refusal_for(&error, 0),
                        );
                    }
                }
            }
            // Deliberately NOT remembered in the early memo: this
            // outcome depends on the live backend state (installed
            // or not, refusing or not), which the memo key cannot
            // capture reliably -- a backend installed after this
            // attempt must be able to turn the next identical
            // attempt into a synchronous compile, exactly as the
            // caches above never memoize native failures. The
            // retryable deferred just registered is unaffected.
            return allocated;
        }
    };
    if trace {
        eprintln!(
            "[SLOT86] created pipeline handle={} vs={} ps={} rt={} abi_vb={}",
            pipeline_handle.to_u64(),
            vertex_code.len(),
            pixel_code.len(),
            spec.render_targets.count,
            spec.abi.vertex_buffers.len()
        );
    }
    // Re-validate the device and allocate under a fresh Objects lock (see
    // SLOT86_HOLD). The lock is dropped before the failure path takes the
    // graphics lock to destroy the just-created pipeline, so this call
    // never nests Objects -> graphics outside the compile above.
    let (device_live, allocated) = {
        let mut o = objects.lock().map_err(|_| FAULT)?;
        let device_live =
            o.0.get(&a.rcx)
                .is_some_and(|x| x.kind == Kind::Device && x.references != u32::MAX);
        let allocated = if device_live {
            allocate(
                m,
                &mut o,
                Kind::Rdna2Pipeline,
                pipeline_handle,
                Some(a.rcx),
                vt,
            )
        } else {
            Ok(None)
        };
        (device_live, allocated)
    };
    match allocated {
        Ok(Some(pointer)) => {
            m.write_u64(a.r9, pointer)
                .map_err(ExitReason::MemoryFault)?;
            // SLOT86_PIPELINE_CACHE: only a pipeline whose COM object
            // allocation and guest write both succeeded is memoized.
            if let Some(key) = &pipeline_cache_key {
                slot86_pipeline_cache_put(
                    key.clone(),
                    Slot86PipelineCacheEntry {
                        pointer,
                        handle: pipeline_handle,
                    },
                );
            }
            // SLOT86_USED_PIPELINES: synchronous creation success is
            // recorded like a cache hit (see above); a later deferred
            // creation of the same content in lazy mode then queues
            // on the priority lane.
            let used_digest = slot86_used_digest_parts(
                &vertex_code_digest,
                &pixel_code_digest,
                &spec_bytes,
                &records_bytes,
                pipeline_depth_stencil,
            );
            slot86_note_used_digest(used_digest);
            if let (Some(key), Some((count, bytes))) = (&early_key, &layout_raw) {
                if let Some(early_layout) = slot86_early_layout_fp_from_bytes(*count, bytes) {
                    slot86_early_memo_put(
                        key.clone(),
                        Slot86EarlyMemoEntry {
                            pointer,
                            handle: pipeline_handle,
                            root: Some(slot86_early_root_fp_resolved(&parsed, v36_root_signature)),
                            layout: Some(early_layout),
                            used_digest: Some(used_digest),
                        },
                    );
                }
            }
            slot86_live_milestone();
            Ok(0)
        }
        result => {
            if trace {
                if device_live {
                    eprintln!("[SLOT86] pipeline object allocation rejected: {result:?}");
                } else {
                    eprintln!(
                        "[SLOT86] device validation rejected: device released during pipeline compilation"
                    );
                }
            }
            let _ = state
                .graphics
                .lock()
                .map_err(|_| FAULT)?
                .destroy_rdna2_pipeline(pipeline_handle);
            match result {
                Err(error) => Err(error),
                _ if !device_live => Ok(INVALID),
                _ => Ok(OUT_OF_MEMORY),
            }
        }
    }
}

#[cfg(test)]
mod pso_tests {
    use super::*;
    use crate::cpu::CpuState;
    use crate::graphics::CompiledRdna2Pipeline;
    use crate::memory::MemoryPermissions;
    use std::sync::atomic::{AtomicBool, Ordering};
    use xenora_shader::{Architecture, CompileError, GraphicsAbi};

    #[test]
    fn pso_shared_code_checks_collisions_and_releases_unused_bytes() {
        let mut slot = Slot86CodeBucket::default();
        let first = slot86_reuse_bucket(&mut slot, b"abc");
        let same = slot86_reuse_bucket(&mut slot, b"abc");
        assert!(Arc::ptr_eq(&first, &same));
        let different = slot86_reuse_bucket(&mut slot, b"abd");
        assert_eq!(different.as_slice(), b"abd");
        assert_eq!(first.as_slice(), b"abc");
        drop(different);
        assert!(slot[0].upgrade().is_none());
        assert_eq!(slot86_reuse_bucket(&mut slot, b"abcd").as_slice(), b"abcd");
    }

    #[test]
    fn pso_shared_code_reuses_alternating_collisions_and_expired_slots() {
        let mut bucket = Slot86CodeBucket::default();
        let mut live = (0..4)
            .map(|i| slot86_reuse_bucket(&mut bucket, &[i]))
            .collect::<Vec<_>>();
        for _ in 0..8 {
            for code in &live {
                assert!(Arc::ptr_eq(code, &slot86_reuse_bucket(&mut bucket, code)));
            }
        }
        drop(live.remove(2));
        live.push(slot86_reuse_bucket(&mut bucket, &[4]));
        for code in &live {
            assert!(Arc::ptr_eq(code, &slot86_reuse_bucket(&mut bucket, code)));
        }
    }

    #[test]
    fn pso_shared_code_eviction_preserves_live_owners() {
        let mut bucket = Slot86CodeBucket::default();
        let live = (0..4)
            .map(|i| slot86_reuse_bucket(&mut bucket, &[i]))
            .collect::<Vec<_>>();
        let hot = slot86_reuse_bucket(&mut bucket, &[0]);
        assert!(Arc::ptr_eq(&live[0], &hot));
        let fifth = slot86_reuse_bucket(&mut bucket, &[4]);
        assert_eq!(fifth.as_slice(), &[4]);
        assert_eq!(live[1].as_slice(), &[1]);
        assert_eq!(Arc::weak_count(&live[1]), 0);
        assert!(Arc::ptr_eq(&hot, &slot86_reuse_bucket(&mut bucket, &[0])));
    }

    const VERTEX_CODE: &[u8] = include_bytes!("../../../../../fixtures/rdna2/x9-varying-vs.bin");
    const PIXEL_CODE: &[u8] = include_bytes!("../../../../../fixtures/rdna2/x9-varying-ps.bin");

    fn call(
        registry: &ImportRegistry,
        module: &str,
        name: &str,
        memory: &mut GuestMemory,
        args: [u64; 4],
    ) -> u64 {
        let binding = registry.binding(module, name).unwrap();
        let mut cpu = CpuState::new(0x1000, 0x8000);
        (binding.handler)(
            &Win64Args {
                rcx: args[0],
                rdx: args[1],
                r8: args[2],
                r9: args[3],
                rsp: 0x8000,
            },
            &mut cpu,
            memory,
        )
        .unwrap()
    }

    fn input_elements() -> [u8; 64] {
        let mut out = [0u8; 64];
        for (index, offset) in [(0usize, 0u32), (1, 16)] {
            let at = index * 32;
            out[at + 12..at + 16].copy_from_slice(&2u32.to_le_bytes());
            out[at + 16..at + 20].copy_from_slice(&0u32.to_le_bytes());
            out[at + 20..at + 24].copy_from_slice(&offset.to_le_bytes());
        }
        out
    }

    fn pipeline_stream(
        vertex: (u64, u64),
        pixel: (u64, u64),
        input_pointer: u64,
        input_count: u32,
    ) -> Vec<u8> {
        crate::pipeline_stream::PipelineStreamBuilder::new()
            .subobject(
                crate::pipeline_stream::SubobjectKind::RootSignature,
                &crate::pipeline_stream::root_signature_payload(0),
            )
            .subobject(
                crate::pipeline_stream::SubobjectKind::VertexShader,
                &crate::pipeline_stream::shader_payload(vertex.0, vertex.1),
            )
            .subobject(
                crate::pipeline_stream::SubobjectKind::PixelShader,
                &crate::pipeline_stream::shader_payload(pixel.0, pixel.1),
            )
            .subobject(
                crate::pipeline_stream::SubobjectKind::Blend,
                &crate::pipeline_stream::blend_disabled_payload(&[0xf, 0, 0, 0, 0, 0, 0, 0]),
            )
            .subobject(
                crate::pipeline_stream::SubobjectKind::SampleMask,
                &u32::MAX.to_le_bytes(),
            )
            .subobject(
                crate::pipeline_stream::SubobjectKind::Rasterizer,
                &crate::pipeline_stream::rasterizer_payload(3, 1, true),
            )
            .subobject(
                crate::pipeline_stream::SubobjectKind::SampleDesc,
                &crate::pipeline_stream::sample_desc_payload(1, 0),
            )
            .subobject(
                crate::pipeline_stream::SubobjectKind::InputLayout,
                &crate::pipeline_stream::input_layout_payload(input_pointer, input_count),
            )
            .subobject(
                crate::pipeline_stream::SubobjectKind::PrimitiveTopology,
                &3u32.to_le_bytes(),
            )
            .subobject(
                crate::pipeline_stream::SubobjectKind::RenderTargetFormats,
                &crate::pipeline_stream::render_target_formats_payload(&[28]),
            )
            .subobject(
                crate::pipeline_stream::SubobjectKind::DepthStencilFormat,
                &0u32.to_le_bytes(),
            )
            .build()
    }

    #[test]
    fn pso_numeric_cache_get_put_clones_and_stage_key() {
        let program = crate::cci::PhoenixV3Program {
            record: crate::cci::NativeRecordCensus {
                slot: "VS",
                code_offset: 0,
                code_size: 4,
                wave32: false,
                root_count: 0,
                resource_count: 0,
                roots: Vec::new(),
                used: Vec::new(),
                vgprs: 0,
            },
            code: vec![1, 2, 3, 4],
        };
        let key = slot86_numeric_cache_key(crate::cci::ShaderStage::Vertex, b"pso-cache-test-blob");
        slot86_numeric_cache_put(key.clone(), Ok(Arc::from(vec![program.clone()])));
        let first = slot86_numeric_cache_get(&key)
            .expect("cache hit")
            .expect("cached Ok");
        assert_eq!(first.len(), 1);
        assert_eq!(first[0], program);
        // Two hits share one allocation: the cache hands out the Arc, not
        // a deep copy of every program.
        let second = slot86_numeric_cache_get(&key)
            .expect("cache hit")
            .expect("cached Ok");
        assert!(Arc::ptr_eq(&first, &second), "hits must share the Arc");
        let bounded = Slot86AdmittedProgram {
            programs: Arc::clone(&first),
            len: 2,
        };
        let full = Slot86AdmittedProgram {
            programs: Arc::clone(&second),
            len: 4,
        };
        assert_eq!(bounded.code(), &[1, 2]);
        assert_eq!(full.code(), &[1, 2, 3, 4]);
        assert_eq!(bounded.code().as_ptr(), full.code().as_ptr());
        assert_eq!(
            slot86_code_digest(bounded.code()),
            slot86_code_digest(&[1, 2])
        );
        assert_eq!(
            slot86_pso_cache_records_bytes(&[slot86_record_only(&first[0])]),
            slot86_pso_cache_records_bytes(&first)
        );
        // A caller mutating a private clone cannot affect the cache.
        let mut caller = first[0].clone();
        caller.code.truncate(2);
        let again = slot86_numeric_cache_get(&key)
            .expect("cache hit")
            .expect("cached Ok");
        assert!(Arc::ptr_eq(&first, &again));
        assert_eq!(again[0].code, vec![1, 2, 3, 4]);

        // The stage is part of the key: the same bytes as a pixel container
        // are a different extraction.
        let pixel_key =
            slot86_numeric_cache_key(crate::cci::ShaderStage::Pixel, b"pso-cache-test-blob");
        assert_ne!(key, pixel_key);
        assert!(slot86_numeric_cache_get(&pixel_key).is_none());

        // Extraction failures cache as failures (pure parse of identical
        // bytes), distinct from a miss.
        let err_key =
            slot86_numeric_cache_key(crate::cci::ShaderStage::Vertex, b"pso-cache-test-err");
        slot86_numeric_cache_put(err_key.clone(), Err("synthetic"));
        assert_eq!(slot86_numeric_cache_get(&err_key), Some(Err("synthetic")));
    }

    #[test]
    fn pso_stage_blob_digest_matches_legacy_copy_then_hash() {
        // Independent re-derivation of the former key: copy
        // stage name + 0 + length + blob into one buffer, then hash
        // it in one shot. The streaming digest must be bit-identical
        // on every shape, fixture containers included.
        let legacy = |stage: crate::cci::ShaderStage, blob: &[u8]| {
            let mut key = Vec::with_capacity(blob.len() + 16);
            key.extend_from_slice(stage.name().as_bytes());
            key.push(0);
            key.extend_from_slice(&(blob.len() as u64).to_le_bytes());
            key.extend_from_slice(blob);
            crate::graphics::graphics_cache_digest(&key)
        };
        let pattern: Vec<u8> = (0..10_000).map(|i| (i % 251) as u8).collect();
        let vs_container =
            crate::cci::build_console_shader(crate::cci::ShaderStage::Vertex, 6, VERTEX_CODE, 0, 0);
        let ps_container =
            crate::cci::build_console_shader(crate::cci::ShaderStage::Pixel, 6, PIXEL_CODE, 0, 0);
        let cases: [(crate::cci::ShaderStage, &[u8]); 7] = [
            (crate::cci::ShaderStage::Vertex, &[]),
            (crate::cci::ShaderStage::Pixel, b"abc"),
            (crate::cci::ShaderStage::Vertex, VERTEX_CODE),
            (crate::cci::ShaderStage::Pixel, PIXEL_CODE),
            (crate::cci::ShaderStage::Vertex, &vs_container),
            (crate::cci::ShaderStage::Pixel, &ps_container),
            (crate::cci::ShaderStage::Vertex, &pattern),
        ];
        for (stage, blob) in cases {
            assert_eq!(
                slot86_stage_blob_digest(stage, blob),
                legacy(stage, blob),
                "stage={:?} len={}",
                stage.name(),
                blob.len()
            );
            assert_eq!(slot86_numeric_cache_key(stage, blob), legacy(stage, blob));
        }
        // The streaming helper itself: split parts digest identically
        // to the one-shot digest over the concatenation.
        assert_eq!(
            crate::graphics::graphics_cache_digest_parts(&[b"abc", b"", b"defghij"]),
            crate::graphics::graphics_cache_digest(b"abcdefghij")
        );
    }

    #[test]
    fn pso_snapshot_hashes_the_callers_spec_and_record_encodings() {
        // The creation attempt encodes the spec and the census records
        // once for its pipeline cache key and hands those exact bytes to
        // the retry snapshot, whose used-pipeline identity hashes them.
        // A build that re-encoded from `spec`/`numeric` would ignore the
        // marker bytes passed here and reproduce the real-content digest.
        let (_state, registry, objects, mut m, device) = device_setup();
        write_vs_ps_stream(&mut m);
        m.write_u64(0x20920, 0xdead_beef).unwrap();
        assert_eq!(slot86(&registry, &mut m, device, 0x20900, 0x20920), 0);
        let deferred = m.read_u64(0x20920).unwrap();
        let snapshot = {
            let key = slot86_deferred_retry_key(&objects, deferred);
            let retries = SLOT86_DEFERRED_RETRIES.lock().unwrap();
            Arc::clone(
                retries
                    .get(&key)
                    .expect("retry entry recorded")
                    .snapshot
                    .as_ref()
                    .expect("retryable snapshot"),
            )
        };
        let vdig = slot86_code_digest(&snapshot.vertex_code);
        let pdig = slot86_code_digest(&snapshot.pixel_code);
        let marker_spec = b"caller-supplied-spec-encoding";
        let marker_records = b"caller-supplied-record-encoding";
        let parts = Slot86SnapshotParts {
            device_ptr: snapshot.device_ptr,
            dev_handle: snapshot.dev_handle,
            vertex_code: &snapshot.vertex_code,
            pixel_code: &snapshot.pixel_code,
            spec: &snapshot.spec,
            numeric: &snapshot.numeric,
            v36_root: snapshot.v36_root,
            depth_stencil: snapshot.depth_stencil,
            spec_bytes: marker_spec,
            records_bytes: marker_records,
            cache_key: None,
            state_token: snapshot.state_token,
            screen: snapshot.screen,
            is_compute_descriptor: false,
            pixel_container: &snapshot.pixel_code,
            pixel_digest: None,
            vertex_code_digest: &vdig,
            pixel_code_digest: &pdig,
        };
        let (built, used_digest, _lasting) = slot86_build_snapshot(&parts);
        assert_eq!(
            used_digest,
            slot86_used_digest_parts(
                &vdig,
                &pdig,
                marker_spec,
                marker_records,
                snapshot.depth_stencil
            )
        );
        assert_ne!(
            used_digest,
            slot86_used_digest_parts(
                &vdig,
                &pdig,
                &slot86_pso_cache_spec_bytes(&snapshot.spec),
                &slot86_pso_cache_records_bytes(&snapshot.numeric),
                snapshot.depth_stencil
            ),
            "the snapshot must not re-encode the spec or the records"
        );
        assert_eq!(built.used_digest, used_digest);
        let mut changed = built.vertex_code.as_ref().clone();
        changed[0] ^= 1;
        assert_eq!(
            slot86_matching_digests(&changed, &built.pixel_code),
            (None, Some(pdig))
        );
        assert_eq!(
            slot86_matching_digests(&built.vertex_code, &built.pixel_code),
            (Some(vdig), Some(built.pixel_code_digest.clone()))
        );
        drop(built);
        assert_eq!(
            slot86_matching_digests(&snapshot.vertex_code, &snapshot.pixel_code),
            (None, None)
        );
    }

    #[test]
    fn pso_digest_keys_preserve_equality_without_debug_tail() {
        // Key version 2: identical inputs -> identical keys, a changed
        // code digest or a changed ABI field -> a different key (the
        // field-for-field ABI encoding covers the dropped Debug tail).
        let (_state, registry, objects, mut m, device) = device_setup();
        write_vs_ps_stream(&mut m);
        m.write_u64(0x20920, 0xdead_beef).unwrap();
        assert_eq!(slot86(&registry, &mut m, device, 0x20900, 0x20920), 0);
        let deferred = m.read_u64(0x20920).unwrap();
        let snapshot = {
            let key = slot86_deferred_retry_key(&objects, deferred);
            let retries = SLOT86_DEFERRED_RETRIES.lock().unwrap();
            Arc::clone(
                retries
                    .get(&key)
                    .expect("retry entry recorded")
                    .snapshot
                    .as_ref()
                    .expect("retryable snapshot"),
            )
        };
        let vdig = slot86_code_digest(&snapshot.vertex_code);
        let pdig = slot86_code_digest(&snapshot.pixel_code);
        let pipeline_key = |v: &[u8], p: &[u8], spec: &crate::graphics_pipeline::PipelineSpec| {
            slot86_pipeline_cache_key(
                7,
                snapshot.dev_handle,
                v,
                p,
                &snapshot.numeric,
                &slot86_pso_cache_spec_bytes(spec),
                &slot86_pso_cache_records_bytes(&snapshot.numeric),
                snapshot.v36_root,
                snapshot.depth_stencil,
            )
            .expect("pipeline cache key")
        };
        let dedup_key = |v: &[u8], p: &[u8], spec: &crate::graphics_pipeline::PipelineSpec| {
            slot86_compile_dedup_key(
                7,
                snapshot.dev_handle,
                v,
                p,
                spec,
                &snapshot.numeric,
                snapshot.v36_root,
                snapshot.depth_stencil,
            )
            .expect("compile dedup key")
        };
        let base = pipeline_key(&vdig, &pdig, &snapshot.spec);
        assert_eq!(base, pipeline_key(&vdig, &pdig, &snapshot.spec));
        assert_eq!(
            dedup_key(&vdig, &pdig, &snapshot.spec),
            dedup_key(&vdig, &pdig, &snapshot.spec)
        );
        // The snapshot's carried used digest is the parts digest over
        // the same inputs (no identity rebuild needed to reproduce).
        assert_eq!(
            slot86_used_digest_parts(
                &vdig,
                &pdig,
                &slot86_pso_cache_spec_bytes(&snapshot.spec),
                &slot86_pso_cache_records_bytes(&snapshot.numeric),
                snapshot.depth_stencil,
            ),
            snapshot.used_digest
        );
        // The shared spec/record encodings must keep both key domains
        // bit-identical to their former inline composition. Rebuild each
        // preimage field-for-field here, independently of the helpers
        // under test.
        let spec_bytes = slot86_pso_cache_spec_bytes(&snapshot.spec);
        let records_bytes = slot86_pso_cache_records_bytes(&snapshot.numeric);
        let legacy_pipeline = {
            let path: Option<u8> = if snapshot.numeric.len() == 2
                && snapshot.numeric.iter().any(|p| !p.record.wave32)
            {
                if snapshot.v36_root.is_some() && snapshot.depth_stencil.is_some() {
                    Some(2)
                } else {
                    None
                }
            } else if snapshot.numeric.len() == 2
                && snapshot.numeric.iter().any(|p| !p.record.roots.is_empty())
            {
                Some(1)
            } else {
                Some(0)
            };
            path.map(|path| {
                let mut key = Vec::new();
                key.push(SLOT86_PSO_KEY_VERSION);
                slot86_pso_cache_usize(&mut key, 7);
                key.extend_from_slice(&snapshot.dev_handle.to_u64().to_le_bytes());
                slot86_pso_cache_bytes(&mut key, &vdig);
                slot86_pso_cache_bytes(&mut key, &pdig);
                slot86_pso_cache_spec(&mut key, &snapshot.spec);
                key.push(path);
                slot86_pso_cache_usize(&mut key, snapshot.numeric.len());
                for program in &snapshot.numeric {
                    slot86_pso_cache_record(&mut key, &program.record);
                }
                if path == 2 {
                    key.extend_from_slice(
                        &snapshot
                            .v36_root
                            .expect("path 2 checked above")
                            .to_u64()
                            .to_le_bytes(),
                    );
                    let (depth, stencil) = snapshot.depth_stencil.expect("path 2 checked above");
                    for value in depth.iter().chain(stencil.iter()) {
                        slot86_pso_cache_u32(&mut key, *value);
                    }
                }
                crate::graphics::graphics_cache_digest(&key)
            })
        };
        assert_eq!(
            slot86_pipeline_cache_key(
                7,
                snapshot.dev_handle,
                &vdig,
                &pdig,
                &snapshot.numeric,
                &spec_bytes,
                &records_bytes,
                snapshot.v36_root,
                snapshot.depth_stencil,
            ),
            legacy_pipeline,
            "memoized encodings preserve the pipeline cache key bytes"
        );
        let mut legacy_used = Vec::new();
        legacy_used.push(SLOT86_PSO_KEY_VERSION);
        slot86_pso_cache_bytes(&mut legacy_used, &vdig);
        slot86_pso_cache_bytes(&mut legacy_used, &pdig);
        slot86_pso_cache_spec(&mut legacy_used, &snapshot.spec);
        slot86_pso_cache_usize(&mut legacy_used, snapshot.numeric.len());
        for program in &snapshot.numeric {
            slot86_pso_cache_record(&mut legacy_used, &program.record);
        }
        match snapshot.depth_stencil {
            Some((depth, stencil)) => {
                legacy_used.push(1);
                for value in depth.iter().chain(stencil.iter()) {
                    slot86_pso_cache_u32(&mut legacy_used, *value);
                }
            }
            None => legacy_used.push(0),
        }
        assert_eq!(
            slot86_used_digest_parts(
                &vdig,
                &pdig,
                &spec_bytes,
                &records_bytes,
                snapshot.depth_stencil,
            ),
            slot86_blake3(&legacy_used),
            "memoized encodings preserve the used-pipeline identity bytes"
        );
        let mut changed_digest = vdig.clone();
        changed_digest[0] ^= 1;
        assert_ne!(base, pipeline_key(&changed_digest, &pdig, &snapshot.spec));
        assert_ne!(
            dedup_key(&vdig, &pdig, &snapshot.spec),
            dedup_key(&changed_digest, &pdig, &snapshot.spec)
        );
        let mut changed_spec = snapshot.spec.clone();
        changed_spec
            .abi
            .scalar_buffers
            .push(xenora_shader::ScalarBuffer { sgpr: 1, slot: 2 });
        assert_ne!(
            base,
            pipeline_key(&vdig, &pdig, &changed_spec),
            "an ABI field change must split the v2 key (no Debug tail)"
        );
        assert_ne!(
            dedup_key(&vdig, &pdig, &snapshot.spec),
            dedup_key(&vdig, &pdig, &changed_spec)
        );
    }

    #[test]
    fn pso_remember_graphics_keeps_identical_arc_and_replaces_on_change() {
        // Registration remembers the objects table's graphics context
        // per deferred creation; the identical Arc must be retained
        // (no replacement), and a different Arc for the same table
        // address replaces it exactly as the former unconditional
        // insert did. A distinctive key keeps the shared static out
        // of other tests' way, and is removed afterwards.
        const KEY: usize = 0x585f_5053_4f5f_5445;
        let first = Arc::new(Mutex::new(crate::graphics::GraphicsContext::new()));
        let second = Arc::new(Mutex::new(crate::graphics::GraphicsContext::new()));
        slot86_remember_graphics(KEY, &first);
        slot86_remember_graphics(KEY, &first);
        {
            let by_objects = SLOT86_GRAPHICS_BY_OBJECTS.lock().unwrap();
            assert!(Arc::ptr_eq(
                by_objects.get(&KEY).expect("remembered"),
                &first
            ));
        }
        slot86_remember_graphics(KEY, &second);
        {
            let mut by_objects = SLOT86_GRAPHICS_BY_OBJECTS.lock().unwrap();
            assert!(Arc::ptr_eq(
                by_objects.get(&KEY).expect("remembered"),
                &second
            ));
            by_objects.remove(&KEY);
        }
    }

    #[test]
    fn pso_register_sharing_hit_does_not_rebuild_snapshot() {
        // Peek-first registration: re-registering poisoned parts under
        // a cache key already in the sharing map must return the
        // shared snapshot untouched -- no build, no code clones.
        let (state, registry, objects, mut m, device) = device_setup();
        write_vs_ps_stream(&mut m);
        m.write_u64(0x20920, 0xdead_beef).unwrap();
        assert_eq!(slot86(&registry, &mut m, device, 0x20900, 0x20920), 0);
        let deferred = m.read_u64(0x20920).unwrap();
        wait_prewarm_settled(&objects, deferred);
        let original = {
            let key = slot86_deferred_retry_key(&objects, deferred);
            let retries = SLOT86_DEFERRED_RETRIES.lock().unwrap();
            Arc::clone(
                retries
                    .get(&key)
                    .expect("retry entry recorded")
                    .snapshot
                    .as_ref()
                    .expect("retryable snapshot"),
            )
        };
        let mut unique_key = vec![0x5au8; 32];
        unique_key[..8].copy_from_slice(&(std::process::id() as u64).to_le_bytes());
        {
            let mut sharing = SLOT86_RETRY_SNAPSHOT_SHARING.lock().unwrap();
            sharing.insert(
                unique_key.clone(),
                Slot86SharedSnapshot {
                    snapshot: Arc::clone(&original),
                    used_digest: original.used_digest,
                    lasting: false,
                    deferred: None,
                },
            );
        }
        let poison_vs = b"poison-vertex-not-the-fixture-code".to_vec();
        let poison_ps = b"poison-pixel-not-the-fixture-code".to_vec();
        let vdig = slot86_code_digest(&poison_vs);
        let pdig = slot86_code_digest(&poison_ps);
        let spec_bytes = slot86_pso_cache_spec_bytes(&original.spec);
        let records_bytes = slot86_pso_cache_records_bytes(&original.numeric);
        let parts = Slot86SnapshotParts {
            device_ptr: original.device_ptr,
            dev_handle: original.dev_handle,
            vertex_code: &poison_vs,
            pixel_code: &poison_ps,
            spec: &original.spec,
            numeric: &original.numeric,
            v36_root: original.v36_root,
            depth_stencil: original.depth_stencil,
            spec_bytes: &spec_bytes,
            records_bytes: &records_bytes,
            cache_key: Some(&unique_key),
            state_token: original.state_token,
            screen: original.screen,
            is_compute_descriptor: false,
            pixel_container: b"poison-pixel-container",
            pixel_digest: original.lasting_key.as_deref(),
            vertex_code_digest: &vdig,
            pixel_code_digest: &pdig,
        };
        slot86_register_deferred_retry(
            &objects,
            deferred,
            &parts,
            "test sharing hit",
            &state.graphics,
            None,
        );
        wait_prewarm_settled(&objects, deferred);
        let after = {
            let key = slot86_deferred_retry_key(&objects, deferred);
            let retries = SLOT86_DEFERRED_RETRIES.lock().unwrap();
            Arc::clone(
                retries
                    .get(&key)
                    .expect("retry entry recorded")
                    .snapshot
                    .as_ref()
                    .expect("retryable snapshot"),
            )
        };
        assert!(
            Arc::ptr_eq(&after, &original),
            "sharing hit must reuse the shared snapshot Arc"
        );
        assert_eq!(after.vertex_code, original.vertex_code);
        assert_ne!(after.vertex_code.as_slice(), poison_vs);
        assert_eq!(after.used_digest, original.used_digest);
        let _ = SLOT86_RETRY_SNAPSHOT_SHARING
            .lock()
            .unwrap()
            .remove(&unique_key);
    }

    #[test]
    fn pso_snapshot_lasting_falls_back_to_memo_after_sharing_eviction() {
        // The sharing entry is the single lasting source; once it is
        // evicted the class is recomputed from the lasting memo by
        // the snapshot's pixel-digest key (exact for recorded true
        // entries, which the memo never evicts).
        let (_state, registry, objects, mut m, device) = device_setup();
        write_vs_ps_stream(&mut m);
        m.write_u64(0x20920, 0xdead_beef).unwrap();
        assert_eq!(slot86(&registry, &mut m, device, 0x20900, 0x20920), 0);
        let deferred = m.read_u64(0x20920).unwrap();
        let probe_arc = {
            let key = slot86_deferred_retry_key(&objects, deferred);
            let retries = SLOT86_DEFERRED_RETRIES.lock().unwrap();
            Arc::clone(
                retries
                    .get(&key)
                    .expect("retry entry recorded")
                    .snapshot
                    .as_ref()
                    .expect("retryable snapshot"),
            )
        };
        let mut probe: Slot86DeferredRetrySnapshot = Clone::clone(&*probe_arc);
        let mut unique_key = vec![0x6bu8; 32];
        unique_key[..8].copy_from_slice(&(std::process::id() as u64).to_le_bytes());
        let mut unique_digest = vec![0x42u8; 32];
        unique_digest[..4].copy_from_slice(&(std::process::id() as u32).to_le_bytes());
        probe.cache_key = Some(unique_key.clone());
        probe.lasting_key = Some(unique_digest.clone());
        // Sharing entry present: its lasting=true wins.
        {
            let mut sharing = SLOT86_RETRY_SNAPSHOT_SHARING.lock().unwrap();
            sharing.insert(
                unique_key.clone(),
                Slot86SharedSnapshot {
                    snapshot: Arc::new(probe.clone()),
                    used_digest: probe.used_digest,
                    lasting: true,
                    deferred: None,
                },
            );
        }
        assert!(slot86_snapshot_is_lasting(&probe));
        // Entry evicted and memo still empty: non-lasting.
        let _ = SLOT86_RETRY_SNAPSHOT_SHARING
            .lock()
            .unwrap()
            .remove(&unique_key);
        assert!(!slot86_snapshot_is_lasting(&probe));
        // Memo recompute: a recorded true entry answers true again.
        {
            let mut memo = SLOT86_LASTING_MEMO.lock().unwrap();
            memo.insert(unique_digest.clone(), true);
        }
        assert!(slot86_snapshot_is_lasting(&probe));
        // The memoized classifier itself records by pixel digest.
        let mut memo_digest = vec![0x24u8; 32];
        memo_digest[..4].copy_from_slice(&(std::process::id() as u32).to_le_bytes());
        assert!(!slot86_retry_is_lasting_memoized(
            false,
            b"ordinary-container",
            Some(&memo_digest),
        ));
        assert_eq!(slot86_lasting_memo_get(&memo_digest), Some(false));
        let _ = SLOT86_LASTING_MEMO.lock().unwrap().remove(&unique_digest);
        let _ = SLOT86_LASTING_MEMO.lock().unwrap().remove(&memo_digest);
    }

    #[test]
    fn pso_authored_parse_failure_memo_skips_repeat_parse() {
        use std::cell::Cell;
        use std::rc::Rc;

        let attempts = Rc::new(Cell::new(0usize));
        let failing = |attempts: Rc<Cell<usize>>| {
            move |_blob: &[u8], _stage: crate::cci::ShaderStage| {
                attempts.set(attempts.get() + 1);
                Err(crate::cci::CciError::Unsupported("synthetic parse failure"))
            }
        };
        let blob_a = b"pso-authored-memo-test-a";
        let blob_b = b"pso-authored-memo-test-b";

        // First attempt runs the parse and is remembered as a failure.
        let first = slot86_console_shader_parse_memoized(
            blob_a,
            crate::cci::ShaderStage::Vertex,
            failing(attempts.clone()),
        );
        assert_eq!(
            first,
            Err(crate::cci::CciError::Unsupported("synthetic parse failure"))
        );
        assert_eq!(attempts.get(), 1);

        // Identical (stage, blob): the memo serves the failure and
        // the parse never runs again.
        let second = slot86_console_shader_parse_memoized(
            blob_a,
            crate::cci::ShaderStage::Vertex,
            failing(attempts.clone()),
        );
        assert_eq!(attempts.get(), 1, "memo hit must skip the parse");
        assert!(matches!(
            second,
            Err(crate::cci::CciError::Unsupported(msg)) if msg.contains("memoized")
        ));

        // A distinct blob, and the same blob at a distinct stage,
        // are distinct keys: both are attempted.
        assert!(
            slot86_console_shader_parse_memoized(
                blob_b,
                crate::cci::ShaderStage::Vertex,
                failing(attempts.clone()),
            )
            .is_err()
        );
        assert_eq!(attempts.get(), 2, "distinct blob must be attempted");
        assert!(
            slot86_console_shader_parse_memoized(
                blob_a,
                crate::cci::ShaderStage::Pixel,
                failing(attempts.clone()),
            )
            .is_err()
        );
        assert_eq!(attempts.get(), 3, "distinct stage must be attempted");

        // Successes are memoized too: the borrowed result is stored in an
        // owned form, so the repeat is served without re-parsing.
        let successes = Rc::new(Cell::new(0usize));
        let succeeding = |attempts: Rc<Cell<usize>>| {
            move |_blob: &[u8], stage: crate::cci::ShaderStage| {
                attempts.set(attempts.get() + 1);
                Ok(crate::cci::ConsoleShader {
                    stage,
                    shader_model: 0,
                    dxil_version: 0,
                    metadata: None,
                    native: Vec::new(),
                    entry_tags: Vec::new(),
                })
            }
        };
        let blob_ok = b"pso-authored-memo-test-ok";
        assert!(
            slot86_console_shader_parse_memoized(
                blob_ok,
                crate::cci::ShaderStage::Vertex,
                succeeding(successes.clone()),
            )
            .is_ok()
        );
        assert!(
            slot86_console_shader_parse_memoized(
                blob_ok,
                crate::cci::ShaderStage::Vertex,
                succeeding(successes.clone()),
            )
            .is_ok()
        );
        assert_eq!(successes.get(), 1, "success memo hit must skip the parse");
        let ok_key = slot86_numeric_cache_key(crate::cci::ShaderStage::Vertex, blob_ok);
        assert!(!slot86_authored_parse_failure_contains(&ok_key));
        assert!(matches!(
            slot86_authored_parse_memo_get(&ok_key),
            Some(Slot86AuthoredParse::Parsed(_))
        ));

        // The real parser goes through the same wrapper: garbage
        // fails, is remembered, and the repeat is the memo's Err.
        let garbage = b"pso-authored-memo-test-garbage-not-a-container";
        assert!(
            slot86_console_shader_parse_memoized(
                garbage,
                crate::cci::ShaderStage::Vertex,
                crate::cci::ConsoleShader::parse,
            )
            .is_err()
        );
        assert!(slot86_authored_parse_failure_contains(
            &slot86_numeric_cache_key(crate::cci::ShaderStage::Vertex, garbage)
        ));
        let repeat = slot86_console_shader_parse_memoized(
            garbage,
            crate::cci::ShaderStage::Vertex,
            crate::cci::ConsoleShader::parse,
        );
        assert!(matches!(
            repeat,
            Err(crate::cci::CciError::Unsupported(msg)) if msg.contains("memoized")
        ));
    }

    #[test]
    fn pso_authored_parse_failure_cache_caps_evict() {
        let key = |byte: u8| vec![byte; 32];

        // Entry cap: inserting past the cap evicts the least recently
        // used key, mirroring `slot86_numeric_cache_put`.
        let mut failures = Slot86AuthoredParseMemo::new();
        failures.insert_capped(key(0), 2, usize::MAX);
        failures.insert_capped(key(1), 2, usize::MAX);
        assert_eq!(failures.set.len(), 2);
        assert_eq!(failures.bytes, 64);
        // Re-inserting a remembered key does not double-charge.
        failures.insert_capped(key(1), 2, usize::MAX);
        assert_eq!(failures.set.len(), 2);
        assert_eq!(failures.bytes, 64);
        failures.insert_capped(key(2), 2, usize::MAX);
        assert!(
            !failures.contains(&key(0)),
            "least-recently-used key evicted at the entry cap"
        );
        assert!(failures.contains(&key(1)) && failures.contains(&key(2)));
        assert_eq!(failures.bytes, 64);

        // Byte budget binds the same way.
        let mut budgeted = Slot86AuthoredParseMemo::new();
        budgeted.insert_capped(key(3), usize::MAX, 40);
        budgeted.insert_capped(key(4), usize::MAX, 40);
        assert!(!budgeted.contains(&key(3)));
        assert!(budgeted.contains(&key(4)));
        assert_eq!(budgeted.bytes, 32);

        // A key larger than the whole budget is never remembered
        // and evicts nothing trying to fit.
        budgeted.insert_capped(vec![9u8; 41], usize::MAX, 40);
        assert!(budgeted.contains(&key(4)));
        assert_eq!(budgeted.bytes, 32);
    }

    #[test]
    fn pso_compile_runs_without_holding_objects_lock() {
        let state = Arc::new(ServicesState::new(Arc::new(super::super::MockClock::new(
            0,
        ))));
        let mut registry = ImportRegistry::new();
        let objects = register_objects(&mut registry, &state);
        let mut m = GuestMemory::new();
        for base in [0x8000u64, 0x10000, 0x20000] {
            m.map_region(base, 0x2000, MemoryPermissions::READ_WRITE)
                .unwrap();
        }
        m.write_bytes(0x10000, &DEVICE).unwrap();
        assert_eq!(
            call(
                &mut registry,
                DLL,
                "D3D12CreateDevice",
                &mut m,
                [0, 0xb000, 0x10000, 0x10100]
            ),
            0
        );
        let device = m.read_u64(0x10100).unwrap();
        m.write_bytes(0x20900, &DXIL_PIPELINE).unwrap();
        m.write_bytes(0x20400, &input_elements()).unwrap();

        // Backend whose compiler probes the Objects lock from inside the
        // compile: success is possible only if slot 86 dropped the lock
        // before calling into the graphics backend (SLOT86_HOLD). The call
        // must still complete synchronously with a real pipeline object.
        let probe_objects = Arc::clone(&objects);
        let objects_free = Arc::new(AtomicBool::new(false));
        let objects_free_probe = Arc::clone(&objects_free);
        state
            .graphics
            .lock()
            .unwrap()
            .set_rdna2_abi_pipeline_backend(
                move |vs, ps, abi: &GraphicsAbi| {
                    if let Ok(_held) = probe_objects.try_lock() {
                        objects_free_probe.store(true, Ordering::SeqCst);
                    }
                    let compiled = xenora_shader::compile_graphics_with_abi(
                        Architecture::Gfx1030,
                        vs,
                        ps,
                        abi,
                    )
                    .map_err(|error: CompileError| {
                        GraphicsError::BackendError(error.to_string())
                    })?;
                    Ok(CompiledRdna2Pipeline {
                        uses_textures: false,
                        msl: compiled.msl.into(),
                        prepared: None,
                        prepared_desc: None,
                    })
                },
                |_| Err(GraphicsError::Unsupported("test renderer")),
            );

        let vs =
            crate::cci::build_console_shader(crate::cci::ShaderStage::Vertex, 6, VERTEX_CODE, 0, 0);
        let ps =
            crate::cci::build_console_shader(crate::cci::ShaderStage::Pixel, 6, PIXEL_CODE, 0, 0);
        let ps_at = (0x20000 + vs.len() as u64 + 3) & !3;
        m.write_bytes(0x20000, &vs).unwrap();
        m.write_bytes(ps_at, &ps).unwrap();
        let stream = pipeline_stream(
            (0x20000, vs.len() as u64),
            (ps_at, ps.len() as u64),
            0x20400,
            2,
        );
        m.write_bytes(0x21000, &stream).unwrap();
        m.write_u64(0x20800, stream.len() as u64).unwrap();
        m.write_u64(0x20808, 0x21000).unwrap();
        m.write_u64(0x20920, 0xdead_beef).unwrap();
        assert_eq!(
            call(
                &mut registry,
                PRIVATE,
                "CreatePipelineStateX",
                &mut m,
                [device, 0x20800, 0x20900, 0x20920]
            ),
            0
        );
        assert!(
            objects_free.load(Ordering::SeqCst),
            "native compilation ran while the Objects lock was held"
        );
        let pointer = m.read_u64(0x20920).unwrap();
        assert_ne!(pointer, 0);
        let (kind, handle) = {
            let objects = objects.lock().unwrap();
            let object = objects.0.get(&pointer).expect("the pipeline object");
            (object.kind, object.handle)
        };
        assert_eq!(kind, Kind::Rdna2Pipeline);
        state
            .graphics
            .lock()
            .unwrap()
            .destroy_rdna2_pipeline(handle)
            .expect("the pipeline was executable");
    }

    #[test]
    fn pso_identical_create_reuses_cached_pipeline() {
        let (state, registry, objects, mut m, device) = device_setup();
        m.write_bytes(0x20900, &DXIL_PIPELINE).unwrap();
        m.write_bytes(0x20400, &input_elements()).unwrap();
        let compiles = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let compiles_probe = Arc::clone(&compiles);
        state
            .graphics
            .lock()
            .unwrap()
            .set_rdna2_abi_pipeline_backend(
                move |vs, ps, abi: &GraphicsAbi| {
                    compiles_probe.fetch_add(1, Ordering::SeqCst);
                    let compiled = xenora_shader::compile_graphics_with_abi(
                        Architecture::Gfx1030,
                        vs,
                        ps,
                        abi,
                    )
                    .map_err(|error: CompileError| {
                        GraphicsError::BackendError(error.to_string())
                    })?;
                    Ok(CompiledRdna2Pipeline {
                        uses_textures: false,
                        msl: compiled.msl.into(),
                        prepared: None,
                        prepared_desc: None,
                    })
                },
                |_| Err(GraphicsError::Unsupported("test renderer")),
            );
        let vs =
            crate::cci::build_console_shader(crate::cci::ShaderStage::Vertex, 6, VERTEX_CODE, 0, 0);
        let ps =
            crate::cci::build_console_shader(crate::cci::ShaderStage::Pixel, 6, PIXEL_CODE, 0, 0);
        let ps_at = (0x20000 + vs.len() as u64 + 3) & !3;
        m.write_bytes(0x20000, &vs).unwrap();
        m.write_bytes(ps_at, &ps).unwrap();
        let stream = pipeline_stream(
            (0x20000, vs.len() as u64),
            (ps_at, ps.len() as u64),
            0x20400,
            2,
        );
        m.write_bytes(0x21000, &stream).unwrap();
        m.write_u64(0x20800, stream.len() as u64).unwrap();
        m.write_u64(0x20808, 0x21000).unwrap();
        m.write_u64(0x20920, 0xdead_beef).unwrap();
        assert_eq!(
            call(
                &registry,
                PRIVATE,
                "CreatePipelineStateX",
                &mut m,
                [device, 0x20800, 0x20900, 0x20920]
            ),
            0
        );
        let first = m.read_u64(0x20920).unwrap();
        assert_ne!(first, 0);
        assert_eq!(compiles.load(Ordering::SeqCst), 1);

        // An identical repeat returns the same COM object with an
        // incremented reference count and does not recompile.
        m.write_u64(0x20928, 0xdead_beef).unwrap();
        assert_eq!(
            call(
                &registry,
                PRIVATE,
                "CreatePipelineStateX",
                &mut m,
                [device, 0x20800, 0x20900, 0x20928]
            ),
            0
        );
        assert_eq!(m.read_u64(0x20928).unwrap(), first);
        assert_eq!(compiles.load(Ordering::SeqCst), 1);
        {
            let objects = objects.lock().unwrap();
            let object = objects.0.get(&first).expect("the reused pipeline object");
            assert_eq!(object.kind, Kind::Rdna2Pipeline);
            assert_eq!(object.references, 2);
        }

        // Different fixed-function state (front face wound the other
        // way) is a different key: it compiles again and returns a
        // distinct object.
        let line_stream = crate::pipeline_stream::PipelineStreamBuilder::new()
            .subobject(
                crate::pipeline_stream::SubobjectKind::RootSignature,
                &crate::pipeline_stream::root_signature_payload(0),
            )
            .subobject(
                crate::pipeline_stream::SubobjectKind::VertexShader,
                &crate::pipeline_stream::shader_payload(0x20000, vs.len() as u64),
            )
            .subobject(
                crate::pipeline_stream::SubobjectKind::PixelShader,
                &crate::pipeline_stream::shader_payload(ps_at, ps.len() as u64),
            )
            .subobject(
                crate::pipeline_stream::SubobjectKind::Blend,
                &crate::pipeline_stream::blend_disabled_payload(&[0xf, 0, 0, 0, 0, 0, 0, 0]),
            )
            .subobject(
                crate::pipeline_stream::SubobjectKind::SampleMask,
                &u32::MAX.to_le_bytes(),
            )
            .subobject(
                crate::pipeline_stream::SubobjectKind::Rasterizer,
                &crate::pipeline_stream::rasterizer_payload(3, 1, false),
            )
            .subobject(
                crate::pipeline_stream::SubobjectKind::SampleDesc,
                &crate::pipeline_stream::sample_desc_payload(1, 0),
            )
            .subobject(
                crate::pipeline_stream::SubobjectKind::InputLayout,
                &crate::pipeline_stream::input_layout_payload(0x20400, 2),
            )
            .subobject(
                crate::pipeline_stream::SubobjectKind::PrimitiveTopology,
                &3u32.to_le_bytes(),
            )
            .subobject(
                crate::pipeline_stream::SubobjectKind::RenderTargetFormats,
                &crate::pipeline_stream::render_target_formats_payload(&[28]),
            )
            .subobject(
                crate::pipeline_stream::SubobjectKind::DepthStencilFormat,
                &0u32.to_le_bytes(),
            )
            .build();
        m.write_bytes(0x21800, &line_stream).unwrap();
        m.write_u64(0x20800, line_stream.len() as u64).unwrap();
        m.write_u64(0x20808, 0x21800).unwrap();
        m.write_u64(0x20930, 0xdead_beef).unwrap();
        assert_eq!(
            call(
                &registry,
                PRIVATE,
                "CreatePipelineStateX",
                &mut m,
                [device, 0x20800, 0x20900, 0x20930]
            ),
            0
        );
        let third = m.read_u64(0x20930).unwrap();
        assert_ne!(third, 0);
        assert_ne!(third, first);
        assert_eq!(compiles.load(Ordering::SeqCst), 2);
    }

    fn guid_text(a: u32, b: u16, c: u16, d: [u8; 8]) -> [u8; 16] {
        let (a, b, c) = (a.to_le_bytes(), b.to_le_bytes(), c.to_le_bytes());
        [
            a[0], a[1], a[2], a[3], b[0], b[1], c[0], c[1], d[0], d[1], d[2], d[3], d[4], d[5],
            d[6], d[7],
        ]
    }

    /// `(state, registry, objects, memory, device)` with one live device.
    // PSO tests share process-global registries (deferred retries,
    // snapshot sharing, the used-pipelines list). Used-only prewarm
    // (default on) makes creation-time enqueue depend on that shared
    // state, so tests must not interleave: serialize them and reset
    // the registries in `device_setup`. The guard lives in a
    // thread-local for the rest of the test thread's life.
    static SLOT86_TEST_SERIAL: Mutex<()> = Mutex::new(());
    thread_local! {
        static SLOT86_TEST_GUARD: std::cell::RefCell<
            Option<std::sync::MutexGuard<'static, ()>>,
        > = const { std::cell::RefCell::new(None) };
    }

    fn slot86_tests_reset_globals() {
        SLOT86_TEST_GUARD.with(|g| {
            let mut slot = g.borrow_mut();
            if slot.is_none() {
                *slot = Some(SLOT86_TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner()));
            }
        });
        let mut retries = SLOT86_DEFERRED_RETRIES
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        retries.clear();
        drop(retries);
        let mut sharing = SLOT86_RETRY_SNAPSHOT_SHARING
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        sharing.clear();
        drop(sharing);
        let mut memo = SLOT86_LASTING_MEMO
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        memo.clear();
        drop(memo);
        let mut terminal_memo = SLOT86_TERMINAL_MEMO
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        terminal_memo.clear();
        drop(terminal_memo);
        let mut graphics = SLOT86_GRAPHICS_BY_OBJECTS
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        graphics.clear();
        drop(graphics);
        // Loaded-empty: never let a developer-machine
        // pso-used-pipelines.txt classify test streams as priority.
        let mut used = SLOT86_USED_PIPELINES
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        used.order.clear();
        used.set.clear();
        used.loaded = true;
        used.unsaved = 0;
        used.last_save = None;
        used.first_unsaved_at = None;
        drop(used);
        // Present counts do not advance in a test process, so a spent shared
        // bind-wait window would otherwise leak into the next test at the
        // same present count.
        dxil_bind_wait_allowance_reset();
    }

    fn device_setup() -> (
        Arc<ServicesState>,
        ImportRegistry,
        Arc<Mutex<Objects>>,
        GuestMemory,
        u64,
    ) {
        slot86_tests_reset_globals();
        let state = Arc::new(ServicesState::new(Arc::new(super::super::MockClock::new(
            0,
        ))));
        let mut registry = ImportRegistry::new();
        let objects = register_objects(&mut registry, &state);
        let mut m = GuestMemory::new();
        for base in [0x8000u64, 0x10000, 0x20000] {
            m.map_region(base, 0x2000, MemoryPermissions::READ_WRITE)
                .unwrap();
        }
        m.write_bytes(0x10000, &DEVICE).unwrap();
        assert_eq!(
            call(
                &registry,
                DLL,
                "D3D12CreateDevice",
                &mut m,
                [0, 0xb000, 0x10000, 0x10100]
            ),
            0
        );
        let device = m.read_u64(0x10100).unwrap();
        (state, registry, objects, m, device)
    }

    fn object_count(objects: &Arc<Mutex<Objects>>) -> usize {
        objects.lock().unwrap().0.len()
    }

    fn deferred_kind(objects: &Arc<Mutex<Objects>>, ptr: u64) -> Kind {
        let objects = objects.lock().unwrap();
        let object = objects.0.get(&ptr).expect("a pipeline object");
        assert_eq!(object.handle, GraphicsHandle::NULL, "deferred = uncompiled");
        object.kind
    }

    /// Poll until the background prewarm for `ptr` has run to an
    /// outcome (parked handle, recorded failure, or terminal
    /// refusal) or fail the test. Creation claims the entry
    /// synchronously when it enqueues, so a settled entry is the
    /// first state with neither claim nor pending outcome cleared.
    /// Used-only prewarm (the default) queues no creation compile
    /// for ordinary snapshots: `attempts == 0` with no claim is
    /// equally settled (nothing was ever queued), and creation
    /// registration completed synchronously before the caller sees
    /// the handle, so no enqueue can still be in flight.
    fn wait_prewarm_settled(objects: &Arc<Mutex<Objects>>, ptr: u64) {
        let key = slot86_deferred_retry_key(objects, ptr);
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let settled = {
                let retries = SLOT86_DEFERRED_RETRIES.lock().unwrap();
                let entry = retries.get(&key).expect("retry entry recorded");
                !entry.in_flight
                    && (entry.prewarmed.is_some()
                        || entry.last_failure.is_some()
                        || entry.terminal_refusal.is_some()
                        || entry.attempts == 0)
            };
            if settled {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "prewarm for {ptr:#x} did not settle"
            );
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    #[test]
    fn pipeline_iids_match_the_larp_guids_and_answer_qi() {
        // Independently derived from the GUID text in larp
        // `pipeline.rs`/`resource.rs` (little-endian memory order).
        let expected = [
            guid_text(
                0x765a30f3,
                0xf624,
                0x4c6f,
                [0xa8, 0x28, 0xac, 0xe9, 0x48, 0x62, 0x24, 0x45],
            ),
            guid_text(
                0x63ee58fb,
                0x1268,
                0x4835,
                [0x86, 0xda, 0xf0, 0x08, 0xce, 0x62, 0xf0, 0xd6],
            ),
            guid_text(
                0x905db94b,
                0xa00c,
                0x4140,
                [0x9d, 0xf5, 0x2b, 0x64, 0xca, 0x9e, 0xa3, 0x57],
            ),
            guid_text(
                0xc4fec28f,
                0x7966,
                0x4e95,
                [0x9f, 0x94, 0xf4, 0x31, 0xcb, 0x56, 0xc3, 0xb8],
            ),
        ];
        assert_eq!(PIPELINE_IIDS, expected);
        for iid in &expected {
            assert!(is_pipeline_iid(iid));
            assert!(
                Kind::DxilPipeline.supports_iid(iid),
                "QI answers {iid:02x?}"
            );
            assert!(Kind::Rdna2Pipeline.supports_iid(iid));
        }
        assert!(!is_pipeline_iid(&[0xee; 16]));
        assert!(!Kind::DxilPipeline.supports_iid(&[0xee; 16]));
    }

    #[test]
    fn compute_probe_precedence_and_deferred_recording() {
        let (_state, registry, objects, mut m, dev) = device_setup();
        let cs = crate::cci::ContainerBuilder::new()
            .part(*b"TEST", vec![1, 2, 3, 4])
            .build();
        m.write_bytes(0x20800, &cs).unwrap();
        m.write_u64(0x20700, 0xdead).unwrap(); // bogus root: liveness is not validated
        m.write_u64(0x20708, 0x20800).unwrap();
        m.write_u64(0x20710, cs.len() as u64).unwrap();
        m.write_bytes(0x20900, &DXIL_PIPELINE).unwrap();
        let before = object_count(&objects);

        // Probe with a known IID and a valid descriptor: S_FALSE, no object.
        assert_eq!(
            call(
                &registry,
                PRIVATE,
                "CreateComputePipelineState",
                &mut m,
                [dev, 0x20700, 0x20900, 0]
            ),
            1
        );
        assert_eq!(object_count(&objects), before);

        // Probe with an unknown IID: E_POINTER (larp `answer`).
        m.write_bytes(0x20a00, &[0xee; 16]).unwrap();
        assert_eq!(
            call(
                &registry,
                PRIVATE,
                "CreateComputePipelineState",
                &mut m,
                [dev, 0x20700, 0x20a00, 0]
            ),
            PIPELINE_E_POINTER
        );
        assert_eq!(object_count(&objects), before);

        // Null descriptor: E_INVALIDARG with the output untouched.
        m.write_u64(0x20920, 0xdead_beef).unwrap();
        assert_eq!(
            call(
                &registry,
                PRIVATE,
                "CreateComputePipelineState",
                &mut m,
                [dev, 0, 0x20900, 0x20920]
            ),
            INVALID
        );
        assert_eq!(m.read_u64(0x20920).unwrap(), 0xdead_beef);
        assert_eq!(object_count(&objects), before);

        // A pageable IID creates a deferred handle.
        m.write_bytes(0x20a00, &PIPELINE_IIDS[1]).unwrap();
        m.write_u64(0x20920, 0xdead_beef).unwrap();
        assert_eq!(
            call(
                &registry,
                PRIVATE,
                "CreateComputePipelineState",
                &mut m,
                [dev, 0x20700, 0x20a00, 0x20920]
            ),
            0
        );
        let ptr = m.read_u64(0x20920).unwrap();
        assert_ne!(ptr, 0);
        assert_eq!(deferred_kind(&objects, ptr), Kind::DxilPipeline);

        // The extended creator ignores its extension count (larp): a huge
        // count with a null extensions pointer still records deferred.
        m.write_bytes(0x20a00, &PIPELINE_IIDS[2]).unwrap();
        m.write_u64(0x8028, 0x20a00).unwrap();
        m.write_u64(0x8030, 0x20920).unwrap();
        m.write_u64(0x20920, 0xdead_beef).unwrap();
        assert_eq!(
            call(
                &registry,
                PRIVATE,
                "CreateComputePipelineStateX",
                &mut m,
                [dev, 0x20700, 999, 0]
            ),
            0
        );
        let ptr = m.read_u64(0x20920).unwrap();
        assert_ne!(ptr, 0);
        assert_eq!(deferred_kind(&objects, ptr), Kind::DxilPipeline);
        assert_eq!(object_count(&objects), before + 2);
    }

    fn write_stream(m: &mut GuestMemory, stream: &[u8]) {
        m.write_bytes(0x21000, stream).unwrap();
        m.write_u64(0x20800, stream.len() as u64).unwrap();
        m.write_u64(0x20808, 0x21000).unwrap();
    }

    fn slot86(
        registry: &ImportRegistry,
        m: &mut GuestMemory,
        device: u64,
        iid_at: u64,
        out_at: u64,
    ) -> u64 {
        call(
            registry,
            PRIVATE,
            "CreatePipelineStateX",
            m,
            [device, 0x20800, iid_at, out_at],
        )
    }

    #[test]
    fn slot86_probe_precedence_iids_and_container_only_shapes() {
        let (_state, registry, objects, mut m, device) = device_setup();
        m.write_bytes(0x20400, &input_elements()).unwrap();
        let vs =
            crate::cci::build_console_shader(crate::cci::ShaderStage::Vertex, 6, VERTEX_CODE, 0, 0);
        let ps =
            crate::cci::build_console_shader(crate::cci::ShaderStage::Pixel, 6, PIXEL_CODE, 0, 0);
        let ps_at = (0x20000 + vs.len() as u64 + 3) & !3;
        m.write_bytes(0x20000, &vs).unwrap();
        m.write_bytes(ps_at, &ps).unwrap();
        // No native backend is installed in this setup: the VS+PS stream
        // below exercises the native-failure deferral, not compilation.
        write_stream(
            &mut m,
            &pipeline_stream(
                (0x20000, vs.len() as u64),
                (ps_at, ps.len() as u64),
                0x20400,
                2,
            ),
        );
        let before = object_count(&objects);

        // Every pipeline IID answers with a deferred handle. The
        // stream is bit-identical across the four calls and no
        // backend is installed here, so each attempt reaches the
        // native-failure deferral. Identical repeats may share one
        // deferred object through the early memo (AddRef instead of
        // a fresh object; bind promotion still compiles it once a
        // backend exists), so the object count is not pinned to
        // four -- settle any background prewarm bookkeeping first,
        // then require only that deferred objects were recorded.
        let mut iid_ptrs = Vec::new();
        for iid in PIPELINE_IIDS {
            m.write_bytes(0x20900, &iid).unwrap();
            m.write_u64(0x20920, 0xdead_beef).unwrap();
            assert_eq!(slot86(&registry, &mut m, device, 0x20900, 0x20920), 0);
            let ptr = m.read_u64(0x20920).unwrap();
            assert_ne!(ptr, 0);
            assert_eq!(deferred_kind(&objects, ptr), Kind::DxilPipeline);
            iid_ptrs.push(ptr);
        }
        iid_ptrs.sort_unstable();
        iid_ptrs.dedup();
        for ptr in &iid_ptrs {
            wait_prewarm_settled(&objects, *ptr);
        }
        let after_iids = object_count(&objects);
        assert!(after_iids > before, "deferred objects recorded");

        // Probe with a known IID: S_FALSE, nothing allocated.
        assert_eq!(slot86(&registry, &mut m, device, 0x20900, 0), 1);
        assert_eq!(object_count(&objects), after_iids);

        // Probe with an unknown IID: E_POINTER.
        m.write_bytes(0x20900, &[0xee; 16]).unwrap();
        assert_eq!(
            slot86(&registry, &mut m, device, 0x20900, 0),
            PIPELINE_E_POINTER
        );

        // Null descriptor: E_INVALIDARG, output untouched.
        m.write_bytes(0x20900, &DXIL_PIPELINE).unwrap();
        m.write_u64(0x20920, 0xdead_beef).unwrap();
        assert_eq!(
            call(
                &registry,
                PRIVATE,
                "CreatePipelineStateX",
                &mut m,
                [device, 0, 0x20900, 0x20920]
            ),
            INVALID
        );
        assert_eq!(m.read_u64(0x20920).unwrap(), 0xdead_beef);
        assert_eq!(object_count(&objects), after_iids);

        // Mesh-only and amplification-only streams record deferred handles.
        let mut extra_ptrs = Vec::new();
        for kind in [
            crate::pipeline_stream::SubobjectKind::MeshShader,
            crate::pipeline_stream::SubobjectKind::AmplificationShader,
        ] {
            write_stream(
                &mut m,
                &crate::pipeline_stream::PipelineStreamBuilder::new()
                    .subobject(
                        crate::pipeline_stream::SubobjectKind::RootSignature,
                        &crate::pipeline_stream::root_signature_payload(0),
                    )
                    .subobject(kind, &crate::pipeline_stream::shader_payload(0x20000, 16))
                    .build(),
            );
            m.write_u64(0x20920, 0xdead_beef).unwrap();
            assert_eq!(slot86(&registry, &mut m, device, 0x20900, 0x20920), 0);
            let ptr = m.read_u64(0x20920).unwrap();
            assert_ne!(ptr, 0, "{kind:?}-only stream must record a handle");
            assert_eq!(deferred_kind(&objects, ptr), Kind::DxilPipeline);
            extra_ptrs.push(ptr);
        }

        // Single-stage streams (vertex-only, pixel-only) record deferred.
        for (kind, at, len) in [
            (
                crate::pipeline_stream::SubobjectKind::VertexShader,
                0x20000u64,
                vs.len() as u64,
            ),
            (
                crate::pipeline_stream::SubobjectKind::PixelShader,
                ps_at,
                ps.len() as u64,
            ),
        ] {
            write_stream(
                &mut m,
                &crate::pipeline_stream::PipelineStreamBuilder::new()
                    .subobject(
                        crate::pipeline_stream::SubobjectKind::RootSignature,
                        &crate::pipeline_stream::root_signature_payload(0),
                    )
                    .subobject(kind, &crate::pipeline_stream::shader_payload(at, len))
                    .build(),
            );
            m.write_u64(0x20920, 0xdead_beef).unwrap();
            assert_eq!(slot86(&registry, &mut m, device, 0x20900, 0x20920), 0);
            let ptr = m.read_u64(0x20920).unwrap();
            assert_ne!(ptr, 0, "{kind:?}-only stream must record a handle");
            assert_eq!(deferred_kind(&objects, ptr), Kind::DxilPipeline);
            extra_ptrs.push(ptr);
        }
        extra_ptrs.sort_unstable();
        extra_ptrs.dedup();
        for ptr in &extra_ptrs {
            wait_prewarm_settled(&objects, *ptr);
        }
        // Container-only shapes may also dedup through the early
        // memo, including against the IID-group objects above;
        // exactly one new object per distinct new handle returned.
        let new_extra = extra_ptrs.iter().filter(|p| !iid_ptrs.contains(p)).count();
        assert_eq!(object_count(&objects), after_iids + new_extra);
    }

    fn create_list_for_bind(registry: &ImportRegistry, m: &mut GuestMemory, device: u64) -> u64 {
        m.write_bytes(0x100a0, &LIST).unwrap();
        m.write_bytes(0x10040, &ALLOCATOR).unwrap();
        assert_eq!(
            call(
                registry,
                PRIVATE,
                "CreateCommandAllocator",
                m,
                [device, 0, 0x10040, 0x10110]
            ),
            0
        );
        let alloc = m.read_u64(0x10110).unwrap();
        m.write_u64(0x8028, 0).unwrap();
        m.write_u64(0x8030, 0x100a0).unwrap();
        m.write_u64(0x8038, 0x10118).unwrap();
        assert_eq!(
            call(
                registry,
                PRIVATE,
                "CreateCommandList",
                m,
                [device, 0, 0, alloc]
            ),
            0
        );
        let list = m.read_u64(0x10118).unwrap();
        assert_ne!(list, 0);
        list
    }

    fn write_vs_ps_stream(m: &mut GuestMemory) -> (Vec<u8>, Vec<u8>) {
        m.write_bytes(0x20900, &DXIL_PIPELINE).unwrap();
        m.write_bytes(0x20400, &input_elements()).unwrap();
        let vs =
            crate::cci::build_console_shader(crate::cci::ShaderStage::Vertex, 6, VERTEX_CODE, 0, 0);
        let ps =
            crate::cci::build_console_shader(crate::cci::ShaderStage::Pixel, 6, PIXEL_CODE, 0, 0);
        let ps_at = (0x20000 + vs.len() as u64 + 3) & !3;
        m.write_bytes(0x20000, &vs).unwrap();
        m.write_bytes(ps_at, &ps).unwrap();
        let stream = pipeline_stream(
            (0x20000, vs.len() as u64),
            (ps_at, ps.len() as u64),
            0x20400,
            2,
        );
        write_stream(m, &stream);
        (vs, ps)
    }

    #[test]
    fn pso_retry_on_bind_promotes_after_backend_installed() {
        let (state, registry, objects, mut m, device) = device_setup();
        write_vs_ps_stream(&mut m);
        // No backend is installed: creation records a deferred handle.
        m.write_u64(0x20920, 0xdead_beef).unwrap();
        assert_eq!(slot86(&registry, &mut m, device, 0x20900, 0x20920), 0);
        let deferred = m.read_u64(0x20920).unwrap();
        assert_ne!(deferred, 0);
        assert_eq!(deferred_kind(&objects, deferred), Kind::DxilPipeline);
        // Used-only prewarm is the default (wave two): this ordinary
        // creation queued no background compile at all, and the
        // creation-time "no compiler configured" refusal is
        // transient-class, so nothing is terminally refused either.
        // The first bind is the first admitted compile.
        wait_prewarm_settled(&objects, deferred);
        {
            let key = slot86_deferred_retry_key(&objects, deferred);
            let retries = SLOT86_DEFERRED_RETRIES.lock().unwrap();
            let entry = retries.get(&key).expect("retry entry recorded");
            assert!(entry.prewarmed.is_none());
            assert_eq!(entry.attempts, 0, "no creation-time prewarm compile");
            assert!(entry.last_failure.is_none());
            assert!(
                entry.terminal_refusal.is_none(),
                "no-backend refusal must stay retryable: {:?}",
                entry.terminal_refusal
            );
        }

        let list = create_list_for_bind(&registry, &mut m, device);
        let compiles = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let compiles_probe = Arc::clone(&compiles);
        state
            .graphics
            .lock()
            .unwrap()
            .set_rdna2_abi_pipeline_backend(
                move |vs, ps, abi: &GraphicsAbi| {
                    compiles_probe.fetch_add(1, Ordering::SeqCst);
                    let compiled = xenora_shader::compile_graphics_with_abi(
                        Architecture::Gfx1030,
                        vs,
                        ps,
                        abi,
                    )
                    .map_err(|error: CompileError| {
                        GraphicsError::BackendError(error.to_string())
                    })?;
                    Ok(CompiledRdna2Pipeline {
                        uses_textures: false,
                        msl: compiled.msl.into(),
                        prepared: None,
                        prepared_desc: None,
                    })
                },
                |_| Err(GraphicsError::Unsupported("test renderer")),
            );

        // No guard was started (no compile ran yet); expire one
        // anyway (the guard test's technique) so this first bind is
        // unambiguously the retry that the now-installed backend
        // satisfies -- a backend installed after creation still
        // turns the deferred handle into a success.
        // First bind queues the retry compile on a host worker (the
        // `dxil.rs` waiting loop polls within its budget for the
        // parked result), promotes the same COM object in place, and
        // binds normally -- exactly one compile, none on this thread.
        assert_eq!(
            call(
                &registry,
                PRIVATE,
                "ListDxilPipeline",
                &mut m,
                [list, deferred, 0, 0]
            ),
            0
        );
        assert_eq!(compiles.load(Ordering::SeqCst), 1);
        {
            let objects = objects.lock().unwrap();
            let object = objects.0.get(&deferred).expect("the pipeline object");
            assert_eq!(object.kind, Kind::Rdna2Pipeline);
            assert_ne!(object.handle, GraphicsHandle::NULL);
            assert!(!objects.0.get(&list).unwrap().dxil_suppressed);
        }
        // A second bind takes the compiled path and does not recompile.
        assert_eq!(
            call(
                &registry,
                PRIVATE,
                "ListDxilPipeline",
                &mut m,
                [list, deferred, 0, 0]
            ),
            0
        );
        assert_eq!(compiles.load(Ordering::SeqCst), 1);

        // The promoted pipeline is in the dedup cache: an identical
        // creation reuses the same COM object without recompiling.
        m.write_u64(0x20928, 0xdead_beef).unwrap();
        assert_eq!(slot86(&registry, &mut m, device, 0x20900, 0x20928), 0);
        assert_eq!(m.read_u64(0x20928).unwrap(), deferred);
        assert_eq!(compiles.load(Ordering::SeqCst), 1);
        assert_eq!(
            objects.lock().unwrap().0.get(&deferred).unwrap().references,
            2
        );
    }

    #[test]
    fn pso_retry_on_bind_guard_and_permanent_refusal() {
        let (state, registry, objects, mut m, device) = device_setup();
        write_vs_ps_stream(&mut m);
        let compiles = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let compiles_probe = Arc::clone(&compiles);
        state
            .graphics
            .lock()
            .unwrap()
            .set_rdna2_abi_pipeline_backend(
                move |_vs, _ps, _abi: &GraphicsAbi| {
                    compiles_probe.fetch_add(1, Ordering::SeqCst);
                    Err(GraphicsError::Unsupported("test backend refuses"))
                },
                |_| Err(GraphicsError::Unsupported("test renderer")),
            );
        m.write_u64(0x20920, 0xdead_beef).unwrap();
        assert_eq!(slot86(&registry, &mut m, device, 0x20900, 0x20920), 0);
        let deferred = m.read_u64(0x20920).unwrap();
        assert_eq!(deferred_kind(&objects, deferred), Kind::DxilPipeline);
        // Creation compiled exactly once. The refusal is
        // deterministic (a backend is installed and refuses), so it
        // terminalized at registration (wave two): no creation
        // prewarm queued a second compile, and the recorded reason
        // replays at every bind.
        wait_prewarm_settled(&objects, deferred);
        assert_eq!(
            compiles.load(Ordering::SeqCst),
            1,
            "one creation compile, terminally refused"
        );
        {
            let key = slot86_deferred_retry_key(&objects, deferred);
            let retries = SLOT86_DEFERRED_RETRIES.lock().unwrap();
            let entry = retries.get(&key).expect("retry entry recorded");
            assert!(!entry.in_flight);
            assert!(entry.prewarmed.is_none());
            assert_eq!(entry.attempts, 0, "no background compile was queued");
            let reason = entry
                .terminal_refusal
                .as_deref()
                .expect("deterministic refusal recorded terminally");
            assert!(
                reason.contains("test backend refuses"),
                "terminal reason carries the refusal: {reason}"
            );
        }

        let list = create_list_for_bind(&registry, &mut m, device);
        let bind = |registry: &ImportRegistry, m: &mut GuestMemory, pipeline: u64| {
            call(
                registry,
                PRIVATE,
                "ListDxilPipeline",
                m,
                [list, pipeline, 0, 0],
            )
        };
        // First bind replays the terminal refusal: it drops without
        // queueing or running any compile.
        assert_eq!(bind(&registry, &mut m, deferred), 0);
        assert_eq!(compiles.load(Ordering::SeqCst), 1);
        assert_eq!(deferred_kind(&objects, deferred), Kind::DxilPipeline);
        assert!(
            objects
                .lock()
                .unwrap()
                .0
                .get(&list)
                .unwrap()
                .dxil_suppressed
        );
        // An immediate re-bind replays it again.
        assert_eq!(bind(&registry, &mut m, deferred), 0);
        assert_eq!(compiles.load(Ordering::SeqCst), 1);
        // Even with the guard long expired, terminal beats retry:
        // the former guard-only loop recompiled here on every bind.
        {
            let key = slot86_deferred_retry_key(&objects, deferred);
            let mut retries = SLOT86_DEFERRED_RETRIES.lock().unwrap();
            retries.get_mut(&key).unwrap().last_failure =
                Some(Instant::now() - (SLOT86_RETRY_GUARD + Duration::from_secs(1)));
        }
        assert_eq!(bind(&registry, &mut m, deferred), 0);
        assert_eq!(
            compiles.load(Ordering::SeqCst),
            1,
            "terminal refusal never recompiles in-run"
        );

        // A permanently refused pipeline (mesh-only stream: it never
        // reached a compilable pair) never retries, even with a working
        // backend installed.
        let compiles_probe = Arc::clone(&compiles);
        state
            .graphics
            .lock()
            .unwrap()
            .set_rdna2_abi_pipeline_backend(
                move |vs, ps, abi: &GraphicsAbi| {
                    compiles_probe.fetch_add(1, Ordering::SeqCst);
                    let compiled = xenora_shader::compile_graphics_with_abi(
                        Architecture::Gfx1030,
                        vs,
                        ps,
                        abi,
                    )
                    .map_err(|error: CompileError| {
                        GraphicsError::BackendError(error.to_string())
                    })?;
                    Ok(CompiledRdna2Pipeline {
                        uses_textures: false,
                        msl: compiled.msl.into(),
                        prepared: None,
                        prepared_desc: None,
                    })
                },
                |_| Err(GraphicsError::Unsupported("test renderer")),
            );
        write_stream(
            &mut m,
            &crate::pipeline_stream::PipelineStreamBuilder::new()
                .subobject(
                    crate::pipeline_stream::SubobjectKind::RootSignature,
                    &crate::pipeline_stream::root_signature_payload(0),
                )
                .subobject(
                    crate::pipeline_stream::SubobjectKind::MeshShader,
                    &crate::pipeline_stream::shader_payload(0x20000, 16),
                )
                .build(),
        );
        m.write_u64(0x20920, 0xdead_beef).unwrap();
        assert_eq!(slot86(&registry, &mut m, device, 0x20900, 0x20920), 0);
        let permanent = m.read_u64(0x20920).unwrap();
        assert_eq!(deferred_kind(&objects, permanent), Kind::DxilPipeline);
        assert_eq!(bind(&registry, &mut m, permanent), 0);
        assert_eq!(compiles.load(Ordering::SeqCst), 1, "no retry compilation");
        assert_eq!(deferred_kind(&objects, permanent), Kind::DxilPipeline);
    }

    #[test]
    fn pso_prewarm_compiles_in_background_and_bind_promotes_without_recompile() {
        let (state, registry, objects, mut m, device) = device_setup();
        write_vs_ps_stream(&mut m);
        // No backend at creation: a deferred handle with a retryable
        // snapshot is recorded. Used-only prewarm (default) queues
        // no creation compile for this ordinary snapshot.
        m.write_u64(0x20920, 0xdead_beef).unwrap();
        assert_eq!(slot86(&registry, &mut m, device, 0x20900, 0x20920), 0);
        let deferred = m.read_u64(0x20920).unwrap();
        assert_eq!(deferred_kind(&objects, deferred), Kind::DxilPipeline);
        wait_prewarm_settled(&objects, deferred);
        let snapshot = {
            let key = slot86_deferred_retry_key(&objects, deferred);
            let retries = SLOT86_DEFERRED_RETRIES.lock().unwrap();
            retries
                .get(&key)
                .expect("retry entry recorded")
                .snapshot
                .as_ref()
                .expect("retryable snapshot")
                .as_ref()
                .clone()
        };

        // Install a succeeding backend and re-register the same
        // snapshot, then enqueue it on the priority lane (below):
        // the worker now compiles in the background and parks its
        // handle.
        let compiles = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let compiles_probe = Arc::clone(&compiles);
        // The prepare backend stands in for the runner's Metal prepare: it
        // must run on the prewarm worker (once) and its result must be parked
        // with the handle so the first draw consumes it.
        let prepares = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let prepares_probe = Arc::clone(&prepares);
        state
            .graphics
            .lock()
            .unwrap()
            .set_pipeline_prepare_backend(move |_descriptor| {
                prepares_probe.fetch_add(1, Ordering::SeqCst);
                Ok(Arc::new(7u32) as Arc<dyn std::any::Any + Send + Sync>)
            });
        state
            .graphics
            .lock()
            .unwrap()
            .set_rdna2_abi_pipeline_backend(
                move |vs, ps, abi: &GraphicsAbi| {
                    compiles_probe.fetch_add(1, Ordering::SeqCst);
                    let compiled = xenora_shader::compile_graphics_with_abi(
                        Architecture::Gfx1030,
                        vs,
                        ps,
                        abi,
                    )
                    .map_err(|error: CompileError| {
                        GraphicsError::BackendError(error.to_string())
                    })?;
                    let descriptor = xenora_metal::PreparedPipelineDesc::single_rgba8(
                        Arc::clone(&compiled.msl),
                        "vs_main",
                        "ps_main",
                    );
                    Ok(CompiledRdna2Pipeline {
                        uses_textures: false,
                        msl: compiled.msl,
                        prepared: None,
                        prepared_desc: Some(descriptor),
                    })
                },
                |_| Err(GraphicsError::Unsupported("test renderer")),
            );
        let vertex_digest = slot86_code_digest(&snapshot.vertex_code);
        let pixel_digest = slot86_code_digest(&snapshot.pixel_code);
        let spec_bytes = slot86_pso_cache_spec_bytes(&snapshot.spec);
        let records_bytes = slot86_pso_cache_records_bytes(&snapshot.numeric);
        let parts = Slot86SnapshotParts {
            device_ptr: snapshot.device_ptr,
            dev_handle: snapshot.dev_handle,
            vertex_code: &snapshot.vertex_code,
            pixel_code: &snapshot.pixel_code,
            spec: &snapshot.spec,
            numeric: &snapshot.numeric,
            v36_root: snapshot.v36_root,
            depth_stencil: snapshot.depth_stencil,
            spec_bytes: &spec_bytes,
            records_bytes: &records_bytes,
            cache_key: snapshot.cache_key.as_ref(),
            state_token: snapshot.state_token,
            screen: snapshot.screen,
            is_compute_descriptor: false,
            // The snapshot's cache key is already in the sharing map,
            // so registration takes the peek-hit path and never reads
            // the container; on a miss this derived code would be the
            // wrong domain, which is exactly why production sites
            // pass the raw guest container.
            pixel_container: &snapshot.pixel_code,
            pixel_digest: snapshot.lasting_key.as_deref(),
            vertex_code_digest: &vertex_digest,
            pixel_code_digest: &pixel_digest,
        };
        slot86_register_deferred_retry(
            &objects,
            deferred,
            &parts,
            "test prewarm",
            &state.graphics,
            None,
        );
        // Used-only prewarm is the default (wave two): this ordinary
        // re-registration queues nothing at creation. Enqueue on the
        // priority lane explicitly -- the bind-requested lane whose
        // background compile this test exercises.
        let entry_snapshot = {
            let key = slot86_deferred_retry_key(&objects, deferred);
            let retries = SLOT86_DEFERRED_RETRIES.lock().unwrap();
            Arc::clone(
                retries
                    .get(&key)
                    .expect("retry entry recorded")
                    .snapshot
                    .as_ref()
                    .expect("retryable snapshot"),
            )
        };
        assert!(slot86_prewarm_try_enqueue(
            &objects,
            deferred,
            entry_snapshot,
            &state.graphics,
            true,
            true
        ));
        wait_prewarm_settled(&objects, deferred);
        assert_eq!(compiles.load(Ordering::SeqCst), 1, "one background compile");
        {
            let key = slot86_deferred_retry_key(&objects, deferred);
            let retries = SLOT86_DEFERRED_RETRIES.lock().unwrap();
            let entry = retries.get(&key).expect("retry entry recorded");
            assert!(!entry.in_flight);
            assert!(entry.prewarmed.is_some(), "worker parked its handle");
            assert!(entry.last_failure.is_none());
        }
        assert_eq!(
            prepares.load(Ordering::SeqCst),
            1,
            "the worker prepared the pipeline once"
        );
        let parked = {
            let key = slot86_deferred_retry_key(&objects, deferred);
            let retries = SLOT86_DEFERRED_RETRIES.lock().unwrap();
            retries
                .get(&key)
                .expect("retry entry recorded")
                .prewarmed
                .expect("worker parked its handle")
        };
        assert!(
            state
                .graphics
                .lock()
                .unwrap()
                .rdna2_pipeline_prepared_is_some(parked),
            "the prepared state is parked beside the handle for the first draw"
        );

        // The first bind promotes the parked handle in place and does
        // not compile again on the guest thread.
        let list = create_list_for_bind(&registry, &mut m, device);
        assert_eq!(
            call(
                &registry,
                PRIVATE,
                "ListDxilPipeline",
                &mut m,
                [list, deferred, 0, 0]
            ),
            0
        );
        assert_eq!(compiles.load(Ordering::SeqCst), 1, "no bind-time recompile");
        assert_eq!(
            prepares.load(Ordering::SeqCst),
            1,
            "no bind-time re-prepare after the worker parked one"
        );
        {
            let objects = objects.lock().unwrap();
            let object = objects.0.get(&deferred).expect("the pipeline object");
            assert_eq!(object.kind, Kind::Rdna2Pipeline);
            assert_ne!(object.handle, GraphicsHandle::NULL);
            assert!(!objects.0.get(&list).unwrap().dxil_suppressed);
        }
    }

    #[test]
    fn pso_bind_wait_stops_at_the_shared_allowance_and_retries() {
        let (state, registry, objects, mut m, device) = device_setup();
        write_vs_ps_stream(&mut m);
        m.write_u64(0x20920, 0xdead_beef).unwrap();
        assert_eq!(slot86(&registry, &mut m, device, 0x20900, 0x20920), 0);
        let deferred = m.read_u64(0x20920).unwrap();
        assert_eq!(deferred_kind(&objects, deferred), Kind::DxilPipeline);
        wait_prewarm_settled(&objects, deferred);

        // A deliberately slow stub compiler: the wait below must stop at the
        // shared allowance, not at this compile's completion.
        state
            .graphics
            .lock()
            .unwrap()
            .set_rdna2_abi_pipeline_backend(
                move |vs, ps, abi: &GraphicsAbi| {
                    std::thread::sleep(Duration::from_secs(2));
                    let compiled =
                        xenora_shader::compile_graphics_with_abi(Architecture::Gfx1030, vs, ps, abi)
                            .map_err(|error: CompileError| {
                                GraphicsError::BackendError(error.to_string())
                            })?;
                    Ok(CompiledRdna2Pipeline {
                        uses_textures: false,
                        msl: compiled.msl.into(),
                        prepared: None,
                        prepared_desc: None,
                    })
                },
                |_| Err(GraphicsError::Unsupported("test renderer")),
            );
        // Exhaust this present window's shared allowance. While the stub holds
        // the graphics lock the present count reads as 0, so the window is
        // the one the wait below observes.
        dxil_bind_wait_allowance_spend(0, Duration::from_secs(60));
        let list = create_list_for_bind(&registry, &mut m, device);
        let started = Instant::now();
        let outcome = dxil_retry_deferred_waiting(&state, &objects, list, deferred, device);
        let waited = started.elapsed();
        assert!(
            matches!(
                outcome,
                Slot86RetryOutcome::RefusedRecent | Slot86RetryOutcome::BudgetExhausted
            ),
            "the bind returns a documented pending outcome, never a success: {outcome:?}"
        );
        assert!(
            waited < Duration::from_secs(1),
            "the bind must not block on the slow compile: waited {waited:?}"
        );
        // The compile stayed queued and settles; the retry promotes it.
        wait_prewarm_settled(&objects, deferred);
        match dxil_retry_deferred_waiting(&state, &objects, list, deferred, device) {
            Slot86RetryOutcome::Promoted(handle) => assert_ne!(handle, GraphicsHandle::NULL),
            other => panic!("retry promotes the parked pipeline: {other:?}"),
        }
    }

    /// Measurement guard for the prewarm compile path: the context lock is
    /// released around the compiler callback (see
    /// `create_rdna2_pipeline_off_lock`), so compiles overlap up to the
    /// bounded PSO compile semaphore instead of serializing on the lock.
    /// Eight simultaneous compile calls are counted through the backend
    /// callback to pin the peak.
    #[test]
    fn pso_prewarm_compiles_overlap_bounded_by_the_compile_semaphore() {
        let (state, registry, objects, mut m, device) = device_setup();
        write_vs_ps_stream(&mut m);
        m.write_u64(0x20920, 0xdead_beef).unwrap();
        assert_eq!(slot86(&registry, &mut m, device, 0x20900, 0x20920), 0);
        let deferred = m.read_u64(0x20920).unwrap();
        wait_prewarm_settled(&objects, deferred);
        let snapshot = {
            let key = slot86_deferred_retry_key(&objects, deferred);
            let retries = SLOT86_DEFERRED_RETRIES.lock().unwrap();
            Arc::clone(
                retries
                    .get(&key)
                    .expect("retry entry recorded")
                    .snapshot
                    .as_ref()
                    .expect("retryable snapshot"),
            )
        };
        let active = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let peak = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (active_probe, peak_probe, calls_probe) =
            (Arc::clone(&active), Arc::clone(&peak), Arc::clone(&calls));
        state
            .graphics
            .lock()
            .unwrap()
            .set_rdna2_abi_pipeline_backend(
                move |vs, ps, abi: &GraphicsAbi| {
                    calls_probe.fetch_add(1, Ordering::SeqCst);
                    let now = active_probe.fetch_add(1, Ordering::SeqCst) + 1;
                    peak_probe.fetch_max(now, Ordering::SeqCst);
                    std::thread::sleep(Duration::from_millis(20));
                    // Count the whole backend invocation: the former code
                    // decremented before the compile below, so the measured
                    // peak covered only the sleep, not the work it stands in
                    // for.
                    let compiled = xenora_shader::compile_graphics_with_abi(
                        Architecture::Gfx1030,
                        vs,
                        ps,
                        abi,
                    );
                    active_probe.fetch_sub(1, Ordering::SeqCst);
                    let compiled =
                        compiled.map_err(|error| GraphicsError::BackendError(error.to_string()))?;
                    Ok(CompiledRdna2Pipeline {
                        uses_textures: false,
                        msl: compiled.msl.into(),
                        prepared: None,
                        prepared_desc: None,
                    })
                },
                |_| Err(GraphicsError::Unsupported("test renderer")),
            );
        let start = Arc::new(std::sync::Barrier::new(8));
        // Per-worker state: one slot per OS thread, so a worker that lost its
        // own counter (or ran twice in another's slot) is visible, and each
        // thread's id proves the workers are real OS threads, not turns.
        let worker_calls: Arc<Vec<std::sync::atomic::AtomicUsize>> = Arc::new(
            (0..8)
                .map(|_| std::sync::atomic::AtomicUsize::new(0))
                .collect(),
        );
        let thread_ids = Arc::new(Mutex::new(Vec::new()));
        let threads: Vec<_> = (0..8)
            .map(|index| {
                let graphics = Arc::clone(&state.graphics);
                let snapshot = Arc::clone(&snapshot);
                let start = Arc::clone(&start);
                let worker_calls = Arc::clone(&worker_calls);
                let thread_ids = Arc::clone(&thread_ids);
                std::thread::spawn(move || {
                    thread_ids.lock().unwrap().push(std::thread::current().id());
                    start.wait();
                    worker_calls[index].fetch_add(1, Ordering::SeqCst);
                    let _ = slot86_compile_with_graphics(&graphics, &snapshot);
                })
            })
            .collect();
        for thread in threads {
            thread.join().unwrap();
        }
        let peak = peak.load(Ordering::SeqCst);
        let calls = calls.load(Ordering::SeqCst);
        println!("prewarm-compile-concurrency: threads=8 calls={calls} peak={peak}");
        assert_eq!(calls, 8, "every spawned compile reached the backend");
        assert!(
            worker_calls
                .iter()
                .all(|slot| slot.load(Ordering::SeqCst) == 1),
            "each OS worker owns its own compile slot"
        );
        let ids = thread_ids.lock().unwrap();
        let distinct: std::collections::HashSet<_> = ids.iter().collect();
        assert_eq!(distinct.len(), 8, "eight distinct OS threads compiled");
        assert!(
            peak > 1,
            "compiles must overlap once the context lock is released: peak={peak}"
        );
        assert!(
            peak <= 6,
            "the bounded PSO compile semaphore caps overlap: peak={peak}"
        );
    }

    #[test]
    fn pso_prewarm_scratch_reuses_one_dedup_key_buffer() {
        let mut scratch = Slot86PrewarmScratch::default();
        assert_eq!(scratch.dedup_key(), None);
        let key = vec![0x5a; 32];
        scratch.set_dedup_key(Some(&key));
        assert_eq!(scratch.dedup_key(), Some(key.as_slice()));
        let pointer = scratch.dedup_key_buffer.as_ptr();
        let capacity = scratch.dedup_key_buffer.capacity();
        for _ in 0..64 {
            scratch.set_dedup_key(Some(&key));
            assert_eq!(
                scratch.dedup_key_buffer.as_ptr(),
                pointer,
                "the worker's buffer is reused, not reallocated per job"
            );
        }
        assert_eq!(scratch.dedup_key_buffer.capacity(), capacity);
        scratch.set_dedup_key(None);
        assert_eq!(scratch.dedup_key(), None);
        assert!(
            scratch.dedup_key_buffer.is_empty(),
            "cleared for the next job"
        );
        assert_eq!(scratch.dedup_key_buffer.capacity(), capacity);
        // A larger key may grow the buffer once; a later smaller key keeps it.
        let larger = vec![0xa5; capacity * 2 + 1];
        scratch.set_dedup_key(Some(&larger));
        let grown = scratch.dedup_key_buffer.capacity();
        assert!(grown >= larger.len());
        scratch.set_dedup_key(Some(&key));
        assert_eq!(scratch.dedup_key_buffer.capacity(), grown);
    }

    #[test]
    fn pso_prewarm_priority_lane_pops_first_and_promotion_moves_jobs() {
        // Worker count: min(parallelism - 2, 6), floored at 2.
        assert_eq!(slot86_prewarm_worker_count_for(0), 2);
        assert_eq!(slot86_prewarm_worker_count_for(1), 2);
        assert_eq!(slot86_prewarm_worker_count_for(2), 2);
        assert_eq!(slot86_prewarm_worker_count_for(3), 2);
        assert_eq!(slot86_prewarm_worker_count_for(4), 2);
        assert_eq!(slot86_prewarm_worker_count_for(7), 5);
        assert_eq!(slot86_prewarm_worker_count_for(8), 6);
        assert_eq!(slot86_prewarm_worker_count_for(16), 6);

        // A real snapshot to carry in dummy jobs (its contents never
        // compile here; only queue order is exercised).
        let (state, registry, objects, mut m, device) = device_setup();
        write_vs_ps_stream(&mut m);
        m.write_u64(0x20920, 0xdead_beef).unwrap();
        assert_eq!(slot86(&registry, &mut m, device, 0x20900, 0x20920), 0);
        let deferred = m.read_u64(0x20920).unwrap();
        wait_prewarm_settled(&objects, deferred);
        let snapshot = {
            let key = slot86_deferred_retry_key(&objects, deferred);
            let retries = SLOT86_DEFERRED_RETRIES.lock().unwrap();
            retries
                .get(&key)
                .expect("retry entry recorded")
                .snapshot
                .clone()
                .expect("retryable snapshot")
        };
        // SLOT86_USED_PIPELINES stability: per-process fields (device
        // pointer/handle, dedup cache key with its state token) must
        // not change the used-list identity, or persisted digests
        // could never match the next run.
        {
            let mut other = (*snapshot).clone();
            other.device_ptr ^= 0xffff;
            other.dev_handle = GraphicsHandle::NULL;
            other.cache_key = Some(vec![9, 9, 9]);
            other.compile_key = std::sync::OnceLock::from(Some(vec![7, 7, 7]));
            other.state_token ^= 0xffff;
            assert_eq!(
                slot86_used_digest_parts(
                    &slot86_code_digest(&other.vertex_code),
                    &slot86_code_digest(&other.pixel_code),
                    &slot86_pso_cache_spec_bytes(&other.spec),
                    &slot86_pso_cache_records_bytes(&other.numeric),
                    other.depth_stencil,
                ),
                snapshot.used_digest,
                "used identity excludes per-process state"
            );
            slot86_note_used_digest(snapshot.used_digest);
            assert!(slot86_used_pipelines_contains_digest(&other.used_digest));
        }
        let make_job = |ptr: u64| Slot86PrewarmJob {
            key: (0, ptr),
            snapshot: Arc::clone(&snapshot),
            graphics: Arc::clone(&state.graphics),
            used_rank: None,
        };

        // Bind-waited lane pops first, then the used-hint priority lane,
        // then every queued normal-lane job.
        let mut inner = Slot86PrewarmInner {
            queue: VecDeque::from([make_job(101), make_job(102)]),
            bind_queue: VecDeque::from([make_job(105)]),
            priority_queue: VecDeque::from([make_job(103)]),
            screen_requested: 0,
            screen_queue: VecDeque::from([make_job(104)]),
            active_cache_keys: BTreeMap::new(),
            succeeded_cache_keys: BTreeMap::new(),
        };
        // The screen lane is not popped by the UTILITY pop: only the
        // dedicated screen worker takes it (checked below).
        assert_eq!(
            slot86_prewarm_pop_screen(&mut inner).unwrap().key,
            (0, 104),
            "screen job is served by the dedicated screen worker"
        );
        let (job, priority_lane) = slot86_prewarm_pop_front(&mut inner).unwrap();
        assert_eq!(
            job.key,
            (0, 105),
            "bind-waited job runs before the used-hint priority lane"
        );
        assert!(
            priority_lane,
            "bind-lane pop is tagged so its worker promotes to DEFAULT QoS"
        );
        let (job, priority_lane) = slot86_prewarm_pop_front(&mut inner).unwrap();
        assert_eq!(
            job.key,
            (0, 103),
            "priority job runs before queued prewarm jobs"
        );
        assert!(
            priority_lane,
            "priority-lane pop is tagged so its worker promotes to DEFAULT QoS"
        );
        let (job, priority_lane) = slot86_prewarm_pop_front(&mut inner).unwrap();
        assert_eq!(job.key, (0, 101));
        assert!(!priority_lane, "normal-lane pop stays at UTILITY QoS");
        let (job, priority_lane) = slot86_prewarm_pop_front(&mut inner).unwrap();
        assert_eq!(job.key, (0, 102));
        assert!(!priority_lane, "normal-lane pop stays at UTILITY QoS");
        assert!(slot86_prewarm_pop_front(&mut inner).is_none());

        inner
            .screen_queue
            .extend([make_job(105), make_job(106), make_job(107)]);
        assert!(slot86_promote_screen(&mut inner, &(0, 107)));
        assert!(slot86_promote_screen(&mut inner, &(0, 106)));
        assert!(slot86_promote_screen(&mut inner, &(0, 107)));
        assert!(!slot86_promote_screen(&mut inner, &(0, 999)));
        for ptr in [107, 106, 105] {
            assert_eq!(slot86_prewarm_pop_screen(&mut inner).unwrap().key, (0, ptr));
        }
        assert_eq!(inner.screen_requested, 0);

        for (ptr, rank, bind) in [
            (108, None, false),
            (109, Some(3), false),
            (110, None, true),
            (111, Some(0), false),
            (112, Some(0), false),
            (113, None, true),
        ] {
            let mut job = make_job(ptr);
            job.used_rank = rank;
            slot86_push_screen(&mut inner, job, bind);
        }
        assert!(slot86_promote_screen(&mut inner, &(0, 109)));
        for ptr in [110, 113, 109, 111, 112, 108] {
            assert_eq!(slot86_prewarm_pop_screen(&mut inner).unwrap().key, (0, ptr));
        }
        assert_eq!(inner.screen_requested, 0);

        // Bind-time promotion moves a still-queued job onto the
        // bind-waited lane, ahead of jobs queued before it.
        let mut inner = Slot86PrewarmInner {
            queue: VecDeque::from([make_job(201), make_job(202), make_job(203)]),
            bind_queue: VecDeque::new(),
            priority_queue: VecDeque::new(),
            screen_requested: 0,
            screen_queue: VecDeque::new(),
            active_cache_keys: BTreeMap::new(),
            succeeded_cache_keys: BTreeMap::new(),
        };
        assert!(slot86_prewarm_promote_in(&mut inner, &(0, 202)));
        assert!(
            !slot86_prewarm_promote_in(&mut inner, &(0, 202)),
            "already on the bind-waited lane"
        );
        assert!(
            !slot86_prewarm_promote_in(&mut inner, &(0, 999)),
            "unknown key (e.g. already running) is a no-op"
        );
        let (job, priority_lane) = slot86_prewarm_pop_front(&mut inner).unwrap();
        assert_eq!(job.key, (0, 202));
        assert!(priority_lane, "bind-promoted job pops as priority lane");
        let (job, priority_lane) = slot86_prewarm_pop_front(&mut inner).unwrap();
        assert_eq!(job.key, (0, 201));
        assert!(!priority_lane);
        let (job, priority_lane) = slot86_prewarm_pop_front(&mut inner).unwrap();
        assert_eq!(job.key, (0, 203));
        assert!(!priority_lane);
    }

    #[test]
    fn pso_used_pipelines_roundtrip_cap_and_recency() {
        let digest_a = slot86_blake3(b"used-key-a");
        let digest_b = slot86_blake3(b"used-key-b");
        let digest_c = slot86_blake3(b"used-key-c");
        assert_ne!(digest_a, digest_b);

        let mut used = Slot86UsedPipelines::new();
        assert!(used.note(digest_a));
        assert!(used.note(digest_b));
        // Re-noting the front entry changes nothing; re-noting an
        // older entry moves it to most-recent without duplicating.
        assert!(!used.note(digest_b));
        assert!(used.note(digest_a));
        assert!(!used.note(digest_a));
        assert_eq!(used.order.len(), 2);
        assert_eq!(used.order.front(), Some(&digest_a));
        assert_eq!(used.order.back(), Some(&digest_b));
        assert!(used.set.contains(&digest_a) && used.set.contains(&digest_b));
        assert!(!used.set.contains(&digest_c));

        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|elapsed| elapsed.as_nanos())
            .unwrap_or(0);
        let dir =
            std::env::temp_dir().join(format!("xenora-pso-used-{}-{unique}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(SLOT86_USED_PIPELINES_FILE);
        slot86_used_save(&path, &used.order, &used.first).unwrap();
        let mut loaded = Slot86UsedPipelines::new();
        loaded.order = slot86_load_hints(&path, &mut loaded.previous_first);
        assert_eq!(loaded.previous_first, [digest_a, digest_b]);
        assert_eq!(loaded.rank(&digest_a), Some(0));
        assert_eq!(loaded.rank(&digest_b), Some(1));
        assert_eq!(
            slot86_used_load(&path),
            used.order,
            "used-list roundtrip preserves most-recent-first order"
        );

        // Junk lines are skipped, duplicates collapse to their first
        // (most-recent) occurrence, and uppercase hex parses.
        let junk_path = dir.join("junk.txt");
        std::fs::write(
            &junk_path,
            format!(
                "# header\n\n{}\nnot-a-digest\n{}\n{}\nshort\n",
                slot86_used_hex(&digest_a),
                slot86_used_hex(&digest_b).to_uppercase(),
                slot86_used_hex(&digest_a),
            ),
        )
        .unwrap();
        assert_eq!(
            slot86_used_load(&junk_path),
            VecDeque::from([digest_a, digest_b])
        );
        assert!(
            slot86_used_load(&dir.join("absent.txt")).is_empty(),
            "missing file loads as an empty list"
        );
        let _ = std::fs::remove_dir_all(&dir);

        // Cap: the least-recent entry is evicted past 8192.
        let digest_of = |i: u64| {
            let mut digest = [0u8; 32];
            digest[..8].copy_from_slice(&i.to_le_bytes());
            digest
        };
        let mut capped = Slot86UsedPipelines::new();
        for i in 0..=SLOT86_USED_PIPELINES_MAX as u64 {
            assert!(capped.note(digest_of(i)));
        }
        assert_eq!(capped.order.len(), SLOT86_USED_PIPELINES_MAX);
        assert_eq!(capped.order.front(), Some(&digest_of(8192)));
        assert_eq!(capped.order.back(), Some(&digest_of(1)));
        assert!(!capped.set.contains(&digest_of(0)));
    }

    #[test]
    fn pso_priority_lane_orders_by_used_list_recency() {
        let digest = |byte: u8| [byte; 32];
        // Persisted used list: most-recent-first.
        let used = VecDeque::from([digest(3), digest(1), digest(2)]);
        assert_eq!(slot86_used_rank_in(&used, &digest(3)), Some(0));
        assert_eq!(slot86_used_rank_in(&used, &digest(1)), Some(1));
        assert_eq!(slot86_used_rank_in(&used, &digest(2)), Some(2));
        assert_eq!(slot86_used_rank_in(&used, &digest(9)), None);

        // Enqueue in deliberately scrambled order; the lane ends up in
        // used-list recency order, with the unranked job last.
        let mut lane: Vec<Option<usize>> = Vec::new();
        for queued in [digest(2), digest(9), digest(3), digest(1)] {
            let rank = slot86_used_rank_in(&used, &queued);
            let at = lane
                .iter()
                .position(|held| slot86_priority_yields(*held, rank))
                .unwrap_or(lane.len());
            lane.insert(at, rank);
        }
        assert_eq!(lane, vec![Some(0), Some(1), Some(2), None]);

        // Missing used list: nothing ranks, so the lane keeps its
        // previous FIFO order.
        let empty: VecDeque<[u8; 32]> = VecDeque::new();
        let mut fifo: Vec<Option<usize>> = Vec::new();
        for queued in [digest(2), digest(9), digest(3), digest(1)] {
            let rank = slot86_used_rank_in(&empty, &queued);
            assert_eq!(rank, None);
            let at = fifo
                .iter()
                .position(|held| slot86_priority_yields(*held, rank))
                .unwrap_or(fifo.len());
            fifo.insert(at, rank);
        }
        assert_eq!(fifo, vec![None, None, None, None]);
    }

    #[test]
    fn pso_used_flush_due_covers_first_flush_before_64_changes() {
        // The wr114 shape: a handful of binds, no save yet this run.
        // The 10 s rule measures from the batch's first change even
        // with `last_save` still `None`, so the file appears during a
        // long run instead of only at 64 changes.
        let now = Instant::now();
        let mut used = Slot86UsedPipelines::new();
        assert!(!slot86_used_flush_due(&used, now), "nothing pending");
        used.unsaved = 5;
        used.first_unsaved_at = Some(now);
        assert!(
            !slot86_used_flush_due(&used, now),
            "pending only moments, below both thresholds"
        );
        assert!(
            slot86_used_flush_due(&used, now + Duration::from_secs(10)),
            "10 s since the first change flushes even below 64 changes"
        );
        // 64 changes with no prior save flush immediately.
        used.unsaved = 64;
        used.first_unsaved_at = Some(now);
        assert!(slot86_used_flush_due(&used, now));
        // After a save 0.5 s ago, 64 more changes still wait out the
        // one-second spacing; at 1 s they flush.
        used.last_save = Some(now);
        assert!(!slot86_used_flush_due(
            &used,
            now + Duration::from_millis(500)
        ));
        assert!(slot86_used_flush_due(&used, now + Duration::from_secs(1)));
    }

    #[test]
    fn pso_used_flush_to_writes_below_threshold_and_resets_batch() {
        // The finish-time flush path (`slot86_flush_used_pipelines`
        // resolves the real path; under test the same helper runs
        // against an explicit temp path): three pending changes --
        // far below the 64-change throttle -- write the file and
        // reset the batch, and a second flush with nothing pending
        // writes nothing.
        let digest_a = slot86_blake3(b"flush-key-a");
        let digest_b = slot86_blake3(b"flush-key-b");
        let mut used = Slot86UsedPipelines::new();
        assert!(used.note(digest_a));
        assert!(used.note(digest_b));
        used.unsaved = 2;
        used.first_unsaved_at = Some(Instant::now());

        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|elapsed| elapsed.as_nanos())
            .unwrap_or(0);
        let dir =
            std::env::temp_dir().join(format!("xenora-pso-flush-{}-{unique}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(SLOT86_USED_PIPELINES_FILE);

        assert!(
            slot86_flush_used_to(&mut used, &path),
            "pending batch writes"
        );
        assert_eq!(used.unsaved, 0);
        assert!(used.first_unsaved_at.is_none());
        assert!(used.last_save.is_some());
        assert_eq!(
            slot86_used_load(&path),
            used.order,
            "flushed file round-trips the pending order"
        );
        assert!(
            !slot86_flush_used_to(&mut used, &path),
            "nothing pending: second flush is a no-op"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pso_retry_guard_logic() {
        // The timestamp guard is the only bind-side pacing left for
        // retry compiles (the former shared spend budget gated the
        // removed inline compile on the binding thread).
        let now = Instant::now();
        assert!(slot86_retry_guard_allows(None, now));
        assert!(!slot86_retry_guard_allows(Some(now), now));
        assert!(!slot86_retry_guard_allows(
            Some(now - SLOT86_RETRY_GUARD + Duration::from_millis(1)),
            now
        ));
        assert!(slot86_retry_guard_allows(
            Some(now - SLOT86_RETRY_GUARD),
            now
        ));
    }

    #[test]
    fn pso_wave2_env_defaults_from_raw_values() {
        // Used-only prewarm: default ON (wave two), opt out `=0`.
        let os = |s: &str| Some(std::ffi::OsString::from(s));
        assert!(slot86_prewarm_used_only_from(None));
        assert!(slot86_prewarm_used_only_from(os("1")));
        assert!(slot86_prewarm_used_only_from(os("yes")));
        assert!(!slot86_prewarm_used_only_from(os("0")));
        // Lazy compile: opt-in only (the synchronous default is
        // retained -- see `slot86_lazy_pso_compile_from`).
        assert!(!slot86_lazy_pso_compile_from(None));
        assert!(!slot86_lazy_pso_compile_from(os("0")));
        assert!(!slot86_lazy_pso_compile_from(os("yes")));
        assert!(slot86_lazy_pso_compile_from(os("1")));
    }

    #[test]
    fn pso_terminal_refusal_classification_and_attempt_cap() {
        let transient =
            GraphicsError::Unsupported("no explicit-ABI RDNA2 pipeline compiler is configured");
        for attempts in 0..SLOT86_TERMINAL_MAX_ATTEMPTS {
            assert!(
                slot86_terminal_refusal_for(&transient, attempts).is_none(),
                "transient refusal stays retryable below the cap ({attempts})"
            );
        }
        let capped = slot86_terminal_refusal_for(&transient, SLOT86_TERMINAL_MAX_ATTEMPTS)
            .expect("transient refusal quarantines at the cap");
        assert!(
            capped.contains("quarantined") && capped.contains("no explicit-ABI"),
            "cap reason names the refusal: {capped}"
        );
        // The V36 env gate is live-read at compile time: transient.
        assert!(
            slot86_terminal_refusal_for(
                &GraphicsError::Unsupported(
                    "V36 Wave64 graphics not enabled or mixed stage widths"
                ),
                0
            )
            .is_none()
        );
        // Deterministic refusals terminalize on the first attempt,
        // with the error text preserved verbatim for bind replay.
        for error in [
            GraphicsError::Unsupported("test backend refuses"),
            GraphicsError::BackendError("graphics ABI: bogus".into()),
            GraphicsError::InvalidDeviceHandle,
            GraphicsError::Unsupported("prewarm compilation panicked"),
        ] {
            let reason = slot86_terminal_refusal_for(&error, 0)
                .expect("deterministic refusal is terminal at once");
            assert!(
                !reason.contains("refused after"),
                "first-attempt terminal: {reason}"
            );
        }
        assert!(
            slot86_terminal_refusal_for(&GraphicsError::Unsupported("test backend refuses"), 0)
                .unwrap()
                .contains("test backend refuses")
        );
    }

    #[test]
    fn pso_terminal_memo_records_only_deterministic_refusals() {
        slot86_tests_reset_globals();
        // Deterministic refusals are memo-worthy at any attempt count;
        // the recorded reason is the per-handle terminal text verbatim.
        let deterministic = GraphicsError::BackendError("graphics ABI: bogus".into());
        let reason = slot86_terminal_memo_reason_for(&deterministic, 0)
            .expect("deterministic refusal is memo-worthy");
        assert!(reason.contains("graphics ABI: bogus"), "{reason}");
        let key = b"pso-terminal-memo-test-key".to_vec();
        assert_eq!(slot86_terminal_memo_get(&key), None);
        slot86_terminal_memo_record(key.clone(), reason.clone());
        assert_eq!(
            slot86_terminal_memo_get(&key).as_deref(),
            Some(reason.as_str())
        );
        // Transient-class refusals are never memo-worthy -- not below
        // the cap and not at it -- so a backend installed later can
        // still turn a new handle for the same content into a success.
        let transient =
            GraphicsError::Unsupported("no explicit-ABI RDNA2 pipeline compiler is configured");
        assert_eq!(slot86_terminal_memo_reason_for(&transient, 0), None);
        assert_eq!(
            slot86_terminal_memo_reason_for(&transient, SLOT86_TERMINAL_MAX_ATTEMPTS),
            None
        );
        assert_eq!(
            slot86_terminal_memo_reason_for(
                &GraphicsError::Unsupported(
                    "V36 Wave64 graphics not enabled or mixed stage widths"
                ),
                0
            ),
            None
        );
        // The memo is bounded: flooding past the cap evicts
        // lexicographic-first keys and keeps the newest inserts live.
        for i in 0..(SLOT86_TERMINAL_MEMO_MAX + 16) {
            slot86_terminal_memo_record(
                format!("pso-terminal-memo-flood-{i:05}").into_bytes(),
                format!("reason-{i}"),
            );
        }
        let memo = SLOT86_TERMINAL_MEMO.lock().unwrap();
        assert_eq!(memo.len(), SLOT86_TERMINAL_MEMO_MAX);
        assert!(
            memo.contains_key(b"pso-terminal-memo-flood-04111".as_slice()),
            "newest flood keys survive eviction"
        );
    }

    #[test]
    fn pso_creation_defers_compile_key_until_first_enqueue_use() {
        // Wave-two creation cost: registering an ordinary deferred
        // snapshot derives no compile-dedup key (and queues no
        // creation compile under used-only prewarm). The key is
        // derived on first enqueue-side use from the stored
        // per-stage code digests, with no re-hash of the codes.
        let (_state, registry, objects, mut m, device) = device_setup();
        write_vs_ps_stream(&mut m);
        m.write_u64(0x20920, 0xdead_beef).unwrap();
        assert_eq!(slot86(&registry, &mut m, device, 0x20900, 0x20920), 0);
        let deferred = m.read_u64(0x20920).unwrap();
        assert_eq!(deferred_kind(&objects, deferred), Kind::DxilPipeline);
        let snapshot = {
            let key = slot86_deferred_retry_key(&objects, deferred);
            let retries = SLOT86_DEFERRED_RETRIES.lock().unwrap();
            let entry = retries.get(&key).expect("retry entry recorded");
            assert_eq!(entry.attempts, 0, "no creation compile queued");
            assert!(
                entry.terminal_refusal.is_none(),
                "no-backend creation refusal is transient, not terminal"
            );
            Arc::clone(entry.snapshot.as_ref().expect("retryable snapshot"))
        };
        assert!(
            snapshot.compile_key.get().is_none(),
            "compile-dedup key must not be derived at creation"
        );
        // Stored digests are the creation-time code digests.
        assert_eq!(
            snapshot.vertex_code_digest,
            slot86_code_digest(&snapshot.vertex_code)
        );
        assert_eq!(
            snapshot.pixel_code_digest,
            slot86_code_digest(&snapshot.pixel_code)
        );
        let expected = slot86_compile_dedup_key(
            snapshot.state_token,
            snapshot.dev_handle,
            &snapshot.vertex_code_digest,
            &snapshot.pixel_code_digest,
            &snapshot.spec,
            &snapshot.numeric,
            snapshot.v36_root,
            snapshot.depth_stencil,
        )
        .expect("compile-dedup key inputs are complete");
        let first = slot86_snapshot_dedup_key(&snapshot).expect("dedup key present");
        assert_eq!(*first, expected);
        assert!(
            snapshot.compile_key.get().is_some(),
            "first use memoizes the deferred key"
        );
        assert_eq!(
            *slot86_snapshot_dedup_key(&snapshot).expect("dedup key present"),
            *first,
            "memoized on reuse"
        );
    }

    #[test]
    fn pso_deferred_retry_reason_is_static_and_upgraded() {
        // Every production registration reason is a literal, so the retry
        // entry stores a `&'static str`: the refused placeholder written by
        // `allocate_deferred_pipeline` and the retry upgrade that replaces it
        // cost no heap `String` each. The binding is a compile-time pin (a
        // `String` field fails to compile here), and the value check proves
        // the later registration replaces the placeholder reason.
        let (state, registry, objects, mut m, device) = device_setup();
        write_vs_ps_stream(&mut m);
        m.write_u64(0x20920, 0xdead_beef).unwrap();
        assert_eq!(slot86(&registry, &mut m, device, 0x20900, 0x20920), 0);
        let deferred = m.read_u64(0x20920).unwrap();
        let snapshot = {
            let key = slot86_deferred_retry_key(&objects, deferred);
            let retries = SLOT86_DEFERRED_RETRIES.lock().unwrap();
            let entry = retries.get(&key).expect("retry entry recorded");
            let reason: &'static str = entry.reason;
            assert_eq!(reason, "native pipeline preparation failed or unsupported");
            Arc::clone(entry.snapshot.as_ref().expect("retryable snapshot"))
        };
        let vertex_digest = slot86_code_digest(&snapshot.vertex_code);
        let pixel_digest = slot86_code_digest(&snapshot.pixel_code);
        let spec_bytes = slot86_pso_cache_spec_bytes(&snapshot.spec);
        let records_bytes = slot86_pso_cache_records_bytes(&snapshot.numeric);
        let parts = Slot86SnapshotParts {
            device_ptr: snapshot.device_ptr,
            dev_handle: snapshot.dev_handle,
            vertex_code: &snapshot.vertex_code,
            pixel_code: &snapshot.pixel_code,
            spec: &snapshot.spec,
            numeric: &snapshot.numeric,
            v36_root: snapshot.v36_root,
            depth_stencil: snapshot.depth_stencil,
            spec_bytes: &spec_bytes,
            records_bytes: &records_bytes,
            cache_key: snapshot.cache_key.as_ref(),
            state_token: snapshot.state_token,
            screen: snapshot.screen,
            is_compute_descriptor: false,
            pixel_container: &snapshot.pixel_code,
            pixel_digest: snapshot.lasting_key.as_deref(),
            vertex_code_digest: &vertex_digest,
            pixel_code_digest: &pixel_digest,
        };
        slot86_register_deferred_retry(
            &objects,
            deferred,
            &parts,
            "static reason probe",
            &state.graphics,
            None,
        );
        let key = slot86_deferred_retry_key(&objects, deferred);
        let retries = SLOT86_DEFERRED_RETRIES.lock().unwrap();
        let reason: &'static str = retries.get(&key).expect("entry recorded").reason;
        assert_eq!(
            reason, "static reason probe",
            "the retry registration replaces the refused placeholder reason"
        );
    }

    #[test]
    fn pso_bind_retry_queues_background_compile_off_caller_thread() {
        // A first bind with no compile in flight must never compile
        // on the calling (guest) thread: it queues the snapshot for
        // a host prewarm worker and returns `RefusedRecent`; the
        // caller's bounded wait (here, a second direct call) then
        // promotes the parked result without recompiling.
        let (state, registry, objects, mut m, device) = device_setup();
        write_vs_ps_stream(&mut m);
        // No backend at creation: deferred handle. Used-only
        // prewarm (default) queues no creation compile for this
        // ordinary snapshot, so no guard timestamp exists yet.
        m.write_u64(0x20920, 0xdead_beef).unwrap();
        assert_eq!(slot86(&registry, &mut m, device, 0x20900, 0x20920), 0);
        let deferred = m.read_u64(0x20920).unwrap();
        assert_eq!(deferred_kind(&objects, deferred), Kind::DxilPipeline);
        wait_prewarm_settled(&objects, deferred);

        let compiles = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let compile_thread: Arc<Mutex<Option<std::thread::ThreadId>>> = Arc::new(Mutex::new(None));
        let compiles_probe = Arc::clone(&compiles);
        let thread_probe = Arc::clone(&compile_thread);
        state
            .graphics
            .lock()
            .unwrap()
            .set_rdna2_abi_pipeline_backend(
                move |vs, ps, abi: &GraphicsAbi| {
                    compiles_probe.fetch_add(1, Ordering::SeqCst);
                    *thread_probe.lock().unwrap() = Some(std::thread::current().id());
                    let compiled = xenora_shader::compile_graphics_with_abi(
                        Architecture::Gfx1030,
                        vs,
                        ps,
                        abi,
                    )
                    .map_err(|error: CompileError| {
                        GraphicsError::BackendError(error.to_string())
                    })?;
                    Ok(CompiledRdna2Pipeline {
                        uses_textures: false,
                        msl: compiled.msl.into(),
                        prepared: None,
                        prepared_desc: None,
                    })
                },
                |_| Err(GraphicsError::Unsupported("test renderer")),
            );
        // Expire the guard so this bind is the retry.
        {
            let key = slot86_deferred_retry_key(&objects, deferred);
            let mut retries = SLOT86_DEFERRED_RETRIES.lock().unwrap();
            retries.get_mut(&key).unwrap().last_failure =
                Some(Instant::now() - (SLOT86_RETRY_GUARD + Duration::from_secs(1)));
        }
        let caller = std::thread::current().id();
        let outcome = slot86_retry_deferred_on_bind(&state, &objects, deferred, device);
        assert!(
            matches!(outcome, Slot86RetryOutcome::RefusedRecent),
            "bind queues the compile instead of running it: {outcome:?}",
            outcome = match &outcome {
                Slot86RetryOutcome::RefusedRecent => "refused-recent",
                Slot86RetryOutcome::Promoted(_) => "promoted",
                Slot86RetryOutcome::BudgetExhausted => "budget",
                Slot86RetryOutcome::RefusedPermanent(_) => "permanent",
                Slot86RetryOutcome::Failed(_) => "failed",
            }
        );
        // Nothing was promoted synchronously on this thread.
        assert_eq!(deferred_kind(&objects, deferred), Kind::DxilPipeline);
        wait_prewarm_settled(&objects, deferred);
        assert_eq!(compiles.load(Ordering::SeqCst), 1, "one worker compile");
        assert_ne!(
            *compile_thread.lock().unwrap(),
            Some(caller),
            "the compile ran on a host worker, not the calling thread"
        );
        // The next bind promotes the parked worker result in place
        // without recompiling anywhere.
        match slot86_retry_deferred_on_bind(&state, &objects, deferred, device) {
            Slot86RetryOutcome::Promoted(handle) => {
                assert_ne!(handle, GraphicsHandle::NULL);
            }
            other => panic!(
                "expected promotion of the parked compile, got {}",
                match &other {
                    Slot86RetryOutcome::RefusedRecent => "refused-recent",
                    Slot86RetryOutcome::BudgetExhausted => "budget",
                    Slot86RetryOutcome::RefusedPermanent(_) => "permanent",
                    Slot86RetryOutcome::Failed(_) => "failed",
                    Slot86RetryOutcome::Promoted(_) => "promoted",
                }
            ),
        }
        assert_eq!(
            compiles.load(Ordering::SeqCst),
            1,
            "no recompile at promotion"
        );
        let objects = objects.lock().unwrap();
        assert_eq!(
            objects.0.get(&deferred).expect("pipeline object").kind,
            Kind::Rdna2Pipeline
        );
    }

    #[test]
    fn pso_retry_blake3_known_answers() {
        // Reference-crate vectors for the pattern byte `i % 251` at each
        // length (generated with blake3 1.8.9), covering the empty
        // input, mid-block, block and chunk boundaries, and multi-chunk
        // trees. These pin `slot86_blake3` to the function larp's
        // `blake3::hash(container)` computes; a wrong schedule, flag,
        // counter, or merge order changes every multi-block value.
        let hex = |bytes: &[u8; 32]| bytes.iter().map(|b| format!("{b:02x}")).collect::<String>();
        let pattern = |len: usize| (0..len).map(|i| (i % 251) as u8).collect::<Vec<u8>>();
        let cases: [(usize, &str); 8] = [
            (
                0,
                "af1349b9f5f9a1a6a0404dea36dcc9499bcb25c9adc112b7cc9a93cae41f3262",
            ),
            (
                1,
                "2d3adedff11b61f14c886e35afa036736dcd87a74d27b5c1510225d0f592e213",
            ),
            (
                65,
                "de1e5fa0be70df6d2be8fffd0e99ceaa8eb6e8c93a63f2d8d1c30ecb6b263dee",
            ),
            (
                1024,
                "42214739f095a406f3fc83deb889744ac00df831c10daa55189b5d121c855af7",
            ),
            (
                1025,
                "d00278ae47eb27b34faecf67b4fe263f82d5412916c1ffd97c8cb7fb814b8444",
            ),
            (
                3073,
                "7124b49501012f81cc7f11ca069ec9226cecb8a2c850cfe644e327d22d3e1cd3",
            ),
            (
                10000,
                "5f81f9e4ab67627b6b036d5d4e3bc40d9d3daa6fcc2b6dd07ab2bbf0a877da54",
            ),
            (
                102400,
                "bc3e3d41a1146b069abffad3c0d44860cf664390afce4d9661f7902e7943e085",
            ),
        ];
        for (len, expected) in cases {
            assert_eq!(hex(&slot86_blake3(&pattern(len))), expected, "len={len}");
        }
        assert_eq!(
            hex(&slot86_blake3(b"abc")),
            "6437b3ac38465133ffb63b75273a8db548c558465d79db03fd359c6cd5bd9d85"
        );
    }

    #[test]
    fn pso_retry_lasting_classification() {
        // Every recorded bake hash is recognised (first eight digest
        // bytes, big-endian, as larp's 16-hex-digit strings spell);
        // neighbouring values are not.
        for hash in SLOT86_BAKE_PIXEL_SHADERS {
            assert!(slot86_bake_pixel_hash(&hash.to_be_bytes()), "{hash:#x}");
            assert!(!slot86_bake_pixel_hash(&(hash ^ 1).to_be_bytes()));
        }
        assert!(!slot86_bake_pixel_hash(&[0u8; 8]));
        // Compute descriptors are lasting regardless of container; an
        // ordinary container (empty, or any bytes whose hash is not a
        // bake hash) is not.
        assert!(slot86_retry_is_lasting(true, b""));
        assert!(slot86_retry_is_lasting(true, b"abc"));
        assert!(!slot86_retry_is_lasting(false, b""));
        assert!(!slot86_retry_is_lasting(false, b"abc"));
        assert!(!slot86_retry_is_lasting(false, &[0u8; 4096]));
    }

    #[test]
    fn pso_retry_screen_classification() {
        // Screen/fullscreen shape: vertex shader, no vertex input
        // layout, no depth format, not mesh.
        assert!(slot86_retry_is_screen(true, false, false, 0));
        // Each disqualifier alone removes the exemption.
        assert!(
            !slot86_retry_is_screen(false, false, false, 0),
            "no vertex shader (compute/pixel-only) is not a screen pass"
        );
        assert!(
            !slot86_retry_is_screen(true, true, false, 0),
            "mesh/amplification pipelines are excluded"
        );
        assert!(
            !slot86_retry_is_screen(true, false, true, 0),
            "a vertex input layout is not a fullscreen pass"
        );
        assert!(
            !slot86_retry_is_screen(true, false, false, 20),
            "a depth attachment (format 20) is not a screen pass"
        );
        assert!(!slot86_retry_is_screen(false, true, true, 20));
        assert!(!slot86_retry_is_screen(true, true, true, 0));
    }

    #[test]
    fn pso_retry_ordinary_snapshot_is_not_lasting() {
        // An ordinary authored VS+PS pipeline refused at creation (no
        // backend installed) records a retryable snapshot on the
        // ordinary 500 ms path, not the lasting bank.
        let (_state, registry, objects, mut m, device) = device_setup();
        write_vs_ps_stream(&mut m);
        m.write_u64(0x20920, 0xdead_beef).unwrap();
        assert_eq!(slot86(&registry, &mut m, device, 0x20900, 0x20920), 0);
        let deferred = m.read_u64(0x20920).unwrap();
        assert_eq!(deferred_kind(&objects, deferred), Kind::DxilPipeline);
        let key = slot86_deferred_retry_key(&objects, deferred);
        let retries = SLOT86_DEFERRED_RETRIES.lock().unwrap();
        let entry = retries.get(&key).expect("retry entry recorded");
        let snapshot = entry.snapshot.as_ref().expect("retryable snapshot");
        assert!(
            !slot86_snapshot_is_lasting(snapshot),
            "ordinary pipeline must take the 500 ms path, not the lasting bank"
        );
        assert!(
            !snapshot.screen,
            "the authored stream declares two vertex inputs, so it is not a screen pass"
        );
    }

    #[test]
    fn pso_retry_screen_snapshot_is_classified_screen() {
        // Same authored VS+PS pair as the ordinary snapshot test, but
        // the stream declares zero input elements and depth format 0:
        // a fullscreen/screen shape. Creation (no backend installed)
        // records a retryable snapshot classified screen, so its
        // prewarm takes the dedicated screen lane and its bind wait
        // keeps the long budget in `dxil.rs`.
        let (_state, registry, objects, mut m, device) = device_setup();
        m.write_bytes(0x20900, &DXIL_PIPELINE).unwrap();
        let vs =
            crate::cci::build_console_shader(crate::cci::ShaderStage::Vertex, 6, VERTEX_CODE, 0, 0);
        let ps =
            crate::cci::build_console_shader(crate::cci::ShaderStage::Pixel, 6, PIXEL_CODE, 0, 0);
        let ps_at = (0x20000 + vs.len() as u64 + 3) & !3;
        m.write_bytes(0x20000, &vs).unwrap();
        m.write_bytes(ps_at, &ps).unwrap();
        let stream = pipeline_stream((0x20000, vs.len() as u64), (ps_at, ps.len() as u64), 0, 0);
        write_stream(&mut m, &stream);
        m.write_u64(0x20920, 0xdead_beef).unwrap();
        assert_eq!(slot86(&registry, &mut m, device, 0x20900, 0x20920), 0);
        let deferred = m.read_u64(0x20920).unwrap();
        assert_eq!(deferred_kind(&objects, deferred), Kind::DxilPipeline);
        wait_prewarm_settled(&objects, deferred);
        let key = slot86_deferred_retry_key(&objects, deferred);
        let retries = SLOT86_DEFERRED_RETRIES.lock().unwrap();
        let entry = retries.get(&key).expect("retry entry recorded");
        let snapshot = entry.snapshot.as_ref().expect("retryable snapshot");
        assert!(
            snapshot.screen,
            "no vertex input + no depth + vertex shader must classify screen"
        );
        assert!(!slot86_snapshot_is_lasting(snapshot));
    }

    #[test]
    fn pso_screen_pending_drop_requeues_for_next_bind() {
        // Screen snapshot as in the classification test above. With
        // no backend installed its prewarm fails and records the
        // guard timestamp; the pending-drop handoff
        // (`slot86_requeue_screen_after_pending_drop`, called from
        // `dxil.rs` when a screen long wait expires) must clear that
        // guard and queue a fresh background compile so the next
        // bind can promote instead of being refused by the guard.
        let (state, registry, objects, mut m, device) = device_setup();
        m.write_bytes(0x20900, &DXIL_PIPELINE).unwrap();
        let vs =
            crate::cci::build_console_shader(crate::cci::ShaderStage::Vertex, 6, VERTEX_CODE, 0, 0);
        let ps =
            crate::cci::build_console_shader(crate::cci::ShaderStage::Pixel, 6, PIXEL_CODE, 0, 0);
        let ps_at = (0x20000 + vs.len() as u64 + 3) & !3;
        m.write_bytes(0x20000, &vs).unwrap();
        m.write_bytes(ps_at, &ps).unwrap();
        let stream = pipeline_stream((0x20000, vs.len() as u64), (ps_at, ps.len() as u64), 0, 0);
        write_stream(&mut m, &stream);
        m.write_u64(0x20920, 0xdead_beef).unwrap();
        assert_eq!(slot86(&registry, &mut m, device, 0x20900, 0x20920), 0);
        let deferred = m.read_u64(0x20920).unwrap();
        wait_prewarm_settled(&objects, deferred);
        // The failed first prewarm may still be dropping its
        // active-cache-key record in its final bookkeeping, which
        // makes the first enqueue attempts refuse as a duplicate;
        // poll within a bound (the settled state already proves the
        // compile outcome; only the duplicate record lags).
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if slot86_requeue_screen_after_pending_drop(&state, &objects, deferred) {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "screen snapshot was not re-queued for its next bind"
            );
            std::thread::sleep(Duration::from_millis(1));
        }
        // The re-queued compile runs to an outcome like any prewarm
        // (still no backend here, so it records a fresh failure).
        wait_prewarm_settled(&objects, deferred);
    }

    #[test]
    fn pso_deferred_creation_reuses_object_for_identical_pipeline_key() {
        // SLOT86_DEFERRED_REUSE: two different raw streams that derive
        // the same exact pipeline cache key must share one deferred COM
        // object (AddRef), exactly as the compiled pipeline cache shares
        // its object. Before the reuse check the second creation
        // allocated another DxilPipeline object and registered another
        // retry entry.
        let (_state, registry, objects, mut m, device) = device_setup();
        // No backend installed: creation records a deferred handle.
        write_vs_ps_stream(&mut m);
        m.write_u64(0x20920, 0xdead_beef).unwrap();
        assert_eq!(slot86(&registry, &mut m, device, 0x20900, 0x20920), 0);
        let first = m.read_u64(0x20920).unwrap();
        assert_ne!(first, 0);
        assert_eq!(deferred_kind(&objects, first), Kind::DxilPipeline);
        wait_prewarm_settled(&objects, first);
        let objects_after_first = object_count(&objects);
        let reuses_before = SLOT86_DEFERRED_REUSES.load(Ordering::SeqCst);

        // Same parsed pipeline, different raw stream bytes: an unknown
        // subobject stops the parser's walk and is ignored, so every
        // input of the exact pipeline key is unchanged, while the
        // early-outcome key (which hashes the raw stream) differs and
        // cannot short-circuit this attempt.
        let len = m.read_u64(0x20800).unwrap() as usize;
        m.write_bytes(0x21000 + len as u64, &[0x7f, 0, 0, 0, 0, 0, 0, 0])
            .unwrap();
        m.write_u64(0x20800, (len + 8) as u64).unwrap();
        m.write_u64(0x20928, 0xdead_beef).unwrap();
        assert_eq!(slot86(&registry, &mut m, device, 0x20900, 0x20928), 0);
        let second = m.read_u64(0x20928).unwrap();
        assert_eq!(
            second, first,
            "identical pipeline content reuses the deferred COM object"
        );
        assert_eq!(
            object_count(&objects),
            objects_after_first,
            "no second deferred COM allocation"
        );
        assert_eq!(
            objects.lock().unwrap().0.get(&first).unwrap().references,
            2,
            "the reused object is AddRef'd for the second guest handle"
        );
        assert_eq!(
            SLOT86_DEFERRED_REUSES.load(Ordering::SeqCst),
            reuses_before + 1
        );
    }

    #[test]
    fn pso_ordinary_pending_drop_is_not_requeued() {
        // Ordinary snapshot (authored stream declares vertex inputs,
        // so not screen): the pending-drop handoff must leave the
        // entry untouched -- no re-queue. Used-only prewarm is the
        // default, so no creation compile ran and no guard
        // timestamp was ever recorded for this entry.
        let (state, registry, objects, mut m, device) = device_setup();
        write_vs_ps_stream(&mut m);
        m.write_u64(0x20920, 0xdead_beef).unwrap();
        assert_eq!(slot86(&registry, &mut m, device, 0x20900, 0x20920), 0);
        let deferred = m.read_u64(0x20920).unwrap();
        wait_prewarm_settled(&objects, deferred);
        assert!(
            !slot86_requeue_screen_after_pending_drop(&state, &objects, deferred),
            "ordinary pipelines never take the screen re-queue"
        );
        let key = slot86_deferred_retry_key(&objects, deferred);
        let retries = SLOT86_DEFERRED_RETRIES.lock().unwrap();
        let entry = retries.get(&key).expect("retry entry recorded");
        assert!(!entry.in_flight);
        assert_eq!(entry.attempts, 0, "used-only: no creation compile queued");
        assert!(
            entry.last_failure.is_none(),
            "no compile ran, so no guard timestamp exists to touch"
        );
    }

    #[test]
    fn pso_early_memo_key_splits_on_stream_device_and_env() {
        // Identical inputs -> identical key; any split on the raw
        // stream bytes, the device token (state, device pointer) or
        // an env-branch bit -> a different key.
        let env = [0u8; 6];
        let base = slot86_early_memo_key(7, 0x1000, GraphicsHandle::NULL, b"stream-a", &env);
        assert_eq!(
            base,
            slot86_early_memo_key(7, 0x1000, GraphicsHandle::NULL, b"stream-a", &env)
        );
        assert_ne!(
            base,
            slot86_early_memo_key(7, 0x1000, GraphicsHandle::NULL, b"stream-b", &env),
            "stream bytes split the key"
        );
        assert_ne!(
            base,
            slot86_early_memo_key(8, 0x1000, GraphicsHandle::NULL, b"stream-a", &env),
            "services-state token splits the key"
        );
        assert_ne!(
            base,
            slot86_early_memo_key(7, 0x2000, GraphicsHandle::NULL, b"stream-a", &env),
            "device pointer splits the key"
        );
        for bit in 0..6 {
            let mut flipped = env;
            flipped[bit] = 1;
            assert_ne!(
                base,
                slot86_early_memo_key(7, 0x1000, GraphicsHandle::NULL, b"stream-a", &flipped),
                "env bit {bit} splits the key"
            );
        }
    }

    #[test]
    fn pso_early_memo_put_capped_bounds_entries_and_bytes() {
        // A local cache, so the tiny caps below cannot evict entries
        // other parallel tests rely on in the process-global memo.
        let mut cache = Slot86EarlyMemoCache {
            map: crate::graphics::Lru::new(),
            charge: crate::graphics::GraphicsCacheCharge::new(),
            bytes: 0,
        };
        let entry = |pointer: u64| Slot86EarlyMemoEntry {
            pointer,
            handle: GraphicsHandle::NULL,
            root: None,
            layout: None,
            used_digest: None,
        };
        let get = |cache: &mut Slot86EarlyMemoCache, key: &[u8]| {
            cache.map.get(&key.to_vec()).map(|(_, entry)| entry.pointer)
        };
        // Entry cap: the least recently used key is evicted.
        slot86_early_memo_put_into(&mut cache, vec![0x21], entry(0x2100), 2, usize::MAX);
        slot86_early_memo_put_into(&mut cache, vec![0x22], entry(0x2200), 2, usize::MAX);
        slot86_early_memo_put_into(&mut cache, vec![0x23], entry(0x2300), 2, usize::MAX);
        assert_eq!(cache.map.len(), 2);
        assert!(get(&mut cache, &[0x21]).is_none(), "first key evicted");
        assert_eq!(get(&mut cache, &[0x22]), Some(0x2200));
        assert_eq!(get(&mut cache, &[0x23]), Some(0x2300));
        // Touch 0x22, then overflow: the untouched 0x23 goes, not the
        // lexicographically-first survivor (the old pop_first policy
        // would have dropped 0x22 here).
        assert_eq!(get(&mut cache, &[0x22]), Some(0x2200));
        slot86_early_memo_put_into(&mut cache, vec![0x24], entry(0x2400), 2, usize::MAX);
        assert_eq!(get(&mut cache, &[0x22]), Some(0x2200), "recent hit kept");
        assert!(get(&mut cache, &[0x23]).is_none(), "LRU entry evicted");
        // A zero cap and an over-budget entry are never stored.
        slot86_early_memo_put_into(&mut cache, vec![0x25], entry(0x2500), 0, usize::MAX);
        assert!(get(&mut cache, &[0x25]).is_none());
        slot86_early_memo_put_into(&mut cache, vec![0x26], entry(0x2600), 4096, 1);
        assert!(get(&mut cache, &[0x26]).is_none());
    }

    #[test]
    fn pso_early_memo_exact_repeat_reuses_deferred_without_rereading_containers() {
        let (_state, registry, objects, mut m, device) = device_setup();
        // Pointed-to containers start as garbage of the valid
        // containers' lengths: the first attempt records a deferred
        // (container-not-admitted) handle.
        m.write_bytes(0x20900, &DXIL_PIPELINE).unwrap();
        m.write_bytes(0x20400, &input_elements()).unwrap();
        let vs =
            crate::cci::build_console_shader(crate::cci::ShaderStage::Vertex, 6, VERTEX_CODE, 0, 0);
        let ps =
            crate::cci::build_console_shader(crate::cci::ShaderStage::Pixel, 6, PIXEL_CODE, 0, 0);
        let ps_at = (0x20000 + vs.len() as u64 + 3) & !3;
        m.write_bytes(0x20000, &vec![0xee; vs.len()]).unwrap();
        m.write_bytes(ps_at, &vec![0xee; ps.len()]).unwrap();
        write_stream(
            &mut m,
            &pipeline_stream(
                (0x20000, vs.len() as u64),
                (ps_at, ps.len() as u64),
                0x20400,
                2,
            ),
        );
        let before = object_count(&objects);
        m.write_u64(0x20920, 0xdead_beef).unwrap();
        assert_eq!(slot86(&registry, &mut m, device, 0x20900, 0x20920), 0);
        let deferred = m.read_u64(0x20920).unwrap();
        assert_eq!(deferred_kind(&objects, deferred), Kind::DxilPipeline);
        assert_eq!(object_count(&objects), before + 1);

        // Replace the pointed-to garbage with the valid containers
        // in place. The stream bytes are unchanged, so the repeat
        // is an exact repeat: it must AddRef the same object without
        // re-reading the containers -- the existing path would now
        // admit them and record a new deferred object.
        m.write_bytes(0x20000, &vs).unwrap();
        m.write_bytes(ps_at, &ps).unwrap();
        m.write_u64(0x20928, 0xdead_beef).unwrap();
        assert_eq!(slot86(&registry, &mut m, device, 0x20900, 0x20928), 0);
        assert_eq!(m.read_u64(0x20928).unwrap(), deferred);
        assert_eq!(object_count(&objects), before + 1, "no second object");
        assert_eq!(
            objects.lock().unwrap().0.get(&deferred).unwrap().references,
            2,
            "one allocation plus one AddRef"
        );

        // The null-output probe still answers S_FALSE and AddRefs
        // nothing.
        assert_eq!(slot86(&registry, &mut m, device, 0x20900, 0), 1);
        assert_eq!(
            objects.lock().unwrap().0.get(&deferred).unwrap().references,
            2
        );
    }

    #[test]
    fn pso_early_memo_layout_change_misses_and_falls_through() {
        let (state, registry, objects, mut m, device) = device_setup();
        write_vs_ps_stream(&mut m);
        // A compiled first outcome: it is memoized with a layout
        // fingerprint (native-failure deferreds are not memoized --
        // see the store-site comment).
        state
            .graphics
            .lock()
            .unwrap()
            .set_rdna2_abi_pipeline_backend(
                |vs, ps, abi: &GraphicsAbi| {
                    let compiled = xenora_shader::compile_graphics_with_abi(
                        Architecture::Gfx1030,
                        vs,
                        ps,
                        abi,
                    )
                    .map_err(|error: CompileError| {
                        GraphicsError::BackendError(error.to_string())
                    })?;
                    Ok(CompiledRdna2Pipeline {
                        uses_textures: false,
                        msl: compiled.msl.into(),
                        prepared: None,
                        prepared_desc: None,
                    })
                },
                |_| Err(GraphicsError::Unsupported("test renderer")),
            );
        m.write_u64(0x20920, 0xdead_beef).unwrap();
        assert_eq!(slot86(&registry, &mut m, device, 0x20900, 0x20920), 0);
        let compiled_ptr = m.read_u64(0x20920).unwrap();
        assert_eq!(
            objects.lock().unwrap().0.get(&compiled_ptr).unwrap().kind,
            Kind::Rdna2Pipeline
        );
        let before = object_count(&objects);

        // Same stream bytes, but the pointed-to layout bytes change
        // (element 0 slot 99 is rejected by the frontend): the
        // layout fingerprint must miss and fall through to a fresh
        // deferred object instead of reusing the compiled one.
        m.write_u64(0x20410, 99).unwrap();
        m.write_u64(0x20928, 0xdead_beef).unwrap();
        assert_eq!(slot86(&registry, &mut m, device, 0x20900, 0x20928), 0);
        let second = m.read_u64(0x20928).unwrap();
        assert_ne!(second, 0);
        assert_ne!(second, compiled_ptr);
        assert_eq!(deferred_kind(&objects, second), Kind::DxilPipeline);
        assert_eq!(object_count(&objects), before + 1);
        assert_eq!(
            objects
                .lock()
                .unwrap()
                .0
                .get(&compiled_ptr)
                .unwrap()
                .references,
            1,
            "the fallthrough created a new object; no AddRef on the old"
        );
    }

    #[test]
    fn pso_early_memo_exact_repeat_reuses_compiled() {
        let (state, registry, objects, mut m, device) = device_setup();
        write_vs_ps_stream(&mut m);
        let compiles_generation = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let compiles = Arc::clone(&compiles_generation);
        state
            .graphics
            .lock()
            .unwrap()
            .set_rdna2_abi_pipeline_backend(
                move |vs, ps, abi: &GraphicsAbi| {
                    compiles.fetch_add(1, Ordering::SeqCst);
                    let compiled = xenora_shader::compile_graphics_with_abi(
                        Architecture::Gfx1030,
                        vs,
                        ps,
                        abi,
                    )
                    .map_err(|error: CompileError| {
                        GraphicsError::BackendError(error.to_string())
                    })?;
                    Ok(CompiledRdna2Pipeline {
                        uses_textures: false,
                        msl: compiled.msl.into(),
                        prepared: None,
                        prepared_desc: None,
                    })
                },
                |_| Err(GraphicsError::Unsupported("test renderer")),
            );
        m.write_u64(0x20920, 0xdead_beef).unwrap();
        assert_eq!(slot86(&registry, &mut m, device, 0x20900, 0x20920), 0);
        let compiled_ptr = m.read_u64(0x20920).unwrap();
        {
            let objects = objects.lock().unwrap();
            let object = objects.0.get(&compiled_ptr).expect("pipeline object");
            assert_eq!(object.kind, Kind::Rdna2Pipeline);
            assert_ne!(object.handle, GraphicsHandle::NULL);
        }
        assert_eq!(compiles_generation.load(Ordering::SeqCst), 1);
        let before = object_count(&objects);

        // Corrupting the container proves the repeat never reaches
        // ingestion: the early memo reuses the compiled object.
        m.write_bytes(0x20000, &[0xee; 64]).unwrap();
        m.write_u64(0x20928, 0xdead_beef).unwrap();
        assert_eq!(slot86(&registry, &mut m, device, 0x20900, 0x20928), 0);
        assert_eq!(m.read_u64(0x20928).unwrap(), compiled_ptr);
        assert_eq!(object_count(&objects), before);
        assert_eq!(
            compiles_generation.load(Ordering::SeqCst),
            1,
            "no recompile"
        );
        assert_eq!(
            objects
                .lock()
                .unwrap()
                .0
                .get(&compiled_ptr)
                .unwrap()
                .references,
            2
        );
    }

    #[test]
    fn slot86_live_due_uses_the_five_second_interval() {
        assert!(!slot86_live_due(0, 0));
        assert!(!slot86_live_due(0, 4_999));
        assert!(slot86_live_due(0, 5_000));
        assert!(slot86_live_due(1_000, 6_500));
        // A clock reset (backwards timestamp) must not spin the line.
        assert!(!slot86_live_due(10_000, 1));
    }

    #[test]
    fn slot86_live_line_splits_warm_and_cold() {
        let snapshot = Slot86LiveSnapshot {
            guest_requests: 10,
            compiler_invocations: 3,
            early_memo_hits: 2,
            pipeline_cache_hits: 4,
            prewarm_promotions: 1,
            compile_ns: 2_500_000,
            compile_max_ns: 1_500_000,
            compile_failures: 1,
            bind_waits: 2,
            bind_wait_ns: 400_000_000,
            bind_wait_max_ns: 300_000_000,
            bind_wait_failed: 1,
            bind_wait_failed_ns: 100_000_000,
            wait_allowance_exhausted: 6,
            prewarm_landed: 1,
            gate_waits: 3,
            gate_wait_ns: 40_000_000,
            gate_hold_ns: 2_000_000,
            gate_hold_max_ns: 1_000_000,
            queued: 1,
            bind_queued: 2,
            priority_queued: 3,
            screen_queued: 4,
            parked: 5,
        };
        // Warm (guest's view: no compile) = early memo + exact cache +
        // landed prewarm promotions; cold = compiler invocations.
        assert_eq!(slot86_live_warm_hits(&snapshot), 7);
        let line = slot86_live_line(&snapshot);
        assert!(line.starts_with("[SLOT86-LIVE] "), "{line}");
        assert!(line.contains("requests=10 compiles=3 warm=7 "), "{line}");
        assert!(
            line.contains("compile_ms=2 compile_max_ms=1 compile_failures=1"),
            "{line}"
        );
        assert!(
            line.contains("bind_waits=2 bind_wait_ms=400 bind_wait_max_ms=300"),
            "{line}"
        );
        assert!(
            line.contains("bind_wait_failed=1 bind_wait_failed_ms=100 wait_allowance_exhausted=6"),
            "{line}"
        );
        assert!(
            line.contains(
                "prewarm_landed=1 gate_waits=3 gate_wait_ms=40 gate_hold_ms=2 gate_hold_max_ms=1"
            ),
            "{line}"
        );
        assert!(
            line.contains("queued=1 bind_queued=2 priority_queued=3 screen_queued=4 parked=5"),
            "{line}"
        );
    }

    #[test]
    fn slot86_prewarm_lane_order_is_bind_then_priority_then_normal() {
        use Slot86PrewarmLane::{Bind, Normal, Priority};
        assert_eq!(slot86_prewarm_next_lane(0, 0, 0), None);
        assert_eq!(slot86_prewarm_next_lane(0, 0, 2), Some((Normal, false)));
        assert_eq!(slot86_prewarm_next_lane(0, 2, 2), Some((Priority, true)));
        assert_eq!(slot86_prewarm_next_lane(2, 2, 2), Some((Bind, true)));
        // A bind-waited job outranks every speculative class.
        assert_eq!(slot86_prewarm_next_lane(1, 9, 9), Some((Bind, true)));
    }

    #[test]
    fn slot86_flight_single_flights_identical_keys() {
        let key = b"slot86-flight-test-key-a".to_vec();
        let leader = match slot86_flight_enter(&key) {
            Slot86FlightTicket::Leader(guard) => guard,
            Slot86FlightTicket::Follower(_) => panic!("first entrant must lead"),
        };
        let follower = match slot86_flight_enter(&key) {
            Slot86FlightTicket::Follower(flight) => flight,
            Slot86FlightTicket::Leader(_) => panic!("second entrant must follow"),
        };
        assert!(!*follower.done.lock().unwrap(), "leader still running");
        // A different key never shares the flight.
        match slot86_flight_enter(b"slot86-flight-test-key-b") {
            Slot86FlightTicket::Leader(guard) => drop(guard),
            Slot86FlightTicket::Follower(_) => panic!("distinct key must lead"),
        }
        drop(leader);
        assert!(
            *follower.done.lock().unwrap(),
            "leader completion marks done"
        );
        follower.wait(); // returns immediately after completion
        // The completed flight is removed: the next entrant leads.
        match slot86_flight_enter(&key) {
            Slot86FlightTicket::Leader(guard) => drop(guard),
            Slot86FlightTicket::Follower(_) => panic!("completed flight must be removed"),
        }
    }

    #[test]
    fn slot86_flight_follower_wakes_when_leader_finishes() {
        let key = b"slot86-flight-test-key-wake".to_vec();
        let leader = match slot86_flight_enter(&key) {
            Slot86FlightTicket::Leader(guard) => guard,
            Slot86FlightTicket::Follower(_) => panic!("first entrant must lead"),
        };
        let follower = match slot86_flight_enter(&key) {
            Slot86FlightTicket::Follower(flight) => flight,
            Slot86FlightTicket::Leader(_) => panic!("second entrant must follow"),
        };
        let (tx, rx) = std::sync::mpsc::channel();
        let waiter = std::thread::spawn(move || {
            follower.wait();
            tx.send(()).expect("test receiver alive");
        });
        assert!(
            rx.recv_timeout(Duration::from_millis(30)).is_err(),
            "follower must block while the leader runs"
        );
        drop(leader);
        rx.recv_timeout(Duration::from_secs(5))
            .expect("leader completion must wake the follower");
        waiter.join().unwrap();
    }
}
