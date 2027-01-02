// SPDX-License-Identifier: GPL-3.0-or-later

//! Guest virtual memory model for Xenora's x86-64 execution bootstrap.
//!
//! Provides isolated, page-aligned guest virtual memory with permission checking
//! (Read, Write, Execute) and bounds enforcement without host OS mapping tricks.

use std::{
    collections::BTreeMap,
    fmt,
    ops::Range,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, AtomicUsize, Ordering},
    },
};

pub(crate) const ALLOCATION_GRANULARITY: u64 = 65_536;
pub(crate) const SPARSE_PAGE_SIZE: usize = 4096;

/// Sparse 4 KiB page-backed storage supporting 64-bit logical lengths without
/// materializing untouched zero gaps. Shared across synthetic drive files and
/// live file-mapping sections.
#[derive(Clone, Debug, Default)]
pub(crate) struct SparsePageStorage {
    pub(crate) len: u64,
    pub(crate) pages: BTreeMap<u64, Box<[u8; SPARSE_PAGE_SIZE]>>,
}

/// Per-backing-page outcome of the single planning pass over a write:
/// whether the source chunk has any nonzero byte, and whether the
/// backing page already exists. Recorded once so the planned write
/// never rescans the source or re-looks-up presence.
#[derive(Clone, Copy, Debug, Default)]
struct WriteChunk {
    nonzero: bool,
    present: bool,
}

/// Chunk plans for one write, inline for the common small spans and
/// spilling to a heap vector only beyond it (the write itself proceeds
/// page by page, so a huge span does not need a huge stack buffer).
enum ChunkPlans {
    Inline { buf: [WriteChunk; 8], len: usize },
    Heap(Vec<WriteChunk>),
}

impl Default for ChunkPlans {
    fn default() -> Self {
        Self::Inline {
            buf: [WriteChunk::default(); 8],
            len: 0,
        }
    }
}

impl ChunkPlans {
    fn push(&mut self, chunk: WriteChunk) {
        match self {
            Self::Inline { buf, len } if *len < buf.len() => {
                buf[*len] = chunk;
                *len += 1;
            }
            Self::Inline { buf, len } => {
                let mut chunks = Vec::with_capacity(*len + 1);
                chunks.extend_from_slice(&buf[..*len]);
                chunks.push(chunk);
                *self = Self::Heap(chunks);
            }
            Self::Heap(chunks) => chunks.push(chunk),
        }
    }

    /// The `index`-th planned chunk, in write order. Callers consume
    /// exactly the chunks the plan recorded for the same span.
    fn get(&self, index: usize) -> WriteChunk {
        match self {
            Self::Inline { buf, len } => {
                debug_assert!(index < *len, "planned chunk index out of plan");
                buf[index]
            }
            Self::Heap(chunks) => chunks[index],
        }
    }
}

/// One planning pass over a guest write: how many backing pages it
/// would materialize (charged against the resident budget before any
/// byte changes, allocation-failure atomicity preserved) plus the
/// per-chunk flags the planned write then reuses. The plan holds no
/// locks and no references, so the budget check runs between planning
/// and writing exactly as the old preflight scan did.
#[derive(Default)]
struct RegionWritePlan {
    needed_pages: u64,
    chunks: ChunkPlans,
    physical_zero_fill: bool,
}

impl SparsePageStorage {
    pub(crate) fn len(&self) -> u64 {
        self.len
    }

    pub(crate) fn allocated_bytes(&self) -> usize {
        self.pages.len().saturating_mul(SPARSE_PAGE_SIZE)
    }

    pub(crate) fn read_byte(&self, offset: u64) -> Option<u8> {
        if offset >= self.len {
            return None;
        }
        let page = offset / SPARSE_PAGE_SIZE as u64;
        let within = (offset % SPARSE_PAGE_SIZE as u64) as usize;
        Some(self.pages.get(&page).map_or(0, |bytes| bytes[within]))
    }

    /// Read up to `dst.len()` bytes starting at `offset`, clamped to `self.len`.
    /// Returns the number of bytes copied.
    pub(crate) fn read_at(&self, offset: u64, mut dst: &mut [u8]) -> usize {
        let available = self.len.saturating_sub(offset);
        let total = usize::try_from(available)
            .unwrap_or(usize::MAX)
            .min(dst.len());
        dst = &mut dst[..total];
        let mut cursor = offset;
        while !dst.is_empty() {
            let page = cursor / SPARSE_PAGE_SIZE as u64;
            let within = (cursor % SPARSE_PAGE_SIZE as u64) as usize;
            let take = (SPARSE_PAGE_SIZE - within).min(dst.len());
            let (head, tail) = dst.split_at_mut(take);
            match self.pages.get(&page) {
                Some(bytes) => copy_page_bytes(head, &bytes[within..within + take]),
                None => head.fill(0),
            }
            cursor += take as u64;
            dst = tail;
        }
        total
    }

    /// Count new 4 KiB pages that writing `src` at `offset` would materialize.
    pub(crate) fn new_pages_for_write(&self, offset: u64, src: &[u8]) -> usize {
        let mut done = 0usize;
        let mut needed = 0usize;
        while done < src.len() {
            let pos = offset + done as u64;
            let page = pos / SPARSE_PAGE_SIZE as u64;
            let within = (pos % SPARSE_PAGE_SIZE as u64) as usize;
            let take = (SPARSE_PAGE_SIZE - within).min(src.len() - done);
            if !self.pages.contains_key(&page) && page_has_data(&src[done..done + take]) {
                needed += 1;
            }
            done += take;
        }
        needed
    }

    /// Write `src` starting at `offset`, extending `self.len` if needed.
    /// Untouched zero pages remain unallocated, and pages zeroed completely
    /// are reclaimed.
    pub(crate) fn write_at(&mut self, offset: u64, src: &[u8]) -> Result<(), MemoryError> {
        let end = offset
            .checked_add(src.len() as u64)
            .ok_or(MemoryError::Overflow)?;
        let mut pending: Vec<(u64, Box<[u8; SPARSE_PAGE_SIZE]>)> = Vec::new();
        // Per-chunk flags from this materialization scan: the copy loop
        // below reuses `nonzero` instead of rescanning the source chunk
        // or the copied page to decide reclamation.
        let mut chunk_plans = ChunkPlans::default();
        let mut done = 0usize;
        while done < src.len() {
            let pos = offset + done as u64;
            let page = pos / SPARSE_PAGE_SIZE as u64;
            let within = (pos % SPARSE_PAGE_SIZE as u64) as usize;
            let take = (SPARSE_PAGE_SIZE - within).min(src.len() - done);
            let chunk = &src[done..done + take];
            let present = self.pages.contains_key(&page);
            let nonzero = page_has_data(chunk);
            chunk_plans.push(WriteChunk { nonzero, present });
            if !present && nonzero {
                let mut buf = Vec::new();
                buf.try_reserve_exact(SPARSE_PAGE_SIZE)
                    .map_err(|_| MemoryError::AllocationFailed)?;
                buf.resize(SPARSE_PAGE_SIZE, 0);
                let boxed: Box<[u8; SPARSE_PAGE_SIZE]> = buf
                    .into_boxed_slice()
                    .try_into()
                    .expect("exact page length");
                pending
                    .try_reserve(1)
                    .map_err(|_| MemoryError::AllocationFailed)?;
                pending.push((page, boxed));
            }
            done += take;
        }
        for (page, buf) in pending {
            self.pages.insert(page, buf);
        }
        done = 0;
        let mut chunk_index = 0usize;
        while done < src.len() {
            let pos = offset + done as u64;
            let page = pos / SPARSE_PAGE_SIZE as u64;
            let within = (pos % SPARSE_PAGE_SIZE as u64) as usize;
            let take = (SPARSE_PAGE_SIZE - within).min(src.len() - done);
            let chunk = &src[done..done + take];
            let planned = chunk_plans.get(chunk_index);
            chunk_index += 1;
            if let Some(existing) = self.pages.get_mut(&page) {
                existing[within..within + take].copy_from_slice(chunk);
                // Reclaim only when this chunk cannot have left a
                // nonzero byte behind: a nonzero chunk needs no page
                // scan at all, and a zero chunk leaves the page
                // all-zero exactly when everything outside it is zero.
                let reclaim = !planned.nonzero
                    && existing[..within].iter().all(|&b| b == 0)
                    && existing[within + take..].iter().all(|&b| b == 0);
                if reclaim {
                    self.pages.remove(&page);
                }
            }
            done += take;
        }
        if end > self.len {
            self.len = end;
        }
        Ok(())
    }

    pub(crate) fn set_len(&mut self, new_len: u64) {
        if new_len < self.len {
            let page_limit = new_len / SPARSE_PAGE_SIZE as u64;
            let tail = (new_len % SPARSE_PAGE_SIZE as u64) as usize;
            self.pages.retain(|&page, _| page <= page_limit);
            if tail == 0 {
                self.pages.remove(&page_limit);
            } else if let Some(last) = self.pages.get_mut(&page_limit) {
                last[tail..].fill(0);
                if last.iter().all(|&b| b == 0) {
                    self.pages.remove(&page_limit);
                }
            }
        }
        self.len = new_len;
    }

    pub(crate) fn clear(&mut self) {
        self.len = 0;
        self.pages.clear();
    }

    pub(crate) fn to_vec_bounded(&self, limit: usize) -> Option<Vec<u8>> {
        let len = usize::try_from(self.len).ok().filter(|&len| len <= limit)?;
        let mut out = Vec::new();
        out.try_reserve_exact(len).ok()?;
        out.resize(len, 0);
        self.read_at(0, &mut out);
        Some(out)
    }
}

/// Permission flags for a mapped memory region.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MemoryPermissions {
    pub read: bool,
    pub write: bool,
    pub execute: bool,
}

impl MemoryPermissions {
    pub const NO_ACCESS: Self = Self {
        read: false,
        write: false,
        execute: false,
    };
    pub const READ_ONLY: Self = Self {
        read: true,
        write: false,
        execute: false,
    };
    pub const READ_WRITE: Self = Self {
        read: true,
        write: true,
        execute: false,
    };
    pub const READ_EXECUTE: Self = Self {
        read: true,
        write: false,
        execute: true,
    };
    pub const READ_WRITE_EXECUTE: Self = Self {
        read: true,
        write: true,
        execute: true,
    };
}

/// Errors occurring during guest memory operations.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MemoryError {
    UnmappedAddress(u64),
    PermissionViolation {
        address: u64,
        required: &'static str,
    },
    OverlappingRegion {
        base: u64,
        size: u64,
    },
    Overflow,
    AllocationFailed,
}

impl fmt::Display for MemoryError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnmappedAddress(addr) => write!(f, "unmapped guest address 0x{addr:016x}"),
            Self::PermissionViolation { address, required } => {
                write!(
                    f,
                    "permission violation at guest address 0x{address:016x}: requires {required}"
                )
            }
            Self::OverlappingRegion { base, size } => {
                write!(
                    f,
                    "overlapping memory region: base 0x{base:016x}, size 0x{size:x}"
                )
            }
            Self::Overflow => write!(f, "guest memory address calculation overflow"),
            Self::AllocationFailed => write!(f, "guest memory allocation exceeds allowed limit"),
        }
    }
}

impl std::error::Error for MemoryError {}

pub(crate) const PROCESS_HEAP: u64 = u64::MAX - 2;

