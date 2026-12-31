use std::sync::atomic::{AtomicU64, Ordering};

/// The verification epoch of a retired link target. Live epochs start at 1.
const RETIRED_EPOCH: u64 = 0;

/// The epoch a chain takes once no further link may be followed. No target
/// is ever verified in it.
const STOPPED_EPOCH: u64 = u64::MAX;

/// Where a link enters a translated full block. Read by the exit stubs of the
/// blocks linked to it.
#[repr(C)]
struct LinkTarget {
    /// The engine epoch in which the dispatcher last selected this block for
    /// `start` and found its guest bytes unchanged, or [`RETIRED_EPOCH`].
    verified_epoch: u64,
    /// Guest address of the block's first instruction.
    start: u64,
    /// Host address of the block's first instruction after the prologue.
    body: u64,
    native_block: Option<JitBlock>,
    body_word: usize,
}

/// A static successor or the last observed destination of a native return.
#[repr(C)]
struct LinkSlot {
    target: u64,
    static_rip: Option<u64>,
    branch_site: Option<JitBranchSite>,
}

const TARGET_EPOCH_OFFSET: u32 = std::mem::offset_of!(LinkTarget, verified_epoch) as u32;
const TARGET_START_OFFSET: u32 = std::mem::offset_of!(LinkTarget, start) as u32;
const TARGET_BODY_OFFSET: u32 = std::mem::offset_of!(LinkTarget, body) as u32;
const SLOT_TARGET_OFFSET: u32 = std::mem::offset_of!(LinkSlot, target) as u32;

/// The link records of one translated full block.
struct BlockLinks {
    target: LinkTarget,
    /// A block has at most two static successors, both sides of a `Jcc`.
    slots: [LinkSlot; 2],
    native_branch_publication: bool,
    branch_words: [Option<usize>; 2],
}

impl BlockLinks {
    fn vacant() -> Self {
        Self {
            target: LinkTarget {
                verified_epoch: RETIRED_EPOCH,
                start: 0,
                body: 0,
                native_block: None,
                body_word: 0,
            },
            slots: std::array::from_fn(|_| LinkSlot {
                target: 0,
                static_rip: None,
                branch_site: None,
            }),
            native_branch_publication: false,
            branch_words: [None; 2],
        }
    }
}

/// Owner of every [`BlockLinks`]. Emitted code embeds their host addresses and
/// slots point at them, so each lives at a fixed address until the engine,
/// with its code cache, is dropped. They are allocated in chunks, so
/// translating a block does not allocate.
#[derive(Default)]
struct LinkArena {
    // Native helper calls embed pointers into these boxes. Any sibling
    // can execute the code after the translating worker has exited.
    decoded_blocks: Vec<Box<[Insn]>>,
    chunks: Vec<*mut [BlockLinks]>,
    /// Records handed out from the last chunk.
    used: usize,
}

const LINK_CHUNK: usize = 64;

// SAFETY: the chunks are plain heap allocations of `BlockLinks` records.
// Once an arena is shared, every access happens under its mutex, and the
// records themselves are only mutated by the engine that owns them while
// the scheduler runs one guest thread at a time; moving the arena between
// threads therefore moves no thread-bound state.
unsafe impl Send for LinkArena {}

/// Link records shared by guest engines: one [`LinkArena`] behind a lock.
/// Chunks live for the arena's life, so a record handed to an engine stays
/// valid while it holds it.
#[derive(Clone)]
struct SharedLinkArena {
    inner: std::sync::Arc<std::sync::Mutex<LinkArena>>,
}

impl SharedLinkArena {
    fn records(&self) -> std::sync::MutexGuard<'_, LinkArena> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn retain_operands(&self, operands: Option<Box<[Insn]>>) {
        if let Some(block) = operands {
            self.records().decoded_blocks.push(block);
        }
    }

    fn new() -> Self {
        Self {
            inner: std::sync::Arc::new(std::sync::Mutex::new(LinkArena::default())),
        }
    }

    fn allocate(&self, start: u64, native_branch_publication: bool) -> *mut BlockLinks {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .allocate(start, native_branch_publication)
    }

    fn finish_publication<T>(
        &self,
        links: *mut BlockLinks,
        publication: Result<T, JitError>,
    ) -> Result<T, ExitReason> {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .finish_publication(links, publication)
    }
}

impl SharedLinkArena {
    /// Test-only view of the arena's chunk count.
    #[cfg(test)]
    fn chunks_len(&self) -> usize {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .chunks
            .len()
    }

    /// Test-only view of the arena's record cursor.
    #[cfg(test)]
    fn used(&self) -> usize {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).used
    }
}

impl LinkArena {
    fn allocate(&mut self, start: u64, native_branch_publication: bool) -> *mut BlockLinks {
        if self.chunks.is_empty() || self.used == LINK_CHUNK {
            let chunk: Box<[BlockLinks]> = (0..LINK_CHUNK).map(|_| BlockLinks::vacant()).collect();
            self.chunks.push(Box::into_raw(chunk));
            self.used = 0;
        }
        let chunk = self.chunks[self.chunks.len() - 1];
        // SAFETY: `used` < LINK_CHUNK, so the record is inside the chunk,
        // and no other pointer to it has been handed out.
        unsafe {
            let links = chunk.cast::<BlockLinks>().add(self.used);
            (*links).target.start = start;
            (*links).native_branch_publication = native_branch_publication;
            self.used += 1;
            links
        }
    }

    /// Resolve a publication attempt. An error from the emitter comes before
    /// any native bytes are published, so no code can hold this tail record.
    /// Once the emitter succeeds, keep the record even if a later step fails.
    fn finish_publication<T>(
        &mut self,
        links: *mut BlockLinks,
        publication: Result<T, JitError>,
    ) -> Result<T, ExitReason> {
        publication.map_err(|_| {
            if !links.is_null() {
                let chunk = *self.chunks.last().expect("unpublished link chunk");
                let index = self.used - 1;
                // Allocation and publication lock separately. A sibling
                // may already own the tail, even in a later chunk. Leave
                // the unused slot in the arena until the epoch is retired.
                if links != chunk.cast::<BlockLinks>().wrapping_add(index) {
                    return ExitReason::JitCacheExhausted;
                }
                // SAFETY: Only the failed, unpublished tail is reclaimed.
                unsafe {
                    if index == 0 {
                        let chunk = self.chunks.pop().expect("tail link chunk");
                        drop(Box::from_raw(chunk));
                        self.used = if self.chunks.is_empty() {
                            0
                        } else {
                            LINK_CHUNK
                        };
                    } else {
                        *links = BlockLinks::vacant();
                        self.used = index;
                    }
                }
            }
            ExitReason::JitCacheExhausted
        })
    }
}

impl Drop for LinkArena {
    fn drop(&mut self) {
        for chunk in self.chunks.drain(..) {
            // SAFETY: each chunk came from `Box::into_raw` and is freed once.
            drop(unsafe { Box::from_raw(chunk) });
        }
    }
}

/// Pages are 4 KiB, the smallest x86-64 page; a store can only write
/// translated bytes on a page that holds some.
const CODE_PAGE_SHIFT: u32 = 12;

/// The guest pages that hold bytes of cached translations, as sorted,
/// disjoint and non-adjacent half-open runs of page numbers.
#[derive(Default)]
struct CodePages {
    runs: Vec<(u64, u64)>,
}

