// SPDX-License-Identifier: GPL-3.0-or-later

//! Guest virtual memory model for Xenora's x86-64 execution bootstrap.
//!
//! Provides isolated, page-aligned guest virtual memory with permission checking
//! (Read, Write, Execute) and bounds enforcement without host OS mapping tricks.

use std::{
    collections::BTreeMap,
    fmt,
    ops::Range,
    sync::{Arc, Mutex},
};

pub(crate) const ALLOCATION_GRANULARITY: u64 = 65_536;
pub(crate) const SPARSE_PAGE_SIZE: usize = 4096;

/// Mutation epoch of one guest address space. Every write to a page with
/// execute permission and every memory-structure mutation bumps it with
/// release ordering, after the mutation itself. Translated-code chains in any
/// worker compare their link validation stamps against the live value, so a
/// mutation invalidates every in-flight chain within one link transfer. Live
/// epochs start at 1; 0 stays reserved for retired link targets.
#[derive(Debug)]
pub(crate) struct MutationEpoch(std::sync::atomic::AtomicU64);

impl Default for MutationEpoch {
    fn default() -> Self {
        // Every address space owns a disjoint stride of the epoch value
        // space, so a link validation stamp written against one memory can
        // never compare equal to the live epoch of another memory an engine
        // is switched to — within a space values only move forward. A stride
        // of 2^32 bumps per space cannot be exhausted in any real run, and 0
        // stays reserved for retired link targets.
        static STRIDE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let base = STRIDE.fetch_add(1u64 << 32, std::sync::atomic::Ordering::Relaxed);
        Self(std::sync::atomic::AtomicU64::new(base + 1))
    }
}

impl MutationEpoch {
    /// Current value. Acquire pairing with the release bump is only needed
    /// where the caller validates against memory contents; chain guards may
    /// treat it as a plain coherent value because properly synchronized guest
    /// cross-modifying code already carries the ordering edge.
    pub(crate) fn load(&self) -> u64 {
        self.0.load(std::sync::atomic::Ordering::Acquire)
    }

    /// Invalidate every chain validated before this point. The caller must
    /// sequence the bump after the mutating write itself.
    pub(crate) fn bump(&self) {
        self.0.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
    }

    /// Raw address of the epoch word, for translated chain guards. Reads of
    /// it from emitted code are plain aligned 64-bit loads, which are
    /// single-copy atomic on AArch64; the correctness ordering for guest
    /// cross-modifying code is carried by the guest's own synchronization.
    pub(crate) fn epoch_word(&self) -> *const u64 {
        std::ptr::from_ref(&self.0).cast::<u64>()
    }
}