/// Page-granular commit size for a heap allocation of `size` requested
/// bytes. A zero request stays a zero-length marker, as before: no byte of
/// it is ever legimiately accessible, so the arena slack means nothing to
/// it, and the empty-marker layouts the memory model supports stay
/// representable.
fn heap_commit(size: usize) -> usize {
    if size == 0 {
        return 0;
    }
    size.checked_add(4095)
        .map(|padded| padded / 4096 * 4096)
        .unwrap_or(size)
}
const MAX_DYNAMIC_BYTES: usize = 64 * 1024 * 1024;

// CLXVIII: bounded experimental virtual/XMem arena budget.
// Heap and module-data budgets remain unchanged.
fn clxviii_dynamic_budget(allocation: AllocationKind) -> usize {
    if matches!(allocation, AllocationKind::HostCom) {
        // Host COM object vtables (one page-committed guest-heap region
        // per object) grow with live guest-held pipelines: a maintainer
        // shader warmup held ~15k live pipeline objects, crossing the
        // shared 64 MiB Heap budget inside the guest's own heap_kind
        // accounting and failing creation with E_OUTOFMEMORY. HostCom
        // has its own hard byte bound, sized to the 262,144-region cap
        // at one 4 KiB commit per object; guest HeapAlloc accounting
        // and its 64 MiB per-kind budget are unchanged.
        1024 * 1024 * 1024
    } else if matches!(allocation, AllocationKind::Virtual | AllocationKind::Xmem)
        && std::env::var_os("XENORA_CLXVIII_XMEM_BUDGET").is_some_and(|v| v == "1")
    {
        128 * 1024 * 1024
    } else {
        MAX_DYNAMIC_BYTES
    }
}

/// Host storage bound for each dynamic allocation kind.
pub(crate) const DYNAMIC_BUDGET: u64 = MAX_DYNAMIC_BYTES as u64;

/// Guest allocation requests above this size print one capped
/// `[large-alloc]` line at the allocating service entry. Movie frame
/// buffers (several planes of a 3840x2160 frame, tens of MiB per set)
/// cross it, while ordinary loader churn does not; the caller PC, when
/// the entry point can read it from the guest stack, names the
/// allocating module (title image, Bink DLL, or a title allocator
/// callback) in a run log after the fact.
pub(crate) const LARGE_ALLOCATION_TRACE_THRESHOLD: u64 = 16 * 1024 * 1024;
const LARGE_ALLOCATION_TRACE_CAP: u64 = 32;
static LARGE_ALLOCATION_TRACES: AtomicU64 = AtomicU64::new(0);

/// Print the capped large-allocation trace for one service allocation
/// attempt. `result` is the guest base handed back, or 0 when the
/// allocation failed: a failed multi-MiB request that the guest then
/// dereferences is otherwise invisible in a run log (the heap services
/// answer null, never a fault, so nothing else records the attempt).
pub(crate) fn trace_large_guest_allocation(
    service: &str,
    size: u64,
    caller_pc: Option<u64>,
    result: u64,
) {
    if size <= LARGE_ALLOCATION_TRACE_THRESHOLD {
        return;
    }
    if LARGE_ALLOCATION_TRACES.fetch_add(1, Ordering::Relaxed) >= LARGE_ALLOCATION_TRACE_CAP {
        return;
    }
    match caller_pc {
        Some(pc) => eprintln!(
            "[large-alloc] service={service} size={size:#x} caller_pc={pc:#x} result={result:#x}"
        ),
        None => eprintln!(
            "[large-alloc] service={service} size={size:#x} caller_pc=unavailable result={result:#x}"
        ),
    }
}
/// How many regions at the front of the table a lookup checks in order before
/// it searches: a program's image and the first mappings are usually there,
/// and a short scan is faster than a search over a small table. Four was the
/// fastest of 0, 4 and 8 in `region_lookup_timing` on an Apple M1 Max (#102).
const FRONT_SCAN: usize = 4;

// Keep the common copies fixed-size while the page lock is held.
#[inline]
fn copy_page_bytes(dst: &mut [u8], src: &[u8]) {
    match dst.len() {
        1 => dst[..1].copy_from_slice(src),
        2 => dst[..2].copy_from_slice(src),
        4 => dst[..4].copy_from_slice(src),
        8 => dst[..8].copy_from_slice(src),
        16 => dst[..16].copy_from_slice(src),
        32 => dst[..32].copy_from_slice(src),
        _ => dst.copy_from_slice(src),
    }
}

/// Slots in the last-resolved-region cache consulted by
/// `search_ending_after` (see `memory_parts/access.rs`). Slot choice is by
/// guest page, so the alternating code/stack/heap pages of an executing
/// guest do not evict each other from a single entry. A second bank
/// indexes 64 KiB windows for sequential accesses across guest pages.
const REGION_HIT_SLOTS: usize = 256;
// Code verification often jumps between pages of one executable mapping.
// Keep this hint separate from the data access hashes.
const CODE_REGION_HINT: usize = 2 * REGION_HIT_SLOTS;

/// Each slot is an index hint shared by concurrent readers. A relaxed load
/// suffices because lookup checks the live region and its neighbours before
/// accepting any index. Clones start with an empty cache.
struct RegionHits(Box<[AtomicUsize]>);

impl Default for RegionHits {
    fn default() -> Self {
        Self(
            std::iter::repeat_with(|| AtomicUsize::new(usize::MAX))
                .take(CODE_REGION_HINT + 1)
                .collect(),
        )
    }
}