impl CodePages {
    /// Record the pages of `len` translated bytes from `start`. A range that
    /// would pass the end of the address space is clamped to its last page.
    fn insert(&mut self, start: u64, len: u64) {
        let Some(last_byte) = len.checked_sub(1) else {
            return;
        };
        let first = start >> CODE_PAGE_SHIFT;
        let end = (start.saturating_add(last_byte) >> CODE_PAGE_SHIFT) + 1;
        // Runs that overlap or touch [first, end) merge into one.
        let from = self.runs.partition_point(|&(_, run_end)| run_end < first);
        if self
            .runs
            .get(from)
            .is_some_and(|&(lo, hi)| lo <= first && end <= hi)
        {
            return;
        }
        let to = from + self.runs[from..].partition_point(|&(run_start, _)| run_start <= end);
        let merged = self.runs[from..to]
            .iter()
            .fold((first, end), |(low, high), &(run_start, run_end)| {
                (low.min(run_start), high.max(run_end))
            });
        self.runs.splice(from..to, [merged]);
    }

    /// Whether a store of `size` bytes at `address` touches any of `runs`.
    fn touches(runs: &[(u64, u64)], address: u64, size: u64) -> bool {
        let first = address >> CODE_PAGE_SHIFT;
        let last = address.saturating_add(size.saturating_sub(1)) >> CODE_PAGE_SHIFT;
        let index = runs.partition_point(|&(_, run_end)| run_end <= first);
        runs.get(index)
            .is_some_and(|&(run_start, _)| run_start <= last)
    }
}

/// FxHash-style multiply-shift hashing for block-cache keys.
///
/// `fx_mix` is the rustc-hash recurrence (rotate by 5, xor, multiply by an
/// odd seed); the slot index then takes the *top* bits of the product with
/// the Fibonacci multiplier. Taking low bits instead would cluster badly
/// here: guest block addresses are usually 16-byte aligned and sequential,
/// so their low bits vary slowly, while the top bits of a multiplied hash
/// change on every step. One multiply-shift replaces the SipHash13 pass
/// `HashMap` ran over every dispatcher lookup.
const FX_HASH_SEED: u64 = 0x51_7c_c1_b7_27_22_0a_95;
const FX_INDEX_MULTIPLIER: u64 = 0x9E37_79B9_7F4A_7C15;

#[inline]
fn fx_mix(hash: u64, value: u64) -> u64 {
    (hash.rotate_left(5) ^ value).wrapping_mul(FX_HASH_SEED)
}

#[inline]
fn fx_index(hash: u64, shift: u32) -> usize {
    hash.wrapping_mul(FX_INDEX_MULTIPLIER).wrapping_shr(shift) as usize
}

/// A block-cache key that can be FxHashed without allocation.
trait BlockCacheKey: Copy + PartialEq {
    fn fx_hash(self) -> u64;
}

impl BlockCacheKey for u64 {
    #[inline]
    fn fx_hash(self) -> u64 {
        fx_mix(0, self)
    }
}

impl BlockCacheKey for (u64, usize) {
    #[inline]
    fn fx_hash(self) -> u64 {
        fx_mix(fx_mix(0, self.0), self.1 as u64)
    }
}

enum BlockSlot<K, V> {
    Empty,
    Tombstone,
    Full(K, V),
}

/// Open-addressing hash map for the block caches: linear probing over a
/// power-of-two slot vector, grown at 3/4 occupancy (live entries plus
/// tombstones) and rehashed without tombstones. Keys are the small
/// `Copy` key types above, so probing costs one multiply-shift, one
/// compare per occupied slot, and no allocation on the hit path.
/// The dispatcher stamps a cache value carries: its hotness (`last_used`)
/// and the epoch its source was last verified in. They are mirrored in
/// atomics beside the value, so a probe can restamp them while holding the
/// slot table only shared; the engine keeps reading and writing the plain
/// fields of values it owns.
trait EntryStamps: Clone {
    fn stamps(&self) -> (u64, u64);
    fn set_stamps(&mut self, last_used: u64, verified_epoch: u64);
}

impl EntryStamps for CachedBlock {
    fn stamps(&self) -> (u64, u64) {
        (self.last_used, self.verified_epoch)
    }

    fn set_stamps(&mut self, last_used: u64, verified_epoch: u64) {
        self.last_used = last_used;
        self.verified_epoch = verified_epoch;
    }
}

#[cfg(test)]
impl EntryStamps for u64 {
    fn stamps(&self) -> (u64, u64) {
        (0, 0)
    }

    fn set_stamps(&mut self, _last_used: u64, _verified_epoch: u64) {}
}

/// A cache value with its dispatcher stamps in atomics. A probe that finds an
/// entry only needs to read and raise these words, so it can hold the slot
/// table shared instead of excluding every other guest thread.
struct Stamped<V> {
    value: V,
    last_used: AtomicU64,
    verified_epoch: AtomicU64,
}

impl<V: EntryStamps> Stamped<V> {
    fn new(value: V) -> Self {
        let (last_used, verified_epoch) = value.stamps();
        Self {
            value,
            last_used: AtomicU64::new(last_used),
            verified_epoch: AtomicU64::new(verified_epoch),
        }
    }

    /// Record a selection at `stamp`, and, when `epoch` is given, that the
    /// source was just verified in it. Stamps only grow: a delayed restamp
    /// must not make a hot block look cold, or a verified one look
    /// unverified, after a sibling already stamped it.
    fn restamp(&self, stamp: u64, epoch: Option<u64>) {
        // Siblings have independent access counters. A slower counter can
        // trail for many selections. Avoid taking write ownership of the
        // cache line in that case; a racing increase still wins via fetch_max.
        if stamp > self.last_used.load(Ordering::Relaxed) {
            self.last_used.fetch_max(stamp, Ordering::Relaxed);
        }
        if let Some(epoch) = epoch {
            // Release publishes the source comparison this stamp credits.
            self.verified_epoch.fetch_max(epoch, Ordering::Release);
        }
    }

    fn into_value(mut self) -> V {
        let last_used = self.last_used.load(Ordering::Relaxed);
        let verified_epoch = self.verified_epoch.load(Ordering::Acquire);
        self.value.set_stamps(last_used, verified_epoch);
        self.value
    }
}

impl<V: EntryStamps + Clone> Stamped<V> {
    fn merged(&self) -> V {
        let mut value = self.value.clone();
        value.set_stamps(
            self.last_used.load(Ordering::Relaxed),
            self.verified_epoch.load(Ordering::Acquire),
        );
        value
    }
}

const CACHE_SHARDS: usize = 16;
type CacheTable<K, V> = BlockCacheMap<K, Stamped<V>>;

// Separate the reader counters so probes of unrelated shards don't write
// the same cache line.
#[repr(align(128))]
struct CacheShard<K, V>(std::sync::RwLock<CacheTable<K, V>>);

/// A block cache shareable by concurrently running guest engines.
///
/// Each slot table sits behind an `RwLock`: structural changes (insert,
/// growth, eviction) take it exclusively, while a dispatcher probe of an
/// existing entry takes it shared and restamps that entry's atomics. A
/// translation is published exactly once per key - a second inserter
/// receives the first entry instead of replacing it, so two threads never
/// execute different code for the same guest block. Values are cloned out;
/// the map keeps its own copy.
struct SharedBlockCache<K, V> {
    inner: std::sync::Arc<[CacheShard<K, V>; CACHE_SHARDS]>,
}

impl<K, V> Clone for SharedBlockCache<K, V> {
    fn clone(&self) -> Self {
        Self {
            inner: std::sync::Arc::clone(&self.inner),
        }
    }
}

impl<K: BlockCacheKey, V> SharedBlockCache<K, V> {
    fn new() -> Self {
        Self {
            inner: std::sync::Arc::new(std::array::from_fn(|_| {
                CacheShard(std::sync::RwLock::new(BlockCacheMap::new()))
            })),
        }
    }

    #[inline]
    fn shard(&self, key: &K) -> &std::sync::RwLock<CacheTable<K, V>> {
        self.shard_for_hash(key.fx_hash())
    }

    #[inline]
    fn shard_for_hash(&self, hash: u64) -> &std::sync::RwLock<CacheTable<K, V>> {
        // Use the high bits before fx_index's second multiplication. Using
        // the table index itself would cluster every shard's linear probes.
        let index = hash >> (64 - CACHE_SHARDS.ilog2());
        &self.inner[index as usize].0
    }