/// Sparse 4 KiB page-backed storage supporting 64-bit logical lengths without
/// materializing untouched zero gaps. Shared across synthetic drive files and
/// live file-mapping sections.
#[derive(Clone, Debug, Default)]
pub(crate) struct SparsePageStorage {
    pub(crate) len: u64,
    pub(crate) pages: BTreeMap<u64, Box<[u8; SPARSE_PAGE_SIZE]>>,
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
                Some(bytes) => head.copy_from_slice(&bytes[within..within + take]),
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
            if !self.pages.contains_key(&page) && src[done..done + take].iter().any(|&b| b != 0) {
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
        let mut done = 0usize;
        while done < src.len() {
            let pos = offset + done as u64;
            let page = pos / SPARSE_PAGE_SIZE as u64;
            let within = (pos % SPARSE_PAGE_SIZE as u64) as usize;
            let take = (SPARSE_PAGE_SIZE - within).min(src.len() - done);
            let chunk = &src[done..done + take];
            if !self.pages.contains_key(&page) && chunk.iter().any(|&b| b != 0) {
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
        while done < src.len() {
            let pos = offset + done as u64;
            let page = pos / SPARSE_PAGE_SIZE as u64;
            let within = (pos % SPARSE_PAGE_SIZE as u64) as usize;
            let take = (SPARSE_PAGE_SIZE - within).min(src.len() - done);
            let chunk = &src[done..done + take];
            if let Some(existing) = self.pages.get_mut(&page) {
                existing[within..within + take].copy_from_slice(chunk);
                if existing.iter().all(|&b| b == 0) {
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
    if matches!(allocation, AllocationKind::Virtual | AllocationKind::Xmem)
        && std::env::var_os("XENORA_CLXVIII_XMEM_BUDGET").is_some_and(|v| v == "1")
    {
        128 * 1024 * 1024
    } else {
        MAX_DYNAMIC_BYTES
    }
}

/// Host storage bound for each dynamic allocation kind.
pub(crate) const DYNAMIC_BUDGET: u64 = MAX_DYNAMIC_BYTES as u64;
/// How many regions at the front of the table a lookup checks in order before
/// it searches: a program's image and the first mappings are usually there,
/// and a short scan is faster than a search over a small table. Four was the
/// fastest of 0, 4 and 8 in `region_lookup_timing` on an Apple M1 Max (#102).
const FRONT_SCAN: usize = 4;

#[derive(Clone, Copy, PartialEq, Eq)]
enum AllocationKind {
    ImageOrStatic,
    /// Process-lifetime metadata maintained by the loader.
    ProcessMetadata,
    Virtual,
    /// Memory returned by `xmem.dll!XMemAlloc`; it shares the virtual-memory
    /// budget but has a distinct ownership domain from `VirtualAlloc`.
    Xmem,
    Wave49Committed,
    Heap(u64),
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

fn phoenix_physical_write(view: &PhoenixPhysicalSlice, offset: usize, src: &[u8]) {
    debug_assert!(offset + src.len() <= PHOENIX_PHYSICAL_PAGE);
    let mut backing = view.store.lock().expect("physical backing");
    let mut done = 0;
    while done < src.len() {
        let pos = view.offset + (offset + done) as u64;
        let key = pos / W49_PAGE as u64;
        let within = (pos % W49_PAGE as u64) as usize;
        let take = (W49_PAGE - within).min(src.len() - done);
        let input = &src[done..done + take];
        if input.iter().all(|&v| v == 0) {
            if within == 0 && take == W49_PAGE {
                backing.pages.remove(&key);
            } else if let Some(page) = backing.pages.get_mut(&key) {
                page[within..within + take].fill(0);
                if page.iter().all(|&v| v == 0) {
                    backing.pages.remove(&key);
                }
            }
        } else {
            let page = backing
                .pages
                .entry(key)
                .or_insert_with(|| Box::new([0; W49_PAGE]));
            page[within..within + take].copy_from_slice(input);
        }
        done += take;
    }
}

#[derive(Clone)]
enum RegionData {
    Dense(Vec<u8>),
    Wave49 {
        len: usize,
        pages: std::collections::BTreeMap<usize, Box<[u8; W49_PAGE]>>,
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
            Self::Dense(bytes) => {
                let len = dst.len();
                dst.copy_from_slice(&bytes[offset..offset + len]);
            }
            Self::Wave49 { pages, .. } => {
                let mut done = 0;
                while done < dst.len() {
                    let pos = offset + done;
                    let within = pos % W49_PAGE;
                    let take = (W49_PAGE - within).min(dst.len() - done);
                    let out = &mut dst[done..done + take];
                    if let Some(page) = pages.get(&(pos / W49_PAGE)) {
                        out.copy_from_slice(&page[within..within + take]);
                    } else {
                        out.fill(0);
                    }
                    done += take;
                }
            }
            Self::PhoenixPhysical { views } => {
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

    fn write(&mut self, offset: usize, src: &[u8]) {
        debug_assert!(offset <= self.len() && src.len() <= self.len() - offset);
        match self {
            Self::Dense(bytes) => bytes[offset..offset + src.len()].copy_from_slice(src),
            Self::Wave49 { pages, .. } => {
                let mut done = 0;
                while done < src.len() {
                    let pos = offset + done;
                    let within = pos % W49_PAGE;
                    let take = (W49_PAGE - within).min(src.len() - done);
                    let key = pos / W49_PAGE;
                    let input = &src[done..done + take];
                    // Do not instantiate untouched all-zero pages. Full-page
                    // zeroing also releases already materialized backing.
                    if input.iter().all(|&b| b == 0) {
                        if within == 0 && take == W49_PAGE {
                            pages.remove(&key);
                        } else if let Some(page) = pages.get_mut(&key) {
                            page[within..within + take].fill(0);
                        }
                    } else {
                        let page = pages.entry(key).or_insert_with(|| Box::new([0; W49_PAGE]));
                        page[within..within + take].copy_from_slice(input);
                    }
                    done += take;
                }
            }
            Self::PhoenixPhysical { views } => {
                let mut done = 0;
                while done < src.len() {
                    let pos = offset + done;
                    let within = pos % PHOENIX_PHYSICAL_PAGE;
                    let take = (PHOENIX_PHYSICAL_PAGE - within).min(src.len() - done);
                    phoenix_physical_write(
                        &views[pos / PHOENIX_PHYSICAL_PAGE],
                        within,
                        &src[done..done + take],
                    );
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

    /// Count backing pages that would need allocation. Zero writes to absent
    /// pages are free. Conservatively do not credit pages reclaimed by this
    /// same write until the write completes.
    fn wave50_new_pages(&self, offset: usize, src: &[u8]) -> u64 {
        if let Self::PhoenixPhysical { views } = self {
            let mut done = 0;
            let mut needed = 0u64;
            while done < src.len() {
                let pos = offset + done;
                let within = pos % PHOENIX_PHYSICAL_PAGE;
                let take = (PHOENIX_PHYSICAL_PAGE - within).min(src.len() - done);
                let view = &views[pos / PHOENIX_PHYSICAL_PAGE];
                needed += view
                    .store
                    .lock()
                    .expect("physical backing")
                    .new_pages_for_write(view.offset + within as u64, &src[done..done + take])
                    as u64;
                done += take;
            }
            // Repeated aliases can overestimate this preflight, never undercount.
            return needed;
        }
        let Self::Wave49 { pages, .. } = self else {
            return 0;
        };
        let mut done = 0;
        let mut new_pages = 0u64;
        while done < src.len() {
            let pos = offset + done;
            let take = (W49_PAGE - pos % W49_PAGE).min(src.len() - done);
            if !pages.contains_key(&(pos / W49_PAGE))
                && src[done..done + take].iter().any(|&b| b != 0)
            {
                new_pages += 1;
            }
            done += take;
        }
        new_pages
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
            Self::Dense(bytes) => bytes[offset..end].fill(byte),
            Self::PhoenixPhysical { views } => {
                let chunk = [byte; W49_PAGE];
                let mut done = 0;
                while done < len {
                    let pos = offset + done;
                    let within = pos % PHOENIX_PHYSICAL_PAGE;
                    let take = (W49_PAGE - within % W49_PAGE).min(len - done);
                    phoenix_physical_write(
                        &views[pos / PHOENIX_PHYSICAL_PAGE],
                        within,
                        &chunk[..take],
                    );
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
                pages.retain(|&key, page| {
                    if key < first || key > last {
                        return true;
                    }
                    let start = key * W49_PAGE;
                    let lo = offset.saturating_sub(start);
                    let hi = (end - start).min(W49_PAGE);
                    if lo == 0 && hi == W49_PAGE {
                        return false;
                    }
                    page[lo..hi].fill(0);
                    page.iter().any(|&b| b != 0)
                });
            }
            Self::Wave49 { pages, .. } => {
                let first = offset / W49_PAGE;
                let last = (end - 1) / W49_PAGE;
                for key in first..=last {
                    let start = key * W49_PAGE;
                    let lo = offset.saturating_sub(start);
                    let hi = (end - start).min(W49_PAGE);
                    let page = pages.entry(key).or_insert_with(|| Box::new([0; W49_PAGE]));
                    page[lo..hi].fill(byte);
                }
            }
        }
    }

    fn dense_mut(&mut self) -> &mut Vec<u8> {
        match self {
            Self::Dense(bytes) => bytes,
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

impl MemoryQueryInfo {
    /// Win64 MEMORY_BASIC_INFORMATION, including PartitionId and padding.
    pub(crate) fn to_win64_bytes(self) -> [u8; 48] {
        let mut bytes = [0u8; 48];
        bytes[0..8].copy_from_slice(&self.base.to_le_bytes());
        bytes[8..16].copy_from_slice(&self.allocation_base.to_le_bytes());
        bytes[16..20].copy_from_slice(&self.allocation_protect.to_le_bytes());
        bytes[24..32].copy_from_slice(&self.region_size.to_le_bytes());
        bytes[32..36].copy_from_slice(&self.state.to_le_bytes());
        bytes[36..40].copy_from_slice(&self.protect.to_le_bytes());
        bytes[40..44].copy_from_slice(&self.kind.to_le_bytes());
        bytes
    }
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

/// PE metadata retained for explicitly mapped package images. Their lifetime
/// belongs to the package startup path, independently of runtime DLL handles.
#[derive(Clone)]
pub(crate) struct DebugImage {
    pub(crate) name: String,
    pub(crate) base: u64,
    pub(crate) size: u32,
    pub(crate) exports: Option<Arc<crate::export_table::ExportTable>>,
}

/// Guest virtual memory address space.
#[derive(Default, Clone)]
pub struct GuestMemory {
    regions: Vec<MappedRegion>,
    /// Address-space mutation epoch shared with every engine executing this
    /// memory; see [`MutationEpoch`].
    pub(crate) mutation_epoch: Arc<MutationEpoch>,
    job_process: Option<Arc<crate::services::jobs::Process>>,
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
    pub(crate) process_environment: Option<crate::peb::ProcessEnvironment>,
    /// Original explicit-package images for guest diagnostic services.
    pub(crate) package_debug_images: Vec<DebugImage>,
    /// Explicit package inputs retained for later imports from resident images.
    pub(crate) package_module_inputs: Vec<(String, Arc<[u8]>)>,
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
    /// Process-wide vectored exception and continue chains in dispatch order.
    /// They live in the address space because fault dispatch has access to the
    /// memory but not to the services object.
    pub(crate) vectored_exception_handlers: Vec<crate::exceptions::VectoredHandler>,
    pub(crate) vectored_continue_handlers: Vec<crate::exceptions::VectoredHandler>,
    pub(crate) next_vectored_handle: u64,
    /// Vectored handler invocations waiting for their sentinel return, by TEB
    /// and stack slot.
    pub(crate) vectored_frames:
        std::collections::BTreeMap<(u64, u64), crate::exceptions::VectoredDispatch>,
    /// The guest time-stamp counter: the value the next RDTSC/RDTSCP reads. One
    /// counter serves every guest thread of the process. It lives here, not in
    /// `CpuState`, because exception dispatch restores earlier register
    /// snapshots, which would move a per-register counter backward.
    time_stamp_counter: u64,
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
        self.time_stamp_counter
    }

    /// Move the guest time-stamp counter forward to `value`. A value at or
    /// below the current one changes nothing, so this never moves it backward.
    pub fn advance_time_stamp_counter_to(&mut self, value: u64) {
        self.time_stamp_counter = self.time_stamp_counter.max(value);
    }

    /// The counter for one RDTSC/RDTSCP, which then advances it by one, modulo 2^64.
    pub(crate) fn read_time_stamp_counter(&mut self) -> u64 {
        let value = self.time_stamp_counter;
        self.time_stamp_counter = value.wrapping_add(1);
        value
    }

    /// Map a new region into guest virtual memory.
    pub fn map_region(
        &mut self,
        base: u64,
        size: usize,
        permissions: MemoryPermissions,
    ) -> Result<(), MemoryError> {
        self.map_region_with_data(base, size, permissions, &[])
    }

    /// Map a new region and initialize it with initial data, bypassing runtime write permission checks.
    pub fn map_region_with_data(
        &mut self,
        base: u64,
        size: usize,
        permissions: MemoryPermissions,
        initial_data: &[u8],
    ) -> Result<(), MemoryError> {
        self.insert_region(
            base,
            size,
            permissions,
            initial_data,
            AllocationKind::ImageOrStatic,
        )
    }

    pub(crate) fn map_process_metadata(
        &mut self,
        base: u64,
        size: usize,
    ) -> Result<(), MemoryError> {
        self.insert_region(
            base,
            size,
            MemoryPermissions::READ_WRITE,
            &[],
            AllocationKind::ProcessMetadata,
        )
    }

    fn insert_region(
        &mut self,
        base: u64,
        size: usize,
        permissions: MemoryPermissions,
        initial_data: &[u8],
        allocation: AllocationKind,
    ) -> Result<(), MemoryError> {
        let size_u64 = size as u64;
        let end = base.checked_add(size_u64).ok_or(MemoryError::Overflow)?;
        for r in &self.regions {
            let r_end = r.base + r.data.len() as u64;
            if base < r_end && r.base < end {
                return Err(MemoryError::OverlappingRegion {
                    base,
                    size: size_u64,
                });
            }
        }
        let empty_in_reservation = size_u64 == 0
            && self
                .module_reservations
                .iter()
                .copied()
                .chain(self.wave48_sparse.iter().copied())
                .chain(self.virtual_reservations.iter().map(|r| (r.base, r.end)))
                .any(|(reservation_base, reservation_end)| {
                    reservation_base <= base && base < reservation_end
                });
        if self.reservation_overlaps(base, end) || empty_in_reservation {
            return Err(MemoryError::OverlappingRegion {
                base,
                size: size_u64,
            });
        }

        if !self.job_allows_growth(size_u64) {
            return Err(MemoryError::AllocationFailed);
        }
        let data = if allocation == AllocationKind::Wave49Committed {
            if !initial_data.is_empty() {
                return Err(MemoryError::AllocationFailed);
            }
            RegionData::Wave49 {
                len: size,
                pages: std::collections::BTreeMap::new(),
            }
        } else {
            let mut bytes = Vec::new();
            bytes
                .try_reserve_exact(size)
                .map_err(|_| MemoryError::AllocationFailed)?;
            bytes.resize(size, 0);
            let copy_len = size.min(initial_data.len());
            bytes[..copy_len].copy_from_slice(&initial_data[..copy_len]);
            RegionData::Dense(bytes)
        };

        // The table is already sorted. Insert at the sorted position instead
        // of pushing and sorting the whole table again; use the end of any
        // equal-base empty markers to preserve the stable ordering the sort
        // provided.
        let position = self.regions.partition_point(|region| region.base <= base);
        self.regions.insert(
            position,
            MappedRegion {
                base,
                data,
                permissions,
                guard: false,
                allocation,
                allocation_base: base,
                allocation_protect: 0,
            },
        );
        self.record_job_usage();
        Ok(())
    }

    /// The first committed region intersecting `[base, end)`. An empty region
    /// inside the span counts because it can later be grown in place.
    pub(crate) fn first_region_overlap(&self, base: u64, end: u64) -> Option<(u64, u64)> {
        self.regions
            .iter()
            .map(|region| (region.base, region.base + region.data.len() as u64))
            .find(|&(region_base, region_end)| {
                (base < region_end && region_base < end)
                    || (region_base == region_end && base <= region_base && region_base < end)
            })
    }

    fn reservation_overlaps(&self, base: u64, end: u64) -> bool {
        self.module_reservations
            .iter()
            .copied()
            .chain(self.wave48_sparse.iter().copied())
            .chain(self.virtual_reservations.iter().map(|r| (r.base, r.end)))
            .any(|(reservation_base, reservation_end)| {
                base < reservation_end && reservation_base < end
            })
    }

    /// Exact image base and admitted span for resource lookup. Null selects the main image.
    pub(crate) fn phoenix_xxxvi_resource_image_span(&self, handle: u64) -> Option<(u64, u64)> {
        if let Some(image) = self.main_image {
            if handle == 0 || handle == image.base {
                return Some((image.base, u64::from(image.size)));
            }
        }
        if handle == 0 {
            return None;
        }
        self.module_reservations.iter().find_map(|&(base, end)| {
            if base == handle {
                end.checked_sub(base).map(|size| (base, size))
            } else {
                None
            }
        })
    }

    /// Retain a complete explicit-module image span without committing its
    /// holes. Module batch mapping calls this only after the image's own
    /// headers and sections have been inserted, so those committed regions are
    /// deliberately allowed to lie inside the retained span.
    pub(crate) fn reserve_module_image_span(
        &mut self,
        base: u64,
        end: u64,
    ) -> Result<(), MemoryError> {
        if end <= base {
            return Err(MemoryError::Overflow);
        }
        if self.reservation_overlaps(base, end) {
            return Err(MemoryError::OverlappingRegion {
                base,
                size: end - base,
            });
        }
        self.module_reservations.push((base, end));
        self.module_reservations.sort_unstable();
        Ok(())
    }

    /// Release one retained explicit-module image span: every committed
    /// region inside `[base, end)` goes away together with the reservation
    /// itself, so the holes become allocatable again. The image's function
    /// table goes with it — unwind metadata must never outlive the memory it
    /// describes. Exception frames are keyed by thread and stack, not by
    /// image, so nothing here rekeys them. Reservations refuse overlaps at creation
    /// and allocations avoid retained holes, so no unrelated region can lie
    /// inside the span. True when the reservation existed.
    pub(crate) fn release_module_image(&mut self, base: u64) -> bool {
        let Some(index) = self
            .module_reservations
            .iter()
            .position(|&(reservation_base, _)| reservation_base == base)
        else {
            return false;
        };
        let (base, end) = self.module_reservations.remove(index);
        // Runtime static TLS storage belongs jointly to the module and the
        // thread. Module unload clears each of its still-live slots before
        // releasing the corresponding independently owned storage.
        let released: Vec<_> = self
            .runtime_tls_slots
            .extract_if(.., |slot| slot.owner == base)
            .collect();
        for slot in released {
            self.release_runtime_tls_slot(slot);
        }
        self.regions
            .retain(|region| !(base <= region.base && region.base < end));
        self.function_tables
            .retain(|table| table.image_base() != base);
        self.record_job_usage();
        true
    }

    /// Configure a synthetic, guest-only GPU VA aperture. No host pointer,
    /// Metal resource, physical page or CPU/GPU alias is created here.
    pub(crate) fn wave107_sparse_bounds_preflight(&self, count: u32) -> Result<(u64, u64), u32> {
        if !matches!(count, 3 | 4) {
            return Err(0x80004001);
        }
        if self.wave48_gpu_count.is_some_and(|old| old != count) {
            return Err(0x800700aa);
        }
        // A software address domain, not an Xbox or Metal GPU address.
        Ok((0x10_0000_0000, 0x20_0000_0000 - 1))
    }

    pub(crate) fn wave48_configure_gpu_va(&mut self, count: u32) -> Result<(u64, u64), u32> {
        let bounds = self.wave107_sparse_bounds_preflight(count)?;
        self.wave48_gpu_count = Some(count);
        Ok(bounds)
    }

    /// Reserve a half-open span without committing any backing bytes.
    /// Uses the same collision authority as module and heap placement.
    pub(crate) fn wave48_reserve_gpu_va(
        &mut self,
        requested: u64,
        size: u64,
    ) -> Result<u64, MemoryError> {
        const LOW: u64 = 0x10_0000_0000;
        const END: u64 = 0x20_0000_0000;
        const ALIGN: u64 = 0x1_0000;
        let max = match self.wave48_gpu_count {
            Some(3) => 16u64 << 30,
            Some(4) => 24u64 << 30,
            _ => return Err(MemoryError::AllocationFailed),
        };
        if size == 0 || !size.is_multiple_of(ALIGN) || size > max || self.wave48_sparse.len() >= 32
        {
            return Err(MemoryError::AllocationFailed);
        }
        let intervals = self.occupied_intervals();
        let base = if requested != 0 {
            if !requested.is_multiple_of(ALIGN) || requested < LOW {
                return Err(MemoryError::AllocationFailed);
            }
            requested
        } else {
            let mut candidate = LOW;
            for (lo, hi) in intervals.iter().copied() {
                let stop = candidate.checked_add(size).ok_or(MemoryError::Overflow)?;
                if stop <= lo {
                    break;
                }
                if candidate < hi {
                    candidate = hi
                        .checked_next_multiple_of(ALIGN)
                        .ok_or(MemoryError::Overflow)?;
                }
            }
            candidate
        };
        let end = base.checked_add(size).ok_or(MemoryError::Overflow)?;
        if base < LOW
            || end > END
            || self.first_region_overlap(base, end).is_some()
            || self.reservation_overlaps(base, end)
        {
            return Err(MemoryError::OverlappingRegion { base, size });
        }
        self.wave48_sparse.push((base, end));
        self.wave48_sparse.sort_unstable();
        Ok(base)
    }

    // These ranges remain in wave48_sparse until a physical mapping is
    // actually installed. None = placeholder, Some = replacement protection.
    pub(crate) fn cxxvi_reserve_placeholder(&mut self, size: u64) -> Result<u64, MemoryError> {
        let base = self.wave48_reserve_gpu_va(0, size)?;
        self.cxxvi_placeholders.insert(base, (base + size, None));
        Ok(base)
    }

    pub(crate) fn cxxvi_split_placeholder(
        &mut self,
        base: u64,
        size: u64,
    ) -> Result<(), VirtualError> {
        const ALIGN: u64 = 65536;
        if size == 0 || base % ALIGN != 0 || size % ALIGN != 0 {
            return Err(VirtualError::InvalidParameter);
        }
        let end = base
            .checked_add(size)
            .ok_or(VirtualError::InvalidParameter)?;
        let (&lo, &(hi, protection)) = self
            .cxxvi_placeholders
            .range(..=base)
            .next_back()
            .ok_or(VirtualError::InvalidAddress)?;
        if protection.is_some() || end > hi || (base == lo && end == hi) {
            return Err(VirtualError::InvalidAddress);
        }
        let index = self
            .wave48_sparse
            .iter()
            .position(|&r| r == (lo, hi))
            .ok_or(VirtualError::InvalidAddress)?;
        let mut parts = Vec::with_capacity(3);
        if lo < base {
            parts.push((lo, base));
        }
        parts.push((base, end));
        if end < hi {
            parts.push((end, hi));
        }
        if self.wave48_sparse.len() + parts.len() - 1 > 32 {
            return Err(VirtualError::OutOfMemory);
        }
        self.wave48_sparse
            .try_reserve(parts.len() - 1)
            .map_err(|_| VirtualError::OutOfMemory)?;
        self.wave48_sparse.remove(index);
        self.cxxvi_placeholders.remove(&lo);
        for (start, stop) in parts {
            self.wave48_sparse.push((start, stop));
            self.cxxvi_placeholders.insert(start, (stop, None));
        }
        self.wave48_sparse.sort_unstable();
        Ok(())
    }

    pub(crate) fn cxxvi_replace_placeholder(
        &mut self,
        base: u64,
        size: u64,
        protection: u32,
    ) -> Result<u64, VirtualError> {
        if size == 0
            || base % 65536 != 0
            || size % 65536 != 0
            || !matches!(protection, 0x1004 | 0x1404 | 0x8404 | 0x2404 | 0x2004)
        {
            return Err(VirtualError::InvalidParameter);
        }
        let end = base
            .checked_add(size)
            .ok_or(VirtualError::InvalidParameter)?;
        if self.cxxvi_placeholders.get(&base) != Some(&(end, None))
            || !self.wave48_sparse.contains(&(base, end))
        {
            return Err(VirtualError::InvalidAddress);
        }
        self.cxxvi_placeholders
            .insert(base, (end, Some(protection)));
        Ok(base)
    }

    // Called only after ownership, VA and size validation. Reuse the same
    // backing for every view of a token; group fresh tokens in one store.
    fn phoenix_physical_views(&mut self, tokens: &[u64]) -> Vec<PhoenixPhysicalSlice> {
        let mut new_store = SparsePageStorage::default();
        new_store.set_len(tokens.len() as u64 * PHOENIX_PHYSICAL_PAGE as u64);
        let store = Arc::new(Mutex::new(new_store));
        let mut next = 0u64;
        let mut views = Vec::with_capacity(tokens.len());
        for &token in tokens {
            let view = self
                .phoenix_physical_bindings
                .entry(token)
                .or_insert_with(|| {
                    let offset = next;
                    next += PHOENIX_PHYSICAL_PAGE as u64;
                    PhoenixPhysicalSlice {
                        store: Arc::clone(&store),
                        offset,
                    }
                });
            views.push(view.clone());
        }
        if next != 0 {
            store.lock().expect("physical backing").set_len(next);
            self.phoenix_physical_stores.push(store);
        }
        views
    }

    /// Map one complete attributed reservation using uniquely owned logical
    /// 64 KiB page tokens. Prior CXIV pages have no accessible backing until
    /// mapped. This initial contiguous operation remains exclusive; the
    /// resulting backing can be shared by scatter aliases. Unmapping,
    /// transfer and host GPU coherency are not modeled.
    pub(crate) fn cxxvii_map_physical_pages(
        &mut self,
        base: u64,
        count: u64,
        array: u64,
    ) -> Result<u64, u32> {
        const PAGE: u64 = 65536;
        if base == 0
            || base % PAGE != 0
            || count == 0
            || count > 262144
            || array == 0
            || array % 8 != 0
        {
            return Err(87);
        }
        let size = count.checked_mul(PAGE).ok_or(87u32)?;
        let end = base.checked_add(size).ok_or(87u32)?;
        let Some(&(stop, Some(protect))) = self.cxxvi_placeholders.get(&base) else {
            return Err(487);
        };
        if stop != end || !matches!(protect, 0x1004 | 0x1404 | 0x8404 | 0x2404 | 0x2004) {
            return Err(487);
        }
        let index = self
            .wave48_sparse
            .iter()
            .position(|&range| range == (base, end))
            .ok_or(487u32)?;
        let bytes = usize::try_from(count.checked_mul(8).ok_or(87u32)?).map_err(|_| 87u32)?;
        self.validate_access(array, bytes, "read")
            .map_err(|_| 998u32)?;
        let mut tokens = std::collections::BTreeSet::new();
        let mut ordered = Vec::new();
        ordered
            .try_reserve_exact(count as usize)
            .map_err(|_| 8u32)?;
        for i in 0..count {
            let token = self
                .read_u64(array.checked_add(i * 8).ok_or(87u32)?)
                .map_err(|_| 998u32)?;
            let Some(page) = self.cxiv_physical_pages.get(&token) else {
                return Err(87);
            };
            if self.cxxvii_mapped_tokens.contains(&token) || !tokens.insert(token) {
                return Err(87);
            }
            // No nonzero backing can be silently discarded. This subset
            // handles fresh CXIV pages only; later aliases need shared backing.
            if page.len() != PAGE || page.allocated_bytes() != 0 {
                return Err(50);
            }
            ordered.push(token);
        }
        self.wave101_check_sparse_commit(size).map_err(|_| 8u32)?;
        let len = usize::try_from(size).map_err(|_| 8u32)?;
        self.wave48_sparse.remove(index);
        if self
            .insert_region(
                base,
                len,
                MemoryPermissions::READ_WRITE,
                &[],
                AllocationKind::Wave49Committed,
            )
            .is_err()
        {
            self.wave48_sparse.insert(index, (base, end));
            return Err(8);
        }
        let views = self.phoenix_physical_views(&ordered);
        let region = self
            .regions
            .iter_mut()
            .find(|r| r.base == base && r.allocation == AllocationKind::Wave49Committed)
            .expect("physical region just inserted");
        region.data = RegionData::PhoenixPhysical { views };
        self.cxxvi_placeholders.remove(&base);
        self.cxxvii_mapped_ranges
            .insert(base, (end, protect, ordered));
        self.cxxvii_mapped_tokens.extend(tokens);
        Ok(base)
    }

    /// Experimental exclusive scatter mapping.
    /// Validate the entire batch before publishing any mappings.
    /// Shared aliases into reserved holes are supported; live destination
    /// replacement and unmapping remain deliberately unsupported.
    pub(crate) fn phoenix_scatter_map(
        &mut self,
        addresses: u64,
        count: u64,
        pages: u64,
    ) -> Result<(), u32> {
        const PAGE: u64 = 65536;
        const MAX_BATCH: u64 = 65536;
        const MAX_RUNS: usize = 8192;

        if addresses == 0 || addresses % 8 != 0 {
            return Err(87);
        }
        if count == 0 {
            return Ok(());
        }
        if count > MAX_BATCH || pages == 0 || pages % 8 != 0 {
            return Err(87);
        }
        if self.wave48_gpu_count.is_none() {
            return Err(487);
        }

        let bytes = usize::try_from(count * 8).map_err(|_| 87u32)?;

        self.validate_access(addresses, bytes, "read")
            .map_err(|_| 998u32)?;
        self.validate_access(pages, bytes, "read")
            .map_err(|_| 998u32)?;

        let mut requested = Vec::new();
        requested
            .try_reserve_exact(count as usize)
            .map_err(|_| 8u32)?;

        let mut tokens = std::collections::BTreeSet::new();

        for i in 0..count {
            let addr = self.read_u64(addresses + i * 8).map_err(|_| 998u32)?;
            let token = self.read_u64(pages + i * 8).map_err(|_| 998u32)?;

            if addr == 0 || addr % PAGE != 0 || addr.checked_add(PAGE).is_none() {
                eprintln!("[XMEM-SCATTER-REJECT] index={i} invalid address={addr:#x}");
                return Err(87);
            }

            if token == 0 {
                eprintln!("[XMEM-SCATTER-REJECT] index={i} unmap unsupported");
                return Err(50);
            }

            let Some(backing) = self.cxiv_physical_pages.get(&token) else {
                eprintln!("[XMEM-SCATTER-REJECT] index={i} unknown token={token:#x}");
                return Err(87);
            };

            if backing.len() != PAGE || backing.allocated_bytes() != 0 {
                eprintln!("[XMEM-SCATTER-REJECT] index={i} token={token:#x} unexpected backing");
                return Err(50);
            }
            if self.cxxvii_mapped_tokens.contains(&token)
                && !self.phoenix_physical_bindings.contains_key(&token)
            {
                eprintln!(
                    "[XMEM-SCATTER-REJECT] index={i} token={token:#x} missing canonical backing"
                );
                return Err(50);
            }
            // Duplicate tokens are valid aliases at distinct virtual addresses.
            tokens.insert(token);

            requested.push((addr, token));
        }

        requested.sort_unstable_by_key(|p| p.0);

        struct Run {
            base: u64,
            end: u64,
            reservation: (u64, u64),
            protect: u32,
            tokens: Vec<u64>,
        }

        let mut runs: Vec<Run> = Vec::new();

        for (addr, token) in requested {
            let index = self.wave48_sparse.partition_point(|&(lo, _)| lo <= addr);

            let Some(&(lo, hi)) = index.checked_sub(1).and_then(|i| self.wave48_sparse.get(i))
            else {
                eprintln!("[XMEM-SCATTER-REJECT] unreserved address={addr:#x}");
                return Err(487);
            };

            if addr < lo || addr + PAGE > hi {
                eprintln!("[XMEM-SCATTER-REJECT] outside reservation address={addr:#x}");
                return Err(487);
            }

            let protect = self
                .cxxvi_placeholders
                .get(&lo)
                .and_then(|&(end, prot)| if end == hi { prot } else { None })
                .unwrap_or(4);

            if let Some(last) = runs.last_mut() {
                if addr < last.end {
                    return Err(87);
                }
                if addr == last.end && last.reservation == (lo, hi) {
                    last.end += PAGE;
                    last.tokens.push(token);
                    continue;
                }
            }

            runs.push(Run {
                base: addr,
                end: addr + PAGE,
                reservation: (lo, hi),
                protect,
                tokens: vec![token],
            });
        }

        if runs.len() > MAX_RUNS.saturating_sub(self.scatter_regions.len()) {
            return Err(8);
        }

        let (logical, _) = self.wave50_xmem_usage();
        let cap = self.wave50_budget().logical;

        if count * PAGE > cap.saturating_sub(logical) {
            eprintln!("[XMEM-SCATTER-REJECT] logical memory budget");
            return Err(8);
        }

        for run in &runs {
            if self.first_region_overlap(run.base, run.end).is_some() {
                return Err(487);
            }
        }

        // Plan remaining reservation holes independently of live state.
        let mut holes = Vec::new();
        let mut placeholders = self.cxxvi_placeholders.clone();

        for &(lo, hi) in &self.wave48_sparse {
            let mut cursor = lo;
            let mut affected = false;

            let old = placeholders.get(&lo).copied();

            for run in runs.iter().filter(|r| r.reservation == (lo, hi)) {
                affected = true;

                if cursor < run.base {
                    holes.push((cursor, run.base));
                }

                cursor = run.end;
            }

            if cursor < hi {
                holes.push((cursor, hi));
            }

            if affected {
                placeholders.remove(&lo);

                if let Some((_, protection)) = old {
                    for &(start, stop) in holes
                        .iter()
                        .filter(|&&(start, stop)| start >= lo && stop <= hi)
                    {
                        placeholders.insert(start, (stop, protection));
                    }
                }
            }
        }

        if holes.len() > MAX_RUNS {
            return Err(8);
        }

        self.regions.try_reserve(runs.len()).map_err(|_| 8u32)?;

        let run_count = runs.len();

        // Commit only after all validation has passed.
        self.wave48_sparse = holes;
        self.cxxvi_placeholders = placeholders;

        for run in runs {
            let views = self.phoenix_physical_views(&run.tokens);
            self.regions.push(MappedRegion {
                base: run.base,
                data: RegionData::PhoenixPhysical { views },
                permissions: MemoryPermissions::READ_WRITE,
                guard: false,
                allocation: AllocationKind::Wave49Committed,
                allocation_base: run.base,
                allocation_protect: run.protect,
            });

            self.scatter_regions.insert(run.base);

            self.cxxvii_mapped_ranges
                .insert(run.base, (run.end, run.protect, run.tokens));
        }

        self.regions.sort_by_key(|r| r.base);
        self.cxxvii_mapped_tokens.extend(tokens);

        eprintln!(
            "[XMEM-SCATTER] mapped pages={count} runs={run_count} bytes={}",
            count * PAGE
        );

        Ok(())
    }

    /// Verify an entire span belongs to contiguous, live CXXVII mappings.
    /// Ordinary heap allocations and holes cannot serve as placed backing.
    pub(crate) fn cxxviii_is_physical_span(&self, base: u64, size: u64) -> bool {
        if size == 0 {
            return false;
        }
        let Some(end) = base.checked_add(size) else {
            return false;
        };
        let Ok(len) = usize::try_from(size) else {
            return false;
        };
        let mut cursor = base;
        while cursor < end {
            let Some((&lo, &(hi, _, _))) = self.cxxvii_mapped_ranges.range(..=cursor).next_back()
            else {
                return false;
            };
            if lo > cursor || hi <= cursor {
                return false;
            }
            cursor = hi.min(end);
        }
        self.can_read(base, len) && self.can_write(base, len)
    }

    /// Explicit fixture-only teardown of an uncommitted reservation. Do not
    /// conflate the as-yet-unverified native free contract with this operation.
    pub(crate) fn wave48_release_gpu_va(&mut self, base: u64) -> bool {
        let Some(i) = self.wave48_sparse.iter().position(|&(lo, _)| lo == base) else {
            return false;
        };
        self.wave48_sparse.remove(i);
        self.cxxvi_placeholders.remove(&base);
        true
    }

    /// Experimental reserve+commit subset. Guest-visible bytes are demand-backed
    /// by private 4 KiB software pages, not physical Xbox pages or Metal storage.
    /// Limits are sampled once per address space and are independent of guest VA size.
    fn wave50_budget(&mut self) -> Wave50Budget {
        *self
            .wave50_limits
            .get_or_insert_with(Wave50Budget::from_host)
    }

    /// Logical bytes and materialized page payload bytes, not total process RSS.
    pub(crate) fn wave50_xmem_usage(&self) -> (u64, u64) {
        let mut logical = 0u64;
        let mut resident = 0u64;
        for region in &self.regions {
            match &region.data {
                RegionData::Wave49 { len, pages } => {
                    logical += *len as u64;
                    resident += pages.len() as u64 * W49_PAGE as u64;
                }
                RegionData::PhoenixPhysical { views } => {
                    logical += views.len() as u64 * PHOENIX_PHYSICAL_PAGE as u64;
                }
                _ => {}
            }
        }
        for store in &self.phoenix_physical_stores {
            resident += store.lock().expect("physical backing").allocated_bytes() as u64;
        }
        (logical, resident)
    }

    /// Preflight the entire write before any guest bytes change. A write
    /// needing new pages over budget must fail atomically. This is a per-address
    /// space payload cap; dense regions and cloned address spaces cost extra.
    fn wave50_check_new_pages(&mut self, new_pages: u64) -> Result<(), MemoryError> {
        if new_pages == 0 {
            return Ok(());
        }
        let cap = self.wave50_budget().resident;
        let (_, used) = self.wave50_xmem_usage();
        let added = new_pages
            .checked_mul(W49_PAGE as u64)
            .ok_or(MemoryError::Overflow)?;
        if added > cap.saturating_sub(used) {
            return Err(MemoryError::AllocationFailed);
        }
        Ok(())
    }

    /// Shared bounds for the software sparse commit paths.
    fn wave101_check_sparse_commit(&mut self, size: u64) -> Result<(), MemoryError> {
        if self.wave48_gpu_count.is_none()
            || size == 0
            || !size.is_multiple_of(ALLOCATION_GRANULARITY)
        {
            return Err(MemoryError::AllocationFailed);
        }
        let mut used = 0u64;
        let mut count = 0;
        for region in &self.regions {
            if region.allocation == AllocationKind::Wave49Committed {
                used = used
                    .checked_add(region.data.len() as u64)
                    .ok_or(MemoryError::Overflow)?;
                if !self.scatter_regions.contains(&region.base) {
                    count += 1;
                }
            }
        }
        let cap = self.wave50_budget().logical;
        if count >= W49_MAX_REGIONS || size > cap.saturating_sub(used) {
            return Err(MemoryError::AllocationFailed);
        }
        Ok(())
    }

    /// Reserve and commit a bounded guest-only span.
    pub(crate) fn wave49_commit_gpu_va(&mut self, size: u64) -> Result<u64, MemoryError> {
        const LOW: u64 = 0x10_0000_0000;
        const END: u64 = 0x20_0000_0000;
        self.wave101_check_sparse_commit(size)?;
        let mut base = LOW;
        for (lo, hi) in self.occupied_intervals() {
            if base.checked_add(size).ok_or(MemoryError::Overflow)? <= lo {
                break;
            }
            if base < hi {
                base = hi
                    .checked_next_multiple_of(W49_ALIGN)
                    .ok_or(MemoryError::Overflow)?;
            }
        }
        let end = base.checked_add(size).ok_or(MemoryError::Overflow)?;
        if end > END
            || self.first_region_overlap(base, end).is_some()
            || self.reservation_overlaps(base, end)
        {
            return Err(MemoryError::AllocationFailed);
        }
        let len = usize::try_from(size).map_err(|_| MemoryError::AllocationFailed)?;
        self.insert_region(
            base,
            len,
            MemoryPermissions::READ_WRITE,
            &[],
            AllocationKind::Wave49Committed,
        )?;
        Ok(base)
    }

    /// Promote an entire explicitly reserved software range in place.
    /// The base must be exact and commit-aligned. No partial commit, native
    /// console flags, host GPU mapping or implicit reservation is supported.
    pub(crate) fn wave101_commit_reserved_gpu_va(&mut self, base: u64) -> Result<u64, MemoryError> {
        if self.cxxvi_placeholders.contains_key(&base) {
            return Err(MemoryError::AllocationFailed);
        }
        let index = self
            .wave48_sparse
            .iter()
            .position(|&(lo, _)| lo == base)
            .ok_or(MemoryError::AllocationFailed)?;
        let (lo, hi) = self.wave48_sparse[index];
        if lo % W49_ALIGN != 0 {
            return Err(MemoryError::AllocationFailed);
        }
        let size = hi.checked_sub(lo).ok_or(MemoryError::Overflow)?;
        self.wave101_check_sparse_commit(size)?;
        let len = usize::try_from(size).map_err(|_| MemoryError::AllocationFailed)?;
        // insert_region refuses overlap with reservations, so temporarily
        // remove only this exact reservation. On failure restore its position.
        self.wave48_sparse.remove(index);
        match self.insert_region(
            lo,
            len,
            MemoryPermissions::READ_WRITE,
            &[],
            AllocationKind::Wave49Committed,
        ) {
            Ok(()) => Ok(lo),
            Err(error) => {
                self.wave48_sparse.insert(index, (lo, hi));
                Err(error)
            }
        }
    }

    /// Return one entire committed software allocation to an inaccessible
    /// reservation, discarding its private backing pages. Exact-base only.
    /// This is the inverse of fixture promotion, not a native console API.
    pub(crate) fn wave103_decommit_to_reservation(&mut self, base: u64) -> bool {
        if self.wave48_sparse.len() >= 32 {
            return false;
        }
        let Some(region) = self
            .regions
            .iter()
            .find(|r| r.base == base && r.allocation == AllocationKind::Wave49Committed)
        else {
            return false;
        };
        let size = region.data.len() as u64;
        let max = match self.wave48_gpu_count {
            Some(3) => 16u64 << 30,
            Some(4) => 24u64 << 30,
            _ => return false,
        };
        let Some(end) = base.checked_add(size) else {
            return false;
        };
        if size == 0 || size > max || self.reservation_overlaps(base, end) {
            return false;
        }
        // Reserve table capacity before removing the committed allocation.
        if self.wave48_sparse.try_reserve(1).is_err() {
            return false;
        }
        if !self.wave49_release_gpu_va(base) {
            return false;
        }
        self.wave48_sparse.push((base, end));
        self.wave48_sparse.sort_unstable();
        true
    }

    /// CLXXVII: identify a readable span contained in one live
    /// software sparse allocation, excluding physical mappings.
    /// This is admission-time provenance, not a lifetime token.
    pub(crate) fn clxxvii_sparse_backing(&self, base: u64, size: u64) -> Option<(u64, u64)> {
        if size == 0 {
            return None;
        }

        let end = base.checked_add(size)?;
        let len = usize::try_from(size).ok()?;

        let region = self.regions.iter().find(|r| {
            r.allocation == AllocationKind::Wave49Committed
                && matches!(&r.data, RegionData::Wave49 { .. })
                && base >= r.base
                && r.base
                    .checked_add(r.data.len() as u64)
                    .is_some_and(|hi| end <= hi)
        })?;

        if !self.can_read(base, len) {
            return None;
        }

        if self
            .cxxvii_mapped_ranges
            .iter()
            .any(|(&lo, &(hi, _, _))| base < hi && lo < end)
        {
            return None;
        }

        Some((region.base, region.data.len() as u64))
    }

    /// Explicit fixture release only; native Xbox release flags remain unknown.
    pub(crate) fn wave49_release_gpu_va(&mut self, base: u64) -> bool {
        if self.cxxvii_mapped_ranges.contains_key(&base) {
            return false;
        }
        self.release_dynamic_allocation(base, AllocationKind::Wave49Committed)
    }

    pub(crate) fn map_module_data(&mut self, bytes: &[u8]) -> Result<u64, MemoryError> {
        let size = bytes.len();
        if size == 0 || size > MAX_DYNAMIC_BYTES - self.dynamic_bytes(AllocationKind::ModuleData) {
            return Err(MemoryError::AllocationFailed);
        }
        let base = self.find_dynamic_base_aligned(size, ALLOCATION_GRANULARITY)?;
        self.insert_region(
            base,
            size,
            MemoryPermissions::READ_ONLY,
            bytes,
            AllocationKind::ModuleData,
        )?;
        Ok(base)
    }

    pub(crate) fn release_module_data(&mut self, base: u64) -> bool {
        self.release_dynamic_allocation(base, AllocationKind::ModuleData)
    }

    /// Commit zeroed read-write pages for a mapped frame-pipeline buffer. The
    /// guest cannot release or reprotect them with the virtual-memory APIs.
    pub(crate) fn map_graphics_allocation(&mut self, size: usize) -> Result<u64, MemoryError> {
        self.map_dynamic_allocation(
            0,
            heap_commit(size),
            MemoryPermissions::READ_WRITE,
            AllocationKind::Graphics,
        )
    }

    pub(crate) fn release_graphics_allocation(&mut self, base: u64) -> bool {
        self.release_dynamic_allocation(base, AllocationKind::Graphics)
    }

    pub(crate) fn map_virtual_allocation(
        &mut self,
        requested_base: u64,
        size: usize,
        permissions: MemoryPermissions,
    ) -> Result<u64, MemoryError> {
        self.map_dynamic_allocation(requested_base, size, permissions, AllocationKind::Virtual)
    }

    pub(crate) fn map_xmem_allocation(
        &mut self,
        requested_base: u64,
        size: usize,
        permissions: MemoryPermissions,
    ) -> Result<u64, MemoryError> {
        self.map_dynamic_allocation(requested_base, size, permissions, AllocationKind::Xmem)
    }

    /// Associate the live address space with its process's optional job
    /// quotas. Account logical committed bytes rather than host RSS.
    pub(crate) fn attach_job_process(
        &mut self,
        process: Arc<crate::services::jobs::Process>,
    ) -> bool {
        let current = self.usage().0;
        let admitted = process.allows_memory_growth(current, 0);
        if admitted {
            process.record_memory_usage(current);
        }
        self.job_process = Some(process);
        admitted
    }

    fn job_allows_growth(&self, additional: u64) -> bool {
        self.job_process
            .as_ref()
            .is_none_or(|process| process.allows_memory_growth(self.usage().0, additional))
    }

    fn record_job_usage(&self) {
        if let Some(process) = &self.job_process {
            process.record_memory_usage(self.usage().0);
        }
    }

    /// Bytes mapped in total, held by virtual allocations, and held by heap
    /// blocks. Each of the last two kinds is bounded by [`DYNAMIC_BUDGET`].
    pub(crate) fn usage(&self) -> (u64, u64, u64) {
        let mapped = self
            .regions
            .iter()
            .map(|region| region.data.len())
            .sum::<usize>();
        let virtual_bytes = self.dynamic_bytes(AllocationKind::Virtual);
        let heap_bytes = self.dynamic_bytes(AllocationKind::Heap(PROCESS_HEAP));
        (mapped as u64, virtual_bytes as u64, heap_bytes as u64)
    }

    /// Committed guest bytes as `(total, private)` for the PSAPI counters.
    /// Total is every committed byte of the address space. Private excludes
    /// memory backed by a file: mapped images and every `MapViewOfFile`
    /// section view, including pagefile-backed ones, are shared commit. All
    /// heaps (the process heap and `HeapCreate` heaps), thread stacks, virtual
    /// allocations, module-data views and graphics buffers count as private.
    pub(crate) fn commitment(&self) -> (u64, u64) {
        let mut total = 0u64;
        let mut file_backed = 0u64;
        for region in &self.regions {
            let bytes = region.data.len() as u64;
            total += bytes;
            if bytes != 0
                && (self.image_allocation_base(region).is_some()
                    || region.allocation == AllocationKind::MappedView)
            {
                file_backed += bytes;
            }
        }
        (total, total.saturating_sub(file_backed))
    }

    pub(crate) fn phoenix_private_heap(&mut self, aligned: bool) -> Option<u64> {
        let existing = if aligned {
            self.phoenix_private_aligned_heap
        } else {
            self.phoenix_private_heap
        };
        if let Some(heap) = existing.filter(|h| self.has_heap(*h)) {
            return Some(heap);
        }
        let heap = self.create_private_heap(0)?;
        if aligned {
            self.phoenix_private_aligned_heap = Some(heap);
        } else {
            self.phoenix_private_heap = Some(heap);
        }
        Some(heap)
    }

    pub(crate) fn private_crt_errno_address(&mut self, teb: u64) -> Result<u64, MemoryError> {
        if let Some(&address) = self.private_crt_errno.get(&teb) {
            return Ok(address);
        }
        if self.private_crt_errno.len() >= 1024 {
            return Err(MemoryError::AllocationFailed);
        }
        let address = self.find_dynamic_base(4)?;
        self.map_region(address, 4, MemoryPermissions::READ_WRITE)?;
        self.private_crt_errno.insert(teb, address);
        Ok(address)
    }

    pub(crate) fn phoenix_locale_id_cell(&mut self, index: usize) -> Result<u64, MemoryError> {
        let existing = *self
            .phoenix_locale_ids
            .get(index)
            .ok_or(MemoryError::Overflow)?;
        if let Some(address) = existing {
            return Ok(address);
        }
        let address = self.find_dynamic_base(8)?;
        self.map_region(address, 8, MemoryPermissions::READ_WRITE)?;
        self.write_u64(address, 0)?;
        self.phoenix_locale_ids[index] = Some(address);
        Ok(address)
    }

    pub(crate) fn crt_errno_address(&mut self, teb: u64) -> Result<u64, MemoryError> {
        if let Some(&address) = self.crt_errno.get(&teb) {
            return Ok(address);
        }
        if self.crt_errno.len() >= 1024 {
            return Err(MemoryError::AllocationFailed);
        }
        let address = self.find_dynamic_base(4)?;
        self.map_region(address, 4, MemoryPermissions::READ_WRITE)?;
        self.crt_errno.insert(teb, address);
        Ok(address)
    }

    pub(crate) fn create_private_heap(&mut self, initial: u64) -> Option<u64> {
        if initial > MAX_DYNAMIC_BYTES as u64
            || self.private_heaps.len() >= 256
            || self.private_heap_serial >= i64::MAX as u64 - 3
        {
            return None;
        }
        self.private_heap_serial += 1;
        let heap = PROCESS_HEAP - self.private_heap_serial;
        self.private_heaps.insert(heap);
        Some(heap)
    }

    pub(crate) fn has_heap(&self, heap: u64) -> bool {
        heap == PROCESS_HEAP || self.private_heaps.contains(&heap)
    }

    /// Declare the image a fixture has already mapped, without running the
    /// loader pipeline. Startup, package loading and the PE loader set this
    /// field themselves; registry tests that drive module services directly
    /// need the same fact without executing an entry point.
    #[doc(hidden)]
    pub fn set_main_image(&mut self, base: u64, size: u32, entry_point: u64) {
        self.main_image = Some(MainImage {
            base,
            size,
            entry_point,
        });
    }

    /// No program started: the null module name has nothing to name.
    pub fn clear_main_image(&mut self) {
        self.main_image = None;
    }

    /// Every live heap handle: the process heap first, then the private
    /// heaps in creation order.
    pub(crate) fn heap_handles(&self) -> Vec<u64> {
        let mut heaps = vec![PROCESS_HEAP];
        heaps.extend(self.private_heaps.iter().rev().copied());
        heaps
    }

    pub(crate) fn destroy_private_heap(&mut self, heap: u64) -> bool {
        if !self.private_heaps.remove(&heap) {
            return false;
        }
        self.regions
            .retain(|region| region.allocation != AllocationKind::Heap(heap));
        self.heap_exact_bytes.retain(|&(owner, _), _| owner != heap);
        self.record_job_usage();
        true
    }

    /// Heap commits are page granular, reproducing the Windows CRT heap,
    /// which carves allocations out of page-committed arenas: bytes just
    /// past a small block stay committed, and guest code that strays a few
    /// bytes past the exact size - the mingw CRT stdio macros do - completes
    /// instead of faulting. The exact requested size is tracked separately
    /// so `heap_allocation_size` keeps answering what the guest asked for.
    pub(crate) fn map_heap_allocation(
        &mut self,
        heap: u64,
        size: usize,
    ) -> Result<u64, MemoryError> {
        self.map_heap_allocation_aligned(heap, size, ALLOCATION_GRANULARITY)
    }

    pub(crate) fn map_heap_allocation_aligned(
        &mut self,
        heap: u64,
        size: usize,
        alignment: u64,
    ) -> Result<u64, MemoryError> {
        if !self.has_heap(heap) || alignment == 0 || !alignment.is_power_of_two() {
            return Err(MemoryError::AllocationFailed);
        }
        let commit = heap_commit(size);
        let base = self.map_dynamic_allocation_aligned(
            0,
            commit,
            MemoryPermissions::READ_WRITE,
            AllocationKind::Heap(heap),
            alignment,
        )?;
        self.heap_exact_bytes.insert((heap, base), size);
        Ok(base)
    }

    fn map_dynamic_allocation(
        &mut self,
        requested_base: u64,
        size: usize,
        permissions: MemoryPermissions,
        allocation: AllocationKind,
    ) -> Result<u64, MemoryError> {
        self.map_dynamic_allocation_aligned(
            requested_base,
            size,
            permissions,
            allocation,
            ALLOCATION_GRANULARITY,
        )
    }

    fn map_dynamic_allocation_aligned(
        &mut self,
        requested_base: u64,
        size: usize,
        permissions: MemoryPermissions,
        allocation: AllocationKind,
        alignment: u64,
    ) -> Result<u64, MemoryError> {
        // Bound retained host storage independently for each allocation kind.
        let allocated = self.dynamic_bytes(allocation);
        if size > clxviii_dynamic_budget(allocation).saturating_sub(allocated)
            || (matches!(allocation, AllocationKind::Heap(_))
                && self
                    .regions
                    .iter()
                    .filter(|r| matches!(r.allocation, AllocationKind::Heap(_)))
                    .count()
                    >= 4096)
        {
            return Err(MemoryError::AllocationFailed);
        }

        let base = if requested_base == 0 {
            self.find_dynamic_base_aligned(size, alignment)?
        } else {
            requested_base
        };
        self.insert_region(base, size, permissions, &[], allocation)?;
        Ok(base)
    }

    fn dynamic_bytes(&self, allocation: AllocationKind) -> usize {
        self.regions
            .iter()
            .filter(|region| match allocation {
                AllocationKind::Heap(_) => matches!(region.allocation, AllocationKind::Heap(_)),
                AllocationKind::Virtual | AllocationKind::Xmem => matches!(
                    region.allocation,
                    AllocationKind::Virtual | AllocationKind::Xmem
                ),
                _ => region.allocation == allocation,
            })
            .map(|region| region.data.len())
            .sum()
    }

    fn find_dynamic_base(&self, size: usize) -> Result<u64, MemoryError> {
        self.find_dynamic_base_aligned(size, ALLOCATION_GRANULARITY)
    }

    fn find_dynamic_base_aligned(&self, size: usize, alignment: u64) -> Result<u64, MemoryError> {
        self.find_free_span(
            size as u64,
            0x0000_0003_0000_0000,
            u64::MAX,
            ALLOCATION_GRANULARITY.max(alignment),
        )
    }

    pub(crate) fn find_free_span(
        &self,
        size: u64,
        lower: u64,
        upper: u64,
        alignment: u64,
    ) -> Result<u64, MemoryError> {
        let mut base = lower
            .checked_next_multiple_of(alignment)
            .ok_or(MemoryError::Overflow)?;
        for (interval_base, interval_end) in self.occupied_intervals() {
            let end = base.checked_add(size).ok_or(MemoryError::Overflow)?;
            if end <= interval_base {
                break;
            }
            if base < interval_end {
                base = interval_end
                    .checked_next_multiple_of(alignment)
                    .ok_or(MemoryError::Overflow)?;
            }
        }
        let end = base.checked_add(size).ok_or(MemoryError::Overflow)?;
        if end > upper {
            return Err(MemoryError::AllocationFailed);
        }
        Ok(base)
    }

    pub(crate) fn resize_heap_allocation(
        &mut self,
        heap: u64,
        base: u64,
        size: usize,
        in_place_only: bool,
    ) -> Result<u64, MemoryError> {
        let index = self
            .regions
            .iter()
            .position(|region| {
                region.base == base && region.allocation == AllocationKind::Heap(heap)
            })
            .ok_or(MemoryError::UnmappedAddress(base))?;
        let previous = self.regions[index].data.len();
        let commit = heap_commit(size);
        let other_bytes = self.dynamic_bytes(AllocationKind::Heap(heap)) - previous;
        if commit > MAX_DYNAMIC_BYTES - other_bytes
            || !self.job_allows_growth(commit.saturating_sub(previous) as u64)
        {
            return Err(MemoryError::AllocationFailed);
        }

        if commit == previous {
            // Growth or shrink inside the same committed page needs no memory
            // operation at all: the slack stays committed, exactly as the
            // Windows heap keeps the arena page committed. Only the exact
            // requested size tracked for the heap APIs changes.
            self.heap_exact_bytes.insert((heap, base), size);
            return Ok(base);
        }

        let region_boundary = self
            .regions
            .get(index + 1)
            .map_or(u64::MAX, |next| next.base);
        let reservation_boundary = self
            .module_reservations
            .iter()
            .copied()
            .chain(self.wave48_sparse.iter().copied())
            .chain(self.virtual_reservations.iter().map(|r| (r.base, r.end)))
            .filter_map(|(reservation_base, reservation_end)| {
                if reservation_base <= base && base < reservation_end {
                    Some(base)
                } else {
                    (reservation_base > base).then_some(reservation_base)
                }
            })
            .min()
            .unwrap_or(u64::MAX);
        let boundary = region_boundary.min(reservation_boundary);
        let destination = if (commit as u64) <= boundary - base {
            base
        } else if in_place_only {
            return Err(MemoryError::AllocationFailed);
        } else {
            self.find_dynamic_base(commit)?
        };

        let region = &mut self.regions[index];
        let data = region.data.dense_mut();
        data.try_reserve_exact(commit.saturating_sub(previous))
            .map_err(|_| MemoryError::AllocationFailed)?;
        data.resize(commit, 0);
        if commit < previous {
            data.shrink_to_fit();
        }
        if destination != base {
            region.base = destination;
            self.regions.sort_by_key(|region| region.base);
        }
        self.heap_exact_bytes.remove(&(heap, base));
        self.heap_exact_bytes.insert((heap, destination), size);
        self.record_job_usage();
        Ok(destination)
    }

    pub(crate) fn map_thread_region(
        &mut self,
        base: u64,
        size: usize,
        permissions: MemoryPermissions,
    ) -> Result<u64, MemoryError> {
        self.map_dynamic_allocation(base, size, permissions, AllocationKind::Thread)
    }

    pub(crate) fn release_thread_region(&mut self, base: u64) -> bool {
        if !self.release_dynamic_allocation(base, AllocationKind::Thread) {
            return false;
        }
        // A worker owns its pointer array. If it exits before a runtime DLL
        // unloads, its DLL storage is reclaimed when that array is released.
        self.release_runtime_tls_array(base);
        true
    }

    /// Drop the runtime TLS of a terminated thread even if its pointer array
    /// is part of the fixed initial process layout rather than a worker region.
    pub(crate) fn release_runtime_tls_array(&mut self, base: u64) {
        let released: Vec<_> = self
            .runtime_tls_slots
            .extract_if(.., |slot| slot.array == base)
            .collect();
        for slot in released {
            self.release_runtime_tls_slot(slot);
        }
    }

    fn release_runtime_tls_slot(&mut self, slot: RuntimeTlsSlot) {
        let address = slot.array + u64::from(slot.index) * 8;
        // Worker cleanup may already have removed its pointer array; there
        // is no slot left to clear in that case.
        if self.can_write(address, 8) {
            self.write_u64(address, 0)
                .expect("mapped writable static TLS slot");
        }
        if let Some(storage) = slot.storage {
            self.release_dynamic_allocation(storage, AllocationKind::Thread);
        }
    }

    pub(crate) fn record_runtime_tls_slot(
        &mut self,
        owner: u64,
        array: u64,
        index: u32,
        storage: Option<u64>,
    ) {
        self.runtime_tls_slots.push(RuntimeTlsSlot {
            owner,
            array,
            index,
            storage,
        });
    }

    pub(crate) fn reserve_initial_tls_index(&mut self, index: u32) {
        self.initial_tls_indexes.insert(index);
    }

    pub(crate) fn runtime_tls_index_in_use(&self, index: u32) -> bool {
        self.initial_tls_indexes.contains(&index)
            || self
                .runtime_tls_slots
                .iter()
                .any(|slot| slot.index == index)
    }

    pub(crate) fn module_has_runtime_tls(&self, owner: u64) -> bool {
        self.runtime_tls_slots
            .iter()
            .any(|slot| slot.owner == owner)
    }

    #[cfg(test)]
    pub(crate) fn release_virtual_allocation(&mut self, base: u64) -> bool {
        self.release_dynamic_allocation(base, AllocationKind::Virtual)
    }

    pub(crate) fn release_xmem_allocation(&mut self, base: u64) -> bool {
        self.release_dynamic_allocation(base, AllocationKind::Xmem)
    }

    pub(crate) fn release_heap_allocation(&mut self, heap: u64, base: u64) -> bool {
        self.release_dynamic_allocation(base, AllocationKind::Heap(heap))
    }

    /// Base of the image allocation a region belongs to, when Xenora knows
    /// it as part of the main image or of an explicit module reservation.
    fn image_allocation_base(&self, region: &MappedRegion) -> Option<u64> {
        if region.allocation != AllocationKind::ImageOrStatic {
            return None;
        }
        if let Some(image) = self.main_image {
            let image_end = image.base.checked_add(u64::from(image.size))?;
            if image.base <= region.base && region.base < image_end {
                return Some(image.base);
            }
        }
        self.module_reservations
            .iter()
            .find(|&&(base, end)| base <= region.base && region.base < end)
            .map(|&(base, _)| base)
    }

    fn allocation_identity(&self, region: &MappedRegion) -> u64 {
        self.image_allocation_base(region)
            .unwrap_or(region.allocation_base)
    }

    /// Describe the committed region containing `address`. Holes in retained
    /// module reservations are not committed memory and therefore return none.
    pub(crate) fn committed_region_info(&self, address: u64) -> Option<CommittedRegionInfo> {
        let (_, region) = self.first_ending_after(address)?;
        if region.base > address || region.data.is_empty() {
            return None;
        }
        let end = region.base.checked_add(region.data.len() as u64)?;
        Some(CommittedRegionInfo {
            base: region.base,
            end,
            allocation_base: self.allocation_identity(region),
            permissions: region.permissions,
            image: self.image_allocation_base(region).is_some(),
        })
    }

    /// Validate the already page-rounded `[start, end)` span for a protection
    /// change and return the first page's current permissions. No mutation is
    /// made, so a service can validate its output pointer before committing.
    #[cfg(test)]
    pub(crate) fn validate_committed_protection_range(
        &self,
        start: u64,
        end: u64,
    ) -> Result<MemoryPermissions, ProtectionError> {
        self.validate_committed_protection_range_with_guard(start, end)
            .map(|(permissions, _)| permissions)
    }

    pub(crate) fn validate_committed_protection_range_with_guard(
        &self,
        start: u64,
        end: u64,
    ) -> Result<(MemoryPermissions, bool), ProtectionError> {
        if end <= start {
            return Err(ProtectionError::Overflow);
        }
        let len = usize::try_from(end - start).map_err(|_| ProtectionError::Overflow)?;
        let pieces = self
            .resolve(start, len, None)
            .map_err(|error| match error {
                MemoryError::UnmappedAddress(address) => ProtectionError::Unmapped(address),
                _ => ProtectionError::Overflow,
            })?;
        let first = pieces
            .first()
            .and_then(|&(index, _, _)| self.regions.get(index))
            .ok_or(ProtectionError::Unmapped(start))?;
        let old = (first.permissions, first.guard);
        if !matches!(
            first.allocation,
            AllocationKind::ImageOrStatic | AllocationKind::Virtual
        ) {
            return Err(ProtectionError::UnsupportedAllocation);
        }
        let identity = (first.allocation, self.allocation_identity(first));
        for &(index, _, _) in &pieces {
            let region = &self.regions[index];
            if (region.allocation, self.allocation_identity(region)) != identity {
                return Err(ProtectionError::CrossesAllocations);
            }
        }
        Ok(old)
    }

    /// Change permissions over the already page-rounded `[start, end)` span.
    /// The caller has validated the public arguments. Complete committed
    /// coverage and one allocation ownership domain are checked before
    /// mutating, so an invalid span leaves every region unchanged.
    pub(crate) fn protect_committed_range(
        &mut self,
        start: u64,
        end: u64,
        permissions: MemoryPermissions,
    ) -> Result<MemoryPermissions, ProtectionError> {
        self.protect_committed_range_with_guard(start, end, permissions, false)
            .map(|(old, _)| old)
    }

    pub(crate) fn protect_committed_range_with_guard(
        &mut self,
        start: u64,
        end: u64,
        permissions: MemoryPermissions,
        guard: bool,
    ) -> Result<(MemoryPermissions, bool), ProtectionError> {
        // Structure mutations invalidate every translated-code chain in
        // every worker of this address space within one link transfer.
        self.mutation_epoch.bump();
        let len = usize::try_from(end - start).map_err(|_| ProtectionError::Overflow)?;
        let pieces = self
            .resolve(start, len, None)
            .map_err(|error| match error {
                MemoryError::UnmappedAddress(address) => ProtectionError::Unmapped(address),
                _ => ProtectionError::Overflow,
            })?;
        let old = self.validate_committed_protection_range_with_guard(start, end)?;

        let regions = std::mem::take(&mut self.regions);
        let mut rebuilt = Vec::with_capacity(regions.len() + pieces.len() * 2);
        for mut region in regions {
            let region_end = region.base + region.data.len() as u64;
            if region.data.is_empty() || end <= region.base || region_end <= start {
                rebuilt.push(region);
                continue;
            }
            if start <= region.base && region_end <= end {
                region.permissions = permissions;
                region.guard = guard;
                rebuilt.push(region);
                continue;
            }

            let middle_start = start.max(region.base);
            let middle_end = end.min(region_end);
            let base = region.base;
            let allocation = region.allocation;
            let allocation_base = region.allocation_base;
            let allocation_protect = region.allocation_protect;
            let old_permissions = region.permissions;
            let old_guard = region.guard;
            let RegionData::Dense(data) = region.data else {
                unreachable!("protection validation refuses non-dense allocations");
            };
            let mut push_piece =
                |piece_base: u64, offset: usize, len: usize, piece_permissions, piece_guard| {
                    if len != 0 {
                        rebuilt.push(MappedRegion {
                            base: piece_base,
                            data: RegionData::Dense(data[offset..offset + len].to_vec()),
                            permissions: piece_permissions,
                            guard: piece_guard,
                            allocation,
                            allocation_base,
                            allocation_protect,
                        });
                    }
                };
            let prefix_len = (middle_start - base) as usize;
            push_piece(base, 0, prefix_len, old_permissions, old_guard);
            let middle_offset = prefix_len;
            let middle_len = (middle_end - middle_start) as usize;
            push_piece(middle_start, middle_offset, middle_len, permissions, guard);
            let suffix_offset = middle_offset + middle_len;
            let suffix_len = (region_end - middle_end) as usize;
            push_piece(
                middle_end,
                suffix_offset,
                suffix_len,
                old_permissions,
                old_guard,
            );
        }
        self.regions = rebuilt;
        Ok(old)
    }

    pub(crate) fn heap_allocation_size(&self, heap: u64, base: u64) -> Option<usize> {
        self.regions.iter().find(|region| {
            region.base == base && region.allocation == AllocationKind::Heap(heap)
        })?;
        self.heap_exact_bytes.get(&(heap, base)).copied()
    }

    fn release_dynamic_allocation(&mut self, base: u64, allocation: AllocationKind) -> bool {
        if allocation == AllocationKind::Virtual {
            let before = self.regions.len();
            // VirtualProtect may split one virtual allocation into adjacent
            // regions. Its original allocation base, not the current piece
            // base, is the ownership key. Other allocation kinds cannot be
            // split by the supported protection surface, and heap allocations
            // may share a base while empty, so they keep exact-base removal.
            self.regions.retain(|region| {
                !(region.allocation == allocation && region.allocation_base == base)
            });
            let removed = self.regions.len() != before;
            if removed {
                self.record_job_usage();
            }
            return removed;
        }
        // Equal-base empty heap markers can form a small cluster, but the
        // sorted table lets the search skip every unrelated region.
        let first = self.regions.partition_point(|region| region.base < base);
        let end = self.regions.partition_point(|region| region.base <= base);
        let Some(index) = self.regions[first..end]
            .iter()
            .position(|region| region.allocation == allocation)
            .map(|index| first + index)
        else {
            return false;
        };
        let removed = self.regions.remove(index).allocation;
        if let AllocationKind::Heap(heap) = removed
            // Empty markers may share a base with another live allocation.
            // Keeping a stale zero is harmless, whereas erasing the record
            // could hide that other allocation's exact size.
            && self.heap_exact_bytes.get(&(heap, base)).copied() != Some(0)
        {
            self.heap_exact_bytes.remove(&(heap, base));
        }
        self.record_job_usage();
        true
    }

    /// The first region, in table order, that ends after `address`: where
    /// every data access and the resolver start (#102). It is the region a
    /// scan from the front would find. The first [`FRONT_SCAN`] regions are checked in order, as
    /// that scan would; past them, the region is located by binary search.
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
        let above = regions.partition_point(|region| region.base <= address);
        if let Some(last) = above.checked_sub(1) {
            // The regions based at `b` end at `above`; they are usually one.
            let base = regions[last].base;
            let mut group = last;
            while group > 0 && regions[group - 1].base == base {
                group -= 1;
            }
            if let Some(offset) = regions[group..above].iter().position(ends_after) {
                return Some(group + offset);
            }
        }
        (above < regions.len()).then_some(above)
    }

    pub(crate) fn check_write(&self, address: u64, size: usize) -> Result<(), MemoryError> {
        self.resolve(address, size, Some("write")).map(|_| ())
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
    fn resolve(
        &self,
        address: u64,
        len: usize,
        required: Option<&'static str>,
    ) -> Result<Vec<(usize, usize, usize)>, MemoryError> {
        let end = address
            .checked_add(len as u64)
            .ok_or(MemoryError::Overflow)?;
        if len == 0 {
            return if self.regions.iter().any(|r| r.contains(address, 0)) {
                Ok(Vec::new())
            } else {
                Err(MemoryError::UnmappedAddress(address))
            };
        }
        let mut pieces = Vec::new();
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
            pieces.push((index, (cursor - region.base) as usize, take));
            cursor += take as u64;
            if cursor == end {
                return Ok(pieces);
            }
        }
        Err(MemoryError::UnmappedAddress(cursor))
    }

    fn read_checked(
        &self,
        address: u64,
        dst: &mut [u8],
        required: Option<&'static str>,
    ) -> Result<(), MemoryError> {
        let mut done = 0;
        for (index, offset, take) in self.resolve(address, dst.len(), required)? {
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
        let pieces = self.resolve(address, src.len(), required)?;
        let mut done = 0;
        let mut new_pages = 0u64;
        for &(index, offset, take) in &pieces {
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
        let mut executable = false;
        for (index, offset, take) in pieces {
            executable |= self.regions[index].permissions.execute;
            self.regions[index]
                .data
                .write(offset, &src[done..done + take]);
            done += take;
        }
        if executable {
            self.mutation_epoch.bump();
        }
        Ok(())
    }

    /// True only for a nonempty writable span entirely backed by sparse
    /// committed memory. Ordinary mappings keep the CRT transfer policy.
    pub(crate) fn is_sparse_fill_span(&self, address: u64, len: u64) -> bool {
        let Ok(len) = usize::try_from(len) else {
            return false;
        };
        len != 0
            && self
                .resolve(address, len, Some("write"))
                .is_ok_and(|pieces| {
                    !pieces.is_empty()
                        && pieces.iter().all(|&(index, _, _)| {
                            self.regions[index].allocation == AllocationKind::Wave49Committed
                        })
                })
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
        let pieces = match self.resolve(address, len, Some("write")) {
            Ok(pieces) => pieces,
            Err(error) => {
                if let MemoryError::UnmappedAddress(at) = error {
                    self.write_fault = Some(at);
                }
                return Err(error);
            }
        };
        let mut needed = 0u64;
        for &(index, offset, take) in &pieces {
            needed = needed
                .checked_add(
                    self.regions[index]
                        .data
                        .wave51_fill_new_pages(offset, take, byte),
                )
                .ok_or(MemoryError::Overflow)?;
        }
        self.wave50_check_new_pages(needed)?;
        let mut executable = false;
        for (index, offset, take) in pieces {
            executable |= self.regions[index].permissions.execute;
            self.regions[index].data.wave51_fill(offset, take, byte);
        }
        if executable {
            self.mutation_epoch.bump();
        }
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
            // The write is complete before the epoch moves, so a validator
            // that observes the bump can never still read the pre-write bytes.
            if self.regions[index].permissions.execute {
                self.mutation_epoch.bump();
            }
            return Ok(());
        }
        let result = self.write_checked(address, src, Some("write"));
        match result {
            Err(MemoryError::UnmappedAddress(at))
            | Err(MemoryError::PermissionViolation {
                address: at,
                required: "guard",
            }) => self.write_fault = Some(at),
            _ => {}
        }
        result
    }

    /// Return whether the complete span is writable without mutating it.
    pub(crate) fn can_write(&self, address: u64, len: usize) -> bool {
        self.resolve(address, len, Some("write")).is_ok()
    }

    /// Return whether the complete span is readable without mutating it.
    pub(crate) fn can_read(&self, address: u64, len: usize) -> bool {
        self.resolve(address, len, Some("read")).is_ok()
    }

    /// Validate a complete guest span without mutating it, preserving the
    /// exact unmapped, permission or overflow error from the shared resolver.
    pub(crate) fn validate_access(
        &self,
        address: u64,
        len: usize,
        required: &'static str,
    ) -> Result<(), MemoryError> {
        self.resolve(address, len, Some(required)).map(|_| ())
    }

    /// Read raw bytes from guest memory at the specified address, checking permissions.
    pub fn read_bytes(&self, address: u64, dst: &mut [u8]) -> Result<(), MemoryError> {
        if let Some((index, range)) = self.contiguous_region(address, dst.len())
            && self.regions[index].permissions.read
            && !self.regions[index].guard
        {
            self.regions[index].data.read(range.start, dst);
            return Ok(());
        }
        self.read_checked(address, dst, Some("read"))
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

    pub(crate) fn virtual_reserve(
        &mut self,
        requested: u64,
        size: u64,
        allocation_protect: u32,
        requirements: Option<(u64, u64, u64)>,
    ) -> Result<u64, VirtualError> {
        // Structure mutations invalidate every translated-code chain in
        // every worker of this address space within one link transfer.
        self.mutation_epoch.bump();
        const PAGE: u64 = SPARSE_PAGE_SIZE as u64;
        if size == 0 {
            return Err(VirtualError::InvalidParameter);
        }
        if self.virtual_reservations.len() >= MAX_VIRTUAL_RESERVATIONS {
            return Err(VirtualError::OutOfMemory);
        }
        let (base, end) = if let Some((lowest, highest, alignment)) = requirements {
            if requested != 0 {
                return Err(VirtualError::InvalidParameter);
            }
            let span = size
                .checked_next_multiple_of(PAGE)
                .ok_or(VirtualError::InvalidParameter)?;
            let lower = USER_MIN_ADDRESS.max(lowest);
            let upper = if highest == 0 {
                USER_MAX_END
            } else {
                highest
                    .checked_add(1)
                    .ok_or(VirtualError::InvalidParameter)?
                    .min(USER_MAX_END)
            };
            let align = if alignment == 0 {
                ALLOCATION_GRANULARITY
            } else {
                alignment
            };
            if lower >= upper {
                return Err(VirtualError::OutOfMemory);
            }
            let base = self
                .find_free_span(span, lower, upper, align)
                .map_err(|_| VirtualError::OutOfMemory)?;
            (base, base + span)
        } else if requested == 0 {
            let span = size
                .checked_next_multiple_of(PAGE)
                .ok_or(VirtualError::InvalidParameter)?;
            let base = self
                .find_free_span(
                    span,
                    0x0000_0003_0000_0000,
                    USER_MAX_END,
                    ALLOCATION_GRANULARITY,
                )
                .map_err(|_| VirtualError::OutOfMemory)?;
            (base, base + span)
        } else {
            let base = requested & !(ALLOCATION_GRANULARITY - 1);
            if base < USER_MIN_ADDRESS {
                return Err(VirtualError::InvalidAddress);
            }
            let end = requested
                .checked_add(size)
                .and_then(|e| e.checked_next_multiple_of(PAGE))
                .ok_or(VirtualError::InvalidParameter)?;
            if end > USER_MAX_END
                || self.first_region_overlap(base, end).is_some()
                || self.reservation_overlaps(base, end)
            {
                return Err(VirtualError::InvalidAddress);
            }
            (base, end)
        };
        let pos = self
            .virtual_reservations
            .partition_point(|entry| entry.base < base);
        self.virtual_reservations.insert(
            pos,
            VirtualReservation {
                base,
                end,
                allocation_protect,
            },
        );
        Ok(base)
    }

    pub(crate) fn virtual_commit(
        &mut self,
        requested: u64,
        size: u64,
        permissions: MemoryPermissions,
        guard: bool,
    ) -> Result<u64, VirtualError> {
        // Structure mutations invalidate every translated-code chain in
        // every worker of this address space within one link transfer.
        self.mutation_epoch.bump();
        const PAGE: u64 = SPARSE_PAGE_SIZE as u64;
        if size == 0 {
            return Err(VirtualError::InvalidParameter);
        }
        if requested == 0 {
            return Err(VirtualError::InvalidAddress);
        }
        let start = requested & !(PAGE - 1);
        let end = requested
            .checked_add(size)
            .and_then(|e| e.checked_next_multiple_of(PAGE))
            .ok_or(VirtualError::InvalidParameter)?;
        let Some(reservation) = self
            .virtual_reservations
            .iter()
            .copied()
            .find(|r| r.base <= start && end <= r.end)
        else {
            return Err(VirtualError::InvalidAddress);
        };
        let mut gaps: Vec<(u64, u64)> = Vec::new();
        let mut cursor = start;
        for region in &self.regions {
            let region_end = region.base + region.data.len() as u64;
            if region.data.is_empty() || region_end <= cursor {
                continue;
            }
            if region.base >= end {
                break;
            }
            if region.allocation != AllocationKind::Virtual
                || region.allocation_base != reservation.base
            {
                return Err(VirtualError::InvalidAddress);
            }
            if region.base > cursor {
                gaps.push((cursor, region.base.min(end)));
            }
            cursor = cursor.max(region_end.min(end));
            if cursor == end {
                break;
            }
        }
        if cursor < end {
            gaps.push((cursor, end));
        }

        let new_bytes: u64 = gaps.iter().map(|&(a, b)| b - a).sum();
        let remaining = clxviii_dynamic_budget(AllocationKind::Virtual)
            .saturating_sub(self.dynamic_bytes(AllocationKind::Virtual))
            as u64;
        if new_bytes > remaining || !self.job_allows_growth(new_bytes) {
            return Err(VirtualError::OutOfMemory);
        }

        let mut pending: Vec<(u64, Vec<u8>)> = Vec::with_capacity(gaps.len());
        for (gap_start, gap_end) in gaps {
            let len =
                usize::try_from(gap_end - gap_start).map_err(|_| VirtualError::OutOfMemory)?;
            let mut bytes = Vec::new();
            bytes
                .try_reserve_exact(len)
                .map_err(|_| VirtualError::OutOfMemory)?;
            bytes.resize(len, 0);
            pending.push((gap_start, bytes));
        }

        // Update protection on already-committed pages in [start, end) without
        // touching their bytes, splitting only when partially covered.
        if pending.len() != 1 || pending[0].0 != start || pending[0].1.len() as u64 != end - start {
            let regions = std::mem::take(&mut self.regions);
            let mut rebuilt = Vec::with_capacity(regions.len() + 2);
            for mut region in regions {
                let region_end = region.base + region.data.len() as u64;
                if region.data.is_empty()
                    || region.allocation != AllocationKind::Virtual
                    || region.allocation_base != reservation.base
                    || end <= region.base
                    || region_end <= start
                {
                    rebuilt.push(region);
                    continue;
                }
                if start <= region.base && region_end <= end {
                    region.permissions = permissions;
                    region.guard = guard;
                    rebuilt.push(region);
                    continue;
                }
                let middle_start = start.max(region.base);
                let middle_end = end.min(region_end);
                let base = region.base;
                let old_permissions = region.permissions;
                let old_guard = region.guard;
                let RegionData::Dense(data) = region.data else {
                    unreachable!("virtual allocations are dense");
                };
                let mut push_piece =
                    |piece_base: u64, offset: usize, len: usize, p: MemoryPermissions, g: bool| {
                        if len != 0 {
                            rebuilt.push(MappedRegion {
                                base: piece_base,
                                data: RegionData::Dense(data[offset..offset + len].to_vec()),
                                permissions: p,
                                guard: g,
                                allocation: AllocationKind::Virtual,
                                allocation_base: reservation.base,
                                allocation_protect: reservation.allocation_protect,
                            });
                        }
                    };
                let prefix_len = (middle_start - base) as usize;
                push_piece(base, 0, prefix_len, old_permissions, old_guard);
                let middle_len = (middle_end - middle_start) as usize;
                push_piece(middle_start, prefix_len, middle_len, permissions, guard);
                let suffix_len = (region_end - middle_end) as usize;
                push_piece(
                    middle_end,
                    prefix_len + middle_len,
                    suffix_len,
                    old_permissions,
                    old_guard,
                );
            }
            self.regions = rebuilt;
        }

        for (gap_start, bytes) in pending {
            let pos = self.regions.partition_point(|r| r.base <= gap_start);
            self.regions.insert(
                pos,
                MappedRegion {
                    base: gap_start,
                    data: RegionData::Dense(bytes),
                    permissions,
                    guard,
                    allocation: AllocationKind::Virtual,
                    allocation_base: reservation.base,
                    allocation_protect: reservation.allocation_protect,
                },
            );
        }
        self.record_job_usage();
        Ok(start)
    }

    pub(crate) fn virtual_reserve_and_commit(
        &mut self,
        requested: u64,
        size: u64,
        allocation_protect: u32,
        permissions: MemoryPermissions,
        guard: bool,
        requirements: Option<(u64, u64, u64)>,
    ) -> Result<u64, VirtualError> {
        // Structure mutations invalidate every translated-code chain in
        // every worker of this address space within one link transfer.
        self.mutation_epoch.bump();
        const PAGE: u64 = SPARSE_PAGE_SIZE as u64;
        if size == 0 {
            return Err(VirtualError::InvalidParameter);
        }
        let span = if requested == 0 {
            size.checked_next_multiple_of(PAGE)
                .ok_or(VirtualError::InvalidParameter)?
        } else {
            let base = requested & !(ALLOCATION_GRANULARITY - 1);
            let end = requested
                .checked_add(size)
                .and_then(|e| e.checked_next_multiple_of(PAGE))
                .ok_or(VirtualError::InvalidParameter)?;
            end - base
        };
        let remaining = clxviii_dynamic_budget(AllocationKind::Virtual)
            .saturating_sub(self.dynamic_bytes(AllocationKind::Virtual))
            as u64;
        if span > remaining {
            return Err(VirtualError::OutOfMemory);
        }
        let base = self.virtual_reserve(requested, size, allocation_protect, requirements)?;
        let end = self
            .virtual_reservations
            .iter()
            .find(|r| r.base == base)
            .expect("inserted reservation")
            .end;
        if let Err(err) = self.virtual_commit(base, end - base, permissions, guard) {
            self.virtual_reservations.retain(|r| r.base != base);
            return Err(err);
        }
        Ok(base)
    }

    pub(crate) fn virtual_decommit(&mut self, address: u64, size: u64) -> Result<(), VirtualError> {
        // Structure mutations invalidate every translated-code chain in
        // every worker of this address space within one link transfer.
        self.mutation_epoch.bump();
        const PAGE: u64 = SPARSE_PAGE_SIZE as u64;
        let (reservation_base, start, end) = if size == 0 {
            let Some(r) = self
                .virtual_reservations
                .iter()
                .find(|r| r.base == address)
                .copied()
            else {
                return Err(VirtualError::InvalidAddress);
            };
            (r.base, r.base, r.end)
        } else {
            let start = address & !(PAGE - 1);
            let end = address
                .checked_add(size)
                .and_then(|e| e.checked_next_multiple_of(PAGE))
                .ok_or(VirtualError::InvalidParameter)?;
            let Some(r) = self
                .virtual_reservations
                .iter()
                .find(|r| r.base <= start && end <= r.end)
                .copied()
            else {
                return Err(VirtualError::InvalidAddress);
            };
            (r.base, start, end)
        };

        let regions = std::mem::take(&mut self.regions);
        let mut rebuilt = Vec::with_capacity(regions.len() + 1);
        for region in regions {
            let region_end = region.base + region.data.len() as u64;
            if region.data.is_empty()
                || region.allocation != AllocationKind::Virtual
                || region.allocation_base != reservation_base
                || end <= region.base
                || region_end <= start
            {
                rebuilt.push(region);
                continue;
            }
            if start <= region.base && region_end <= end {
                continue;
            }
            let base = region.base;
            let permissions = region.permissions;
            let guard = region.guard;
            let allocation_protect = region.allocation_protect;
            let RegionData::Dense(data) = region.data else {
                unreachable!("virtual allocations are dense");
            };
            if base < start {
                let len = (start - base) as usize;
                rebuilt.push(MappedRegion {
                    base,
                    data: RegionData::Dense(data[..len].to_vec()),
                    permissions,
                    guard,
                    allocation: AllocationKind::Virtual,
                    allocation_base: reservation_base,
                    allocation_protect,
                });
            }
            if end < region_end {
                let offset = (end - base) as usize;
                rebuilt.push(MappedRegion {
                    base: end,
                    data: RegionData::Dense(data[offset..].to_vec()),
                    permissions,
                    guard,
                    allocation: AllocationKind::Virtual,
                    allocation_base: reservation_base,
                    allocation_protect,
                });
            }
        }
        self.regions = rebuilt;
        self.record_job_usage();
        Ok(())
    }

    pub(crate) fn virtual_reservation_size(&self, base: u64) -> Option<u64> {
        self.virtual_reservations
            .iter()
            .find(|reservation| reservation.base == base)
            .map(|reservation| reservation.end - reservation.base)
    }

    pub(crate) fn virtual_release(&mut self, address: u64, size: u64) -> Result<(), VirtualError> {
        // Structure mutations invalidate every translated-code chain in
        // every worker of this address space within one link transfer.
        self.mutation_epoch.bump();
        if size != 0 {
            return Err(VirtualError::InvalidParameter);
        }
        let Some(pos) = self
            .virtual_reservations
            .iter()
            .position(|r| r.base == address)
        else {
            return Err(VirtualError::InvalidAddress);
        };
        self.virtual_reservations.remove(pos);
        self.regions.retain(|region| {
            !(region.allocation == AllocationKind::Virtual && region.allocation_base == address)
        });
        self.record_job_usage();
        Ok(())
    }

    pub(crate) fn query_memory(&self, address: u64) -> Option<MemoryQueryInfo> {
        const PAGE: u64 = SPARSE_PAGE_SIZE as u64;
        const MEM_COMMIT: u32 = 0x1000;
        const MEM_RESERVE: u32 = 0x2000;
        const MEM_FREE: u32 = 0x10000;
        const MEM_PRIVATE: u32 = 0x2_0000;
        const MEM_MAPPED: u32 = 0x4_0000;
        const MEM_IMAGE: u32 = 0x0100_0000;

        let page = address & !(PAGE - 1);
        if page >= USER_MAX_END {
            return None;
        }
        let protect_bits = |permissions: MemoryPermissions, guard: bool| -> u32 {
            let base = match (permissions.read, permissions.write, permissions.execute) {
                (false, false, false) => 0x01,
                (true, false, false) => 0x02,
                (true, true, false) => 0x04,
                (false, false, true) => 0x10,
                (true, false, true) => 0x20,
                (true, true, true) => 0x40,
                _ => 0,
            };
            if guard { base | 0x100 } else { base }
        };

        if let Some((index, first)) = self.first_ending_after(page)
            && first.base <= page
            && !first.data.is_empty()
        {
            let identity = self.allocation_identity(first);
            let mut end = first.base + first.data.len() as u64;
            for next in &self.regions[index + 1..] {
                if next.data.is_empty() {
                    continue;
                }
                if next.base != end
                    || next.allocation != first.allocation
                    || self.allocation_identity(next) != identity
                    || next.permissions != first.permissions
                    || next.guard != first.guard
                {
                    break;
                }
                end += next.data.len() as u64;
            }
            let protect = protect_bits(first.permissions, first.guard);
            let is_image = self.image_allocation_base(first).is_some();
            let kind = if is_image {
                MEM_IMAGE
            } else if first.allocation == AllocationKind::MappedView {
                MEM_MAPPED
            } else {
                MEM_PRIVATE
            };
            let (allocation_base, allocation_protect) = match first.allocation {
                AllocationKind::Virtual => self
                    .virtual_reservations
                    .iter()
                    .find(|r| r.base == identity)
                    .map_or((identity, protect), |r| (r.base, r.allocation_protect)),
                AllocationKind::MappedView => (first.allocation_base, first.allocation_protect),
                _ => (identity, protect),
            };
            return Some(MemoryQueryInfo {
                base: page,
                allocation_base,
                allocation_protect,
                region_size: end - page,
                state: MEM_COMMIT,
                protect,
                kind,
            });
        }

        if let Some(reservation) = self
            .virtual_reservations
            .iter()
            .find(|r| r.base <= page && page < r.end)
        {
            let next_committed = self
                .regions
                .iter()
                .filter(|r| !r.data.is_empty() && r.base > page && r.base < reservation.end)
                .map(|r| r.base)
                .min()
                .unwrap_or(reservation.end);
            return Some(MemoryQueryInfo {
                base: page,
                allocation_base: reservation.base,
                allocation_protect: reservation.allocation_protect,
                region_size: next_committed - page,
                state: MEM_RESERVE,
                protect: 0,
                kind: MEM_PRIVATE,
            });
        }

        if let Some(&(res_base, res_end)) = self
            .module_reservations
            .iter()
            .chain(self.wave48_sparse.iter())
            .find(|&&(b, e)| b <= page && page < e)
        {
            let next_committed = self
                .regions
                .iter()
                .filter(|r| !r.data.is_empty() && r.base > page && r.base < res_end)
                .map(|r| r.base)
                .min()
                .unwrap_or(res_end);
            return Some(MemoryQueryInfo {
                base: page,
                allocation_base: res_base,
                allocation_protect: 0x01,
                region_size: next_committed - page,
                state: MEM_RESERVE,
                protect: 0,
                kind: MEM_PRIVATE,
            });
        }

        let mut next_occupied = USER_MAX_END;
        for region in &self.regions {
            if !region.data.is_empty() && region.base > page {
                next_occupied = next_occupied.min(region.base);
                break;
            }
        }
        for &(res_base, _) in self
            .module_reservations
            .iter()
            .chain(self.wave48_sparse.iter())
        {
            if res_base > page {
                next_occupied = next_occupied.min(res_base);
            }
        }
        for r in &self.virtual_reservations {
            if r.base > page {
                next_occupied = next_occupied.min(r.base);
            }
        }
        Some(MemoryQueryInfo {
            base: page,
            allocation_base: 0,
            allocation_protect: 0,
            region_size: next_occupied - page,
            state: MEM_FREE,
            protect: 0x01,
            kind: 0,
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn map_view(
        &mut self,
        placed: u64,
        logical_len: usize,
        section_offset: u64,
        backing: Arc<Mutex<SparsePageStorage>>,
        permissions: MemoryPermissions,
        allocation_protect: u32,
        copy_on_write: bool,
    ) -> Result<u64, MemoryError> {
        let mapped_len = logical_len
            .max(1)
            .checked_next_multiple_of(SPARSE_PAGE_SIZE)
            .ok_or(MemoryError::Overflow)?;
        let base = if placed != 0 {
            if !placed.is_multiple_of(ALLOCATION_GRANULARITY) || placed < USER_MIN_ADDRESS {
                return Err(MemoryError::AllocationFailed);
            }
            let end = placed
                .checked_add(mapped_len as u64)
                .ok_or(MemoryError::Overflow)?;
            if end > USER_MAX_END {
                return Err(MemoryError::AllocationFailed);
            }
            if self.first_region_overlap(placed, end).is_some()
                || self.reservation_overlaps(placed, end)
            {
                return Err(MemoryError::OverlappingRegion {
                    base: placed,
                    size: mapped_len as u64,
                });
            }
            placed
        } else {
            self.find_free_span(
                mapped_len as u64,
                0x0000_0003_0000_0000,
                USER_MAX_END,
                ALLOCATION_GRANULARITY,
            )?
        };
        if !self.job_allows_growth(mapped_len as u64) {
            return Err(MemoryError::AllocationFailed);
        }
        let pos = self.regions.partition_point(|r| r.base <= base);
        self.regions.insert(
            pos,
            MappedRegion {
                base,
                data: RegionData::MappedView {
                    logical_len,
                    mapped_len,
                    section_offset,
                    backing,
                    private_pages: copy_on_write.then(BTreeMap::new),
                },
                permissions,
                guard: false,
                allocation: AllocationKind::MappedView,
                allocation_base: base,
                allocation_protect,
            },
        );
        self.record_job_usage();
        Ok(base)
    }

    pub(crate) fn unmap_view(&mut self, base: u64) -> bool {
        // Structure mutations invalidate every translated-code chain in
        // every worker of this address space within one link transfer.
        self.mutation_epoch.bump();
        let before = self.regions.len();
        self.regions.retain(|region| {
            !(region.base == base && region.allocation == AllocationKind::MappedView)
        });
        let removed = self.regions.len() != before;
        if removed {
            self.record_job_usage();
        }
        removed
    }

    pub(crate) fn view_logical_len(&self, base: u64) -> Option<usize> {
        self.regions.iter().find_map(|region| {
            if region.base == base
                && region.allocation == AllocationKind::MappedView
                && let RegionData::MappedView { logical_len, .. } = &region.data
            {
                return Some(*logical_len);
            }
            None
        })
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn occupied_intervals_coalesce_committed_regions_inside_reservations() {
        use crate::memory::MemoryPermissions;
        let mut memory = crate::memory::GuestMemory::new();
        // Committed headers and sections inside the retained module span, as
        // batch mapping leaves them.
        memory
            .map_region(0x180_0000_0000, 4096, MemoryPermissions::READ_WRITE)
            .unwrap();
        memory
            .map_region(0x180_0000_1000, 4096, MemoryPermissions::READ_EXECUTE)
            .unwrap();
        memory
            .reserve_module_image_span(0x180_0000_0000, 0x180_0000_8000)
            .unwrap();
        // An adjacent unrelated allocation and a disjoint one.
        memory
            .map_region(0x180_0000_8000, 4096, MemoryPermissions::READ_WRITE)
            .unwrap();
        memory
            .map_region(0x10000, 4096, MemoryPermissions::READ_WRITE)
            .unwrap();
        let intervals = memory.occupied_intervals();
        // No two emitted intervals overlap, and the union is exact: the small
        // disjoint region stays its own interval, while everything inside or
        // adjacent to the reservation merges into one span.
        assert!(intervals.contains(&(0x10000, 0x11000)));
        assert!(intervals.contains(&(0x180_0000_0000, 0x180_0000_9000)));
        for pair in intervals.windows(2) {
            assert!(pair[0].1 <= pair[1].0, "overlapping emission: {pair:?}");
        }
    }

    #[test]
    fn release_module_image_reclaims_the_span_and_keeps_unrelated_regions() {
        use crate::memory::MemoryPermissions;
        let mut memory = crate::memory::GuestMemory::new();
        // An unrelated virtual allocation before and after the module span.
        memory
            .map_region(0x10000, 4096, MemoryPermissions::READ_WRITE)
            .unwrap();
        memory
            .map_region(0x180_0001_0000, 4096, MemoryPermissions::READ_WRITE)
            .unwrap();
        // Committed headers and one section inside the retained module span.
        memory
            .map_region(0x180_0000_0000, 4096, MemoryPermissions::READ_WRITE)
            .unwrap();
        memory
            .map_region(0x180_0000_1000, 4096, MemoryPermissions::READ_EXECUTE)
            .unwrap();
        memory
            .reserve_module_image_span(0x180_0000_0000, 0x180_0000_8000)
            .unwrap();
        assert!(memory.release_module_image(0x180_0000_0000));
        // The reservation and its committed regions are gone.
        assert!(memory.read_u64(0x180_0000_0000).is_err());
        assert!(memory.read_u64(0x180_0000_1000).is_err());
        // Unrelated allocations survive.
        assert!(memory.read_u64(0x10000).is_ok());
        assert!(memory.read_u64(0x180_0001_0000).is_ok());
        // The holes are allocatable again, including inside the old span.
        assert!(
            memory
                .map_region(0x180_0000_4000, 4096, MemoryPermissions::READ_WRITE)
                .is_ok()
        );
        // A second release of the same base reports absence.
        assert!(!memory.release_module_image(0x180_0000_0000));
    }

    use super::*;

    #[test]
    fn runtime_tls_storage_releases_with_either_owner() {
        let mut memory = GuestMemory::new();
        let module = 0x180_0000_0000;
        memory
            .reserve_module_image_span(module, module + 0x10000)
            .unwrap();
        let first_array = memory
            .map_thread_region(0x30000, 4096, MemoryPermissions::READ_WRITE)
            .unwrap();
        let second_array = memory
            .map_thread_region(0x40000, 4096, MemoryPermissions::READ_WRITE)
            .unwrap();
        let first_storage = memory
            .map_thread_region(0x50000, 8, MemoryPermissions::READ_WRITE)
            .unwrap();
        let second_storage = memory
            .map_thread_region(0x60000, 8, MemoryPermissions::READ_WRITE)
            .unwrap();
        let unrelated = memory
            .map_thread_region(0x70000, 8, MemoryPermissions::READ_WRITE)
            .unwrap();
        memory.write_u64(first_array + 8, first_storage).unwrap();
        memory.write_u64(second_array + 8, second_storage).unwrap();
        memory.record_runtime_tls_slot(module, first_array, 1, Some(first_storage));
        memory.record_runtime_tls_slot(module, second_array, 1, Some(second_storage));
        memory.write_u64(second_array + 16, 1).unwrap();
        memory.record_runtime_tls_slot(module, second_array, 2, None);
        assert!(memory.release_thread_region(first_array));
        assert!(memory.read_u64(first_storage).is_err());
        assert!(memory.runtime_tls_index_in_use(1));
        // Changing a guest pointer must never change the storage owner.
        memory.write_u64(second_array + 8, unrelated).unwrap();
        assert!(memory.release_module_image(module));
        assert_eq!(memory.read_u64(second_array + 8), Ok(0));
        assert_eq!(memory.read_u64(second_array + 16), Ok(0));
        assert!(memory.read_u64(second_storage).is_err());
        assert_eq!(memory.read_u64(unrelated), Ok(0));
        assert!(!memory.runtime_tls_index_in_use(1));
        assert!(!memory.runtime_tls_index_in_use(2));
    }

    #[test]
    fn private_heap_destruction_reclaims_only_owned_regions() {
        let mut memory = GuestMemory::new();
        let private = memory.create_private_heap(0).unwrap();
        let peer = memory.create_private_heap(0).unwrap();
        let address = memory.map_heap_allocation(private, 16).unwrap();
        let retained = memory.map_heap_allocation(peer, 16).unwrap();
        assert!(!memory.release_heap_allocation(peer, address));
        assert_eq!(memory.heap_allocation_size(PROCESS_HEAP, address), None);
        // A release attempt on the wrong heap must not erase the owner's
        // exact-size record. LocalFree's fixed-handle fallback relies on this
        // when a guest passes the backing address of a movable allocation.
        assert_eq!(memory.heap_allocation_size(private, address), Some(16));
        assert!(!memory.destroy_private_heap(PROCESS_HEAP));
        assert!(memory.destroy_private_heap(private));
        assert!(!memory.destroy_private_heap(private));
        assert!(memory.map_heap_allocation(private, 16).is_err());
        assert!(memory.read_u8(address).is_err());
        assert_eq!(memory.read_u8(retained), Ok(0));
        assert_ne!(memory.create_private_heap(0).unwrap(), private);
    }

    #[test]
    fn protection_rejects_unsupported_allocation_ownership() {
        let mut memory = GuestMemory::new();
        let heap = memory.map_heap_allocation(PROCESS_HEAP, 0x1000).unwrap();
        let xmem = memory
            .map_xmem_allocation(0, 0x1000, MemoryPermissions::READ_WRITE)
            .unwrap();
        for base in [heap, xmem] {
            assert_eq!(
                memory.validate_committed_protection_range(base, base + 0x1000),
                Err(ProtectionError::UnsupportedAllocation)
            );
            memory.write_u8(base, 0x5a).unwrap();
        }
    }

    #[test]
    fn xmem_allocations_have_a_distinct_owner_and_share_the_virtual_budget() {
        let mut memory = GuestMemory::new();
        let before = memory.usage().1;
        let virtual_base = memory
            .map_virtual_allocation(0, 0x1000, MemoryPermissions::READ_WRITE)
            .unwrap();
        let xmem_base = memory
            .map_xmem_allocation(0, 0x2000, MemoryPermissions::READ_WRITE)
            .unwrap();
        assert_ne!(virtual_base, xmem_base);
        assert_eq!(memory.usage().1, before + 0x3000);

        assert!(!memory.release_virtual_allocation(xmem_base));
        assert!(!memory.release_xmem_allocation(virtual_base));
        assert_eq!(memory.read_u8(xmem_base), Ok(0));
        assert_eq!(memory.read_u8(virtual_base), Ok(0));

        assert!(memory.release_xmem_allocation(xmem_base));
        assert!(memory.release_virtual_allocation(virtual_base));
        assert_eq!(memory.usage().1, before);
    }

    #[test]
    fn heap_allocations_commit_page_slack_but_report_exact_sizes() {
        // The Windows CRT heap carves blocks out of page-committed arenas, so
        // the bytes just past a small allocation are committed zeroes rather
        // than a fault (#1421). The heap APIs keep reporting the exact
        // requested size regardless.
        let mut memory = GuestMemory::new();
        let base = memory.map_heap_allocation(PROCESS_HEAP, 8).unwrap();
        assert_eq!(memory.heap_allocation_size(PROCESS_HEAP, base), Some(8));
        for at in [base, base + 8, base + 4095] {
            assert_eq!(memory.read_u8(at), Ok(0));
            assert_eq!(memory.write_u8(at, 0xaa), Ok(()));
        }
        assert_eq!(
            memory.read_u8(base + 4096),
            Err(MemoryError::UnmappedAddress(base + 4096))
        );
        // A zero-length request stays a zero-length marker: no byte of it is
        // committed, and it can share its base with other empty markers.
        let empty = memory.map_heap_allocation(PROCESS_HEAP, 0).unwrap();
        assert_eq!(memory.heap_allocation_size(PROCESS_HEAP, empty), Some(0));
        // Growth inside the committed page is a pure in-place size change:
        // the base cannot move, even when a move is allowed.
        let grown = memory
            .resize_heap_allocation(PROCESS_HEAP, base, 4000, false)
            .unwrap();
        assert_eq!(grown, base);
        assert_eq!(memory.heap_allocation_size(PROCESS_HEAP, base), Some(4000));
        assert_eq!(memory.read_u8(base), Ok(0xaa));
        assert_eq!(
            memory.resize_heap_allocation(PROCESS_HEAP, base, 0, true),
            Ok(base)
        );
        assert_eq!(memory.heap_allocation_size(PROCESS_HEAP, base), Some(0));
    }

    #[test]
    fn heap_resize_moves_only_when_allowed_and_preserves_bytes() {
        let mut memory = GuestMemory::new();
        let base = memory.map_heap_allocation(PROCESS_HEAP, 19).unwrap();
        let neighbor = memory.map_heap_allocation(PROCESS_HEAP, 1).unwrap();
        memory.write_u8(base, 0xab).unwrap();
        memory.write_u8(neighbor, 0xcd).unwrap();
        let growth = (neighbor - base) as usize + 1;
        assert_eq!(
            memory.resize_heap_allocation(PROCESS_HEAP, base, growth, true),
            Err(MemoryError::AllocationFailed)
        );
        assert_eq!(memory.heap_allocation_size(PROCESS_HEAP, base), Some(19));
        let moved = memory
            .resize_heap_allocation(PROCESS_HEAP, base, growth, false)
            .unwrap();
        assert_ne!(moved, base);
        assert_eq!(memory.read_u8(moved), Ok(0xab));
        assert_eq!(memory.read_u8(neighbor), Ok(0xcd));
        assert_eq!(memory.read_u8(moved + growth as u64 - 1), Ok(0));
        assert_eq!(memory.heap_allocation_size(PROCESS_HEAP, base), None);
        assert_eq!(
            memory.resize_heap_allocation(PROCESS_HEAP, moved, 1, true),
            Ok(moved)
        );
        assert_eq!(memory.heap_allocation_size(PROCESS_HEAP, moved), Some(1));
    }

    #[test]
    fn wave49_demand_backing_zero_cross_page_clone_release() {
        let mut m = GuestMemory::new();
        let large = 0x4940_0000u64;
        assert!(m.wave49_commit_gpu_va(large).is_err());
        m.wave48_configure_gpu_va(4).unwrap();
        let a = m.wave48_reserve_gpu_va(0, 24u64 << 30).unwrap();
        let b = m.wave48_reserve_gpu_va(0, 24u64 << 30).unwrap();
        let c = m.wave49_commit_gpu_va(large).unwrap();
        assert_eq!(c, b + (24u64 << 30));
        assert_eq!(c % W49_ALIGN, 0);
        assert!(m.read_u8(a).is_err());
        assert_eq!(m.read_u64(c), Ok(0));
        assert_eq!(m.read_u64(c + large - 8), Ok(0));
        assert!(m.fetch_instruction_byte(c).is_err());
        let at = c + W49_PAGE as u64 - 3;
        m.write_u64(at, 0x1234_5678_9abc_def0).unwrap();
        assert_eq!(m.read_u64(at), Ok(0x1234_5678_9abc_def0));
        let r = m.regions.iter().find(|r| r.base == c).unwrap();
        match &r.data {
            RegionData::Wave49 { pages, .. } => assert_eq!(pages.len(), 2),
            _ => panic!("expected demand-backed region"),
        }
        let mut clone = m.clone();
        clone.write_u64(at, 42).unwrap();
        assert_eq!(m.read_u64(at), Ok(0x1234_5678_9abc_def0));
        assert_eq!(clone.read_u64(at), Ok(42));
        assert!(m.write_u64(c + large - 4, 1).is_err());
        assert_eq!(m.read_u64(c + large - 8), Ok(0));
        assert!(!m.wave49_release_gpu_va(c + W49_ALIGN));
        assert!(!m.wave48_release_gpu_va(c));
        assert!(m.wave49_release_gpu_va(c));
        assert!(m.read_u8(c).is_err());
        assert_eq!(m.wave49_commit_gpu_va(large), Ok(c));
        assert_eq!(m.read_u64(at), Ok(0));
    }

    #[test]
    fn wave101_promotion_budget_failure_preserves_reservation() {
        let mut m = GuestMemory::new();
        m.wave50_limits = Some(Wave50Budget {
            logical: W49_ALIGN,
            resident: 2 * W49_PAGE as u64,
        });
        m.wave48_configure_gpu_va(4).unwrap();
        let a = m.wave48_reserve_gpu_va(0, W49_ALIGN).unwrap();
        let b = m.wave48_reserve_gpu_va(0, W49_ALIGN).unwrap();
        assert_eq!(m.wave101_commit_reserved_gpu_va(a), Ok(a));
        assert_eq!(
            m.wave101_commit_reserved_gpu_va(a),
            Err(MemoryError::AllocationFailed)
        );
        assert_eq!(
            m.wave101_commit_reserved_gpu_va(b),
            Err(MemoryError::AllocationFailed)
        );
        assert!(m.read_u8(b).is_err());
        assert!(m.wave48_reserve_gpu_va(b, W49_ALIGN).is_err());
        assert_eq!(m.wave50_xmem_usage(), (W49_ALIGN, 0));
        assert!(m.wave49_release_gpu_va(a));
        assert_eq!(m.wave101_commit_reserved_gpu_va(b), Ok(b));
        assert_eq!(m.read_u64(b), Ok(0));
        assert!(m.fetch_instruction_byte(b).is_err());
        m.write_u64(b + W49_PAGE as u64 - 4, 0x123456789abcdef0)
            .unwrap();
        assert_eq!(m.wave50_xmem_usage(), (W49_ALIGN, 2 * W49_PAGE as u64));
        assert_eq!(m.read_u64(b + W49_PAGE as u64 - 4), Ok(0x123456789abcdef0));
        assert!(m.wave49_release_gpu_va(b));
        assert_eq!(m.wave50_xmem_usage(), (0, 0));
    }

    #[test]
    fn wave101_promotion_rejects_interior_and_misaligned_bases() {
        let mut m = GuestMemory::new();
        let (lo, _) = m.wave48_configure_gpu_va(4).unwrap();
        let p = m.wave48_reserve_gpu_va(lo + 65536, 65536).unwrap();
        assert!(m.wave101_commit_reserved_gpu_va(p).is_err());
        assert!(m.wave101_commit_reserved_gpu_va(p + 1).is_err());
        assert!(m.wave48_release_gpu_va(p));
        let p = m.wave48_reserve_gpu_va(lo, W49_ALIGN).unwrap();
        assert!(m.wave101_commit_reserved_gpu_va(p + 65536).is_err());
        assert!(m.wave48_release_gpu_va(p));
    }

    #[test]
    fn wave103_decommit_preserves_address_and_reclaims_payload() {
        let mut m = GuestMemory::new();
        m.wave50_limits = Some(Wave50Budget {
            logical: W49_ALIGN,
            resident: 2 * W49_PAGE as u64,
        });
        m.wave48_configure_gpu_va(4).unwrap();
        let p = m.wave49_commit_gpu_va(W49_ALIGN).unwrap();
        m.write_u64(p + W49_PAGE as u64 - 4, u64::MAX).unwrap();
        assert_eq!(m.wave50_xmem_usage(), (W49_ALIGN, 2 * W49_PAGE as u64));
        assert!(!m.wave103_decommit_to_reservation(p + 1));
        assert_eq!(m.read_u64(p + W49_PAGE as u64 - 4), Ok(u64::MAX));
        assert!(m.wave103_decommit_to_reservation(p));
        assert_eq!(m.wave50_xmem_usage(), (0, 0));
        assert!(m.read_u8(p).is_err());
        assert!(m.wave48_reserve_gpu_va(p, W49_ALIGN).is_err());
        assert!(!m.wave103_decommit_to_reservation(p));
        assert_eq!(m.wave101_commit_reserved_gpu_va(p), Ok(p));
        assert_eq!(m.read_u64(p + W49_PAGE as u64 - 4), Ok(0));
        assert!(m.wave49_release_gpu_va(p));
    }

    #[test]
    fn wave103_decommit_capacity_failure_preserves_bytes() {
        let mut m = GuestMemory::new();
        m.wave50_limits = Some(Wave50Budget {
            logical: W49_ALIGN,
            resident: W49_PAGE as u64,
        });
        m.wave48_configure_gpu_va(4).unwrap();
        let p = m.wave49_commit_gpu_va(W49_ALIGN).unwrap();
        m.write_u8(p, 0x5a).unwrap();
        let reservations: Vec<_> = (0..32)
            .map(|_| m.wave48_reserve_gpu_va(0, 65536).unwrap())
            .collect();
        assert!(!m.wave103_decommit_to_reservation(p));
        assert_eq!(m.read_u8(p), Ok(0x5a));
        assert!(m.wave48_release_gpu_va(reservations[0]));
        assert!(m.wave103_decommit_to_reservation(p));
        assert!(m.read_u8(p).is_err());
        assert!(m.wave48_release_gpu_va(p));
    }

    #[test]
    fn wave49_alignment_budget_and_zero_reclaim() {
        let mut m = GuestMemory::new();
        m.wave50_limits = Some(Wave50Budget {
            logical: W49_MAX_COMMITTED,
            resident: W49_PAGE as u64,
        });
        let (lo, _) = m.wave48_configure_gpu_va(4).unwrap();
        m.map_region(lo, 4096, MemoryPermissions::READ_WRITE)
            .unwrap();
        assert!(m.wave49_commit_gpu_va(1).is_err());
        assert!(m.wave49_commit_gpu_va(0).is_err());
        let c = m.wave49_commit_gpu_va(W49_MAX_COMMITTED).unwrap();
        assert_eq!(c, lo + W49_ALIGN);
        assert!(m.wave49_commit_gpu_va(W49_ALIGN).is_err());
        m.write_u8(c, 7).unwrap();
        m.write_bytes(c, &[0; W49_PAGE]).unwrap();
        match &m.regions.iter().find(|r| r.base == c).unwrap().data {
            RegionData::Wave49 { pages, .. } => assert!(pages.is_empty()),
            _ => panic!("expected demand-backed region"),
        }
        assert_eq!(m.read_u8(c), Ok(0));
        assert!(
            m.map_region(c + W49_ALIGN, 4096, MemoryPermissions::READ_WRITE)
                .is_err()
        );
        assert!(m.wave49_release_gpu_va(c));
        assert_eq!(m.wave49_commit_gpu_va(W49_ALIGN), Ok(c));
    }

    #[test]
    fn wave51_large_zero_fill_reclaims_pages_and_preserves_edges() {
        let mut m = GuestMemory::new();
        m.wave50_limits = Some(Wave50Budget {
            logical: 4u64 << 30,
            resident: 4 * W49_PAGE as u64,
        });
        m.wave48_configure_gpu_va(4).unwrap();
        let size = 2u64 << 30;
        let p = m.wave49_commit_gpu_va(size).unwrap();
        m.write_u8(p, 1).unwrap();
        m.write_u8(p + 10, 2).unwrap();
        m.write_u8(p + 65536, 3).unwrap();
        m.write_u8(p + size - 1, 4).unwrap();
        m.wave51_fill_bytes(p + 1, size - 2, 0).unwrap();
        assert_eq!(m.read_u8(p), Ok(1));
        assert_eq!(m.read_u8(p + 10), Ok(0));
        assert_eq!(m.read_u8(p + 65536), Ok(0));
        assert_eq!(m.read_u8(p + size - 1), Ok(4));
        assert_eq!(m.wave50_xmem_usage(), (size, 2 * W49_PAGE as u64));
        m.wave51_fill_bytes(p, size, 0).unwrap();
        assert_eq!(m.wave50_xmem_usage(), (size, 0));
    }

    #[test]
    fn wave51_fill_preflights_permissions_and_resident_budget() {
        let mut m = GuestMemory::new();
        m.wave50_limits = Some(Wave50Budget {
            logical: 2 * W49_ALIGN,
            resident: W49_PAGE as u64,
        });
        m.wave48_configure_gpu_va(4).unwrap();
        let p = m.wave49_commit_gpu_va(W49_ALIGN).unwrap();
        m.wave51_fill_bytes(p + 3, 10, 0xab).unwrap();
        assert_eq!(m.read_u8(p + 2), Ok(0));
        assert_eq!(m.read_u8(p + 3), Ok(0xab));
        assert_eq!(m.read_u8(p + 12), Ok(0xab));
        assert_eq!(m.read_u8(p + 13), Ok(0));
        assert_eq!(
            m.wave51_fill_bytes(p, 2 * W49_PAGE as u64, 0xcd),
            Err(MemoryError::AllocationFailed)
        );
        assert_eq!(m.read_u8(p + 3), Ok(0xab));
        assert_eq!(m.read_u8(p + W49_PAGE as u64), Ok(0));
        assert!(m.wave51_fill_bytes(p, W49_ALIGN + 1, 0).is_err());
        assert_eq!(m.read_u8(p + 3), Ok(0xab));
        assert!(m.wave51_fill_bytes(u64::MAX, 2, 0).is_err());
        assert_eq!(m.wave51_fill_bytes(0, 0, 0xff), Ok(()));
        m.map_region(0x10000, 16, MemoryPermissions::READ_WRITE)
            .unwrap();
        m.map_region(0x10010, 16, MemoryPermissions::READ_ONLY)
            .unwrap();
        m.write_u8(0x10000, 9).unwrap();
        assert!(m.wave51_fill_bytes(0x10000, 32, 1).is_err());
        assert_eq!(m.read_u8(0x10000), Ok(9));
        m.wave51_fill_bytes(0x10000, 16, 5).unwrap();
        assert_eq!(m.read_u8(0x1000f), Ok(5));
    }

    #[test]
    fn wave50_large_commits_and_resident_budget() {
        let mut m = GuestMemory::new();
        m.wave50_limits = Some(Wave50Budget {
            logical: 16u64 << 30,
            resident: W49_PAGE as u64,
        });
        m.wave48_configure_gpu_va(4).unwrap();
        let a = m.wave48_reserve_gpu_va(0, 24u64 << 30).unwrap();
        let b = m.wave48_reserve_gpu_va(0, 24u64 << 30).unwrap();
        let c = m.wave49_commit_gpu_va(0x4940_0000).unwrap();
        let d = m.wave49_commit_gpu_va(0x8970_0000).unwrap();
        assert_eq!(a + (24u64 << 30), b);
        assert_eq!(b + (24u64 << 30), c);
        assert_eq!(d, c + 0x4940_0000);
        assert_eq!(d % W49_ALIGN, 0);
        assert_eq!(m.wave50_xmem_usage(), (0xd2b0_0000, 0));
        assert_eq!(m.read_u64(d + 0x8970_0000 - 8), Ok(0));
        m.write_u8(c, 7).unwrap();
        assert_eq!(m.wave50_xmem_usage().1, W49_PAGE as u64);
        assert_eq!(m.write_u8(d, 1), Err(MemoryError::AllocationFailed));
        assert_eq!(m.read_u8(d), Ok(0));
        // A failing cross-page write may not modify its already-backed prefix.
        assert_eq!(
            m.write_u64(c + W49_PAGE as u64 - 4, u64::MAX),
            Err(MemoryError::AllocationFailed)
        );
        assert_eq!(m.read_u64(c + W49_PAGE as u64 - 4), Ok(0));
        m.write_bytes(c, &[0; W49_PAGE]).unwrap();
        m.write_u8(d, 9).unwrap();
        assert_eq!(m.read_u8(d), Ok(9));
        assert!(m.wave49_release_gpu_va(d));
        assert_eq!(m.wave50_xmem_usage(), (0x4940_0000, 0));
    }

    #[test]
    fn wave50_configured_logical_budget_and_length_granularity() {
        let mut m = GuestMemory::new();
        m.wave50_limits = Some(Wave50Budget {
            logical: 4 * W49_ALIGN,
            resident: W49_PAGE as u64,
        });
        m.wave48_configure_gpu_va(4).unwrap();
        assert!(m.wave49_commit_gpu_va(65535).is_err());
        let p = m.wave49_commit_gpu_va(65536).unwrap();
        let q = m.wave49_commit_gpu_va(3 * W49_ALIGN).unwrap();
        assert_eq!(q, p + W49_ALIGN);
        assert!(m.wave49_commit_gpu_va(W49_ALIGN).is_err());
        assert!(m.wave49_release_gpu_va(q));
        assert_eq!(m.wave49_commit_gpu_va(3 * W49_ALIGN), Ok(q));
    }

    #[test]
    fn phoenix_cxxvi_placeholder_lifecycle() {
        let mut m = GuestMemory::new();
        m.wave48_configure_gpu_va(4).unwrap();
        let ordinary = m.wave48_reserve_gpu_va(0, 0x20000).unwrap();
        assert!(m.cxxvi_split_placeholder(ordinary, 0x10000).is_err());
        let before = m.wave50_xmem_usage();
        let base = m.cxxvi_reserve_placeholder(0xb900000).unwrap();
        let sizes = [0x1000000u64, 0x2000000, 0x3000000, 0x4000000, 0x1900000];
        assert_eq!(sizes.iter().sum::<u64>(), 0xb900000);
        assert!(m.cxxvi_split_placeholder(base, 1).is_err());
        assert!(m.cxxvi_split_placeholder(base, 0xb910000).is_err());
        assert!(m.cxxvi_split_placeholder(base, 0xb900000).is_err());
        assert!(m.cxxvi_replace_placeholder(base, sizes[0], 0x1004).is_err());
        let mut cursor = base;
        for size in &sizes[..4] {
            m.cxxvi_split_placeholder(cursor, *size).unwrap();
            cursor += size;
        }
        cursor = base;
        for (size, protect) in sizes
            .into_iter()
            .zip([0x1004, 0x1404, 0x8404, 0x2404, 0x2004])
        {
            assert!(m.cxxvi_replace_placeholder(cursor, size, 4).is_err());
            assert_eq!(
                m.cxxvi_replace_placeholder(cursor, size, protect).unwrap(),
                cursor
            );
            assert!(m.cxxvi_replace_placeholder(cursor, size, protect).is_err());
            assert!(m.cxxvi_split_placeholder(cursor, 0x10000).is_err());
            assert!(m.wave101_commit_reserved_gpu_va(cursor).is_err());
            assert!(!m.can_read(cursor, 1));
            assert!(!m.can_write(cursor + size - 1, 1));
            assert!(m.wave48_reserve_gpu_va(cursor, 0x10000).is_err());
            assert_eq!(
                m.cxxvi_placeholders.get(&cursor),
                Some(&(cursor + size, Some(protect)))
            );
            cursor += size;
        }
        assert_eq!(m.wave50_xmem_usage(), before);
        cursor = base;
        for size in sizes {
            assert!(m.wave48_release_gpu_va(cursor));
            assert!(!m.cxxvi_placeholders.contains_key(&cursor));
            cursor += size;
        }
        assert_eq!(m.wave50_xmem_usage(), before);
    }

    #[test]
    fn phoenix_cxxvii_exclusive_physical_mapping() {
        let mut m = GuestMemory::new();
        m.wave48_configure_gpu_va(4).unwrap();
        m.map_region(0x100000, 0x10000, MemoryPermissions::READ_WRITE)
            .unwrap();
        let count_ptr = 0x100000;
        let array = 0x100100;
        m.write_u64(count_ptr, 2960).unwrap();
        assert_eq!(m.cxiv_allocate_pages(0x280, count_ptr, array), Ok(2960));
        let base = m.cxxvi_reserve_placeholder(0xb900000).unwrap();
        let sizes = [0xa00000u64, 0x100000, 0x1b00000, 0x2f00000, 0x6400000];
        let mut bases = [0u64; 5];
        let mut cursor = base;
        for (i, size) in sizes.iter().enumerate() {
            bases[i] = cursor;
            if i < 4 {
                m.cxxvi_split_placeholder(cursor, *size).unwrap();
            }
            cursor += size;
        }
        assert_eq!(cursor, base + 0xb900000);
        assert_eq!(
            m.cxxvii_map_physical_pages(bases[0], sizes[0] / 65536, array),
            Err(487)
        );
        for (i, p) in [0x1004, 0x1404, 0x8404, 0x2404, 0x2004]
            .into_iter()
            .enumerate()
        {
            m.cxxvi_replace_placeholder(bases[i], sizes[i], p).unwrap();
        }
        let before = m.wave50_xmem_usage();
        assert_eq!(m.cxxvii_map_physical_pages(bases[3], 1, array), Err(487));
        let token = m.read_u64(array).unwrap();
        let second = m.read_u64(array + 8).unwrap();
        m.write_u64(array + 8, token).unwrap();
        assert_eq!(
            m.cxxvii_map_physical_pages(bases[3], sizes[3] / 65536, array),
            Err(87)
        );
        assert!(!m.can_read(bases[3], 1));
        assert_eq!(m.wave50_xmem_usage(), before);
        m.write_u64(array + 8, second).unwrap();
        let mut pfns = array;
        for i in [3usize, 4, 0, 1, 2] {
            let pages = sizes[i] / 65536;
            if i != 3 {
                assert_eq!(m.cxxvii_map_physical_pages(bases[i], pages, array), Err(87));
            }
            assert_eq!(
                m.cxxvii_map_physical_pages(bases[i], pages, pfns),
                Ok(bases[i])
            );
            assert_eq!(m.read_u8(bases[i]).unwrap(), 0);
            assert!(m.can_write(bases[i] + sizes[i] - 1, 1));
            assert!(m.fetch_instruction_byte(bases[i]).is_err());
            assert!(m.cxxvii_map_physical_pages(bases[i], pages, pfns).is_err());
            assert!(!m.wave49_release_gpu_va(bases[i]));
            assert!(!m.wave103_decommit_to_reservation(bases[i]));
            pfns += pages * 8;
        }
        assert_eq!(pfns, array + 2960 * 8);
        assert_eq!(m.cxxvii_mapped_tokens.len(), 2960);
        assert_eq!(m.cxxvii_mapped_ranges.len(), 5);
        assert_eq!(m.wave50_xmem_usage(), (before.0 + 0xb900000, before.1));
        m.write_u64(bases[3] + 65536 - 4, 0x123456789abcdef0)
            .unwrap();
        assert_eq!(
            m.read_u64(bases[3] + 65536 - 4).unwrap(),
            0x123456789abcdef0
        );
        assert_eq!(m.cxiv_free_pages(1, array), Err(87));
        assert_eq!(m.cxiv_physical_pages.len(), 2960);
    }

    #[test]
    fn wave48_sparse_reservations_are_uncommitted_and_exclusive() {
        let mut m = GuestMemory::new();
        let size = 24u64 << 30;
        assert!(m.wave48_reserve_gpu_va(0, size).is_err());
        let (low, high) = m.wave48_configure_gpu_va(4).unwrap();
        let before = m.usage();
        let a = m.wave48_reserve_gpu_va(0, size).unwrap();
        let b = m.wave48_reserve_gpu_va(0, size).unwrap();
        assert_eq!(a, low);
        assert_eq!(b, a + size);
        assert!(b + size - 1 <= high);
        assert_eq!(m.usage(), before);
        assert!(m.read_u8(a).is_err());
        assert!(
            m.map_region(a, 65536, MemoryPermissions::READ_WRITE)
                .is_err()
        );
        assert!(m.reserve_module_image_span(a, a + 65536).is_err());
        assert!(m.wave48_reserve_gpu_va(a, 65536).is_err());
        assert!(m.wave48_reserve_gpu_va(0, size).is_err());
        assert!(m.wave48_configure_gpu_va(3).is_err());
        assert!(!m.wave48_release_gpu_va(a + 65536));
        assert!(m.wave48_release_gpu_va(a));
        assert!(!m.wave48_release_gpu_va(a));
        assert_eq!(m.wave48_reserve_gpu_va(0, size), Ok(a));
        assert_eq!(m.usage(), before);
    }
    #[test]
    fn wave48_sparse_validation_and_static_collision() {
        let mut m = GuestMemory::new();
        assert!(m.wave48_configure_gpu_va(2).is_err());
        let (low, _) = m.wave48_configure_gpu_va(3).unwrap();
        m.map_region(low, 65536, MemoryPermissions::READ_WRITE)
            .unwrap();
        assert!(m.wave48_reserve_gpu_va(0, 0).is_err());
        assert!(m.wave48_reserve_gpu_va(0, 1).is_err());
        assert!(m.wave48_reserve_gpu_va(0, 24u64 << 30).is_err());
        assert!(m.wave48_reserve_gpu_va(low, 65536).is_err());
        assert_eq!(m.wave48_reserve_gpu_va(0, 65536), Ok(low + 65536));
        assert_eq!(m.wave48_configure_gpu_va(3).unwrap().0, low);
        assert!(m.wave48_reserve_gpu_va(u64::MAX - 65535, 65536).is_err());
    }

    #[test]
    fn module_reservations_reject_reused_holes_and_guide_dynamic_bases() {
        const BASE: u64 = 0x0000_0003_0000_0000;
        let mut memory = GuestMemory::new();
        memory
            .reserve_module_image_span(BASE + 0x1000, BASE + 0x20000)
            .unwrap();

        for (base, size) in [
            (BASE + 0x1800, 0x100),
            (BASE + 0x2800, 0x1000),
            (BASE + 0x1800, 0),
        ] {
            assert_eq!(
                memory.map_region(base, size, MemoryPermissions::READ_WRITE),
                Err(MemoryError::OverlappingRegion {
                    base,
                    size: size as u64,
                })
            );
            assert_eq!(
                memory.map_virtual_allocation(base, size, MemoryPermissions::READ_WRITE),
                Err(MemoryError::OverlappingRegion {
                    base,
                    size: size as u64,
                })
            );
        }

        let allocated = memory
            .map_virtual_allocation(0, 0x1000, MemoryPermissions::READ_WRITE)
            .unwrap();
        assert_eq!(allocated, BASE);
        let after = memory
            .map_virtual_allocation(0, 0x1000, MemoryPermissions::READ_WRITE)
            .unwrap();
        assert_eq!(after, BASE + 0x20000);
    }

    #[test]
    fn module_reservations_bound_heap_growth_and_adjacency() {
        const BASE: u64 = 0x0000_0003_0000_0000;
        let mut memory = GuestMemory::new();
        memory
            .reserve_module_image_span(BASE + 0x1000, BASE + 0x20000)
            .unwrap();
        memory
            .reserve_module_image_span(BASE + 0x20000, BASE + 0x30000)
            .unwrap();
        assert_eq!(
            memory.reserve_module_image_span(BASE + 0x1800, BASE + 0x28000),
            Err(MemoryError::OverlappingRegion {
                base: BASE + 0x1800,
                size: 0x26800,
            })
        );

        let heap = memory.map_heap_allocation(PROCESS_HEAP, 1).unwrap();
        assert_eq!(heap, BASE);
        assert_eq!(
            memory.resize_heap_allocation(PROCESS_HEAP, heap, 0x1000, true),
            Ok(heap)
        );
        assert_eq!(
            memory.resize_heap_allocation(PROCESS_HEAP, heap, 0x1001, true),
            Err(MemoryError::AllocationFailed)
        );
        let moved = memory
            .resize_heap_allocation(PROCESS_HEAP, heap, 0x1001, false)
            .unwrap();
        assert_eq!(moved, BASE + 0x30000);
    }
}

#[cfg(test)]
mod instruction_fetch_tests {
    use super::{MemoryPermissions as P, *};

    fn denied(address: u64) -> Result<u8, MemoryError> {
        Err(MemoryError::PermissionViolation {
            address,
            required: "execute",
        })
    }
    fn missing(address: u64) -> Result<u8, MemoryError> {
        Err(MemoryError::UnmappedAddress(address))
    }

    #[test]
    fn fetch_reports_overflow_before_lookup() {
        let m = GuestMemory::new();
        for at in [0, 1, 0x1000, u64::MAX - 1] {
            assert_eq!(m.fetch_instruction_byte(at), missing(at));
        }
        assert_eq!(
            m.fetch_instruction_byte(u64::MAX),
            Err(MemoryError::Overflow)
        );
        let mut m = GuestMemory::new();
        m.map_region(u64::MAX, 0, P::NO_ACCESS).unwrap();
        assert_eq!(
            m.fetch_instruction_byte(u64::MAX),
            Err(MemoryError::Overflow)
        );
    }

    #[test]
    fn fetch_checks_execute_permission_for_every_byte_value() {
        let bytes: Vec<u8> = (0..=255).collect();
        for flags in 0..8 {
            let permission = P {
                read: flags & 1 != 0,
                write: flags & 2 != 0,
                execute: flags & 4 != 0,
            };
            let mut m = GuestMemory::new();
            m.map_region_with_data(0x1000, bytes.len(), permission, &bytes)
                .unwrap();
            for (offset, byte) in bytes.iter().enumerate() {
                let at = 0x1000 + offset as u64;
                assert_eq!(
                    m.fetch_instruction_byte(at),
                    if flags & 4 != 0 {
                        Ok(*byte)
                    } else {
                        denied(at)
                    },
                    "flags={flags}, at={at:x}"
                );
            }
        }
    }

    #[test]
    fn fetch_handles_sparse_and_out_of_order_mappings() {
        let mut m = GuestMemory::new();
        m.map_region_with_data(0x3000, 2, P::READ_EXECUTE, &[0xc1, 0xc2])
            .unwrap();
        m.map_region_with_data(0, 2, P::READ_EXECUTE, &[0x01, 0x02])
            .unwrap();
        m.map_region_with_data(0x2000, 1, P::READ_ONLY, &[0xb1])
            .unwrap();
        m.map_region_with_data(0x1000, 2, P::READ_EXECUTE, &[0xa1, 0xa2])
            .unwrap();
        for (at, byte) in [
            (0, 1),
            (1, 2),
            (0x1000, 0xa1),
            (0x1001, 0xa2),
            (0x3000, 0xc1),
            (0x3001, 0xc2),
        ] {
            assert_eq!(m.fetch_instruction_byte(at), Ok(byte));
        }
        assert_eq!(m.fetch_instruction_byte(0x2000), denied(0x2000));
        for at in [2, 0xfff, 0x1002, 0x2001, 0x2fff, 0x3002] {
            assert_eq!(m.fetch_instruction_byte(at), missing(at));
        }
    }

    #[test]
    fn fetch_ignores_empty_mappings_at_shared_boundaries() {
        for zero_first in [false, true] {
            for execute in [false, true] {
                let mut m = GuestMemory::new();
                let permission = P {
                    read: false,
                    write: false,
                    execute,
                };
                if zero_first {
                    for _ in 0..7 {
                        m.map_region(0x1000, 0, P::READ_WRITE_EXECUTE).unwrap();
                    }
                }
                m.map_region_with_data(0x1000, 2, permission, &[0x34, 0x56])
                    .unwrap();
                for _ in 0..7 {
                    m.map_region(0x1000, 0, P::NO_ACCESS).unwrap();
                }
                for _ in 0..7 {
                    m.map_region(0x1002, 0, P::READ_WRITE_EXECUTE).unwrap();
                }
                for (at, byte) in [(0x1000, 0x34), (0x1001, 0x56)] {
                    assert_eq!(
                        m.fetch_instruction_byte(at),
                        if execute { Ok(byte) } else { denied(at) }
                    );
                }
                assert_eq!(m.fetch_instruction_byte(0x1002), missing(0x1002));
            }
        }
        let mut m = GuestMemory::new();
        for at in [1, 1, 2, 0x1000] {
            m.map_region(at, 0, P::READ_WRITE_EXECUTE).unwrap();
        }
        for at in [0, 1, 2, 3, 0x1000] {
            assert_eq!(m.fetch_instruction_byte(at), missing(at));
        }
    }

    #[test]
    fn fetch_checks_adjacent_mapping_permissions() {
        let mut m = GuestMemory::new();
        m.map_region_with_data(0x1000, 1, P::READ_EXECUTE, &[0xa5])
            .unwrap();
        m.map_region_with_data(0x1001, 1, P::READ_WRITE, &[0x5a])
            .unwrap();
        m.map_region(0x1001, 0, P::READ_EXECUTE).unwrap();
        m.map_region_with_data(0x1002, 1, P::READ_EXECUTE, &[0xc3])
            .unwrap();
        assert_eq!(m.fetch_instruction_byte(0x1000), Ok(0xa5));
        assert_eq!(m.fetch_instruction_byte(0x1001), denied(0x1001));
        assert_eq!(m.fetch_instruction_byte(0x1002), Ok(0xc3));
        assert_eq!(m.fetch_instruction_byte(0x1003), missing(0x1003));
    }

    #[test]
    fn fetch_handles_the_highest_region_end() {
        let mut m = GuestMemory::new();
        m.map_region_with_data(u64::MAX - 2, 2, P::READ_EXECUTE, &[0x12, 0x34])
            .unwrap();
        m.map_region(u64::MAX, 0, P::READ_EXECUTE).unwrap();
        assert_eq!(
            m.fetch_instruction_byte(u64::MAX - 3),
            missing(u64::MAX - 3)
        );
        assert_eq!(m.fetch_instruction_byte(u64::MAX - 2), Ok(0x12));
        assert_eq!(m.fetch_instruction_byte(u64::MAX - 1), Ok(0x34));
        assert_eq!(
            m.fetch_instruction_byte(u64::MAX),
            Err(MemoryError::Overflow)
        );
    }

    #[test]
    fn fetch_observes_writes_clones_and_mapping_changes() {
        let mut m = GuestMemory::new();
        m.map_region_with_data(0x1000, 1, P::READ_WRITE_EXECUTE, &[0x11])
            .unwrap();
        let mut clone = m.clone();
        m.write_u8(0x1000, 0x22).unwrap();
        clone.write_u8(0x1000, 0x33).unwrap();
        assert_eq!(m.fetch_instruction_byte(0x1000), Ok(0x22));
        assert_eq!(clone.fetch_instruction_byte(0x1000), Ok(0x33));
        let base = m
            .map_virtual_allocation(0x4000, 1, P::READ_WRITE_EXECUTE)
            .unwrap();
        m.write_u8(base, 0x44).unwrap();
        assert_eq!(m.fetch_instruction_byte(base), Ok(0x44));
        assert!(m.release_virtual_allocation(base));
        assert_eq!(m.fetch_instruction_byte(base), missing(base));
        m.map_region_with_data(base, 1, P::READ_ONLY, &[0x55])
            .unwrap();
        assert_eq!(m.fetch_instruction_byte(base), denied(base));
        assert_eq!(clone.fetch_instruction_byte(base), missing(base));
    }

    #[test]
    fn fetch_keeps_first_mapping_priority_after_empty_heap_growth() {
        // Existing private allocation methods can grow a zero allocation onto an
        // earlier mapping at its base. The fetch-only patch must preserve the
        // original mapping's priority even for this already-representable state.
        let mut m = GuestMemory::new();
        m.map_region_with_data(0x1000, 1, P::READ_EXECUTE, &[0x90])
            .unwrap();
        const BASE: u64 = 0x0000_0003_0000_0000;
        m.map_region_with_data(BASE, 4, P::READ_EXECUTE, &[0x11, 0x22, 0x33, 0x44])
            .unwrap();
        let empty = m.map_heap_allocation(PROCESS_HEAP, 0).unwrap();
        assert_eq!(empty, BASE);
        assert_eq!(
            m.resize_heap_allocation(PROCESS_HEAP, empty, 2, true),
            Ok(BASE)
        );
        assert_eq!(m.fetch_instruction_byte(BASE), Ok(0x11));
        assert_eq!(m.fetch_instruction_byte(BASE + 1), Ok(0x22));
        assert_eq!(m.fetch_instruction_byte(BASE + 3), Ok(0x44));
    }
}

#[cfg(test)]
mod data_access_contract_tests {
    use super::{MemoryPermissions as P, *};
    const A: u64 = 0x10_0000;

    #[test]
    fn data_permissions_are_independent_and_failed_reads_leave_output_untouched() {
        for bits in 0..8 {
            let p = P {
                read: bits & 1 != 0,
                write: bits & 2 != 0,
                execute: bits & 4 != 0,
            };
            let mut m = GuestMemory::new();
            m.map_region_with_data(A, 4, p, &[1, 2, 3, 4]).unwrap();
            let mut out = [0xee; 2];
            let read = m.read_bytes(A + 1, &mut out);
            assert_eq!(
                read,
                if p.read {
                    Ok(())
                } else {
                    Err(MemoryError::PermissionViolation {
                        address: A + 1,
                        required: "read",
                    })
                }
            );
            assert_eq!(out, if p.read { [2, 3] } else { [0xee; 2] });
            let write = m.write_bytes(A + 1, &[0x55, 0x66]);
            assert_eq!(
                write,
                if p.write {
                    Ok(())
                } else {
                    Err(MemoryError::PermissionViolation {
                        address: A + 1,
                        required: "write",
                    })
                }
            );
            let mut stored = [0; 4];
            m.read_checked(A, &mut stored, None).unwrap();
            assert_eq!(
                stored,
                if p.write {
                    [1, 0x55, 0x66, 4]
                } else {
                    [1, 2, 3, 4]
                }
            );
        }
    }

    #[test]
    fn empty_data_spans_keep_inclusive_ends_and_ignore_permissions() {
        let mut m = GuestMemory::new();
        m.map_region(A, 0, P::NO_ACCESS).unwrap();
        m.map_region(A + 16, 3, P::NO_ACCESS).unwrap();
        m.map_region(u64::MAX, 0, P::NO_ACCESS).unwrap();
        for at in [A, A + 16, A + 17, A + 19, u64::MAX] {
            assert_eq!(m.read_bytes(at, &mut []), Ok(()));
            assert_eq!(m.write_bytes(at, &[]), Ok(()));
        }
        for at in [A - 1, A + 1, A + 15, A + 20] {
            assert_eq!(
                m.read_bytes(at, &mut []),
                Err(MemoryError::UnmappedAddress(at))
            );
            assert_eq!(
                m.write_bytes(at, &[]),
                Err(MemoryError::UnmappedAddress(at))
            );
        }
    }

    #[test]
    fn data_address_overflow_precedes_permissions_and_preserves_output() {
        let mut m = GuestMemory::new();
        m.map_region(u64::MAX - 3, 3, P::NO_ACCESS).unwrap();
        let mut out = [0xee; 2];
        assert_eq!(
            m.read_bytes(u64::MAX - 1, &mut out),
            Err(MemoryError::Overflow)
        );
        assert_eq!(out, [0xee; 2]);
        assert_eq!(
            m.write_bytes(u64::MAX - 1, &[1, 2]),
            Err(MemoryError::Overflow)
        );
        assert_eq!(
            m.read_bytes(u64::MAX, &mut out[..1]),
            Err(MemoryError::Overflow)
        );
        assert_eq!(m.write_bytes(u64::MAX, &[1]), Err(MemoryError::Overflow));
        assert_eq!(m.read_u16(u64::MAX - 1), Err(MemoryError::Overflow));
    }

    #[test]
    fn split_data_accesses_keep_exact_fallback_errors_and_atomicity() {
        for (gap, right) in [
            (0, P::READ_WRITE),
            (0, P::READ_ONLY),
            (0, P::NO_ACCESS),
            (
                0,
                P {
                    read: false,
                    write: true,
                    execute: false,
                },
            ),
            (1, P::READ_WRITE),
        ] {
            let mut m = GuestMemory::new();
            m.map_region_with_data(A, 8, P::READ_WRITE, &[0, 1, 2, 3, 4, 5, 6, 7])
                .unwrap();
            let b = A + 8 + gap;
            m.map_region_with_data(b, 8, right, &[8, 9, 10, 11, 12, 13, 14, 15])
                .unwrap();
            let mut expected = m.clone();
            let mut actual_out = [0xee; 4];
            let mut expected_out = [0xee; 4];
            assert_eq!(
                m.read_bytes(A + 6, &mut actual_out),
                expected.read_checked(A + 6, &mut expected_out, Some("read"))
            );
            assert_eq!(actual_out, expected_out);
            assert_eq!(
                actual_out,
                if gap == 0 && right.read {
                    [6, 7, 8, 9]
                } else {
                    [0xee; 4]
                }
            );
            let bytes = [0xa0, 0xa1, 0xa2, 0xa3];
            assert_eq!(
                m.write_bytes(A + 6, &bytes),
                expected.write_checked(A + 6, &bytes, Some("write"))
            );
            let written = gap == 0 && right.write;
            assert_eq!(
                m.read_u64_bypass(A).unwrap().to_le_bytes(),
                if written {
                    [0, 1, 2, 3, 4, 5, 0xa0, 0xa1]
                } else {
                    [0, 1, 2, 3, 4, 5, 6, 7]
                }
            );
            assert_eq!(
                m.read_u64_bypass(b).unwrap().to_le_bytes(),
                if written {
                    [0xa2, 0xa3, 10, 11, 12, 13, 14, 15]
                } else {
                    [8, 9, 10, 11, 12, 13, 14, 15]
                }
            );
        }
    }

    #[test]
    fn data_accesses_keep_first_mapping_priority_for_partial_overlaps() {
        const BASE: u64 = 0x0000_0003_0000_0000;
        for first in [P::READ_WRITE, P::READ_ONLY] {
            let mut m = GuestMemory::new();
            m.map_region(0x1000, 1, P::NO_ACCESS).unwrap();
            m.map_region_with_data(BASE, 4, first, &[1, 2, 3, 4])
                .unwrap();
            let empty = m.map_heap_allocation(PROCESS_HEAP, 0).unwrap();
            assert_eq!(empty, BASE);
            assert_eq!(
                m.resize_heap_allocation(PROCESS_HEAP, empty, 8, true),
                Ok(BASE)
            );
            let mut out = [0xee; 8];
            assert_eq!(m.read_bytes(BASE, &mut out), Ok(()));
            assert_eq!(out, [1, 2, 3, 4, 0, 0, 0, 0]);
            assert_eq!(m.read_u16(BASE), Ok(0x0201));
            let bytes = [0xa0, 0xa1, 0xa2, 0xa3, 0xa4, 0xa5, 0xa6, 0xa7];
            let mut expected = m.clone();
            assert_eq!(
                m.write_bytes(BASE, &bytes),
                expected.write_checked(BASE, &bytes, Some("write"))
            );
            m.read_bytes(BASE, &mut out).unwrap();
            assert_eq!(
                out,
                if first.write {
                    bytes
                } else {
                    [1, 2, 3, 4, 0, 0, 0, 0]
                }
            );
        }
    }

    #[test]
    fn data_accesses_observe_writes_clones_release_and_remap() {
        let mut m = GuestMemory::new();
        m.map_region_with_data(A, 8, P::READ_WRITE, &[1; 8])
            .unwrap();
        let mut clone = m.clone();
        m.write_u64(A, 0x1122_3344_5566_7788).unwrap();
        clone.write_u32(A, 0xaabb_ccdd).unwrap();
        assert_eq!(m.read_u64(A), Ok(0x1122_3344_5566_7788));
        assert_eq!(clone.read_u64(A), Ok(0x0101_0101_aabb_ccdd));
        let b = m.map_virtual_allocation(0x4000, 2, P::READ_WRITE).unwrap();
        m.write_u16(b, 0x1234).unwrap();
        assert_eq!(m.read_u16(b), Ok(0x1234));
        assert!(m.release_virtual_allocation(b));
        assert_eq!(m.read_u16(b), Err(MemoryError::UnmappedAddress(b)));
        m.map_region_with_data(b, 2, P::READ_ONLY, &[0x56, 0x78])
            .unwrap();
        assert_eq!(m.read_u16(b), Ok(0x7856));
        assert_eq!(
            m.write_u8(b, 0),
            Err(MemoryError::PermissionViolation {
                address: b,
                required: "write"
            })
        );
        assert_eq!(clone.read_u16(b), Err(MemoryError::UnmappedAddress(b)));
    }
}

#[cfg(test)]
mod data_memory_bench {
    use super::{MemoryPermissions as P, *};
    use crate::{CpuState, DbtEngine, ExitReason, Register};
    use std::{hint::black_box, time::Instant};

    const CODE: u64 = 0x1000;
    const VALUE: u64 = 0xffff_ff00;
    #[derive(Clone, Copy)]
    enum Kind {
        Registers,
        Counter,
        Sequential,
        Split,
    }

    fn setting(name: &str, default: usize, maximum: usize) -> usize {
        let value = std::env::var(name).map_or(default, |s| s.parse().expect(name));
        assert!((1..=maximum).contains(&value), "invalid {name}");
        value
    }
    fn quantile(sorted: &[f64], fraction: f64) -> f64 {
        let rank = (sorted.len() - 1) as f64 * fraction;
        let lo = rank.floor() as usize;
        sorted[lo] + (sorted[rank.ceil() as usize] - sorted[lo]) * rank.fract()
    }
    fn guest(kind: Kind, iterations: usize, data: u64) -> (Vec<u8>, usize) {
        // MOV RCX, iterations; MOV RDX, VALUE (control) or RSI, data; XOR EAX,EAX.
        let registers = matches!(kind, Kind::Registers);
        let sequential = matches!(kind, Kind::Sequential);
        let mut code = vec![0x48, 0xb9];
        code.extend_from_slice(&(iterations as u64).to_le_bytes());
        code.extend_from_slice(&[0x48, if registers { 0xba } else { 0xbe }]);
        let target = if registers { VALUE } else { data };
        code.extend_from_slice(&target.to_le_bytes());
        code.extend_from_slice(&[0x31, 0xc0]);
        let per_iteration = if registers {
            // ADD RAX,RDX; ADD RDX,1; DEC RCX; JNZ -12.
            code.extend_from_slice(&[
                0x48, 0x01, 0xd0, 0x48, 0x83, 0xc2, 0x01, 0x48, 0xff, 0xc9, 0x75, 0xf4,
            ]);
            4
        } else {
            // MOV RDX,[RSI]; ADD RAX,RDX; ADD RDX,1; MOV [RSI],RDX.
            code.extend_from_slice(&[
                0x48, 0x8b, 0x16, 0x48, 0x01, 0xd0, 0x48, 0x83, 0xc2, 0x01, 0x48, 0x89, 0x16,
            ]);
            if sequential {
                code.extend_from_slice(&[0x48, 0x83, 0xc6, 0x08]); // ADD RSI,8.
            }
            // DEC RCX; JNZ -22 (sequential) or -18 (counter).
            let back = if sequential { 0xea } else { 0xee };
            code.extend_from_slice(&[0x48, 0xff, 0xc9, 0x75, back]);
            6 + usize::from(sequential)
        };
        code.push(0xf4); // HLT; three setup instructions and one halt.
        (code, iterations * per_iteration + 4)
    }

    // Run identical source on the baseline and candidate with the same release profile.
    // Allocation counting is deliberately separate: instrumentation distorts these timings.
    #[test]
    #[ignore = "manual, correctness-gated warm DBT data-memory timing"]
    fn warm_data_memory_benchmark() {
        let samples = setting("XENORA_DATA_BENCH_SAMPLES", 31, 1001);
        let counter = setting("XENORA_DATA_BENCH_ITERS", 32768, 65536);
        let sequential = setting("XENORA_DATA_BENCH_STREAM_ITERS", 16384, 65536);
        for (label, kind, regions, last) in [
            ("register-control", Kind::Registers, 4, false),
            ("counter-front", Kind::Counter, 4, false),
            ("counter-front-many", Kind::Counter, 64, false),
            ("counter-first", Kind::Counter, 4, false),
            ("counter-first-many", Kind::Counter, 64, false),
            ("counter-third-many", Kind::Counter, 64, false),
            ("counter-middle", Kind::Counter, 64, false),
            ("counter-last", Kind::Counter, 64, true),
            ("sequential-front", Kind::Sequential, 4, false),
            ("sequential-front-many", Kind::Sequential, 64, false),
            ("sequential-first", Kind::Sequential, 4, false),
            ("sequential-first-many", Kind::Sequential, 64, false),
            ("sequential-last", Kind::Sequential, 64, true),
            ("split-counter-control", Kind::Split, 4, false),
        ] {
            let iterations = if matches!(kind, Kind::Sequential) {
                sequential
            } else {
                counter
            };
            let code_address = if label.contains("-first") {
                0x8000_0000
            } else {
                CODE
            };
            let data = if last {
                0x4000_0000
            } else if label.contains("-third") {
                0x20_1000
            } else if label.contains("-middle") {
                0x23_f000
            } else {
                0x1_0000
            };
            let (code, expected_instructions) = guest(kind, iterations, data);
            let words = if matches!(kind, Kind::Sequential) {
                iterations
            } else {
                1
            };
            let initial: Vec<u8> = (0..words)
                .flat_map(|i| (VALUE + i as u64).to_le_bytes())
                .collect();
            let increment = match kind {
                Kind::Registers => 0,
                Kind::Sequential => 1,
                _ => iterations as u64,
            };
            let expected: Vec<u8> = (0..words)
                .flat_map(|i| (VALUE + i as u64 + increment).to_le_bytes())
                .collect();
            let mut memory = GuestMemory::new();
            memory
                .map_region_with_data(code_address, 4096, P::READ_EXECUTE, &code)
                .unwrap();
            let pieces = if matches!(kind, Kind::Split) {
                memory
                    .map_region_with_data(data, 4, P::READ_WRITE, &initial[..4])
                    .unwrap();
                memory
                    .map_region_with_data(data + 4, 4, P::READ_WRITE, &initial[4..])
                    .unwrap();
                2
            } else {
                memory
                    .map_region_with_data(data, initial.len(), P::READ_WRITE, &initial)
                    .unwrap();
                1
            };
            for i in 0..regions - pieces - 1 {
                memory
                    .map_region(0x20_0000 + i as u64 * 8192, 4096, P::READ_ONLY)
                    .unwrap();
            }
            let initial_cpu = CpuState::new(code_address, 0x8000_0000); // No stack instructions.
            let mut dbt = DbtEngine::new(1024 * 1024).unwrap();
            let mut readback = vec![0; initial.len()];
            let n = iterations as u64;
            let sum = n * VALUE + n * (n - 1) / 2;
            let mut timings = Vec::with_capacity(samples);
            let warmups = 5;
            for sample in 0..samples + warmups {
                memory.write_bytes(data, &initial).unwrap();
                let mut cpu = initial_cpu.clone();
                let before = dbt.metrics;
                let started = Instant::now();
                let result = black_box(dbt.run(&mut cpu, &mut memory, expected_instructions + 16));
                let elapsed = started.elapsed();
                assert_eq!(result.exit_reason, ExitReason::Halt, "{label}");
                assert_eq!(
                    result.instructions_executed, expected_instructions,
                    "{label}"
                );
                let state = (
                    cpu.get(Register::Rax),
                    cpu.get(Register::Rdx),
                    cpu.get(Register::Rcx),
                );
                assert_eq!(state, (sum, VALUE + n, 0), "{label}");
                memory.read_bytes(data, &mut readback).unwrap();
                assert_eq!(readback, expected, "{label}");
                assert_eq!(dbt.metrics.interpreter_fallbacks, 0, "{label}");
                if sample > 0 {
                    let compiled = |m: crate::DbtMetrics| {
                        (m.blocks_compiled, m.native_bytes_emitted, m.cache_misses)
                    };
                    assert_eq!(compiled(dbt.metrics), compiled(before), "{label}");
                    if sample >= warmups {
                        timings.push(elapsed.as_nanos() as f64 / n as f64);
                    }
                } else {
                    assert!(dbt.metrics.blocks_compiled > 0, "{label}");
                }
            }
            timings.sort_by(f64::total_cmp);
            println!(
                "warm-data label={label} regions={regions} iterations={iterations} samples={samples} warmups={warmups} instructions={expected_instructions} median_ns_per_iteration={:.3} p10={:.3} p90={:.3}",
                quantile(&timings, 0.5),
                quantile(&timings, 0.1),
                quantile(&timings, 0.9)
            );
        }
    }
}

#[cfg(test)]
mod mapping_group_contract_tests {
    use super::*;

    #[test]
    fn aliases_preserve_bytes_across_resize_relocation_and_release() {
        const BASE: u64 = 0x0000_0003_0000_0000;
        let mut memory = GuestMemory::new();
        memory
            .map_region(BASE - 16, 8, MemoryPermissions::READ_ONLY)
            .unwrap();
        memory
            .map_region_with_data(BASE, 4, MemoryPermissions::READ_ONLY, &[1, 2, 3, 4])
            .unwrap();
        memory
            .map_region(BASE + 0x2000, 8, MemoryPermissions::READ_ONLY)
            .unwrap();
        let heap = memory.create_private_heap(0).unwrap();
        assert_eq!(memory.map_heap_allocation(PROCESS_HEAP, 0), Ok(BASE));
        assert_eq!(memory.map_heap_allocation(heap, 0), Ok(BASE));
        assert_eq!(
            memory.resize_heap_allocation(PROCESS_HEAP, BASE, 8, true),
            Err(MemoryError::AllocationFailed)
        );
        assert_eq!(memory.resize_heap_allocation(heap, BASE, 8, true), Ok(BASE));
        memory.write_bytes(BASE + 4, &[5, 6, 7, 8]).unwrap();
        assert_eq!(memory.read_u64(BASE), Ok(0x0807_0605_0403_0201));
        // Heap commits are page granular: a growth inside the committed
        // page always stays in place, so the no-room-in-place and move cases
        // exercise with sizes that cross the page boundary.
        assert_eq!(
            memory.resize_heap_allocation(heap, BASE, 0x2001, true),
            Err(MemoryError::AllocationFailed)
        );
        let moved = memory
            .resize_heap_allocation(heap, BASE, 0x2001, false)
            .unwrap();
        assert_ne!(moved, BASE);
        let mut bytes = [0xff; 32];
        memory.read_bytes(moved, &mut bytes).unwrap();
        let mut expected = [0; 32];
        expected[4..8].copy_from_slice(&[5, 6, 7, 8]);
        assert_eq!(bytes, expected);
        let mut failed = [0xff; 8];
        assert_eq!(
            memory.read_bytes(BASE, &mut failed),
            Err(MemoryError::UnmappedAddress(BASE + 4))
        );
        assert_eq!(failed, [0xff; 8]);
        assert_eq!(
            memory.resize_heap_allocation(PROCESS_HEAP, BASE, 8, true),
            Ok(BASE)
        );
        assert_eq!(memory.read_u64(BASE), Ok(0x0403_0201));
        assert_eq!(
            memory.resize_heap_allocation(PROCESS_HEAP, BASE, 2, true),
            Ok(BASE)
        );
        assert_eq!(memory.read_u16(BASE + 2), Ok(0x0403));
        assert!(memory.release_heap_allocation(PROCESS_HEAP, BASE));
        assert_eq!(memory.read_u32(BASE), Ok(0x0403_0201));
        assert_eq!(memory.read_u64(BASE - 16), Ok(0));
        assert_eq!(memory.read_u64(BASE + 0x2000), Ok(0));
    }
}

#[cfg(test)]
mod bounds_access_contract_tests {
    use super::*;

    #[test]
    fn permitted_empty_spans_and_high_addresses_keep_exact_bounds() {
        let mut memory = GuestMemory::new();
        memory
            .map_region_with_data(
                u64::MAX - 8,
                8,
                MemoryPermissions::READ_WRITE,
                &[1, 2, 3, 4, 5, 6, 7, 8],
            )
            .unwrap();
        for at in [u64::MAX - 8, u64::MAX - 4, u64::MAX - 1, u64::MAX] {
            assert_eq!(memory.read_bytes(at, &mut []), Ok(()));
            assert_eq!(memory.write_bytes(at, &[]), Ok(()));
        }
        assert_eq!(memory.read_u64(u64::MAX - 8), Ok(0x0807_0605_0403_0201));
        assert_eq!(memory.read_u8(u64::MAX - 1), Ok(8));
        let mut failed = [0xee; 2];
        assert_eq!(
            memory.read_bytes(u64::MAX - 1, &mut failed),
            Err(MemoryError::Overflow)
        );
        assert_eq!(failed, [0xee; 2]);
        assert_eq!(
            memory.write_u16(u64::MAX - 1, 0xffff),
            Err(MemoryError::Overflow)
        );
        assert_eq!(memory.read_u64(u64::MAX - 7), Err(MemoryError::Overflow));
        assert_eq!(
            memory.write_u64(u64::MAX - 7, u64::MAX),
            Err(MemoryError::Overflow)
        );
        memory.write_u8(u64::MAX - 1, 0x99).unwrap();
        let mut actual = [0; 8];
        memory.read_bytes(u64::MAX - 8, &mut actual).unwrap();
        assert_eq!(actual, [1, 2, 3, 4, 5, 6, 7, 0x99]);
    }
}

#[cfg(test)]
mod mapping_search_contract_tests {
    use super::*;

    #[test]
    fn every_mapping_and_gap_keeps_its_bytes_across_table_sizes() {
        const BASE: u64 = 0x40_0000;
        for count in [0usize, 1, 2, 3, 4, 5, 7, 8, 9, 15, 16, 17, 31, 32, 33] {
            let mut memory = GuestMemory::new();
            for index in (0..count).rev() {
                memory
                    .map_region_with_data(
                        BASE + index as u64 * 0x100,
                        8,
                        MemoryPermissions::READ_WRITE,
                        &[(index + 1) as u8; 8],
                    )
                    .unwrap();
            }
            assert_eq!(
                memory.read_u8(BASE - 1),
                Err(MemoryError::UnmappedAddress(BASE - 1))
            );
            if count == 0 {
                assert_eq!(
                    memory.read_u8(BASE),
                    Err(MemoryError::UnmappedAddress(BASE))
                );
                assert_eq!(
                    memory.write_u8(BASE, 1),
                    Err(MemoryError::UnmappedAddress(BASE))
                );
                assert_eq!(
                    memory.read_bytes(BASE, &mut []),
                    Err(MemoryError::UnmappedAddress(BASE))
                );
            }
            for index in 0..count {
                let address = BASE + index as u64 * 0x100;
                let mut actual = [0; 8];
                memory.read_bytes(address, &mut actual).unwrap();
                assert_eq!(actual, [(index + 1) as u8; 8]);
                let replacement = [0x80 + index as u8; 8];
                memory.write_bytes(address, &replacement).unwrap();
                memory.read_bytes(address, &mut actual).unwrap();
                assert_eq!(actual, replacement);
                assert_eq!(memory.read_bytes(address + 8, &mut []), Ok(()));
                assert_eq!(
                    memory.read_u8(address + 8),
                    Err(MemoryError::UnmappedAddress(address + 8))
                );
                let mut failed = [0xee; 2];
                assert_eq!(
                    memory.read_bytes(address + 7, &mut failed),
                    Err(MemoryError::UnmappedAddress(address + 8))
                );
                assert_eq!(failed, [0xee; 2]);
            }
        }
    }
}

/// An opt-in timing run for region insertion and removal (#106). Run in a
/// release build on an otherwise idle host:
///
/// ```text
/// cargo test --release -p xenora-loader --lib region_maintenance_timing -- --ignored --nocapture
/// ```
///
/// The run uses the public heap mapping surface and the internal exact-base
/// release path. Every returned allocation is removed once and the empty final
/// table is checked.
#[cfg(test)]
mod region_maintenance_timing {
    use super::*;
    use std::time::Instant;

    #[test]
    #[ignore = "manual region maintenance timing run; release build on an otherwise idle host"]
    fn region_maintenance_timing() {
        for blocks in [1usize, 16, 256, 4096] {
            let started = Instant::now();
            let mut memory = GuestMemory::new();
            let mut bases = Vec::with_capacity(blocks);
            for _ in 0..blocks {
                bases.push(memory.map_heap_allocation(PROCESS_HEAP, 64).unwrap());
            }
            let inserted = started.elapsed();

            let started = Instant::now();
            for &base in bases.iter().rev() {
                assert!(
                    memory.release_dynamic_allocation(base, AllocationKind::Heap(PROCESS_HEAP))
                );
            }
            let removed = started.elapsed();
            assert!(memory.regions.is_empty());
            println!(
                "blocks={blocks} insert={inserted:?} remove={removed:?} insert_per_op={:.1?} remove_per_op={:.1?}",
                inserted / blocks as u32,
                removed / blocks as u32,
            );
        }
    }
}

/// An opt-in timing run for the region lookup (#102). It times data reads,
/// data writes and instruction fetches in tables of 1 to 4096 heap blocks,
/// with code mapped below and above the heap. Run the same source on the
/// baseline and the candidate, in a release build, on an otherwise idle host:
///
/// ```text
/// cargo test --release -p xenora-loader --lib region_lookup_timing -- --ignored --nocapture
/// ```
///
/// Every sample is checked: each block holds its own index, so a lookup that
/// finds the wrong block, or a fetch from the wrong code, fails the run.
#[cfg(test)]
mod region_lookup_timing {
    use super::{MemoryPermissions as P, *};
    use std::hint::black_box;
    use std::time::Instant;

    /// Below the heap, where a program's image is.
    const LOW_CODE: u64 = 0x1_4000_0000;
    /// Above every heap block: the region a front-to-back scan reaches last.
    const HIGH_CODE: u64 = 0x7000_0000_0000;

    fn setting(name: &str, default: usize, maximum: usize) -> usize {
        let value = std::env::var(name).map_or(default, |s| s.parse().expect(name));
        assert!((1..=maximum).contains(&value), "invalid {name}");
        value
    }

    fn quantile(sorted: &[f64], fraction: f64) -> f64 {
        let rank = (sorted.len() - 1) as f64 * fraction;
        let lo = rank.floor() as usize;
        sorted[lo] + (sorted[rank.ceil() as usize] - sorted[lo]) * rank.fract()
    }

    /// The order in which the blocks are visited: xorshift64 from a fixed
    /// seed, so every run and both builds visit the same blocks.
    fn order(blocks: usize, accesses: usize) -> Vec<usize> {
        let mut state = 0x9E37_79B9_7F4A_7C15u64;
        (0..accesses)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                (state % blocks as u64) as usize
            })
            .collect()
    }

    #[test]
    #[ignore = "manual region lookup timing run; release build on an otherwise idle host"]
    fn region_lookup_timing() {
        let samples = setting("XENORA_LOOKUP_SAMPLES", 31, 1001);
        let accesses = setting("XENORA_LOOKUP_ACCESSES", 65_536, 1 << 22);
        let warmups = 3;
        for blocks in [1usize, 16, 256, 4096] {
            let mut memory = GuestMemory::new();
            memory
                .map_region_with_data(LOW_CODE, 4096, P::READ_EXECUTE, &[0x90; 4096])
                .unwrap();
            let bases: Vec<u64> = (0..blocks)
                .map(|_| memory.map_heap_allocation(PROCESS_HEAP, 64).unwrap())
                .collect();
            assert!(bases.iter().all(|&base| base < HIGH_CODE));
            memory
                .map_region_with_data(HIGH_CODE, 4096, P::READ_EXECUTE, &[0xc3; 4096])
                .unwrap();
            for (index, &base) in bases.iter().enumerate() {
                memory.write_u32(base, index as u32).unwrap();
            }
            let order = order(blocks, accesses);
            let expected_sum: u64 = order.iter().map(|&index| index as u64).sum();
            for label in ["read", "write", "fetch-low", "fetch-high"] {
                let mut timings = Vec::with_capacity(samples);
                for sample in 0..samples + warmups {
                    let started = Instant::now();
                    let checked = match label {
                        "read" => {
                            let mut sum = 0u64;
                            for &index in &order {
                                sum += u64::from(memory.read_u32(black_box(bases[index])).unwrap());
                            }
                            sum
                        }
                        "write" => {
                            for (step, &index) in order.iter().enumerate() {
                                memory
                                    .write_u32(black_box(bases[index] + 4), step as u32)
                                    .unwrap();
                            }
                            0
                        }
                        _ => {
                            let code = if label == "fetch-low" {
                                LOW_CODE
                            } else {
                                HIGH_CODE
                            };
                            let mut sum = 0u64;
                            for step in 0..accesses as u64 {
                                let address = black_box(code + (step & 0xfff));
                                sum += u64::from(memory.fetch_instruction_byte(address).unwrap());
                            }
                            sum
                        }
                    };
                    let elapsed = started.elapsed();
                    let expected = match label {
                        "read" => expected_sum,
                        "write" => 0,
                        "fetch-low" => 0x90 * accesses as u64,
                        _ => 0xc3 * accesses as u64,
                    };
                    assert_eq!(black_box(checked), expected, "{label} blocks={blocks}");
                    if label == "write" {
                        // The last write to each block holds the step it was made at.
                        let mut last = vec![None; blocks];
                        for (step, &index) in order.iter().enumerate() {
                            last[index] = Some(step as u32);
                        }
                        for (index, step) in last.into_iter().enumerate() {
                            if let Some(step) = step {
                                assert_eq!(memory.read_u32(bases[index] + 4), Ok(step));
                            }
                        }
                    }
                    if sample >= warmups {
                        timings.push(elapsed.as_nanos() as f64 / accesses as f64);
                    }
                }
                timings.sort_by(f64::total_cmp);
                println!(
                    "region-lookup op={label} blocks={blocks} regions={} accesses={accesses} samples={samples} warmups={warmups} median_ns_per_access={:.3} p10={:.3} p90={:.3}",
                    blocks + 2,
                    quantile(&timings, 0.5),
                    quantile(&timings, 0.1),
                    quantile(&timings, 0.9)
                );
            }
        }
    }
}

/// What a lookup finds in large tables (#102). Expected values follow from
/// the layouts built here and the contract the other tests pin: the earliest
/// mapping that covers a byte supplies it, an access may continue into the
/// next mapping, and a failure reports the lowest address it may not touch.
#[cfg(test)]
mod region_lookup_contract_tests {
    use super::{MemoryPermissions as P, *};

    /// Where a zero-size dynamic allocation is placed when a mapping starts
    /// there: the first candidate base.
    const SHARED: u64 = 0x0000_0003_0000_0000;
    const LOW: u64 = 0x10_0000;
    const HIGH: u64 = 0x5_0000_0000;
    const STRIDE: u64 = 0x100;
    const SIZE: usize = 0x40;

    fn byte_of(index: usize) -> u8 {
        (index % 251) as u8 + 1
    }

    fn permissions_of(index: usize) -> P {
        if index % 3 == 2 {
            P::READ_ONLY
        } else {
            P::READ_WRITE_EXECUTE
        }
    }

    /// `count` mappings from `start`, each `SIZE` bytes of one value, with
    /// empty mappings at the base and the end of every fifth one.
    fn map_run(memory: &mut GuestMemory, start: u64, first: usize, count: usize) {
        for index in first..first + count {
            let base = start + (index - first) as u64 * STRIDE;
            if index % 5 == 0 {
                memory.map_region(base, 0, P::NO_ACCESS).unwrap();
            }
            memory
                .map_region_with_data(base, SIZE, permissions_of(index), &[byte_of(index); SIZE])
                .unwrap();
            if index % 5 == 0 {
                memory.map_region(base, 0, P::NO_ACCESS).unwrap();
                memory
                    .map_region(base + SIZE as u64, 0, P::READ_WRITE_EXECUTE)
                    .unwrap();
            }
        }
    }

    /// Check every mapping of a run and the gaps around it.
    fn check_run(memory: &mut GuestMemory, start: u64, first: usize, count: usize) {
        for index in first..first + count {
            let base = start + (index - first) as u64 * STRIDE;
            let end = base + SIZE as u64;
            let byte = byte_of(index);
            let permissions = permissions_of(index);
            for at in [base, base + 1, end - 1] {
                assert_eq!(memory.read_u8(at), Ok(byte), "{at:#x}");
                assert_eq!(
                    memory.fetch_instruction_byte(at),
                    if permissions.execute {
                        Ok(byte)
                    } else {
                        Err(MemoryError::PermissionViolation {
                            address: at,
                            required: "execute",
                        })
                    },
                    "{at:#x}"
                );
            }
            let mut out = [0u8; SIZE];
            assert_eq!(memory.read_bytes(base, &mut out), Ok(()));
            assert_eq!(out, [byte; SIZE]);
            let written = if permissions.write {
                Ok(())
            } else {
                Err(MemoryError::PermissionViolation {
                    address: base + 2,
                    required: "write",
                })
            };
            assert_eq!(memory.write_u8(base + 2, byte), written, "{base:#x}");
            for gap in [base - 1, end] {
                assert_eq!(memory.read_u8(gap), Err(MemoryError::UnmappedAddress(gap)));
                assert_eq!(
                    memory.fetch_instruction_byte(gap),
                    Err(MemoryError::UnmappedAddress(gap))
                );
            }
            // Running off the end reports the first unmapped byte, and the
            // output is untouched.
            let mut failed = [0xee; 4];
            assert_eq!(
                memory.read_bytes(end - 2, &mut failed),
                Err(MemoryError::UnmappedAddress(end))
            );
            assert_eq!(failed, [0xee; 4]);
            assert_eq!(memory.read_bytes(end, &mut []), Ok(()), "{end:#x}");
        }
    }

    #[test]
    fn large_tables_keep_every_mapping_gap_and_permission() {
        let mut memory = GuestMemory::new();
        map_run(&mut memory, HIGH, 700, 700);
        map_run(&mut memory, LOW, 0, 700);
        check_run(&mut memory, LOW, 0, 700);
        check_run(&mut memory, HIGH, 700, 700);
        assert_eq!(memory.read_u8(0), Err(MemoryError::UnmappedAddress(0)));
        let last = HIGH + 699 * STRIDE + SIZE as u64;
        assert_eq!(
            memory.fetch_instruction_byte(u64::MAX - 1),
            Err(MemoryError::UnmappedAddress(u64::MAX - 1))
        );
        assert_eq!(
            memory.read_u8(last + 0x1000),
            Err(MemoryError::UnmappedAddress(last + 0x1000))
        );
    }

    #[test]
    fn overlapping_mappings_keep_first_mapping_priority_in_a_large_table() {
        let mut memory = GuestMemory::new();
        map_run(&mut memory, LOW, 0, 400);
        map_run(&mut memory, HIGH, 400, 400);
        // A mapping at the first candidate base, then two empty heap blocks,
        // one per heap, that land on it and grow in place over it: three
        // mappings at one base, in the order they were made.
        memory
            .map_region_with_data(SHARED, 4, P::READ_EXECUTE, &[1, 2, 3, 4])
            .unwrap();
        let first = memory.map_heap_allocation(PROCESS_HEAP, 0).unwrap();
        assert_eq!(first, SHARED);
        assert_eq!(
            memory.resize_heap_allocation(PROCESS_HEAP, first, 8, true),
            Ok(SHARED)
        );
        let heap = memory.create_private_heap(0).unwrap();
        let second = memory.map_heap_allocation(heap, 0).unwrap();
        assert_eq!(second, SHARED);
        assert_eq!(
            memory.resize_heap_allocation(heap, second, 12, true),
            Ok(SHARED)
        );
        // Bytes 0-3 come from the mapping, 4-7 from the first block and 8-11
        // from the second; both blocks start zeroed.
        let mut out = [0xee; 12];
        assert_eq!(memory.read_bytes(SHARED, &mut out), Ok(()));
        assert_eq!(out, [1, 2, 3, 4, 0, 0, 0, 0, 0, 0, 0, 0]);
        // The mapping is not writable, so a write that starts in it fails at
        // its first byte and writes nothing.
        assert_eq!(
            memory.write_u8(SHARED + 1, 9),
            Err(MemoryError::PermissionViolation {
                address: SHARED + 1,
                required: "write",
            })
        );
        // The blocks are writable and not executable.
        assert_eq!(memory.write_u8(SHARED + 5, 0x55), Ok(()));
        assert_eq!(memory.write_u8(SHARED + 9, 0x99), Ok(()));
        assert_eq!(memory.read_u8(SHARED + 5), Ok(0x55));
        assert_eq!(memory.read_u8(SHARED + 9), Ok(0x99));
        assert_eq!(memory.fetch_instruction_byte(SHARED + 3), Ok(4));
        for at in [SHARED + 4, SHARED + 11] {
            assert_eq!(
                memory.fetch_instruction_byte(at),
                Err(MemoryError::PermissionViolation {
                    address: at,
                    required: "execute",
                })
            );
        }
        // A write across the mapping into the blocks fails at the mapping;
        // one that starts in the first block runs on into the second.
        assert_eq!(
            memory.write_bytes(SHARED + 2, &[7; 4]),
            Err(MemoryError::PermissionViolation {
                address: SHARED + 2,
                required: "write",
            })
        );
        assert_eq!(memory.write_bytes(SHARED + 6, &[7; 6]), Ok(()));
        // Heap commits are page granular, so the blocks do not end at their
        // exact sizes: the slack reads back as zeroes, and memory ends at
        // the end of the shared commit page instead.
        let mut out = [0xee; 13];
        memory.read_bytes(SHARED, &mut out).unwrap();
        assert_eq!(out, [1, 2, 3, 4, 0, 0x55, 7, 7, 7, 7, 7, 7, 0]);
        let mut out = [0xee; 12];
        memory.read_bytes(SHARED, &mut out).unwrap();
        assert_eq!(out, [1, 2, 3, 4, 0, 0x55, 7, 7, 7, 7, 7, 7]);
        assert_eq!(
            memory.read_u8(SHARED + 0x1000),
            Err(MemoryError::UnmappedAddress(SHARED + 0x1000))
        );
        check_run(&mut memory, LOW, 0, 400);
        check_run(&mut memory, HIGH, 400, 400);
    }

    #[test]
    fn accesses_split_across_adjacent_mappings_in_a_large_table() {
        let mut memory = GuestMemory::new();
        map_run(&mut memory, LOW, 0, 500);
        // Three adjacent mappings in the middle of the table, the last not
        // readable.
        const SPLIT: u64 = 0x2_0000_0000;
        memory
            .map_region_with_data(SPLIT, 8, P::READ_WRITE, &[0x11; 8])
            .unwrap();
        memory
            .map_region_with_data(SPLIT + 8, 8, P::READ_EXECUTE, &[0x22; 8])
            .unwrap();
        memory
            .map_region_with_data(SPLIT + 16, 8, P::NO_ACCESS, &[0x33; 8])
            .unwrap();
        map_run(&mut memory, HIGH, 500, 500);
        // Twelve bytes from the middle of the first mapping run on through
        // the second.
        let mut out = [0u8; 12];
        assert_eq!(memory.read_bytes(SPLIT + 4, &mut out), Ok(()));
        assert_eq!(
            out,
            [
                0x11, 0x11, 0x11, 0x11, 0x22, 0x22, 0x22, 0x22, 0x22, 0x22, 0x22, 0x22
            ]
        );
        // One byte further reaches the mapping that cannot be read.
        let mut out = [0xee; 13];
        assert_eq!(
            memory.read_bytes(SPLIT + 4, &mut out),
            Err(MemoryError::PermissionViolation {
                address: SPLIT + 16,
                required: "read",
            })
        );
        assert_eq!(out, [0xee; 13]);
        assert_eq!(
            memory.write_bytes(SPLIT + 4, &[0x44; 8]),
            Err(MemoryError::PermissionViolation {
                address: SPLIT + 8,
                required: "write",
            })
        );
        assert_eq!(memory.read_u64(SPLIT), Ok(0x1111_1111_1111_1111));
        assert_eq!(
            memory.fetch_instruction_byte(SPLIT + 7),
            Err(MemoryError::PermissionViolation {
                address: SPLIT + 7,
                required: "execute"
            })
        );
        assert_eq!(memory.fetch_instruction_byte(SPLIT + 8), Ok(0x22));
        assert_eq!(
            memory.read_u8(SPLIT + 24),
            Err(MemoryError::UnmappedAddress(SPLIT + 24))
        );
        check_run(&mut memory, LOW, 0, 500);
        check_run(&mut memory, HIGH, 500, 500);
    }
}

/// The indexed lookup against the front-to-back scan it replaced (#102),
/// after random sequences of every operation that changes the table.
#[cfg(test)]
mod region_lookup_differential_tests {
    use super::{MemoryPermissions as P, *};

    /// Where fixed mappings and dynamic allocations meet: dynamic bases
    /// start here, on 64 KiB boundaries.
    const WINDOW: u64 = 0x0000_0003_0000_0000;

    struct Rng(u64);

    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }

        fn below(&mut self, bound: u64) -> u64 {
            self.next() % bound
        }

        fn pick<T: Copy>(&mut self, items: &[T]) -> T {
            items[self.below(items.len() as u64) as usize]
        }
    }

    /// The lookup before #102: the first region, from the front, that ends
    /// after `address`.
    fn scanned(memory: &GuestMemory, address: u64) -> Option<usize> {
        memory
            .regions
            .iter()
            .position(|region| region.base + region.data.len() as u64 > address)
    }

    /// The resolver before #102, unchanged: the same loop from the front of
    /// the table.
    fn resolve_scanned(
        memory: &GuestMemory,
        address: u64,
        len: usize,
        required: Option<&'static str>,
    ) -> Result<Vec<(usize, usize, usize)>, MemoryError> {
        let end = address
            .checked_add(len as u64)
            .ok_or(MemoryError::Overflow)?;
        if len == 0 {
            return if memory.regions.iter().any(|r| r.contains(address, 0)) {
                Ok(Vec::new())
            } else {
                Err(MemoryError::UnmappedAddress(address))
            };
        }
        let mut pieces = Vec::new();
        let mut cursor = address;
        for (index, region) in memory.regions.iter().enumerate() {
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
            pieces.push((index, (cursor - region.base) as usize, take));
            cursor += take as u64;
            if cursor == end {
                return Ok(pieces);
            }
        }
        Err(MemoryError::UnmappedAddress(cursor))
    }

    /// The order and the invariant `first_ending_after` relies on.
    fn check_table(memory: &GuestMemory) {
        let regions = &memory.regions;
        assert!(regions.windows(2).all(|pair| pair[0].base <= pair[1].base));
        for outer in regions {
            let outer_end = outer.base + outer.data.len() as u64;
            for inner in regions {
                assert!(
                    !(outer.base < inner.base && inner.base < outer_end),
                    "base {:#x} inside [{:#x}, {outer_end:#x})",
                    inner.base,
                    outer.base
                );
            }
        }
    }

    fn change(memory: &mut GuestMemory, rng: &mut Rng, heaps: &mut Vec<u64>) {
        let permissions = rng.pick(&[
            P::NO_ACCESS,
            P::READ_ONLY,
            P::READ_WRITE,
            P::READ_EXECUTE,
            P::READ_WRITE_EXECUTE,
        ]);
        let size = rng.pick(&[0usize, 0, 1, 8, 0x40, 0x4000, 0x1_0000, 0x1_8000]);
        let heap_blocks: Vec<(u64, u64)> = memory
            .regions
            .iter()
            .filter_map(|region| match region.allocation {
                AllocationKind::Heap(heap) => Some((heap, region.base)),
                _ => None,
            })
            .collect();
        match rng.below(10) {
            0 | 1 => {
                let base = if rng.below(16) == 0 {
                    u64::MAX - rng.below(0x100)
                } else {
                    WINDOW + rng.below(48) * 0x8000 + rng.pick(&[0, 0, 4, 0x40])
                };
                let size = size.min((u64::MAX - base) as usize);
                let _ = memory.map_region(base, size, permissions);
            }
            2 => {
                let fixed = WINDOW + rng.below(48) * 0x8000;
                let base = rng.pick(&[0, fixed]);
                let _ = memory.map_virtual_allocation(base, size, permissions);
            }
            3 | 4 => {
                let heap = rng.pick(heaps);
                let _ = memory.map_heap_allocation(heap, rng.pick(&[0, 0, 1, 8, 0x40]));
            }
            5 | 6 if !heap_blocks.is_empty() => {
                let (heap, base) = rng.pick(&heap_blocks);
                let _ = memory.resize_heap_allocation(heap, base, size, rng.below(2) == 0);
            }
            7 if !heap_blocks.is_empty() => {
                let (heap, base) = rng.pick(&heap_blocks);
                assert!(memory.release_heap_allocation(heap, base));
            }
            8 => {
                let virtual_bases: Vec<u64> = memory
                    .regions
                    .iter()
                    .filter(|region| region.allocation == AllocationKind::Virtual)
                    .map(|region| region.base)
                    .collect();
                if virtual_bases.is_empty() {
                    let _ = memory.map_thread_region(0, size, permissions);
                } else {
                    assert!(memory.release_virtual_allocation(rng.pick(&virtual_bases)));
                }
            }
            _ => {
                if heaps.len() > 1 && rng.below(3) == 0 {
                    let heap = heaps.remove(1 + rng.below(heaps.len() as u64 - 1) as usize);
                    assert!(memory.destroy_private_heap(heap));
                } else if let Some(heap) = memory.create_private_heap(0) {
                    heaps.push(heap);
                }
            }
        }
    }

    #[test]
    fn indexed_lookup_matches_a_front_to_back_scan_after_random_changes() {
        let (mut shared_bases, mut overlaps) = (0usize, 0usize);
        for seed in 1..=32u64 {
            let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
            let mut memory = GuestMemory::new();
            let mut heaps = vec![PROCESS_HEAP];
            for _ in 0..120 {
                change(&mut memory, &mut rng, &mut heaps);
                check_table(&memory);
                let regions = &memory.regions;
                shared_bases += regions
                    .windows(2)
                    .filter(|pair| pair[0].base == pair[1].base)
                    .count();
                overlaps += regions
                    .windows(2)
                    .filter(|pair| {
                        pair[0].base == pair[1].base
                            && !pair[0].data.is_empty()
                            && !pair[1].data.is_empty()
                    })
                    .count();
                let mut probes = vec![0, 1, WINDOW - 1, u64::MAX - 1, u64::MAX];
                for region in regions {
                    let end = region.base + region.data.len() as u64;
                    for probe in [region.base, end] {
                        probes.extend([probe.wrapping_sub(1), probe, probe.wrapping_add(1)]);
                    }
                }
                for _ in 0..16 {
                    probes.push(WINDOW + rng.below(48 * 0x8000 + 0x2_0000));
                }
                for &probe in &probes {
                    assert_eq!(
                        memory.first_ending_after(probe).map(|(index, _)| index),
                        scanned(&memory, probe),
                        "seed {seed} probe {probe:#x}"
                    );
                    for len in [0usize, 1, 2, 7, 0x41, 0x1_0001] {
                        for required in [None, Some("read"), Some("write"), Some("execute")] {
                            assert_eq!(
                                memory.resolve(probe, len, required),
                                resolve_scanned(&memory, probe, len, required),
                                "seed {seed} probe {probe:#x} len {len} {required:?}"
                            );
                        }
                    }
                }
            }
        }
        // The runs must reach the layouts the invariant is about: mappings
        // that share a base, and non-empty ones that overlap.
        eprintln!("shared bases {shared_bases}, overlaps {overlaps}");
        assert!(shared_bases > 0, "no two mappings ever shared a base");
        assert!(overlaps > 0, "no two non-empty mappings ever overlapped");
    }
}
impl GuestMemory {
    /// Every half-open interval of the address space that module placement
    /// must treat as occupied: committed regions and retained module
    /// reservation spans. Runtime module loading needs the true state of the
    /// address space, not the startup-only static list.
    pub(crate) fn occupied_intervals(&self) -> Vec<(u64, u64)> {
        let mut intervals: Vec<(u64, u64)> = self
            .regions
            .iter()
            .map(|region| (region.base, region.base + region.data.len() as u64))
            .collect();
        intervals.extend_from_slice(&self.module_reservations);
        intervals.extend_from_slice(&self.wave48_sparse);
        intervals.extend(self.virtual_reservations.iter().map(|r| (r.base, r.end)));
        intervals.sort_unstable();
        // Coalesce overlapping and adjacent intervals into their union.
        // Committed module headers and sections lie inside their retained
        // reservation span by design, and the layout planner requires a
        // non-overlapping view of unusable memory.
        let mut union: Vec<(u64, u64)> = Vec::with_capacity(intervals.len());
        for (start, end) in intervals {
            match union.last_mut() {
                Some((_, last_end)) if start <= *last_end => {
                    *last_end = (*last_end).max(end);
                }
                _ => union.push((start, end)),
            }
        }
        union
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
        if n == 0 || n > self.cxiv_physical_pages.len() || array == 0 || array % 8 != 0 {
            return Err(87);
        }
        let bytes = n.checked_mul(8).ok_or(87u32)?;
        self.validate_access(array, bytes, "read")
            .map_err(|_| 998u32)?;
        let mut tokens = std::collections::BTreeSet::new();
        for i in 0..count {
            let p = array.checked_add(i * 8).ok_or(87u32)?;
            let token = self.read_u64(p).map_err(|_| 998u32)?;
            if !self.cxiv_physical_pages.contains_key(&token)
                || self.cxxvii_mapped_tokens.contains(&token)
                || !tokens.insert(token)
            {
                return Err(87);
            }
        }
        for token in tokens {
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
        assert_eq!(m.cxiv_free_pages(2, array), Err(87));
        assert_eq!(m.cxiv_physical_pages.len(), 2);
        m.write_u64(array + 8, b).unwrap();
        assert_eq!(m.cxiv_free_pages(2, array), Ok(()));
        assert_eq!(m.cxiv_free_pages(2, array), Err(87));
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

        let result = m.map_xmem_allocation(0, 64 * 1024 * 1024, MemoryPermissions::READ_WRITE);

        let enabled = std::env::var_os("XENORA_CLXVIII_XMEM_BUDGET").is_some_and(|v| v == "1");

        if enabled {
            let arena = result.expect("64 MiB arena");
            assert_eq!(arena & 0xffff, 0);

            m.write_u8(arena, 0x5a).unwrap();
            m.write_u8(arena + 0x3ffffff, 0xa5).unwrap();

            assert_eq!(m.read_u8(arena), Ok(0x5a));
            assert_eq!(m.read_u8(arena + 0x3ffffff), Ok(0xa5));

            assert!(
                m.map_xmem_allocation(0, 64 * 1024 * 1024, MemoryPermissions::READ_WRITE,)
                    .is_err()
            );

            assert!(m.release_xmem_allocation(arena));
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
fn clxxxiv_physical_flags_supported(flags: u64, extended: bool) -> bool {
    flags == 0x280 || (extended && flags == 0x380)
}

#[cfg(test)]
mod phoenix_clxxxiv_tests {
    use super::*;

    #[test]
    fn phoenix_clxxxiv_flag_validation() {
        assert!(clxxxiv_physical_flags_supported(0x280, false));

        assert!(clxxxiv_physical_flags_supported(0x280, true));

        assert!(clxxxiv_physical_flags_supported(0x380, true));

        assert!(!clxxxiv_physical_flags_supported(0x380, false));

        for flags in [0, 0x180, 0x381, 0x480, u64::MAX] {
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
        let enabled = std::env::var_os("XENORA_CLXXXIV_PHYSICAL_FLAGS").is_some_and(|v| v == "1");

        let mut m = GuestMemory::new();

        m.map_region(0x100000, 4096, MemoryPermissions::READ_WRITE)
            .unwrap();

        let count = 0x100000;
        let array = 0x100100;

        m.write_u64(count, 4).unwrap();

        let result = m.cxiv_allocate_pages(0x380, count, array);

        if !enabled {
            assert_eq!(result, Err(50));
            assert!(m.cxiv_physical_pages.is_empty());
            return;
        }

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
        assert_eq!(m.wave50_xmem_usage(), (before.0 + 3 * PAGE, before.1));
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
        assert!(m.cxiv_free_pages(1, 0x100100).is_err());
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