impl Clone for RegionHits {
    fn clone(&self) -> Self {
        Self::default()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AllocationKind {
    ImageOrStatic,
    Virtual,
    /// Memory returned by `xmem.dll!XMemAlloc`; it shares the virtual-memory
    /// budget but has a distinct ownership domain from `VirtualAlloc`.
    Xmem,
    Wave49Committed,
    Heap(u64),
    /// Host-created COM object vtable allocation (one per live COM
    /// object). Released through the heap release path by host destroy
    /// code; budgeted separately from guest Heap allocations.
    HostCom,
    /// Stack, guard or TEB of a guest thread; only the scheduler frees it.
    Thread,
    /// Immutable non-executable LoadLibraryEx view.
    ModuleData,
    /// Persistently mapped upload or readback buffer of the synthetic frame
    /// pipeline; only `xenora_graphics.dll` frees it.
    Graphics,
    /// Live mapped view of a `CreateFileMapping` section; only `UnmapViewOfFile`
    /// releases it.
    MappedView,
}

// Demand-backed software pages. Ordinary mappings retain their original Vec.
// The logical span participates in the existing overlap and permission checks;
// absent backing pages read as zero. Clone owns independent page copies.
const W49_PAGE: usize = 4096;

/// Reduce one block without a separate comparison call or zero buffer.
/// Every byte contributes, including alpha and unaligned edge lanes.
#[inline]
pub(crate) fn block_has_data(block: &[u8; 128]) -> bool {
    block
        .as_chunks::<16>()
        .0
        .iter()
        .fold(0u128, |bits, lane| bits | u128::from_ne_bytes(*lane))
        != 0
}

/// Compare long zero runs in bulk, retaining early exit for short writes
/// and pages that start with data. Both sparse stores split at page edges.
#[inline]
pub(crate) fn page_has_data(bytes: &[u8]) -> bool {
    let Some((prefix, rest)) = bytes.split_first_chunk::<32>() else {
        return bytes.iter().any(|&b| b != 0);
    };
    if bytes[0] != 0 || *prefix != [0; 32] {
        return true;
    }
    // Stop after the first nonzero group. A small zero store often
    // leaves data near the start of an otherwise large physical page.
    let (groups, tail) = rest.as_chunks::<128>();
    let (words, tail) = tail.as_chunks::<8>();
    groups.iter().any(block_has_data)
        || words.iter().any(|word| *word != [0; 8])
        || tail.iter().any(|&b| b != 0)
}

#[test]
fn zero_scan_detects_every_byte_in_unaligned_blocks_and_tails() {
    let mut bytes = [0u8; 4097];
    for len in [0, 1, 31, 32, 33, 127, 128, 159, 160, 161, 295, 4096] {
        let span = &mut bytes[1..1 + len];
        assert!(!page_has_data(span));
        for index in 0..len {
            span[index] = 1 << (index % 8);
            assert!(page_has_data(span), "len={len} index={index}");
            span[index] = 0;
        }
    }
}

const W49_ALIGN: u64 = 2 * 1024 * 1024;
const W49_MAX_COMMITTED: u64 = 16 * 1024 * 1024 * 1024;
const W50_MIB: u64 = 1024 * 1024;

/// Logical guest commitment is independent of host physical memory. Only
/// materialized private software page payloads count toward the resident cap.
#[derive(Clone, Copy)]
struct Wave50Budget {
    logical: u64,
    resident: u64,
}

fn wave50_env_mib(name: &str, default: u64, min: u64, max: u64) -> u64 {
    std::env::var(name)
        .ok()
        .and_then(|s| s.parse::<u64>().ok())
        .filter(|v| (min..=max).contains(v))
        .map(|v| v * W50_MIB)
        .unwrap_or(default)
}

#[cfg(target_os = "macos")]
fn wave50_host_ram() -> Option<u64> {
    let mut bytes = 0u64;
    let mut len = std::mem::size_of::<u64>();
    // SAFETY: the name is NUL terminated; output and length point to live
    // writable values. No input buffer is provided for this read-only query.
    let rc = unsafe {
        libc::sysctlbyname(
            c"hw.memsize".as_ptr(),
            (&mut bytes as *mut u64).cast(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    (rc == 0 && len == std::mem::size_of::<u64>() && bytes != 0).then_some(bytes)
}

#[cfg(not(target_os = "macos"))]
fn wave50_host_ram() -> Option<u64> {
    None
}

impl Wave50Budget {
    fn from_host() -> Self {
        let logical = wave50_env_mib("XENORA_XMEM_LOGICAL_MIB", W49_MAX_COMMITTED, 64, 65536);
        let default_resident = wave50_host_ram()
            .map(|ram| (ram / 4).clamp(256 * W50_MIB, 8 * 1024 * W50_MIB))
            .unwrap_or(1024 * W50_MIB);
        let resident =
            wave50_env_mib("XENORA_XMEM_RESIDENT_MIB", default_resident, 16, 32768).min(logical);
        Self { logical, resident }
    }
}
const W49_MAX_REGIONS: usize = 16;

// A logical 64 KiB page is a slice of one shared sparse software store.
// The backing is owned by the memory model, not a host PFN or GPU pointer.
#[derive(Clone)]
struct PhoenixPhysicalSlice {
    store: Arc<Mutex<SparsePageStorage>>,
    offset: u64,
}

const PHOENIX_PHYSICAL_PAGE: usize = 65536;

/// Fill one 64 KiB view segment with a constant byte under a single
/// store lock. The byte is known up front, so no chunk is rescanned to
/// learn it is zero, and a partial zero fill reclaims the page from the
/// bytes outside the filled range alone (the range itself is zero once
/// filled), exactly as the planned write in `RegionData::write_planned`
/// does. Used by the wave51 fill path, whose preflight already counted
/// the pages this fill materializes.
fn phoenix_physical_fill(view: &PhoenixPhysicalSlice, offset: usize, len: usize, byte: u8) {
    debug_assert!(offset + len <= PHOENIX_PHYSICAL_PAGE);
    let mut backing = view.store.lock().expect("physical backing");
    if byte == 0 && len >= W49_PAGE * 2 {
        let start = view.offset + offset as u64;
        let first = start / W49_PAGE as u64;
        let last = (start + len as u64 - 1) / W49_PAGE as u64;
        if backing.pages.range(first..=last).next().is_none() {
            return;
        }
    }
    let mut done = 0;
    while done < len {
        let pos = view.offset + (offset + done) as u64;
        let key = pos / W49_PAGE as u64;
        let within = (pos % W49_PAGE as u64) as usize;
        let take = (W49_PAGE - within).min(len - done);
        if byte == 0 {
            if within == 0 && take == W49_PAGE {
                backing.pages.remove(&key);
            } else if let Some(page) = backing.pages.get_mut(&key) {
                page[within..within + take].fill(0);
                if page[..within].iter().all(|&v| v == 0)
                    && page[within + take..].iter().all(|&v| v == 0)
                {
                    backing.pages.remove(&key);
                }
            }
        } else {
            let page = backing
                .pages
                .entry(key)
                .or_insert_with(|| Box::new([0; W49_PAGE]));
            page[within..within + take].fill(byte);
        }
        done += take;
    }
}

/// Dense region bytes with interior mutability: the shared (concurrent)
/// executor reads and writes them through `&self` under a per-region
/// reader-writer lock, while the exclusive single-threaded path uses
/// [`Self::get_mut`] and pays no lock at all.
pub(crate) struct DenseRegion {
    /// Shared so a zero-copy Metal wrapper can keep the allocation pinned
    /// after this region (or its whole [`GuestMemory`]) is dropped. Only
    /// explicit clones of the region deep-copy the bytes; the wrapper's
    /// keeper is the sole other holder of this `Arc`.
    bytes: Arc<std::sync::RwLock<Vec<u8>>>,
    /// Lazily published only for non-writable code. Never cache a match:
    /// every validation still compares the live instruction bytes.
    code_base: std::sync::atomic::AtomicPtr<u8>,
    /// Cached `bytes` length, so a lookup reads it without taking the lock.
    /// Only [`Self::resize`] changes it, under exclusive `&mut self`, so it
    /// always equals the vector's length while any `&self` reader runs.
    len: usize,
    /// The page-aligned interior of `bytes`, wrapped as a shared
    /// `MTLBuffer` once and reused by every later GPU read of this region.
    /// Keeping it here ties its lifetime to the region; the wrapper's own
    /// keeper keeps the bytes alive if the region is dropped first.
    uma: Mutex<Option<DenseUmaView>>,
}

/// One cached no-copy Metal view of a dense region: `offset` is where the
/// wrapped span starts inside the region's bytes.
struct DenseUmaView {
    buffer: xenora_metal::UmaSharedBuffer,
    offset: usize,
}

impl Clone for DenseRegion {
    fn clone(&self) -> Self {
        Self::new(self.guard().clone())
    }
}

impl DenseRegion {
    pub(crate) fn new(bytes: Vec<u8>) -> Self {
        Self {
            len: bytes.len(),
            bytes: Arc::new(std::sync::RwLock::new(bytes)),
            code_base: std::sync::atomic::AtomicPtr::new(std::ptr::null_mut()),
            uma: Mutex::new(None),
        }
    }

    fn guard(&self) -> std::sync::RwLockReadGuard<'_, Vec<u8>> {
        self.bytes.read().unwrap_or_else(|e| e.into_inner())
    }

    /// Exclusive `Vec` access that never invalidates a live UMA wrapper.
    /// When a wrapper's keeper holds a second `Arc` reference, the bytes
    /// are copied into a fresh allocation first; the old allocation stays
    /// untouched for the wrapper and this region moves to the copy.
    fn exclusive_vec(&mut self) -> &mut Vec<u8> {
        *self.code_base.get_mut() = std::ptr::null_mut();
        if Arc::strong_count(&self.bytes) > 1 {
            let copy = self.guard().clone();
            self.bytes = Arc::new(std::sync::RwLock::new(copy));
        }
        Arc::get_mut(&mut self.bytes)
            .expect("sole strong reference after the split above")
            .get_mut()
            .unwrap_or_else(|e| e.into_inner())
    }

    pub(crate) fn len(&self) -> usize {
        self.len
    }

    /// Grow or shrink to `new_len`, zero-filling, and keep the cached
    /// length exact. Exclusive access means no reader holds the lock, and
    /// a failed reservation leaves both the vector and the cache untouched.
    pub(crate) fn resize(
        &mut self,
        new_len: usize,
    ) -> Result<(), std::collections::TryReserveError> {
        let bytes = self.exclusive_vec();
        bytes.try_reserve_exact(new_len.saturating_sub(bytes.len()))?;
        bytes.resize(new_len, 0);
        self.len = bytes.len();
        Ok(())
    }

    /// Base pointer of the bytes. Valid while the region is not exclusively
    /// mutated (the DBT fast-cache contract already requires that).
    pub(crate) fn as_ptr(&self) -> *const u8 {
        self.guard().as_ptr()
    }

    /// Exclusive access for the single-executor path: no lock is taken
    /// unless a UMA wrapper still pins the current allocation.
    pub(crate) fn get_mut(&mut self) -> &mut Vec<u8> {
        self.exclusive_vec()
    }

    /// Run one exclusive window over the bytes through the region's own
    /// write lock. Unlike [`Self::get_mut`], this needs only `&self`: a
    /// shared executor slice can mutate the region without fabricating a
    /// `&mut GuestMemory`, and the lock serializes the window against every
    /// concurrent shared reader and writer of the same region.
    pub(crate) fn with_exclusive<R>(&self, run: impl FnOnce(&mut Vec<u8>) -> R) -> R {
        let mut bytes = self.bytes.write().unwrap_or_else(|e| e.into_inner());
        // The callback may replace the Vec even when its length is unchanged.
        self.code_base.store(std::ptr::null_mut(), Ordering::Release);
        run(&mut bytes)
    }

    /// Shared read of `range` into `dst`, safe from several host threads.
    pub(crate) fn read(&self, range: std::ops::Range<usize>, dst: &mut [u8]) {
        // Concurrent DBT probes supply a runtime width. Select a fixed-size
        // copy before locking so scalar loads need no variable-size memcpy
        // under the region lock. Keep the same range and length checks.
        match dst.len() {
            1 => dst[..1].copy_from_slice(&self.guard()[range]),
            2 => dst[..2].copy_from_slice(&self.guard()[range]),
            4 => dst[..4].copy_from_slice(&self.guard()[range]),
            8 => dst[..8].copy_from_slice(&self.guard()[range]),
            16 => dst[..16].copy_from_slice(&self.guard()[range]),
            32 => dst[..32].copy_from_slice(&self.guard()[range]),
            _ => dst.copy_from_slice(&self.guard()[range]),
        }
    }

    /// Shared write of `src` into `range`, safe from several host threads
    /// (the per-region lock serializes conflicting accesses).
    pub(crate) fn write(&self, range: std::ops::Range<usize>, src: &[u8]) {
        // Keep runtime-width scalar stores off the general memcpy path,
        // with the same range checks and one write lock per operation.
        self.with_exclusive(|bytes| {
            let dst = &mut bytes[range];
            match src.len() {
                1 => dst.copy_from_slice(&src[..1]),
                2 => dst.copy_from_slice(&src[..2]),
                4 => dst.copy_from_slice(&src[..4]),
                8 => dst.copy_from_slice(&src[..8]),
                16 => dst.copy_from_slice(&src[..16]),
                32 => dst.copy_from_slice(&src[..32]),
                _ => dst.copy_from_slice(src),
            }
        });
    }

    /// Fill `range` under the same per-region write lock, without a bounce
    /// buffer. Used by shared guest fills of dense memory.
    pub(crate) fn fill(&self, range: std::ops::Range<usize>, byte: u8) {
        self.with_exclusive(|bytes| bytes[range].fill(byte));
    }

    /// Whether `range` equals `expected` (one shared read).
    pub(crate) fn equals(&self, range: std::ops::Range<usize>, expected: &[u8]) -> bool {
        self.guard()[range] == *expected
    }

    /// # Safety
    /// The mapping must exclude all writers for the duration of this call,
    /// as for instruction decoding from `span`. Shared writes and fills
    /// never resize; all paths exposing the Vec itself clear `code_base`.
    unsafe fn immutable_code_matches(&self, range: std::ops::Range<usize>, expected: &[u8]) -> bool {
        let mut base = self.code_base.load(Ordering::Acquire);
        if base.is_null() {
            let bytes = self.guard();
            if bytes.len() != self.len {
                return bytes[range] == *expected;
            }
            base = bytes.as_ptr().cast_mut();
            self.code_base.store(base, Ordering::Release);
        }
        // SAFETY: the pointer covers self.len initialized bytes, the caller
        // excludes mutation, and the slice does not escape this comparison.
        let bytes = unsafe { std::slice::from_raw_parts(base, self.len) };
        bytes[range] == *expected
    }

    /// Host pointer and remaining length from `start`. Valid while the
    /// region is not exclusively mutated, like [`Self::as_ptr`].
    pub(crate) fn span(&self, start: usize) -> Option<(*const u8, usize)> {
        let guard = self.guard();
        let len = guard.len().checked_sub(start)?;
        Some((guard.as_ptr().wrapping_add(start), len))
    }

    pub(crate) fn slice_to_vec(&self, range: std::ops::Range<usize>) -> Vec<u8> {
        self.guard()[range].to_vec()
    }

    pub(crate) fn into_bytes(self) -> Vec<u8> {
        match Arc::try_unwrap(self.bytes) {
            Ok(bytes) => bytes.into_inner().unwrap_or_else(|e| e.into_inner()),
            // A live UMA wrapper still pins the allocation: hand out a copy
            // rather than freeing memory its `MTLBuffer` still references.
            Err(shared) => shared
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .clone(),
        }
    }

    /// The largest page-aligned interior of the bytes, aliased without a
    /// copy, with its byte offset from the region start. Capped at Metal's
    /// 64 MiB UMA limit. `None` when the region is too short to hold one
    /// whole 16 KiB page inside its allocation.
    ///
    /// The returned region keeps the backing allocation alive through its
    /// keeper, so it stays valid even after this `DenseRegion` is dropped.
    pub(crate) fn shared_region(
        &self,
    ) -> Option<(xenora_metal::uma::SharedHostRegion, usize)> {
        const PAGE: usize = xenora_metal::APPLE_VM_PAGE_SIZE;
        let guard = self.guard();
        let base = guard.as_ptr() as usize;
        let len = guard.len();
        drop(guard);
        let start = base.checked_next_multiple_of(PAGE)?;
        let end = base.checked_add(len)? & !(PAGE - 1);
        let end = end.min(start.checked_add(xenora_metal::MAX_UMA_BUFFER_BYTES)?);
        if start >= end {
            return None;
        }
        let keeper = Arc::clone(&self.bytes);
        // SAFETY: `start..end` lies inside the live allocation `len` bytes
        // wide, is 16 KiB aligned and page-multiple, and `keeper` retains
        // that allocation for at least as long as the returned region.
        let region = unsafe {
            xenora_metal::uma::SharedHostRegion::new(
                std::ptr::NonNull::new(start as *mut u8)?,
                end - start,
                keeper,
            )
        }
        .ok()?;
        Some((region, start - base))
    }

    /// Wrap (once) and reuse the page-aligned interior of this region as a
    /// shared `MTLBuffer`. `run` receives the buffer and the offset of the
    /// requested span inside it, and returns `None` when the span does not
    /// fit the wrapped window (the caller then falls back to copying).
    ///
    /// The wrapper stays cached here, so repeated GPU reads of the same
    /// dense region reuse one `MTLBuffer` instead of re-wrapping or copying.
    pub(crate) fn with_uma<R>(
        &self,
        compute: &xenora_metal::NativeCompute,
        run: impl FnOnce(&xenora_metal::UmaSharedBuffer, usize) -> Option<R>,
    ) -> Result<Option<R>, xenora_metal::MetalError> {
        let mut slot = self.uma.lock().unwrap_or_else(|e| e.into_inner());
        if slot.is_none() {
            let Some((region, offset)) = self.shared_region() else {
                return Ok(None);
            };
            let buffer =
                xenora_metal::UmaSharedBuffer::wrap_shared_region(compute.device(), region)?;
            *slot = Some(DenseUmaView { buffer, offset });
        }
        let view = slot.as_ref().expect("cached UMA view");
        Ok(run(&view.buffer, view.offset))
    }

    #[cfg(test)]
    pub(crate) fn keeper_strong_count(&self) -> usize {
        Arc::strong_count(&self.bytes)
    }
}

// Each snapshot owns its lock. Readers and writers of the same live
// page synchronize here; snapshots share bytes only until the next write.
struct ResidentPage(std::sync::RwLock<Arc<[u8; W49_PAGE]>>);

impl Clone for ResidentPage {
    fn clone(&self) -> Self {
        Self(std::sync::RwLock::new(Arc::clone(&self.0.read().unwrap())))
    }
}

impl ResidentPage {
    fn zeroed() -> Self {
        Self(std::sync::RwLock::new(Arc::new([0; W49_PAGE])))
    }

    fn exclusive(&mut self) -> &mut [u8; W49_PAGE] {
        Arc::make_mut(self.0.get_mut().unwrap())
    }
}

#[derive(Clone)]
enum RegionData {
    Dense(DenseRegion),
    Wave49 {
        len: usize,
        // Snapshots own their page tables and resident charges. Only immutable
        // payloads are shared; every in-place write detaches the touched page.
        pages: BTreeMap<usize, ResidentPage>,
    },
    PhoenixPhysical {
        views: Vec<PhoenixPhysicalSlice>,
    },
    MappedView {
        logical_len: usize,
        mapped_len: usize,
        section_offset: u64,
        backing: Arc<Mutex<SparsePageStorage>>,
        private_pages: Option<BTreeMap<u64, Box<[u8; SPARSE_PAGE_SIZE]>>>,
    },
}

#[test]
fn physical_plan_tracks_zero_prefix_across_unaligned_views() {
    let store = Arc::new(Mutex::new(SparsePageStorage::default()));
    let region = RegionData::PhoenixPhysical {
        views: (0..2)
            .map(|i| PhoenixPhysicalSlice {
                store: store.clone(),
                offset: (i * PHOENIX_PHYSICAL_PAGE) as u64,
            })
            .collect(),
    };
    let mut src = vec![0; PHOENIX_PHYSICAL_PAGE + 1];
    assert!(region.plan_write(1, &src).physical_zero_fill);
    for index in [0, 4095, 4096, 65534, 65535, 65536] {
        src[index] = 1;
        let plan = region.plan_write(1, &src);
        assert!(!plan.physical_zero_fill);
        assert_eq!(plan.needed_pages, 1);
        for page in 0..17 {
            assert_eq!(plan.chunks.get(page).nonzero, page == (index + 1) / 4096);
        }
        src[index] = 0;
    }
}

impl RegionData {
    fn len(&self) -> usize {
        match self {
            Self::Dense(bytes) => bytes.len(),
            Self::Wave49 { len, .. } => *len,
            Self::PhoenixPhysical { views } => views.len() * PHOENIX_PHYSICAL_PAGE,
            Self::MappedView { mapped_len, .. } => *mapped_len,
        }
    }

    fn is_empty(&self) -> bool {
        self.len() == 0
    }

    fn read(&self, offset: usize, dst: &mut [u8]) {
        debug_assert!(offset <= self.len() && dst.len() <= self.len() - offset);
        match self {
            Self::Dense(bytes) => bytes.read(offset..offset + dst.len(), dst),
            Self::Wave49 { pages, .. } => {
                let within = offset % W49_PAGE;
                if !dst.is_empty() && dst.len() <= W49_PAGE - within {
                    if let Some(page) = pages.get(&(offset / W49_PAGE)) {
                        let guard = page.0.read().unwrap();
                        copy_page_bytes(dst, &guard[within..within + dst.len()]);
                    } else {
                        dst.fill(0);
                    }
                    return;
                }
                let mut done = 0;
                while done < dst.len() {
                    let pos = offset + done;
                    let within = pos % W49_PAGE;
                    let take = (W49_PAGE - within).min(dst.len() - done);
                    let out = &mut dst[done..done + take];
                    if let Some(page) = pages.get(&(pos / W49_PAGE)) {
                        out.copy_from_slice(&page.0.read().unwrap()[within..within + take]);
                    } else {
                        out.fill(0);
                    }
                    done += take;
                }
            }
            Self::PhoenixPhysical { views } => {
                // Skip both chunk walks when one view and one backing page
                // cover the load. Aliases still take the same store lock.
                let within = offset % PHOENIX_PHYSICAL_PAGE;
                if !dst.is_empty() && dst.len() <= PHOENIX_PHYSICAL_PAGE - within {
                    let view = &views[offset / PHOENIX_PHYSICAL_PAGE];
                    let pos = view.offset + within as u64;
                    let start = (pos % SPARSE_PAGE_SIZE as u64) as usize;
                    let store = view.store.lock().expect("physical backing");
                    if dst.len() <= SPARSE_PAGE_SIZE - start
                        && dst.len() as u64 <= store.len.saturating_sub(pos)
                    {
                        match store.pages.get(&(pos / SPARSE_PAGE_SIZE as u64)) {
                            Some(page) => copy_page_bytes(dst, &page[start..start + dst.len()]),
                            None => dst.fill(0),
                        }
                    } else {
                        let n = store.read_at(pos, dst);
                        debug_assert_eq!(n, dst.len());
                        dst[n..].fill(0);
                    }
                    return;
                }
                let mut done = 0;
                while done < dst.len() {
                    let pos = offset + done;
                    let within = pos % PHOENIX_PHYSICAL_PAGE;
                    let take = (PHOENIX_PHYSICAL_PAGE - within).min(dst.len() - done);
                    let view = &views[pos / PHOENIX_PHYSICAL_PAGE];
                    let n = view
                        .store
                        .lock()
                        .expect("physical backing")
                        .read_at(view.offset + within as u64, &mut dst[done..done + take]);
                    debug_assert_eq!(n, take);
                    dst[done + n..done + take].fill(0);
                    done += take;
                }
            }
            Self::MappedView {
                logical_len,
                section_offset,
                backing,
                private_pages,
                ..
            } => {
                let backing = backing.lock().expect("mapped section backing");
                let mut done = 0usize;
                while done < dst.len() {
                    let view_pos = offset + done;
                    let within = view_pos % SPARSE_PAGE_SIZE;
                    let take = (SPARSE_PAGE_SIZE - within).min(dst.len() - done);
                    let out = &mut dst[done..done + take];
                    if view_pos >= *logical_len {
                        out.fill(0);
                    } else {
                        let valid = take.min(*logical_len - view_pos);
                        let abs_off = *section_offset + view_pos as u64;
                        let abs_page = abs_off / SPARSE_PAGE_SIZE as u64;
                        let page_off = (abs_off % SPARSE_PAGE_SIZE as u64) as usize;
                        if let Some(priv_page) =
                            private_pages.as_ref().and_then(|map| map.get(&abs_page))
                        {
                            out[..valid].copy_from_slice(&priv_page[page_off..page_off + valid]);
                        } else {
                            let read = backing.read_at(abs_off, &mut out[..valid]);
                            out[read..valid].fill(0);
                        }
                        out[valid..].fill(0);
                    }
                    done += take;
                }
            }
        }
    }

    /// Single read-only planning pass over a write: per backing-page
    /// chunk, whether the source bytes are nonzero and whether the
    /// page already exists, plus the total count of pages the write
    /// would materialize. Zero writes to absent pages are free, and
    /// pages this same write would reclaim are not credited (the
    /// preflight never undercounts; repeated PhoenixPhysical aliases
    /// of one store page are counted per occurrence, as before).
    /// Dense and mapped-view backing needs no preflight count.
    fn plan_write(&self, offset: usize, src: &[u8]) -> RegionWritePlan {
        let mut plan = RegionWritePlan::default();
        match self {
            Self::Dense(_) | Self::MappedView { .. } => {}
            Self::Wave49 { pages, .. } => {
                let mut done = 0;
                while done < src.len() {
                    let pos = offset + done;
                    let take = (W49_PAGE - pos % W49_PAGE).min(src.len() - done);
                    let present = pages.contains_key(&(pos / W49_PAGE));
                    let nonzero = page_has_data(&src[done..done + take]);
                    if nonzero && !present {
                        plan.needed_pages += 1;
                    }
                    plan.chunks.push(WriteChunk { nonzero, present });
                    done += take;
                }
            }
            Self::PhoenixPhysical { views } => {
                // Keep the proven zero prefix when a large write turns out
                // to contain data. Source and backing pages may be unaligned.
                let zero_prefix = if src.len() >= PHOENIX_PHYSICAL_PAGE {
                    let Some(first) = src.chunks(W49_PAGE).position(page_has_data) else {
                        plan.physical_zero_fill = true;
                        return plan;
                    };
                    first * W49_PAGE
                } else {
                    0
                };
                let mut done = 0;
                while done < src.len() {
                    let pos = offset + done;
                    let within = pos % PHOENIX_PHYSICAL_PAGE;
                    let seg_take = (PHOENIX_PHYSICAL_PAGE - within).min(src.len() - done);
                    let view = &views[pos / PHOENIX_PHYSICAL_PAGE];
                    let mut backing = view.store.lock().expect("physical backing");
                    let mut seg_done = 0;
                    while seg_done < seg_take {
                        let abs = view.offset + (within + seg_done) as u64;
                        let page_within = (abs % W49_PAGE as u64) as usize;
                        let take = (W49_PAGE - page_within).min(seg_take - seg_done);
                        let src_off = done + seg_done;
                        let present = backing.pages.contains_key(&(abs / W49_PAGE as u64));
                        let end = src_off + take;
                        let nonzero = end > zero_prefix
                            && page_has_data(&src[src_off.max(zero_prefix)..end]);
                        if nonzero && !present {
                            plan.needed_pages += 1;
                        }
                        plan.chunks.push(WriteChunk { nonzero, present });
                        seg_done += take;
                    }
                    done += seg_take;
                }
            }
        }
        plan
    }

    /// Write `src` through a plan from [`Self::plan_write`] for the
    /// same span: the planned nonzero/present flags replace the
    /// source rescans and presence lookups the unplanned write paid
    /// twice (once here, once in its old preflight). PhoenixPhysical
    /// backing is locked once per 64 KiB view segment. The memmove
    /// copy itself is unchanged.
    fn write_planned(&mut self, offset: usize, src: &[u8], plan: &RegionWritePlan) {
        debug_assert!(offset <= self.len() && src.len() <= self.len() - offset);
        if plan.physical_zero_fill {
            self.wave51_fill(offset, src.len(), 0);
            return;
        }
        match self {
            Self::Dense(bytes) => bytes.get_mut()[offset..offset + src.len()].copy_from_slice(src),
            Self::Wave49 { pages, .. } => {
                let mut done = 0;
                let mut chunk_index = 0usize;
                while done < src.len() {
                    let pos = offset + done;
                    let within = pos % W49_PAGE;
                    let take = (W49_PAGE - within).min(src.len() - done);
                    let key = pos / W49_PAGE;
                    let input = &src[done..done + take];
                    let planned = plan.chunks.get(chunk_index);
                    chunk_index += 1;
                    // Do not instantiate untouched all-zero pages. Full-page
                    // zeroing also releases already materialized backing.
                    if planned.nonzero {
                        let page = pages.entry(key).or_insert_with(ResidentPage::zeroed);
                        page.exclusive()[within..within + take].copy_from_slice(input);
                    } else if within == 0 && take == W49_PAGE {
                        if planned.present {
                            pages.remove(&key);
                        }
                    } else if planned.present {
                        if let Some(page) = pages.get_mut(&key) {
                            page.exclusive()[within..within + take].fill(0);
                        }
                    }
                    done += take;
                }
            }
            Self::PhoenixPhysical { views } => {
                let mut done = 0;
                let mut chunk_index = 0usize;
                while done < src.len() {
                    let pos = offset + done;
                    let within = pos % PHOENIX_PHYSICAL_PAGE;
                    let seg_take = (PHOENIX_PHYSICAL_PAGE - within).min(src.len() - done);
                    let view = &views[pos / PHOENIX_PHYSICAL_PAGE];
                    let mut backing = view.store.lock().expect("physical backing");
                    let mut seg_done = 0;
                    while seg_done < seg_take {
                        let abs = view.offset + (within + seg_done) as u64;
                        let page_within = (abs % W49_PAGE as u64) as usize;
                        let take = (W49_PAGE - page_within).min(seg_take - seg_done);
                        let src_off = done + seg_done;
                        let input = &src[src_off..src_off + take];
                        let key = abs / W49_PAGE as u64;
                        let planned = plan.chunks.get(chunk_index);
                        chunk_index += 1;
                        if planned.nonzero {
                            let page = backing
                                .pages
                                .entry(key)
                                .or_insert_with(|| Box::new([0; W49_PAGE]));
                            page[page_within..page_within + take].copy_from_slice(input);
                        } else if page_within == 0 && take == W49_PAGE {
                            // Unconditional, unlike Wave49 above: an
                            // earlier chunk of this same write may have
                            // materialized this page through an alias
                            // view, after the plan recorded it absent.
                            backing.pages.remove(&key);
                        } else {
                            let reclaim = match backing.pages.get_mut(&key) {
                                Some(page) => {
                                    page[page_within..page_within + take].fill(0);
                                    page[..page_within].iter().all(|&v| v == 0)
                                        && page[page_within + take..].iter().all(|&v| v == 0)
                                }
                                None => false,
                            };
                            if reclaim {
                                backing.pages.remove(&key);
                            }
                        }
                        seg_done += take;
                    }
                    done += seg_take;
                }
            }
            Self::MappedView {
                logical_len,
                section_offset,
                backing,
                private_pages,
                ..
            } => {
                let mut backing = backing.lock().expect("mapped section backing");
                let mut done = 0usize;
                while done < src.len() {
                    let view_pos = offset + done;
                    let within = view_pos % SPARSE_PAGE_SIZE;
                    let take = (SPARSE_PAGE_SIZE - within).min(src.len() - done);
                    if view_pos < *logical_len {
                        let valid = take.min(*logical_len - view_pos);
                        let abs_off = *section_offset + view_pos as u64;
                        let abs_page = abs_off / SPARSE_PAGE_SIZE as u64;
                        let page_off = (abs_off % SPARSE_PAGE_SIZE as u64) as usize;
                        let chunk = &src[done..done + valid];
                        if let Some(priv_map) = private_pages.as_mut() {
                            let page = priv_map.entry(abs_page).or_insert_with(|| {
                                let mut buf = Box::new([0u8; SPARSE_PAGE_SIZE]);
                                let page_start = abs_page * SPARSE_PAGE_SIZE as u64;
                                let view_end = *section_offset + *logical_len as u64;
                                let copy_len = view_end
                                    .saturating_sub(page_start)
                                    .min(SPARSE_PAGE_SIZE as u64)
                                    as usize;
                                if copy_len > 0 {
                                    backing.read_at(page_start, &mut buf[..copy_len]);
                                }
                                buf
                            });
                            page[page_off..page_off + valid].copy_from_slice(chunk);
                        } else {
                            let _ = backing.write_at(abs_off, chunk);
                        }
                    }
                    done += take;
                }
            }
        }
    }

    /// Count additional page payloads for a constant fill without building a buffer.
    fn wave51_fill_new_pages(&self, offset: usize, len: usize, byte: u8) -> u64 {
        if len == 0 || byte == 0 {
            return 0;
        }
        match self {
            Self::Dense(_) | Self::MappedView { .. } => 0,
            Self::PhoenixPhysical { views } => {
                let mut done = 0;
                let mut needed = 0u64;
                while done < len {
                    let pos = offset + done;
                    let within = pos % PHOENIX_PHYSICAL_PAGE;
                    let take = (PHOENIX_PHYSICAL_PAGE - within).min(len - done);
                    let view = &views[pos / PHOENIX_PHYSICAL_PAGE];
                    let start = view.offset + within as u64;
                    let first = start / W49_PAGE as u64;
                    let last = (start + take as u64 - 1) / W49_PAGE as u64;
                    let present = view
                        .store
                        .lock()
                        .expect("physical backing")
                        .pages
                        .range(first..=last)
                        .count() as u64;
                    needed += last - first + 1 - present;
                    done += take;
                }
                needed
            }
            Self::Wave49 { pages, .. } => {
                let first = offset / W49_PAGE;
                let last = (offset + len - 1) / W49_PAGE;
                (last - first + 1 - pages.range(first..=last).count()) as u64
            }
        }
    }

    /// Called only after complete address, permission and backing-budget checks.
    fn wave51_fill(&mut self, offset: usize, len: usize, byte: u8) {
        debug_assert!(offset <= self.len() && len <= self.len() - offset);
        if len == 0 {
            return;
        }
        let end = offset + len;
        match self {
            Self::Dense(bytes) => bytes.get_mut()[offset..end].fill(byte),
            Self::PhoenixPhysical { views } => {
                // One store lock per 64 KiB view segment; the constant
                // byte needs no per-chunk materialization buffer.
                let mut done = 0;
                while done < len {
                    let pos = offset + done;
                    let within = pos % PHOENIX_PHYSICAL_PAGE;
                    let take = (PHOENIX_PHYSICAL_PAGE - within).min(len - done);
                    phoenix_physical_fill(&views[pos / PHOENIX_PHYSICAL_PAGE], within, take, byte);
                    done += take;
                }
            }
            Self::MappedView { .. } => {
                unreachable!("wave51 fill applies only to Wave49 sparse regions")
            }
            Self::Wave49 { pages, .. } if byte == 0 => {
                // Inspect existing pages only. An untouched gigabyte of zeros
                // needs neither a temporary buffer nor new backing pages.
                let first = offset / W49_PAGE;
                let last = (end - 1) / W49_PAGE;
                // Small clears in a large heap must not walk unrelated pages
                // while the executor holds exclusive memory access.
                let removed = pages.extract_if(first..=last, |&key, page| {
                    let start = key * W49_PAGE;
                    let lo = offset.saturating_sub(start);
                    let hi = (end - start).min(W49_PAGE);
                    if lo == 0 && hi == W49_PAGE {
                        return true;
                    }
                    let page = page.exclusive();
                    page[lo..hi].fill(0);
                    !page_has_data(&page[..])
                });
                removed.for_each(drop);
            }
            Self::Wave49 { pages, .. } => {
                let first = offset / W49_PAGE;
                let last = (end - 1) / W49_PAGE;
                for key in first..=last {
                    let start = key * W49_PAGE;
                    let lo = offset.saturating_sub(start);
                    let hi = (end - start).min(W49_PAGE);
                    let page = pages.entry(key).or_insert_with(ResidentPage::zeroed);
                    page.exclusive()[lo..hi].fill(byte);
                }
            }
        }
    }

    fn resize_dense(&mut self, new_len: usize) -> Result<(), std::collections::TryReserveError> {
        match self {
            Self::Dense(bytes) => bytes.resize(new_len),
            Self::Wave49 { .. } | Self::MappedView { .. } | Self::PhoenixPhysical { .. } => {
                unreachable!("only ordinary heap allocations can resize")
            }
        }
    }
}

pub(crate) const USER_MIN_ADDRESS: u64 = 0x1_0000;
pub(crate) const USER_MAX_END: u64 = 0x7fff_ffff_0000;
const MAX_VIRTUAL_RESERVATIONS: usize = 16_384;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum VirtualError {
    InvalidParameter,
    InvalidAddress,
    OutOfMemory,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct MemoryQueryInfo {
    pub(crate) base: u64,
    pub(crate) allocation_base: u64,
    pub(crate) allocation_protect: u32,
    pub(crate) region_size: u64,
    pub(crate) state: u32,
    pub(crate) protect: u32,
    pub(crate) kind: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct VirtualReservation {
    base: u64,
    end: u64,
    allocation_protect: u32,
}

#[derive(Clone)]
struct MappedRegion {
    base: u64,
    data: RegionData,
    permissions: MemoryPermissions,
    guard: bool,
    allocation: AllocationKind,
    /// Base of the initial allocation this region came from. Splitting a
    /// region for `VirtualProtect` preserves it, so adjacent but independent
    /// allocations remain distinct ownership domains.
    allocation_base: u64,
    /// Initial protection recorded for mapped views (used by VirtualQuery).
    allocation_protect: u32,
}

/// Why a requested protection change was not made.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ProtectionError {
    Overflow,
    Unmapped(u64),
    CrossesAllocations,
    UnsupportedAllocation,
}

/// Committed-memory attributes exposed to the virtual-memory services.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct CommittedRegionInfo {
    pub(crate) base: u64,
    pub(crate) end: u64,
    pub(crate) allocation_base: u64,
    pub(crate) permissions: MemoryPermissions,
    pub(crate) image: bool,
}

impl MappedRegion {
    fn contains(&self, address: u64, size: usize) -> bool {
        let size_u64 = size as u64;
        let Some(end) = address.checked_add(size_u64) else {
            return false;
        };
        let region_end = self.base + self.data.len() as u64;
        address >= self.base && end <= region_end
    }
}

/// Where the program's own image is: its handle, size and entry point.
#[derive(Clone, Copy)]
pub(crate) struct MainImage {
    pub(crate) base: u64,
    pub(crate) size: u32,
    pub(crate) entry_point: u64,
}

/// Per-thread ownership of a runtime module's static TLS slot. The guest
/// slot contains a pointer, but releasing the allocation uses the loader's
/// own address, even if guest code changed the slot.
#[derive(Clone, Copy)]
struct RuntimeTlsSlot {
    owner: u64,
    array: u64,
    index: u32,
    storage: Option<u64>,
}

#[derive(Default)]
struct GuestCounter(AtomicU64);

// Cloning guest memory takes a snapshot, including the next timestamp.
impl Clone for GuestCounter {
    fn clone(&self) -> Self {
        Self(self.0.load(Ordering::SeqCst).into())
    }
}

/// Guest virtual memory address space.
#[derive(Default, Clone)]
pub struct GuestMemory {
    pub(crate) parallel_writes: Option<Arc<crate::graphics::ParallelWriteTable>>,
    regions: Vec<MappedRegion>,
    region_hits: RegionHits,
    cxiv_physical_pages: std::collections::BTreeMap<u64, SparsePageStorage>,
    clxxxiv_physical_flags: std::collections::BTreeMap<u64, u64>,
    cxiv_next_physical: u64,
    /// Exact requested size of each live heap allocation, keyed by owning
    /// heap and base. Heap commits are page granular (see
    /// `map_heap_allocation`), so the region length is the commit, not the
    /// size the guest asked for; the Win32 heap APIs report the requested
    /// size. The heap is part of the key so a release attempt on the wrong
    /// heap cannot erase another heap's size record.
    heap_exact_bytes: std::collections::HashMap<(u64, u64), usize>,
    /// Complete `[base, end)` spans retained for explicit module images. The
    /// committed headers and sections remain ordinary regions inside these
    /// spans; the records themselves cost no per-byte backing and exist so
    /// later allocations cannot reuse the uncommitted holes.
    module_reservations: Vec<(u64, u64)>,
    virtual_reservations: Vec<VirtualReservation>,
    wave48_sparse: Vec<(u64, u64)>,
    cxxvi_placeholders: std::collections::BTreeMap<u64, (u64, Option<u32>)>,
    cxxvii_mapped_tokens: std::collections::BTreeSet<u64>,
    scatter_regions: std::collections::BTreeSet<u64>,
    // Canonical token -> physical bytes. Count resident storage once, not per alias.
    phoenix_physical_bindings: BTreeMap<u64, PhoenixPhysicalSlice>,
    phoenix_physical_stores: Vec<Arc<Mutex<SparsePageStorage>>>,
    cxxvii_mapped_ranges: std::collections::BTreeMap<u64, (u64, u32, Vec<u64>)>,
    wave48_gpu_count: Option<u32>,
    wave50_limits: Option<Wave50Budget>,
    runtime_tls_slots: Vec<RuntimeTlsSlot>,
    initial_tls_indexes: std::collections::BTreeSet<u32>,
    private_heaps: std::collections::BTreeSet<u64>,
    private_heap_serial: u64,
    // Stable errno pointers indexed by the guest thread's TEB address.
    crt_errno: std::collections::BTreeMap<u64, u64>,
    // Process-owned, distinct MSVCP narrow collate/ctype locale::id cells.
    // Cloned with the address space so a preparation rollback restores both
    // the bytes and the cached addresses. Not allocated from a guest heap.
    phoenix_locale_ids: [Option<u64>; 2],
    private_crt_errno: std::collections::BTreeMap<u64, u64>,
    phoenix_private_heap: Option<u64>,
    phoenix_private_aligned_heap: Option<u64>,
    pub(crate) callback_frames:
        std::collections::BTreeMap<(u64, u64), crate::imports::CallbackFrame>,
    /// The program's image, for module services.
    pub(crate) main_image: Option<MainImage>,
    /// Function tables of the mapped images, for exception dispatch.
    pub(crate) function_tables: Vec<crate::exceptions::FunctionTable>,
    /// Exception dispatches waiting for a guest handler, by TEB and stack slot.
    pub(crate) exception_frames:
        std::collections::BTreeMap<(u64, u64), crate::exceptions::Dispatch>,
    /// `__C_specific_handler` calls waiting for a guest filter or termination
    /// handler, by TEB and stack slot.
    pub(crate) scope_frames: std::collections::BTreeMap<(u64, u64), crate::exceptions::ScopeWalk>,
    /// Microsoft C++ EH3 funclet calls waiting to return, by TEB and stack slot.
    pub(crate) eh3_frames: std::collections::BTreeMap<(u64, u64), crate::exceptions::Eh3Frame>,
    /// EH3 catch plans that survive the unwind to their catch frame, by TEB
    /// and establisher frame.
    pub(crate) eh3_catches: std::collections::BTreeMap<(u64, u64), crate::exceptions::Eh3Catch>,
    /// Standard-library exception objects constructed by the recovered MSVC
    /// `_Throw_C_error` and `_X...` helpers, by their guest object address.
    /// These are private Xenora objects, not guest-programmed class objects.
    pub(crate) msvc_exceptions:
        std::collections::BTreeMap<u64, crate::exceptions::RuntimeClassException>,
    /// The unmapped address the last failed checked write stopped at. A data
    /// fault at this address was a write, which an access-violation record
    /// reports; [`MemoryError::UnmappedAddress`] does not say.
    pub(crate) write_fault: Option<u64>,
    /// The filter `SetUnhandledExceptionFilter` stored, or 0 for none. One
    /// filter serves every guest thread of the process.
    pub(crate) unhandled_filter: u64,
    /// Vectored exception handlers in call order: the first entry runs first.
    /// One list serves every guest thread of the process, like
    /// `unhandled_filter`.
    pub(crate) vectored_handlers: Vec<crate::exceptions::VectoredHandler>,
    /// The handle the next `AddVectoredExceptionHandler` call hands out.
    pub(crate) next_vectored_handle: u64,
    /// Vectored handler calls waiting to return, by TEB and stack slot.
    pub(crate) vectored_frames:
        std::collections::BTreeMap<(u64, u64), crate::exceptions::VectoredCall>,
    /// The guest time-stamp counter: the value the next RDTSC/RDTSCP reads. One
    /// counter serves every guest thread of the process. It lives here, not in
    /// `CpuState`, because exception dispatch restores earlier register
    /// snapshots, which would move a per-register counter backward.
    time_stamp_counter: GuestCounter,
}

impl GuestMemory {
    /// Create a new empty guest address space.
    pub fn new() -> Self {
        Self::default()
    }

    /// The value the next RDTSC/RDTSCP reads. It is 0 when the address space is
    /// created. Only those instructions and
    /// [`GuestMemory::advance_time_stamp_counter_to`] change it; no host timer is read.
    pub fn time_stamp_counter(&self) -> u64 {
        self.time_stamp_counter.0.load(Ordering::SeqCst)
    }

    /// Move the guest time-stamp counter forward to `value`. A value at or
    /// below the current one changes nothing, so this never moves it backward.
    pub fn advance_time_stamp_counter_to(&mut self, value: u64) {
        let counter = self.time_stamp_counter.0.get_mut();
        *counter = (*counter).max(value);
    }

    /// The counter for one RDTSC/RDTSCP, which then advances it by one, modulo 2^64.
    pub(crate) fn read_time_stamp_counter(&self) -> u64 {
        self.time_stamp_counter.0.fetch_add(1, Ordering::SeqCst)
    }

    /// Run one exclusive window over the dense region containing `address`,
    /// needing only `&self`.
    ///
    /// The region's own lock is the interior mutability that makes the
    /// exclusive view sound while other host threads keep using
    /// `&GuestMemory` for shared reads and writes (the concurrent executor's
    /// `SharedMemory` handle). Returns `None` when no committed region covers
    /// `address`, the region is a guard or not writable, or its backing is
    /// not dense.
    pub fn with_dense_exclusive<R>(
        &self,
        address: u64,
        run: impl FnOnce(&mut Vec<u8>) -> R,
    ) -> Option<R> {
        let (_, region) = self.first_ending_after(address)?;
        let region_end = region.base + region.data.len() as u64;
        if region.guard
            || !region.permissions.write
            || address < region.base
            || address.checked_add(1)? > region_end
        {
            return None;
        }
        let RegionData::Dense(bytes) = &region.data else {
            return None;
        };
        Some(bytes.with_exclusive(run))
    }
}

include!("memory_parts/regions.rs");

include!("memory_parts/budgets.rs");

include!("memory_parts/heap.rs");

include!("memory_parts/access.rs");

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
#[path = "memory_parts/stitch.rs"]
mod stitch;

include!("memory_parts/virtual.rs");

include!("memory_parts/tests.rs");
impl GuestMemory {
    /// Every half-open interval of the address space that module placement
    /// must treat as occupied: committed regions and retained module
    /// reservation spans. Runtime module loading needs the true state of the
    /// address space, not the startup-only static list.
    pub(crate) fn occupied_intervals(&self) -> Vec<(u64, u64)> {
        let mut union = Vec::with_capacity(
            self.regions.len()
                + self.module_reservations.len()
                + self.wave48_sparse.len()
                + self.virtual_reservations.len(),
        );
        self.visit_occupied_intervals(|start, end| union.push((start, end)));
        union
    }

    /// Stream the same union to consumers that only need a single pass.
    pub(crate) fn visit_occupied_intervals(&self, mut visit: impl FnMut(u64, u64)) {
        // Every source stream is already sorted by start address: regions
        // by base (the table invariant in `memory_parts/access.rs`),
        // module reservations sorted on insert, Wave48 holes kept sorted
        // at every push/splice/assignment, and virtual reservations
        // inserted by base. Merging the four sorted streams therefore
        // yields the same start order as collecting and sorting, ends
        // need not be sorted, so no collect-and-sort pass is needed.
        // Coalesce overlapping and adjacent intervals into their union.
        // Committed module headers and sections lie inside their retained
        // reservation span by design, and the layout planner requires a
        // non-overlapping view of unusable memory.
        let mut pending: Option<(u64, u64)> = None;
        let (mut region_index, mut module_index, mut wave48_index, mut virtual_index) =
            (0, 0, 0, 0);
        loop {
            // Next smallest start among the stream heads; ties keep the
            // earlier stream's head, which cannot change the union
            // because equal starts coalesce by maximum end below.
            let mut next: Option<(u64, u64)> = None;
            let mut advance = 0u8;
            if let Some(region) = self.regions.get(region_index) {
                let candidate = (region.base, region.base + region.data.len() as u64);
                if next.is_none_or(|current| candidate.0 < current.0) {
                    next = Some(candidate);
                    advance = 0;
                }
            }
            if let Some(&candidate) = self.module_reservations.get(module_index)
                && next.is_none_or(|current| candidate.0 < current.0)
            {
                next = Some(candidate);
                advance = 1;
            }
            if let Some(&candidate) = self.wave48_sparse.get(wave48_index)
                && next.is_none_or(|current| candidate.0 < current.0)
            {
                next = Some(candidate);
                advance = 2;
            }
            if let Some(reservation) = self.virtual_reservations.get(virtual_index) {
                let candidate = (reservation.base, reservation.end);
                if next.is_none_or(|current| candidate.0 < current.0) {
                    next = Some(candidate);
                    advance = 3;
                }
            }
            let Some((start, end)) = next else {
                break;
            };
            match advance {
                0 => region_index += 1,
                1 => module_index += 1,
                2 => wave48_index += 1,
                _ => virtual_index += 1,
            }
            match pending.as_mut() {
                Some((_, last_end)) if start <= *last_end => {
                    *last_end = (*last_end).max(end);
                }
                _ => {
                    if let Some((lo, hi)) = pending.replace((start, end)) {
                        visit(lo, hi);
                    }
                }
            }
        }
        if let Some((lo, hi)) = pending {
            visit(lo, hi);
        }
    }
}

impl GuestMemory {
    /// Experimental allocation-only contract: 64 KiB guest-owned logical
    /// pages, with zero-initialized sparse backing; no CPU or GPU aliases yet.
    pub(crate) fn cxiv_allocate_pages(
        &mut self,
        flags: u64,
        count_ptr: u64,
        array: u64,
    ) -> Result<u64, u32> {
        const MAX_PAGES: usize = 16 * 1024 * 1024 * 1024usize / 65536;
        let extended = std::env::var_os("XENORA_CLXXXIV_PHYSICAL_FLAGS").is_some_and(|v| v == "1");

        if !clxxxiv_physical_flags_supported(flags, extended) {
            return Err(50);
        }
        if count_ptr == 0 || array == 0 || count_ptr % 8 != 0 || array % 8 != 0 {
            return Err(87);
        }
        let count = self.read_u64(count_ptr).map_err(|_| 998u32)?;
        let n = usize::try_from(count).map_err(|_| 87u32)?;
        if n == 0 || n > MAX_PAGES {
            return Err(87);
        }
        if n > MAX_PAGES.saturating_sub(self.cxiv_physical_pages.len()) {
            return Err(8);
        }
        let bytes = n.checked_mul(8).ok_or(87u32)?;
        let end = array.checked_add(bytes as u64).ok_or(87u32)?;
        let count_end = count_ptr.checked_add(8).ok_or(87u32)?;
        if array < count_end && count_ptr < end {
            return Err(87);
        }
        self.validate_access(array, bytes, "write")
            .map_err(|_| 998u32)?;
        self.validate_access(count_ptr, 8, "write")
            .map_err(|_| 998u32)?;
        // Tokens are software-only aligned identifiers, not host PFNs.
        let first = self.cxiv_next_physical.max(0x10000);
        let next = first
            .checked_add(count.checked_mul(16).ok_or(8u32)?)
            .ok_or(8u32)?;
        let mut raw = Vec::new();
        raw.try_reserve_exact(bytes).map_err(|_| 8u32)?;
        for i in 0..count {
            raw.extend_from_slice(&(first + i * 16).to_le_bytes());
        }
        // Full allocation only. The in/out count already equals the actual count.
        self.write_bytes(array, &raw).map_err(|_| 998u32)?;
        for i in 0..count {
            let mut page = SparsePageStorage::default();
            page.set_len(65536);
            let token = first + i * 16;

            self.cxiv_physical_pages.insert(token, page);
            self.clxxxiv_physical_flags.insert(token, flags);
        }
        self.cxiv_next_physical = next;
        Ok(count)
    }

    pub(crate) fn cxiv_free_pages(&mut self, count: u64, array: u64) -> Result<(), u32> {
        let n = usize::try_from(count).map_err(|_| 87u32)?;
        if n == 0 {
            return Ok(());
        }
        if array == 0 || array % 8 != 0 {
            return Err(87);
        }
        let bytes = n.checked_mul(8).ok_or(87u32)?;
        self.validate_access(array, bytes, "read")
            .map_err(|_| 998u32)?;
        for i in 0..count {
            let p = array.checked_add(i * 8).ok_or(87u32)?;
            let token = self.read_u64(p).map_err(|_| 998u32)?;
            // Unknown, duplicate, or still-mapped tokens are ignored: the
            // reference model frees what it can and always succeeds, and
            // mapped views keep their backing alive.
            if self.cxxvii_mapped_tokens.contains(&token) {
                continue;
            }
            self.cxiv_physical_pages.remove(&token);
            self.clxxxiv_physical_flags.remove(&token);
        }
        Ok(())
    }
}

#[cfg(test)]
mod phoenix_cxiv_tests {
    use super::*;
    #[test]
    fn cxiv_physical_lifetime_and_rejections() {
        let mut m = GuestMemory::new();
        m.map_region(0x100000, 4096, MemoryPermissions::READ_WRITE)
            .unwrap();
        let count = 0x100000;
        let array = 0x100100;
        m.write_u64(count, 2).unwrap();
        assert_eq!(m.cxiv_allocate_pages(0, count, array), Err(50));
        assert_eq!(m.cxiv_allocate_pages(0x280, count, count), Err(87));
        assert!(m.cxiv_physical_pages.is_empty());
        assert_eq!(m.cxiv_allocate_pages(0x280, count, array), Ok(2));
        assert_eq!(m.read_u64(count).unwrap(), 2);
        let a = m.read_u64(array).unwrap();
        let b = m.read_u64(array + 8).unwrap();
        assert_ne!(a, b);
        assert_eq!(m.cxiv_physical_pages[&a].len(), 65536);
        assert_eq!(m.cxiv_physical_pages[&a].allocated_bytes(), 0);
        m.write_u64(array + 8, a).unwrap();
        // Duplicate token in one call: first occurrence frees, the repeat
        // is ignored (reference lenient-free semantics).
        assert_eq!(m.cxiv_free_pages(2, array), Ok(()));
        assert_eq!(m.cxiv_physical_pages.len(), 1);
        m.write_u64(array + 8, b).unwrap();
        assert_eq!(m.cxiv_free_pages(2, array), Ok(()));
        // Double-free of already-released tokens is tolerated.
        assert_eq!(m.cxiv_free_pages(2, array), Ok(()));
        assert!(m.cxiv_physical_pages.is_empty());
        assert_eq!(m.cxiv_allocate_pages(0x280, count, array), Ok(2));
        assert_ne!(m.read_u64(array).unwrap(), a);
    }
}

#[cfg(test)]
mod phoenix_clxviii_tests {
    use super::*;

    #[test]
    fn phoenix_clxviii_arena_budget() {
        let mut m = GuestMemory::new();

        let existing = m
            .map_virtual_allocation(0, 12288, MemoryPermissions::READ_WRITE)
            .unwrap();

        let result = m.map_virtual_allocation(0, 64 * 1024 * 1024, MemoryPermissions::READ_WRITE);

        let enabled = std::env::var_os("XENORA_CLXVIII_XMEM_BUDGET").is_some_and(|v| v == "1");

        if enabled {
            let arena = result.expect("64 MiB arena");
            assert_eq!(arena & 0xffff, 0);

            m.write_u8(arena, 0x5a).unwrap();
            m.write_u8(arena + 0x3ffffff, 0xa5).unwrap();

            assert_eq!(m.read_u8(arena), Ok(0x5a));
            assert_eq!(m.read_u8(arena + 0x3ffffff), Ok(0xa5));

            assert!(
                m.map_virtual_allocation(0, 64 * 1024 * 1024, MemoryPermissions::READ_WRITE,)
                    .is_err()
            );

            assert!(m.release_virtual_allocation(arena));
        } else {
            assert!(result.is_err());
        }

        assert!(m.release_virtual_allocation(existing));
    }
}

#[cfg(test)]
mod phoenix_clxxvii_tests {
    use super::*;

    #[test]
    fn phoenix_clxxvii_sparse_containment() {
        let mut m = GuestMemory::new();

        m.wave50_limits = Some(Wave50Budget {
            logical: 2 * W49_ALIGN,
            resident: 2 * W49_PAGE as u64,
        });

        m.wave48_configure_gpu_va(4).unwrap();

        let base = m.wave49_commit_gpu_va(W49_ALIGN).unwrap();

        assert_eq!(
            m.clxxvii_sparse_backing(base, 6144),
            Some((base, W49_ALIGN))
        );

        assert_eq!(
            m.clxxvii_sparse_backing(base + 4096, 6144),
            Some((base, W49_ALIGN))
        );

        assert_eq!(m.clxxvii_sparse_backing(base + W49_ALIGN - 2, 4), None);

        assert_eq!(m.clxxvii_sparse_backing(base, 0), None);
        assert_eq!(m.clxxvii_sparse_backing(u64::MAX, 2), None);

        // Provenance disappears on release.
        assert!(m.wave49_release_gpu_va(base));

        assert_eq!(m.clxxvii_sparse_backing(base, 6144), None);
    }

    #[test]
    fn phoenix_clxxvii_reject_ordinary_memory() {
        let mut m = GuestMemory::new();

        m.map_region(0x10000, 4096, MemoryPermissions::READ_WRITE)
            .unwrap();

        assert_eq!(m.clxxvii_sparse_backing(0x10000, 64), None);
    }
}

// CLXXXIV: bounded experimental physical allocation attributes.
//
// Flags remain distinct metadata. Native cache policy and GPU
// coherency semantics have not yet been established.
fn clxxxiv_physical_flags_supported(flags: u64, _extended: bool) -> bool {
    // Observed shapes: plain (0x280), TileHeap (0x380) and 0x180, which the
    // title requests during boot. The reference model ignores the flag word
    // entirely, and Xenora only records it per page (no consumer branches on
    // it), so admitting another observed shape cannot change mapping
    // behaviour; a shape no reference ever used stays refused.
    flags == 0x180 || flags == 0x280 || flags == 0x380
}

#[cfg(test)]
mod phoenix_clxxxiv_tests {
    use super::*;

    #[test]
    fn phoenix_clxxxiv_flag_validation() {
        assert!(clxxxiv_physical_flags_supported(0x280, false));

        assert!(clxxxiv_physical_flags_supported(0x280, true));

        assert!(clxxxiv_physical_flags_supported(0x380, true));

        assert!(clxxxiv_physical_flags_supported(0x380, false));

        // The boot's 0x180 request: the reference ignores the flag word and
        // Xenora only records it, so the shape is admitted.
        assert!(clxxxiv_physical_flags_supported(0x180, false));
        assert!(clxxxiv_physical_flags_supported(0x180, true));

        for flags in [0, 0x181, 0x381, 0x480, u64::MAX] {
            assert!(!clxxxiv_physical_flags_supported(flags, true));
        }
    }

    #[test]
    fn phoenix_clxxxiv_metadata_lifetime() {
        let mut m = GuestMemory::new();

        m.map_region(0x100000, 4096, MemoryPermissions::READ_WRITE)
            .unwrap();

        let count = 0x100000;
        let array = 0x100100;

        m.write_u64(count, 2).unwrap();

        assert_eq!(m.cxiv_allocate_pages(0x280, count, array), Ok(2));

        let first = m.read_u64(array).unwrap();
        let second = m.read_u64(array + 8).unwrap();

        assert_eq!(m.clxxxiv_physical_flags.get(&first), Some(&0x280));

        assert_eq!(m.clxxxiv_physical_flags.get(&second), Some(&0x280));

        assert_eq!(m.cxiv_physical_pages[&first].allocated_bytes(), 0);

        assert_eq!(m.cxiv_free_pages(2, array), Ok(()));

        assert!(m.clxxxiv_physical_flags.is_empty());
        assert!(m.cxiv_physical_pages.is_empty());
    }

    #[test]
    fn phoenix_clxxxiv_extended_allocation() {
        // The 0x380 (TileHeap) shape is admitted unconditionally, like the
        // reference model's always-on exports (see
        // `clxxxiv_physical_flags_supported` and the flag-validation test).
        let mut m = GuestMemory::new();

        m.map_region(0x100000, 4096, MemoryPermissions::READ_WRITE)
            .unwrap();

        let count = 0x100000;
        let array = 0x100100;

        m.write_u64(count, 4).unwrap();

        let result = m.cxiv_allocate_pages(0x380, count, array);

        assert_eq!(result, Ok(4));

        for i in 0..4 {
            let token = m.read_u64(array + i * 8).unwrap();

            assert_eq!(m.clxxxiv_physical_flags.get(&token), Some(&0x380));

            assert_eq!(m.cxiv_physical_pages[&token].len(), 65536);

            assert_eq!(m.cxiv_physical_pages[&token].allocated_bytes(), 0);
        }

        assert_eq!(m.cxiv_free_pages(4, array), Ok(()));

        assert!(m.clxxxiv_physical_flags.is_empty());
    }
}

#[cfg(test)]
mod phoenix_scatter_tests {
    use super::*;

    #[test]
    fn phoenix_scatter_large_initial_mapping() {
        const N: u64 = 6720;
        const PAGE: u64 = 65536;
        const ADDRESSES: u64 = 0x100000;
        const TOKENS: u64 = 0x110000;
        const COUNT: u64 = 0x11f000;

        let mut m = GuestMemory::new();
        m.wave48_configure_gpu_va(4).unwrap();

        m.map_region(ADDRESSES, 0x20000, MemoryPermissions::READ_WRITE)
            .unwrap();

        m.write_u64(COUNT, N).unwrap();

        assert_eq!(m.cxiv_allocate_pages(0x280, COUNT, TOKENS), Ok(N));

        let base = m.wave48_reserve_gpu_va(0, (N + 2) * PAGE).unwrap();

        for i in 0..N {
            m.write_u64(ADDRESSES + i * 8, base + (i + 1) * PAGE)
                .unwrap();
        }

        let before = m.wave50_xmem_usage();

        assert_eq!(m.phoenix_scatter_map(ADDRESSES, N, TOKENS), Ok(()));

        assert_eq!(m.scatter_regions.len(), 1);
        assert_eq!(m.wave50_xmem_usage().0, before.0 + N * PAGE);
        assert_eq!(m.wave50_xmem_usage().1, before.1);

        assert!(m.cxxviii_is_physical_span(base + PAGE, N * PAGE));

        assert!(m.read_u64(base).is_err());
        assert!(m.read_u64(base + (N + 1) * PAGE).is_err());

        let last = base + N * PAGE;
        m.write_u64(last, 0x12345678).unwrap();
        assert_eq!(m.read_u64(last).unwrap(), 0x12345678);

        assert!(m.phoenix_scatter_map(ADDRESSES, N, TOKENS).is_err());
        assert_eq!(m.read_u64(last).unwrap(), 0x12345678);
    }

    #[test]
    fn phoenix_scatter_atomic_rejection_and_holes() {
        const PAGE: u64 = 65536;

        let mut m = GuestMemory::new();
        m.wave48_configure_gpu_va(4).unwrap();
        m.map_region(0x100000, 4096, MemoryPermissions::READ_WRITE)
            .unwrap();

        m.write_u64(0x100000, 2).unwrap();
        m.cxiv_allocate_pages(0x280, 0x100000, 0x100100).unwrap();

        let base = m.wave48_reserve_gpu_va(0, 3 * PAGE).unwrap();

        m.write_u64(0x100200, base).unwrap();
        m.write_u64(0x100208, base + 2 * PAGE).unwrap();

        let valid = m.read_u64(0x100108).unwrap();
        m.write_u64(0x100108, u64::MAX).unwrap();

        let before = m.wave48_sparse.clone();

        assert!(m.phoenix_scatter_map(0x100200, 2, 0x100100).is_err());

        assert_eq!(m.wave48_sparse, before);
        assert!(m.scatter_regions.is_empty());
        assert!(m.read_u64(base).is_err());

        m.write_u64(0x100108, valid).unwrap();

        assert_eq!(m.phoenix_scatter_map(0x100200, 2, 0x100100), Ok(()));

        assert_eq!(m.scatter_regions.len(), 2);
        assert_eq!(m.read_u64(base).unwrap(), 0);
        assert!(m.read_u64(base + PAGE).is_err());
        assert_eq!(m.read_u64(base + 2 * PAGE).unwrap(), 0);
    }
}

#[cfg(test)]
mod phoenix_shared_physical_tests {
    use super::*;

    #[test]
    fn phoenix_shared_physical_aliases_and_budget() {
        const PAGE: u64 = 65536;
        let mut m = GuestMemory::new();
        m.wave48_configure_gpu_va(4).unwrap();
        m.wave50_limits = Some(Wave50Budget {
            logical: 64 * 1024 * 1024,
            resident: 16 * 1024 * 1024,
        });
        m.map_region(0x100000, 4096, MemoryPermissions::READ_WRITE)
            .unwrap();
        m.write_u64(0x100000, 2).unwrap();
        m.cxiv_allocate_pages(0x280, 0x100000, 0x100100).unwrap();
        let a = m.read_u64(0x100100).unwrap();
        let b = m.read_u64(0x100108).unwrap();
        let base = m.cxxvi_reserve_placeholder(2 * PAGE).unwrap();
        m.cxxvi_replace_placeholder(base, 2 * PAGE, 0x1004).unwrap();
        assert_eq!(m.cxxvii_map_physical_pages(base, 2, 0x100100), Ok(base));
        m.write_u64(base + PAGE - 4, 0x12345678abcdef01).unwrap();
        let before = m.wave50_xmem_usage();
        let alias = m.wave48_reserve_gpu_va(0, 4 * PAGE).unwrap();
        for (i, token) in [a, b, a].into_iter().enumerate() {
            m.write_u64(0x100200 + i as u64 * 8, alias + i as u64 * PAGE)
                .unwrap();
            m.write_u64(0x100300 + i as u64 * 8, token).unwrap();
        }
        assert_eq!(m.phoenix_scatter_map(0x100200, 3, 0x100300), Ok(()));
        // Alias windows over already-bound tokens charge no new logical
        // bytes (unique-token accounting, RAM audit R5).
        assert_eq!(m.wave50_xmem_usage(), before);
        assert_eq!(m.read_u64(alias + PAGE - 4).unwrap(), 0x12345678abcdef01);
        m.write_u64(alias + 2 * PAGE, 0xdeadbeef).unwrap();
        assert_eq!(m.read_u64(base).unwrap(), 0xdeadbeef);
        assert_eq!(m.read_u64(alias).unwrap(), 0xdeadbeef);
        m.write_u64(base + 8, 0x55aa).unwrap();
        assert_eq!(m.read_u64(alias + 2 * PAGE + 8).unwrap(), 0x55aa);
        m.wave51_fill_bytes(alias, PAGE, 0).unwrap();
        assert_eq!(m.read_u64(base).unwrap(), 0);
        assert_eq!(m.read_u64(alias + 2 * PAGE + 8).unwrap(), 0);
        assert_eq!(m.read_u32(base + PAGE).unwrap(), 0x12345678);
        assert!(m.read_u64(alias + 3 * PAGE).is_err());
        // Freeing still-mapped tokens is a no-op success (reference
        // model frees what it can); alias backing stays alive.
        assert_eq!(m.cxiv_free_pages(1, 0x100100), Ok(()));
        assert_eq!(m.read_u32(base + PAGE).unwrap(), 0x12345678);
        assert!(!m.wave49_release_gpu_va(alias));

        // PHOENIX_STREAM_BATCH_V1: unaligned bulk writes crossing a 64 KiB
        // physical-page boundary are visible through every live alias.
        let mut block = [0u8; 32];
        for (i, byte) in block.iter_mut().enumerate() {
            *byte = (i + 1) as u8;
        }
        m.write_bytes(alias + PAGE - 16, &block).unwrap();
        let mut observed = [0u8; 32];
        m.read_bytes(base + PAGE - 16, &mut observed).unwrap();
        assert_eq!(observed, block);
        let mut tail = [0u8; 16];
        m.read_bytes(alias + 3 * PAGE - 16, &mut tail).unwrap();
        assert_eq!(&tail[..], &block[..16]);
    }

    #[test]
    fn phoenix_shared_physical_invalid_batch_is_atomic() {
        const PAGE: u64 = 65536;
        let mut m = GuestMemory::new();
        m.wave48_configure_gpu_va(4).unwrap();
        m.map_region(0x100000, 4096, MemoryPermissions::READ_WRITE)
            .unwrap();
        m.write_u64(0x100000, 1).unwrap();
        m.cxiv_allocate_pages(0x280, 0x100000, 0x100100).unwrap();
        let token = m.read_u64(0x100100).unwrap();
        let base = m.wave48_reserve_gpu_va(0, 2 * PAGE).unwrap();
        m.write_u64(0x100200, base).unwrap();
        m.write_u64(0x100208, base + PAGE).unwrap();
        m.write_u64(0x100300, token).unwrap();
        m.write_u64(0x100308, u64::MAX).unwrap();
        let before = m.wave50_xmem_usage();
        assert!(m.phoenix_scatter_map(0x100200, 2, 0x100300).is_err());
        assert_eq!(m.wave50_xmem_usage(), before);
        assert!(m.phoenix_physical_bindings.is_empty());
        assert!(m.read_u64(base).is_err());
    }
}

// PHOENIX_V40_1_AUTHORED_FIXTURE
// Cargo enables this only for the CLI's dev dependency; normal builds retain
// the existing crate-private GPU allocation API and no fixture constructor.
#[cfg(feature = "phoenix-v40-test-fixture")]
impl GuestMemory {
    #[doc(hidden)]
    pub fn phoenix_v40_fixture_memory() -> Result<(Self, u64), String> {
        let mut memory = Self::new();
        memory
            .wave48_configure_gpu_va(4)
            .map_err(|error| format!("fixture GPU VA setup: {error:?}"))?;
        let addr = memory
            .wave49_commit_gpu_va(0x200000)
            .map_err(|error| format!("fixture GPU VA commit: {error:?}"))?;
        Ok((memory, addr))
    }
}

#[cfg(test)]
mod region_exclusive_window_tests {
    use super::{GuestMemory, MemoryPermissions, RegionData};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc;

    /// A shared reader holds the region's read lock while another thread asks
    /// for the exclusive window through `&GuestMemory`. The window must not
    /// enter - and so cannot alias the reader's view - until the reader drops
    /// its guard; once it does, the window sees and rewrites the bytes.
    #[test]
    fn exclusive_region_window_cannot_alias_a_shared_reader() {
        let mut memory = GuestMemory::new();
        memory
            .map_region_with_data(0x4000, 0x40, MemoryPermissions::READ_WRITE, &[0u8; 0x40])
            .unwrap();

        let attempted = AtomicBool::new(false);
        let entered = AtomicBool::new(false);
        let (held_tx, held_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel::<()>();

        std::thread::scope(|scope| {
            let memory_ref = &memory;
            let attempted_ref = &attempted;
            let entered_ref = &entered;
            let reader = scope.spawn(move || {
                let (_, region) = memory_ref.first_ending_after(0x4000).unwrap();
                let RegionData::Dense(bytes) = &region.data else {
                    panic!("0x4000 is dense");
                };
                let _guard = bytes.guard();
                held_tx.send(()).unwrap();
                // The window's thread announces its attempt, then blocks on
                // the write lock this read guard holds.
                while !attempted_ref.load(Ordering::SeqCst) {
                    std::hint::spin_loop();
                }
                assert!(
                    !entered_ref.load(Ordering::SeqCst),
                    "exclusive window entered while a shared reader held the region"
                );
                release_rx.recv().unwrap();
            });

            held_rx.recv().unwrap();
            let writer = scope.spawn(|| {
                attempted.store(true, Ordering::SeqCst);
                memory
                    .with_dense_exclusive(0x4000, |bytes| {
                        entered.store(true, Ordering::SeqCst);
                        bytes[0] = 0xab;
                    })
                    .expect("0x4000 is a writable dense region");
            });

            release_tx.send(()).unwrap();
            reader.join().unwrap();
            writer.join().unwrap();
        });

        assert!(entered.load(Ordering::SeqCst));
        assert_eq!(memory.read_u8(0x4000).unwrap(), 0xab);
    }
}