    // Whole-cache operations acquire every shard in ascending order and
    // keep the guards together, preserving a single snapshot across keys.
    fn read_all(&self) -> [std::sync::RwLockReadGuard<'_, CacheTable<K, V>>; CACHE_SHARDS] {
        self.inner
            .each_ref()
            .map(|s| s.0.read().unwrap_or_else(|e| e.into_inner()))
    }

    fn write_all(&self) -> [std::sync::RwLockWriteGuard<'_, CacheTable<K, V>>; CACHE_SHARDS] {
        self.inner
            .each_ref()
            .map(|s| s.0.write().unwrap_or_else(|e| e.into_inner()))
    }

    fn len(&self) -> usize {
        self.read_all().iter().map(|map| map.len()).sum()
    }
}

impl<K: BlockCacheKey, V: EntryStamps> SharedBlockCache<K, V> {
    fn get(&self, key: &K) -> Option<V>
    where
        V: Clone,
    {
        self.shard(key)
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(key)
            .map(Stamped::merged)
    }

    /// Insert `value` for `key` unless another thread already did; returns
    /// the entry that is now published (the first inserter's value wins).
    fn insert_if_absent(&self, key: K, value: V) -> V
    where
        V: Clone,
    {
        let mut map = self.shard(&key).write().unwrap_or_else(|e| e.into_inner());
        match map.get(&key) {
            Some(existing) => existing.merged(),
            None => {
                map.insert(key, Stamped::new(value.clone()));
                value
            }
        }
    }

    fn is_empty(&self) -> bool {
        self.read_all().iter().all(|map| map.is_empty())
    }

    fn contains_key(&self, key: &K) -> bool {
        self.shard(key)
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .contains_key(key)
    }

    /// Run `f` on the entry for `key` under a shared lock; `None` when the
    /// key is absent. A probe only restamps the entry's atomics, so this
    /// never excludes other readers. The closure must not call back into
    /// the cache.
    #[inline]
    fn with_entry<R>(
        &self,
        key: &K,
        hint: Option<usize>,
        f: impl FnOnce(usize, &Stamped<V>) -> R,
    ) -> Option<R> {
        let hash = key.fx_hash();
        let table = self
            .shard_for_hash(hash)
            .read()
            .unwrap_or_else(|e| e.into_inner());
        let (index, entry) = table.locate_hashed(key, hash, hint)?;
        Some(f(index, entry))
    }

    fn insert(&self, key: K, value: V) -> Option<V> {
        self.shard(&key)
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .insert(key, Stamped::new(value))
            .map(Stamped::into_value)
    }

    fn clear(&self) {
        for map in &mut self.write_all() {
            map.clear();
        }
    }

    fn shrink_to_fit(&self) {
        for map in &mut self.write_all() {
            map.shrink_to_fit();
        }
    }

    /// Visit every value under a shared lock (read-only; hot-block stats).
    fn for_each(&self, mut f: impl FnMut(&V)) {
        for map in &self.read_all() {
            for entry in map.values() {
                f(&entry.value);
            }
        }
    }

    /// Take every entry out, leaving the cache empty. The atomics are folded
    /// back into the values first, so a caller ranking survivors sees every
    /// restamp a probe recorded.
    fn drain_entries(&self) -> Vec<(K, V)> {
        let mut maps = self.write_all();
        let mut entries = Vec::with_capacity(maps.iter().map(|map| map.len()).sum());
        for map in &mut maps {
            let mut old = std::mem::replace(&mut **map, BlockCacheMap::new());
            entries.extend(
                old.drain_entries()
                    .into_iter()
                    .map(|(key, entry)| (key, entry.into_value())),
            );
        }
        entries
    }
}

struct BlockCacheMap<K, V> {
    slots: Vec<BlockSlot<K, V>>,
    /// `64 - log2(slots.len())` while the table is non-empty.
    shift: u32,
    len: usize,
    tombstones: usize,
}

impl<K: BlockCacheKey, V> BlockCacheMap<K, V> {
    fn new() -> Self {
        Self {
            slots: Vec::new(),
            shift: 0,
            len: 0,
            tombstones: 0,
        }
    }

    fn len(&self) -> usize {
        self.len
    }

    fn is_empty(&self) -> bool {
        self.len == 0
    }

    #[inline]
    fn locate(&self, key: &K, hint: Option<usize>) -> Option<(usize, &V)> {
        self.locate_hashed(key, key.fx_hash(), hint)
    }

    #[inline]
    fn locate_hashed(&self, key: &K, hash: u64, hint: Option<usize>) -> Option<(usize, &V)> {
        // A verifier releases the shard while reading guest memory. Reuse
        // its probe position only if the current table still agrees.
        if let Some(index) = hint
            && let Some(BlockSlot::Full(existing, value)) = self.slots.get(index)
            && existing == key
        {
            return Some((index, value));
        }
        if self.slots.is_empty() {
            return None;
        }
        let mask = self.slots.len() - 1;
        let mut index = fx_index(hash, self.shift);
        loop {
            match &self.slots[index] {
                BlockSlot::Empty => return None,
                BlockSlot::Tombstone => {}
                BlockSlot::Full(existing, value) if existing == key => return Some((index, value)),
                BlockSlot::Full(..) => {}
            }
            index = (index + 1) & mask;
        }
    }

    fn get(&self, key: &K) -> Option<&V> {
        self.locate(key, None).map(|(_, value)| value)
    }

    fn get_mut(&mut self, key: &K) -> Option<&mut V> {
        let (index, _) = self.locate(key, None)?;
        match &mut self.slots[index] {
            BlockSlot::Full(_, value) => Some(value),
            _ => unreachable!("locate only returns a matching full slot"),
        }
    }

    fn contains_key(&self, key: &K) -> bool {
        self.get(key).is_some()
    }

    /// Insert `value`, replacing any previous entry for `key` and returning
    /// its old value.
    fn insert(&mut self, key: K, value: V) -> Option<V> {
        if self.slots.is_empty() || (self.len + self.tombstones + 1) * 4 > self.slots.len() * 3 {
            self.grow();
        }
        let hash = key.fx_hash();
        let mask = self.slots.len() - 1;
        let mut index = fx_index(hash, self.shift);
        let mut first_tombstone = None;
        loop {
            match &self.slots[index] {
                BlockSlot::Empty => {
                    let target = first_tombstone.unwrap_or(index);
                    if first_tombstone.is_some() {
                        self.tombstones -= 1;
                    }
                    self.slots[target] = BlockSlot::Full(key, value);
                    self.len += 1;
                    return None;
                }
                BlockSlot::Tombstone => {
                    if first_tombstone.is_none() {
                        first_tombstone = Some(index);
                    }
                }
                BlockSlot::Full(existing, _) if *existing == key => {
                    let old =
                        std::mem::replace(&mut self.slots[index], BlockSlot::Full(key, value));
                    return match old {
                        BlockSlot::Full(_, old_value) => Some(old_value),
                        _ => unreachable!("slot matched as full above"),
                    };
                }
                BlockSlot::Full(..) => {}
            }
            index = (index + 1) & mask;
        }
    }

    fn remove(&mut self, key: &K) -> Option<V> {
        let (index, _) = self.locate(key, None)?;
        let old = std::mem::replace(&mut self.slots[index], BlockSlot::Tombstone);
        self.len -= 1;
        self.tombstones += 1;
        match old {
            BlockSlot::Full(_, value) => Some(value),
            _ => unreachable!("locate only returns a matching full slot"),
        }
    }

    fn clear(&mut self) {
        for slot in &mut self.slots {
            *slot = BlockSlot::Empty;
        }
        self.len = 0;
        self.tombstones = 0;
    }

    fn shrink_to_fit(&mut self) {
        if self.len == 0 {
            self.slots = Vec::new();
            self.shift = 0;
            self.tombstones = 0;
            return;
        }
        let mut capacity = 32;
        while self.len * 2 > capacity {
            capacity *= 2;
        }
        if capacity < self.slots.len() || self.tombstones > 0 {
            self.rehash(capacity);
        }
    }

    fn values(&self) -> impl Iterator<Item = &V> {
        self.slots.iter().filter_map(|slot| match slot {
            BlockSlot::Full(_, value) => Some(value),
            _ => None,
        })
    }

    /// Take every entry out, leaving the allocated slots behind for reuse.
    /// Used by JIT-cache compaction to rank and replay survivors.
    fn drain_entries(&mut self) -> Vec<(K, V)> {
        let mut entries = Vec::with_capacity(self.len);
        for slot in &mut self.slots {
            if let BlockSlot::Full(key, value) = std::mem::replace(slot, BlockSlot::Empty) {
                entries.push((key, value));
            }
        }
        self.len = 0;
        self.tombstones = 0;
        entries
    }

    fn grow(&mut self) {
        let mut capacity = if self.slots.is_empty() {
            32
        } else {
            self.slots.len() * 2
        };
        while (self.len + 1) * 4 > capacity * 3 {
            capacity *= 2;
        }
        self.rehash(capacity);
    }

    fn rehash(&mut self, capacity: usize) {
        debug_assert!(capacity.is_power_of_two() && capacity > 0);
        let shift = 64 - capacity.trailing_zeros();
        let mut slots: Vec<BlockSlot<K, V>> = (0..capacity).map(|_| BlockSlot::Empty).collect();
        let mask = capacity - 1;
        for slot in std::mem::take(&mut self.slots) {
            if let BlockSlot::Full(key, value) = slot {
                let mut index = fx_index(key.fx_hash(), shift);
                while matches!(slots[index], BlockSlot::Full(..)) {
                    index = (index + 1) & mask;
                }
                slots[index] = BlockSlot::Full(key, value);
            }
        }
        self.slots = slots;
        self.shift = shift;
        self.tombstones = 0;
    }
}

impl<K: BlockCacheKey, V> std::ops::Index<&K> for BlockCacheMap<K, V> {
    type Output = V;

    fn index(&self, key: &K) -> &V {
        // Mirrors `HashMap`'s indexing contract, which existing callers
        // (and tests) rely on.
        match self.get(key) {
            Some(value) => value,
            None => panic!("no entry found for key"),
        }
    }
}

/// A translated block and the guest bytes it was translated from.
///
/// A cached block is only valid while those bytes are still executable at the
/// same address. Guest stores into code (Intel SDM Vol. 3A 11.6) and a different
/// address space at the same address both change them.
// SAFETY: a cached block is plain owned data plus two pointers into
// process-shared arenas: `code` into the SharedCodeArena (immutable once
// published) and `links` into the SharedLinkArena (records mutated only
// under its lock, by the one engine the scheduler runs at a time). The
// cache lock orders every map access, and block fields are only touched
// under it; no thread-bound state is stored in a block.
unsafe impl Send for CachedBlock {}

// SAFETY: shared access through the cache's read lock only reads a block's
// plain fields or clones its `Arc` source; the dispatcher stamps live in the
// atomics of the surrounding `Stamped` entry, never in the block itself, and
// the pointees are as described above (immutable code, link records owned by
// their arena). No `&CachedBlock` is used to mutate a block.
unsafe impl Sync for CachedBlock {}

#[derive(Clone)]
struct CachedBlock {
    code: *const u8,
    start: u64,
    /// Guest bytes this translation was decoded from. Shared, so a probe can
    /// snapshot the entry under the cache lock and compare the bytes after
    /// releasing it without copying them.
    source: std::sync::Arc<[u8]>,
    /// Link records of a full block; null for a budget-limited one.
    links: *mut BlockLinks,
    /// Native bytes emitted for this translation, for hot-block reporting.
    native_bytes: usize,
    /// The engine epoch in which `source` was last proven to still be the
    /// guest bytes at `start`: at translation time, or by a dispatcher
    /// source comparison. While the engine epoch is unchanged, every writer
    /// that could change guest bytes (a store into a code page, the shared
    /// semantics, a service call, a fault dispatch, the host between runs)
    /// advances the epoch first, so the dispatcher may skip re-comparing —
    /// exactly the trust the direct-link stubs already place in a verified
    /// epoch. [`RETIRED_EPOCH`] means "unverified": the next dispatcher
    /// selection must compare before use.
    verified_epoch: u64,
    /// Dispatcher access stamp of the last selection (monotonic engine
    /// counter). Approximate LRU: links followed inside a native chain do
    /// not stamp their targets, but every slice re-enters through the
    /// dispatcher, so a block in a hot loop is re-stamped at least once per
    /// slice. Used only to choose compaction victims.
    last_used: u64,
}

/// One decoded basic block and exactly the guest bytes its decoder consumed.
struct DecodedBlock {
    next_rip: u64,
    source: Box<[u8]>,
}

/// Result of translating decoded instructions into ARM64 words.
///
/// The same emission path serves a cold translation and the fresh translation
/// that validates a persistent-cache entry. Validation passes no link records,
/// so it rejects any entry whose words would require host addresses.
struct EmittedWords {
    /// Word offset of the first guest instruction, for a link target body.
    body: usize,
    /// Whether every emitted word is free of host pointers and direct links.
    portable: bool,
    /// Exact-length storage whose instruction addresses are used by helpers.
    helper_insns: Option<Box<[Insn]>>,
}

/// A block the dispatcher selected: its entry point, link records and the
/// identity and translation sizes needed by optional profiling.
struct SelectedBlock {
    code: *const u8,
    links: *mut BlockLinks,
    key: (u64, usize),
    source_len: usize,
    native_bytes: usize,
}

impl CachedBlock {
    fn is_current(&self, memory: &GuestMemory) -> bool {
        // Resolve permissions and compare in one lookup. Split spans and
        // execute-only mappings still use the instruction fetch path.
        const MAX_SOURCE_LEN: usize = MAX_BLOCK_INSTRUCTIONS * MAX_INSTRUCTION_LEN;
        if let Some(matches) =
            memory.contiguous_code_matches::<MAX_SOURCE_LEN>(self.start, &self.source)
        {
            return matches;
        }

        self.source.iter().enumerate().all(|(offset, &byte)| {
            let address = self.start.wrapping_add(offset as u64);
            matches!(memory.fetch_instruction_byte(address), Ok(current) if current == byte)
        })
    }
}

/// What one dispatcher probe of a cached block found.
enum BlockProbe {
    /// The source still matches guest memory, or the entry's verification
    /// epoch already proved it unchanged. The entry was restamped.
    Hit {
        code: *const u8,
        links: *mut BlockLinks,
        source_len: usize,
        native_bytes: usize,
        /// Whether this probe compared the source bytes.
        compared: bool,
    },
    /// The entry exists but its source no longer matches guest memory.
    Stale { links: *mut BlockLinks },
}

/// Stamp a link target's epoch after a probe re-verified its source.
///
/// The exit stub reads this word with an ordinary load while it may run on a
/// sibling thread, and the dispatcher retires it (`RETIRED_EPOCH`) with a
/// release store before rewriting the body, so the stamp goes through the
/// same atomic word. It must never resurrect a retired target or lower a
/// newer epoch: a plain store could put a live epoch back after a retirement,
/// letting a stub follow a body that is being rewritten for another epoch.
///
/// A release store orders the source verification before the epoch becomes
/// visible. Reference: <https://doc.rust-lang.org/std/sync/atomic/enum.Ordering.html>;
/// AArch64 memory model: <https://developer.arm.com/documentation/100941/latest/>.
fn stamp_link_epoch(target: *mut LinkTarget, epoch: u64) {
    let word = DbtEngine::link_word(DbtEngine::link_epoch_word(target));
    let mut current = DbtEngine::load_link_epoch(target);
    loop {
        if current == RETIRED_EPOCH || current >= epoch {
            return;
        }
        // SAFETY: `word` is the target's 8-byte aligned epoch field in the
        // link arena, which outlives every engine that can reach it; all
        // Rust-side accesses go through `AtomicU64`.
        match unsafe {
            (*word).compare_exchange(
                current,
                epoch,
                std::sync::atomic::Ordering::Release,
                std::sync::atomic::Ordering::Acquire,
            )
        } {
            Ok(_) => return,
            Err(observed) => current = observed,
        }
    }
}

/// Engine-local positions for recurring full blocks. Keep no references to
/// movable entries or executable code. Even after a drain or rehash the
/// position is only a suggestion to `locate_hashed` under the shard lock.
const SELECTION_HINTS: usize = 256;
struct SelectionHints(Box<[(u64, Option<usize>)]>);

impl Default for SelectionHints {
    fn default() -> Self {
        Self(vec![(0, None); SELECTION_HINTS].into_boxed_slice())
    }
}

impl SelectionHints {
    #[inline]
    fn slot(&mut self, rip: u64) -> &mut Option<usize> {
        // Fold in the page number so equal offsets on different pages spread out.
        let index = (rip ^ (rip >> CODE_PAGE_SHIFT)) as usize & (SELECTION_HINTS - 1);
        let hint = &mut self.0[index];
        if hint.0 != rip {
            *hint = (rip, None);
        }
        &mut hint.1
    }
}

#[inline]
fn probe_block<K: BlockCacheKey>(
    cache: &SharedBlockCache<K, CachedBlock>,
    key: &K,
    memory: &GuestMemory,
    epoch: u64,
    stamp: u64,
) -> Option<BlockProbe> {
    probe_with_hint(cache, key, memory, epoch, stamp, &mut None)
}

enum ProbeStep {
    Settled(BlockProbe),
    Check(usize, CachedBlock),
}

impl SharedBlockCache<u64, CachedBlock> {
    /// A sole owner can update stamps in place. A sibling, stale position
    /// or non-image comparison goes through the ordinary shared probe.
    #[inline]
    fn probe_selection(
        &mut self,
        rip: u64,
        memory: &GuestMemory,
        epoch: u64,
        stamp: u64,
        hint: &mut Option<usize>,
    ) -> Option<BlockProbe> {
        if let Some(index) = *hint
            // Avoid get_mut's atomic weak-count lock on every shared hit.
            // The count is only a hint; get_mut still proves uniqueness.
            && std::sync::Arc::strong_count(&self.inner) == 1
            && let Some(shards) = std::sync::Arc::get_mut(&mut self.inner)
        {
            let shard = rip.fx_hash() >> (64 - CACHE_SHARDS.ilog2());
            let table = shards[shard as usize]
                .0
                .get_mut()
                .unwrap_or_else(|e| e.into_inner());
            if let Some(BlockSlot::Full(key, entry)) = table.slots.get_mut(index)
                && *key == rip
            {
                let block = &entry.value;
                let verified = entry.verified_epoch.get_mut();
                let fresh = epoch != RETIRED_EPOCH && *verified == epoch;
                if fresh || memory.hot_image_code_matches(block.start, &block.source) == Some(true)
                {
                    let used = entry.last_used.get_mut();
                    *used = (*used).max(stamp);
                    *verified = (*verified).max(epoch);
                    if !block.links.is_null() {
                        // SAFETY: the matching entry remains published under exclusive access.
                        let target = unsafe { std::ptr::addr_of_mut!((*block.links).target) };
                        stamp_link_epoch(target, epoch);
                    }
                    return Some(BlockProbe::Hit {
                        code: block.code,
                        links: block.links,
                        source_len: block.source.len(),
                        native_bytes: block.native_bytes,
                        compared: !fresh,
                    });
                }
            }
        }
        probe_with_hint(self, &rip, memory, epoch, stamp, hint)
    }
}

/// Probe `key` in `cache` for the dispatcher.
///
/// One shared pass settles a fresh or directly verified entry: it restamps the
/// entry and its link target and takes the returned fields, without cloning
/// the entry or releasing the lock. Restamping only raises atomics, so the
/// pass never excludes other guest threads. Otherwise the pass snapshots the
/// entry, its source is compared against guest memory with the lock released
/// (the comparison is pure and idempotent, and can walk a lot of guest
/// memory), and the shared lock is taken again only to restamp the exact
/// entry that was checked. A concurrent replacement in between makes the
/// probe retry on the now-published entry, so a verification is never
/// credited to a different translation. Returns `None` on a miss.
#[inline]
fn probe_with_hint<K: BlockCacheKey>(
    cache: &SharedBlockCache<K, CachedBlock>,
    key: &K,
    memory: &GuestMemory,
    epoch: u64,
    stamp: u64,
    hint: &mut Option<usize>,
) -> Option<BlockProbe> {
    loop {
        let step = cache.with_entry(key, *hint, |index, entry| {
            if *hint != Some(index) {
                *hint = Some(index);
            }
            let block = &entry.value;
            // Epoch 0 is RETIRED_EPOCH, never a live epoch: a block stamped 0
            // must still pay the comparison.
            let verified = entry.verified_epoch.load(Ordering::Acquire);
            let fresh = epoch != RETIRED_EPOCH && verified == epoch;
            if !fresh {
                match memory.hot_image_code_matches(block.start, &block.source) {
                    None => return ProbeStep::Check(index, block.clone()),
                    Some(false) => {
                        entry.restamp(stamp, None);
                        return ProbeStep::Settled(BlockProbe::Stale { links: block.links });
                    }
                    Some(true) => {}
                }
            }
            // A newer sibling stamp still requires our byte comparison, but
            // fetch_max cannot advance it. Avoid taking write ownership.
            entry.restamp(stamp, (verified < epoch).then_some(epoch));
            if !block.links.is_null() {
                // SAFETY: the link record belongs to the shared arena and
                // this entry is still published. The stamp is an atomic
                // release publication that never resurrects a retired
                // target, so a concurrent retire or republish wins.
                let target = unsafe { std::ptr::addr_of_mut!((*block.links).target) };
                stamp_link_epoch(target, epoch);
            }
            ProbeStep::Settled(BlockProbe::Hit {
                code: block.code,
                links: block.links,
                source_len: block.source.len(),
                native_bytes: block.native_bytes,
                compared: !fresh,
            })
        })?;
        let (index, cached) = match step {
            ProbeStep::Settled(probe) => return Some(probe),
            ProbeStep::Check(index, cached) => (index, cached),
        };
        if let Some(result) = verify_snapshot(cache, key, index, cached, memory, epoch, stamp) {
            return Some(result);
        }
    }
}

// None means publication changed during verification: retry the current entry.
#[inline]
fn verify_snapshot<K: BlockCacheKey>(
    cache: &SharedBlockCache<K, CachedBlock>,
    key: &K,
    index: usize,
    cached: CachedBlock,
    memory: &GuestMemory,
    epoch: u64,
    stamp: u64,
) -> Option<BlockProbe> {
    let current = cached.is_current(memory);
    cache.with_entry(key, Some(index), |_, entry| {
        let block = &entry.value;
        if block.code != cached.code || !std::sync::Arc::ptr_eq(&block.source, &cached.source) {
            return None;
        }
        entry.restamp(stamp, current.then_some(epoch));
        if !current {
            return Some(BlockProbe::Stale { links: block.links });
        }
        if !block.links.is_null() {
            // SAFETY: the matching entry is still published under the shard lock.
            let target = unsafe { std::ptr::addr_of_mut!((*block.links).target) };
            stamp_link_epoch(target, epoch);
        }
        Some(BlockProbe::Hit {
            code: block.code,
            links: block.links,
            source_len: block.source.len(),
            native_bytes: block.native_bytes,
            compared: true,
        })
    })?
}

#[cfg(test)]
mod shared_block_cache_tests {
    use super::*;

    fn cached_block(start: u64, source: &[u8]) -> CachedBlock {
        CachedBlock {
            // Never dereferenced by the cache tests.
            code: start as *const u8,
            start,
            source: source.into(),
            links: std::ptr::null_mut(),
            native_bytes: source.len() * 4,
            verified_epoch: RETIRED_EPOCH,
            last_used: 0,
        }
    }

    #[test]
    fn hinted_selection_tracks_sibling_publication_and_drop() {
        let mut cache = SharedBlockCache::new();
        let mut memory = GuestMemory::new();
        let rip = 0x1000u64;
        memory
            .map_region_with_data(rip, 1, MemoryPermissions::READ_WRITE_EXECUTE, &[0x90])
            .unwrap();
        cache.insert(rip, cached_block(rip, &[0x90]));
        let mut hint = None;
        assert!(matches!(
            cache.probe_selection(rip, &memory, 7, 1, &mut hint),
            Some(BlockProbe::Hit { compared: true, .. })
        ));
        assert!(hint.is_some());
        let sibling = cache.clone();
        assert!(matches!(
            cache.probe_selection(rip, &memory, 7, 2, &mut hint),
            Some(BlockProbe::Hit {
                compared: false,
                ..
            })
        ));
        assert_eq!(sibling.get(&rip).unwrap().stamps(), (2, 7));
        sibling.insert(rip, cached_block(rip, &[0xcc]));
        assert!(matches!(
            cache.probe_selection(rip, &memory, 7, 3, &mut hint),
            Some(BlockProbe::Stale { .. })
        ));
        sibling.insert(rip, cached_block(rip, &[0x90]));
        drop(sibling);
        assert!(matches!(
            cache.probe_selection(rip, &memory, 8, 4, &mut hint),
            Some(BlockProbe::Hit { compared: true, .. })
        ));
        assert_eq!(cache.get(&rip).unwrap().stamps(), (4, 8));
    }

    #[test]
    fn recurring_selection_rechecks_replaced_and_drained_slots() {
        let mut hints = SelectionHints::default();
        let cache = SharedBlockCache::new();
        let sibling = cache.clone();
        let mut memory = GuestMemory::new();
        let rip = 0x1000u64;
        memory
            .map_region_with_data(rip, 1, MemoryPermissions::READ_WRITE_EXECUTE, &[0x90])
            .unwrap();
        cache.insert(rip, cached_block(rip, &[0x90]));
        let mut select = |stamp| probe_with_hint(&cache, &rip, &memory, 7, stamp, hints.slot(rip));
        assert!(matches!(
            select(1),
            Some(BlockProbe::Hit { compared: true, .. })
        ));
        assert!(matches!(
            select(2),
            Some(BlockProbe::Hit {
                compared: false,
                ..
            })
        ));
        assert_eq!(cache.get(&rip).unwrap().stamps(), (2, 7));
        sibling.insert(rip, cached_block(rip, &[0xcc]));
        assert!(matches!(select(3), Some(BlockProbe::Stale { .. })));
        assert_eq!(sibling.drain_entries()[0].1.stamps(), (3, RETIRED_EPOCH));
        assert!(select(4).is_none());
        assert!(hints.slot(rip).is_some());
        assert!(hints.slot(rip + SELECTION_HINTS as u64).is_none());
    }

    #[test]
    fn selection_hashes_each_budget_key_once_even_with_a_stale_hint() {
        #[derive(Clone, Copy, PartialEq)]
        struct Key(u64, usize);
        static HASHES: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        impl BlockCacheKey for Key {
            fn fx_hash(self) -> u64 {
                HASHES.fetch_add(1, Ordering::Relaxed);
                // Force both budgets into the same probe chain.
                self.0.fx_hash()
            }
        }

        let cache = SharedBlockCache::new();
        cache.insert(Key(4096, 1), 11u64);
        cache.insert(Key(4096, 2), 22u64);
        HASHES.store(0, Ordering::Relaxed);
        let slot = cache.with_entry(&Key(4096, 1), None, |slot, _| slot);
        assert!(slot.is_some());
        assert_eq!(HASHES.load(Ordering::Relaxed), 1);
        let value = cache.with_entry(&Key(4096, 2), slot, |_, entry| entry.value);
        assert_eq!(value, Some(22));
        assert_eq!(HASHES.load(Ordering::Relaxed), 2);
    }

    #[test]
    fn independent_shards_and_whole_cache_operations() {
        let cache = SharedBlockCache::<(u64, usize), u64>::new();
        let keys: Vec<_> = (0..256u64)
            .map(|i| (i << 12, 1 + i as usize % 64))
            .collect();
        for (i, &key) in keys.iter().enumerate() {
            cache.insert(key, i as u64);
        }
        let first = cache.shard(&keys[0]);
        let other = keys
            .iter()
            .find(|key| !std::ptr::eq(first, cache.shard(key)))
            .unwrap();
        {
            let _guard = first.write().unwrap();
            assert!(cache.shard(other).try_read().is_ok());
        }
        cache.shrink_to_fit();
        assert_eq!(cache.len(), keys.len());
        let mut seen = Vec::new();
        cache.for_each(|&value| seen.push(value));
        seen.sort_unstable();
        assert_eq!(seen, (0..256).collect::<Vec<u64>>());
        let mut drained = cache.drain_entries();
        drained.sort_by_key(|&(_, value)| value);
        assert_eq!(
            drained,
            keys.iter().copied().zip(0u64..).collect::<Vec<_>>()
        );
        assert!(cache.is_empty());
        for key in keys {
            assert_eq!(cache.insert_if_absent(key, 42), 42);
            assert!(cache.contains_key(&key));
        }
        cache.clear();
        assert_eq!(cache.len(), 0);
    }

    #[test]
    fn one_translation_per_key_under_contention() {
        let cache: SharedBlockCache<u64, u64> = SharedBlockCache::new();
        let mut handles = Vec::new();
        for thread in 0..8u64 {
            let cache = cache.clone();
            handles.push(std::thread::spawn(move || {
                let mut seen = Vec::new();
                for key in 0..64u64 {
                    // Each thread offers its own value; the published one
                    // must be identical for every thread.
                    seen.push((key, cache.insert_if_absent(key, thread * 1000 + key)));
                }
                seen
            }));
        }
        let mut published: std::collections::BTreeMap<u64, u64> = std::collections::BTreeMap::new();
        for handle in handles {
            for (key, value) in handle.join().unwrap() {
                published
                    .entry(key)
                    .and_modify(|first| {
                        assert_eq!(*first, value, "key {key} published twice differently")
                    })
                    .or_insert(value);
            }
        }
        assert_eq!(published.len(), 64);
        assert_eq!(cache.len(), 64);
        for (key, value) in published {
            assert_eq!(cache.get(&key), Some(value));
        }
    }

    #[test]
    fn stale_snapshot_cannot_stamp_a_replacement_at_the_same_code_address() {
        let mut memory = GuestMemory::new();
        memory
            .map_region_with_data(0x1000, 1, MemoryPermissions::READ_EXECUTE, &[0x90])
            .unwrap();
        let cache = SharedBlockCache::<u64, CachedBlock>::new();
        let old = cached_block(0x1000, &[0x90]);
        cache.insert(0x1000, old.clone());
        let index = cache.with_entry(&0x1000, None, |i, _| i).unwrap();
        cache.insert(0x1000, cached_block(0x1000, &[0xcc]));
        let before = cache.get(&0x1000).unwrap().stamps();
        assert!(verify_snapshot(&cache, &0x1000, index, old, &memory, 9, 22).is_none());
        assert_eq!(cache.get(&0x1000).unwrap().stamps(), before);
    }

    #[test]
    fn hinted_image_hit_rechecks_replacement_in_a_new_epoch() {
        let rip = 0x1000u64;
        let image = |byte| {
            let mut memory = GuestMemory::new();
            memory
                .map_region_with_data(rip, 1, MemoryPermissions::READ_EXECUTE, &[byte])
                .unwrap();
            memory
        };
        let mut cache = SharedBlockCache::new();
        cache.insert(rip, cached_block(rip, &[0x90]));
        let mut hints = SelectionHints::default();
        let hint = hints.slot(rip);
        assert!(matches!(
            cache.probe_selection(rip, &image(0x90), 1, 1, hint),
            Some(BlockProbe::Hit { compared: true, .. })
        ));
        assert!(matches!(
            cache.probe_selection(rip, &image(0xcc), 2, 2, hint),
            Some(BlockProbe::Stale { .. })
        ));
        assert_eq!(cache.get(&rip).unwrap().stamps(), (2, 1));
    }

    #[test]
    fn older_epoch_rechecks_image_without_replacing_newer_stamp() {
        let mut memory = GuestMemory::new();
        memory
            .map_region_with_data(0x1000, 1, MemoryPermissions::READ_EXECUTE, &[0x90])
            .unwrap();
        let cache = SharedBlockCache::<u64, CachedBlock>::new();
        let mut block = cached_block(0x1000, &[0x90]);
        block.verified_epoch = 12;
        cache.insert(0x1000, block);
        assert!(matches!(
            probe_block(&cache, &0x1000, &memory, 8, 100),
            Some(BlockProbe::Hit { compared: true, .. })
        ));
        assert_eq!(cache.get(&0x1000).unwrap().stamps(), (100, 12));
    }

    #[test]
    fn trailing_sibling_stamp_still_verifies_new_epoch() {
        let mut memory = GuestMemory::new();
        memory
            .map_region_with_data(0x1000, 1, MemoryPermissions::READ_WRITE_EXECUTE, &[0x90])
            .unwrap();
        let cache = SharedBlockCache::<u64, CachedBlock>::new();
        let mut block = cached_block(0x1000, &[0x90]);
        block.last_used = 100;
        block.verified_epoch = 7;
        cache.insert(0x1000, block);
        let sibling = cache.clone();
        drop(cache);

        assert!(matches!(
            probe_block(&sibling, &0x1000, &memory, 8, 1),
            Some(BlockProbe::Hit { compared: true, .. })
        ));
        assert_eq!(sibling.get(&0x1000).unwrap().stamps(), (100, 8));
        memory.write_bytes(0x1000, &[0xcc]).unwrap();
        assert!(matches!(
            probe_block(&sibling, &0x1000, &memory, 9, 2),
            Some(BlockProbe::Stale { .. })
        ));
        assert_eq!(sibling.get(&0x1000).unwrap().stamps(), (100, 8));
    }

    #[test]
    fn equal_access_stamp_does_not_suppress_epoch_publication() {
        let entry = Stamped::new(cached_block(0x1000, &[0x90]));
        entry.restamp(12, Some(7));
        entry.restamp(12, Some(8));
        assert_eq!(entry.merged().stamps(), (12, 8));
        entry.restamp(13, Some(7));
        assert_eq!(entry.into_value().stamps(), (13, 8));
    }

    #[test]
    fn probe_compares_once_per_epoch_and_restamps_the_same_entry() {
        let mut memory = GuestMemory::new();
        memory
            .map_region_with_data(
                0x1000,
                4,
                MemoryPermissions::READ_WRITE_EXECUTE,
                &[0x90, 0x90, 0x90, 0xF4],
            )
            .unwrap();
        let cache: SharedBlockCache<u64, CachedBlock> = SharedBlockCache::new();
        cache.insert(0x1000, cached_block(0x1000, &[0x90, 0x90, 0x90, 0xF4]));

        // A retired epoch forces the byte comparison; the next probe of the
        // same entry trusts the epoch it just restamped.
        let first = match probe_block(&cache, &0x1000, &memory, 7, 11) {
            Some(BlockProbe::Hit {
                code,
                links,
                source_len,
                native_bytes,
                compared,
            }) => (code, links, source_len, native_bytes, compared),
            _ => panic!("first probe must hit"),
        };
        let second = match probe_block(&cache, &0x1000, &memory, 7, 12) {
            Some(BlockProbe::Hit {
                code,
                links,
                source_len,
                native_bytes,
                compared,
            }) => (code, links, source_len, native_bytes, compared),
            _ => panic!("second probe must hit"),
        };
        assert_eq!(
            first,
            (0x1000 as *const u8, std::ptr::null_mut(), 4, 16, true)
        );
        assert_eq!(second, (first.0, first.1, first.2, first.3, false));
        let cached = cache.get(&0x1000).unwrap();
        assert_eq!(cached.verified_epoch, 7);
        assert_eq!(cached.last_used, 12);

        // A new epoch re-compares; changed guest bytes make the entry stale
        // without lowering the epoch it was last verified in.
        memory
            .write_bytes(0x1000, &[0xCC, 0xCC, 0xCC, 0xCC])
            .unwrap();
        assert!(matches!(
            probe_block(&cache, &0x1000, &memory, 8, 13),
            Some(BlockProbe::Stale { .. })
        ));
        let cached = cache.get(&0x1000).unwrap();
        assert_eq!(cached.verified_epoch, 7);
        assert_eq!(cached.last_used, 13);
    }

    #[test]
    fn probe_never_resurrects_a_retired_link_epoch() {
        let mut memory = GuestMemory::new();
        memory
            .map_region_with_data(
                0x3000,
                2,
                MemoryPermissions::READ_WRITE_EXECUTE,
                &[0x90, 0xF4],
            )
            .unwrap();
        let arena = SharedLinkArena::new();
        let links = arena.allocate(0x3000, false);
        let cache: SharedBlockCache<u64, CachedBlock> = SharedBlockCache::new();
        let mut block = cached_block(0x3000, &[0x90, 0xF4]);
        block.links = links;
        cache.insert(0x3000, block);
        // SAFETY: `arena` outlives every access below.
        let target = unsafe { std::ptr::addr_of_mut!((*links).target) };

        // A target retired by the dispatcher before the stub could follow it:
        // the retiring engine may now rewrite the body for another epoch.
        DbtEngine::publish_link_target(target, 0xabc, 1);
        DbtEngine::store_link_word(DbtEngine::link_epoch_word(target), RETIRED_EPOCH);
        assert!(matches!(
            probe_block(&cache, &0x3000, &memory, 7, 1),
            Some(BlockProbe::Hit { .. })
        ));
        assert_eq!(
            DbtEngine::load_link_epoch(target),
            RETIRED_EPOCH,
            "a probe must not stamp a live epoch onto a retired target"
        );
        assert_eq!(
            DbtEngine::load_link_word(DbtEngine::link_body_word(target)),
            0xabc
        );

        // A live target is never stamped backwards either.
        DbtEngine::publish_link_target(target, 0xdef, 9);
        assert!(matches!(
            probe_block(&cache, &0x3000, &memory, 7, 2),
            Some(BlockProbe::Hit { .. })
        ));
        assert_eq!(DbtEngine::load_link_epoch(target), 9);
    }

    #[test]
    fn double_lookup_returns_one_publication() {
        // Two engines translating the same guest block: the first
        // publication wins and every later lookup returns it, never the
        // loser's translation.
        let cache: SharedBlockCache<u64, CachedBlock> = SharedBlockCache::new();
        let first = cache.insert_if_absent(0x2000, cached_block(0x2000, &[0x90, 0xF4]));
        let second = cache.insert_if_absent(0x2000, cached_block(0x2000, &[0xCC, 0xF4]));
        assert!(std::sync::Arc::ptr_eq(&first.source, &second.source));
        let lookup = cache.get(&0x2000).unwrap();
        assert!(std::sync::Arc::ptr_eq(&lookup.source, &first.source));
        assert_eq!(lookup.source.as_ref(), &[0x90, 0xF4]);
    }

    #[test]
    fn a_hit_restamps_while_the_slot_table_is_only_shared() {
        let mut memory = GuestMemory::new();
        memory
            .map_region_with_data(0x4000, 1, MemoryPermissions::READ_WRITE_EXECUTE, &[0x90])
            .unwrap();
        let cache: SharedBlockCache<u64, CachedBlock> = SharedBlockCache::new();
        let mut block = cached_block(0x4000, &[0x90]);
        block.verified_epoch = 7;
        cache.insert(0x4000, block);

        // Hold the table shared while another thread probes an epoch-fresh
        // entry. A hit that restamped through the exclusive lock could not
        // make progress here.
        let guard = cache.shard(&0x4000).read().unwrap();
        let (sender, receiver) = std::sync::mpsc::channel();
        let probe = {
            let cache = cache.clone();
            std::thread::spawn(move || {
                let hit = matches!(
                    probe_block(&cache, &0x4000, &memory, 7, 41),
                    Some(BlockProbe::Hit {
                        compared: false,
                        ..
                    })
                );
                sender.send(hit).unwrap();
            })
        };
        let hit = receiver.recv_timeout(std::time::Duration::from_secs(5));
        drop(guard);
        probe.join().unwrap();
        assert!(
            hit.expect("a hit blocked on an exclusive lock"),
            "the probe must take the epoch-fresh hit path"
        );
        let cached = cache.get(&0x4000).unwrap();
        assert_eq!(cached.last_used, 41, "a hit restamps hotness");
        assert_eq!(cached.verified_epoch, 7);
    }

    #[test]
    fn restamps_choose_the_same_eviction_victims() {
        let mut memory = GuestMemory::new();
        let keys = [0x5000u64, 0x6000, 0x7000];
        for key in keys {
            memory
                .map_region_with_data(key, 1, MemoryPermissions::READ_WRITE_EXECUTE, &[0x90])
                .unwrap();
        }
        let cache: SharedBlockCache<u64, CachedBlock> = SharedBlockCache::new();
        for (index, key) in keys.into_iter().enumerate() {
            let mut block = cached_block(key, &[0x90]);
            block.last_used = 10 * (index as u64 + 1);
            cache.insert(key, block);
        }

        // A fixed selection sequence: each probe raises hotness, and the
        // first block is probed again last so it ends up the hottest. The
        // first block's first probe pays the byte comparison, the second is
        // an epoch-fresh hit; both must restamp.
        for (key, stamp) in [
            (0x5000u64, 100u64),
            (0x6000, 101),
            (0x7000, 102),
            (0x5000, 103),
        ] {
            assert!(
                matches!(
                    probe_block(&cache, &key, &memory, 7, stamp),
                    Some(BlockProbe::Hit { .. })
                ),
                "probe of {key:#x} at {stamp} must hit"
            );
        }

        // Compaction ranks survivors by this stamp, coldest first.
        let mut drained = cache.drain_entries();
        drained.sort_unstable_by(|(_, a), (_, b)| a.last_used.cmp(&b.last_used));
        let ranked: Vec<(u64, u64)> = drained
            .iter()
            .map(|(key, block)| (*key, block.last_used))
            .collect();
        assert_eq!(ranked, vec![(0x6000, 101), (0x7000, 102), (0x5000, 103)]);
        let hottest = &drained.iter().find(|(key, _)| *key == 0x5000).unwrap().1;
        assert_eq!(hottest.verified_epoch, 7);
    }
}

#[cfg(test)]
mod block_cache_map_tests {
    use super::*;

    #[test]
    fn verification_slot_hint_survives_replacement_and_table_changes() {
        let mut map = BlockCacheMap::<u64, u64>::new();
        map.insert(1, 10);
        map.insert(2, 20);
        let (slot, _) = map.locate(&1, None).unwrap();
        assert_eq!(map.locate(&2, Some(slot)).unwrap().1, &20);
        map.insert(1, 11);
        assert_eq!(map.locate(&1, Some(slot)), Some((slot, &11)));
        map.remove(&1);
        assert_eq!(map.locate(&1, Some(slot)), None);
        for key in 3..512 {
            map.insert(key, key);
        }
        assert_eq!(map.locate(&2, Some(slot)).unwrap().1, &20);
        assert_eq!(map.locate(&2, Some(usize::MAX)).unwrap().1, &20);
        map.clear();
        assert_eq!(map.locate(&2, Some(slot)), None);
    }

    #[test]
    fn insert_get_replace_and_remove() {
        let mut map: BlockCacheMap<u64, u64> = BlockCacheMap::new();
        assert!(map.is_empty());
        assert_eq!(map.insert(0x1000, 1), None);
        assert_eq!(map.insert(0x1040, 2), None);
        assert_eq!(map.get(&0x1000), Some(&1));
        assert_eq!(map[&0x1040], 2);
        assert_eq!(map.insert(0x1000, 3), Some(1));
        assert_eq!(map.get(&0x1000), Some(&3));
        assert_eq!(map.len(), 2);
        assert!(map.contains_key(&0x1040));
        assert_eq!(map.remove(&0x1000), Some(3));
        assert_eq!(map.get(&0x1000), None);
        assert_eq!(map.remove(&0x1000), None);
        // The tombstone left by removal must not hide entries probed past it.
        assert_eq!(map.get(&0x1040), Some(&2));
        assert_eq!(map.insert(0x1000, 4), None);
        assert_eq!(map.get(&0x1000), Some(&4));
    }

    #[test]
    fn sequential_aligned_keys_survive_growth_and_shrink() {
        let mut map: BlockCacheMap<u64, u64> = BlockCacheMap::new();
        // Page-aligned bases plus 64-byte steps: the key shape guest block
        // addresses actually take, and the worst case for low-bit indexing.
        for index in 0..10_000u64 {
            let key = 0x1_0000 + index * 64;
            assert_eq!(map.insert(key, index), None);
        }
        assert_eq!(map.len(), 10_000);
        for index in 0..10_000u64 {
            let key = 0x1_0000 + index * 64;
            assert_eq!(map.get(&key), Some(&index), "key {key:#x}");
        }
        for index in (0..10_000u64).step_by(2) {
            assert_eq!(map.remove(&(0x1_0000 + index * 64)), Some(index));
        }
        map.shrink_to_fit();
        assert_eq!(map.len(), 5_000);
        for index in 0..10_000u64 {
            let key = 0x1_0000 + index * 64;
            let expected = if index % 2 == 0 { None } else { Some(index) };
            assert_eq!(map.get(&key).copied(), expected, "key {key:#x}");
        }
        // Reinsertion after removals and shrink still works.
        assert_eq!(map.insert(0x1_0000, 42), None);
        assert_eq!(map[&0x1_0000], 42);
    }

    #[test]
    fn tuple_keys_distinguish_block_limits() {
        let mut map: BlockCacheMap<(u64, usize), u64> = BlockCacheMap::new();
        assert_eq!(map.insert((0x1000, MAX_BLOCK_INSTRUCTIONS), 1), None);
        assert_eq!(map.insert((0x1000, 7), 2), None);
        assert_eq!(map.insert((0x1040, 7), 3), None);
        assert_eq!(map.get(&(0x1000, 7)), Some(&2));
        assert_eq!(map.get(&(0x1000, MAX_BLOCK_INSTRUCTIONS)), Some(&1));
        assert_eq!(map.values().count(), 3);
        let drained = map.drain_entries();
        assert_eq!(drained.len(), 3);
        assert!(map.is_empty());
        assert_eq!(map.get(&(0x1000, 7)), None);
    }

    #[test]
    #[should_panic(expected = "no entry found for key")]
    fn index_of_a_missing_key_panics_like_hashmap() {
        let map: BlockCacheMap<u64, u64> = BlockCacheMap::new();
        let _ = map[&0x1000];
    }
}
