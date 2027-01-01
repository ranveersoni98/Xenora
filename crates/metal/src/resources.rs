// SPDX-License-Identifier: GPL-3.0-or-later

//! Heap-backed resident GPU resources with explicit ownership (`MTLHeap` +
//! `MTLResidencySet`).
//!
//! Provides a bounded `MTLHeapType::Placement` allocator that creates
//! `MTLBuffer` and `MTLTexture` resources at device-aligned heap offsets, tracks
//! caller-supplied guest virtual addresses without treating them as host
//! pointers, adds the backing heap to an `MTLResidencySet`, and releases heap
//! intervals deterministically when owned handles drop.

use std::collections::{BTreeMap, VecDeque};
use std::ffi::c_void;
use std::ptr::{NonNull, copy_nonoverlapping};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::{Duration, Instant};

use objc2::rc::{Retained, autoreleasepool};
use objc2::runtime::{NSObjectProtocol, ProtocolObject};
use objc2::sel;
use objc2_foundation::{NSRange, NSString};
use objc2_metal::{
    MTLAllocation, MTLBlitCommandEncoder, MTLBuffer, MTLCommandBuffer, MTLCommandEncoder,
    MTLCommandQueue, MTLDevice, MTLHeap, MTLHeapDescriptor, MTLHeapType, MTLLibrary, MTLOrigin,
    MTLPixelFormat, MTLPurgeableState, MTLRegion, MTLResidencySet, MTLResidencySetDescriptor,
    MTLResource, MTLResourceOptions, MTLSize, MTLStorageMode, MTLTexture, MTLTextureDescriptor,
    MTLTextureSwizzle, MTLTextureSwizzleChannels, MTLTextureUsage,
};
use xenora_texture::{
    AddressMode, BorderColor, FilterMode, SamplerDesc as TextureSamplerDesc, SamplerError,
    TextureMetadata,
};

use crate::device_memory::AllocatedReading;
use crate::sampler::MetalSampler;
use crate::texture_pipeline::Rgba8TextureDesc;
use crate::{MetalError, NativeCompute, Rgba8MipLevel};

/// Upper bound on one placement heap arena in bytes (64 MiB).
pub const MAX_HEAP_BYTES: usize = 64 * 1024 * 1024;
/// Upper bound on concurrent live allocations tracked in one arena.
pub const MAX_HEAP_ALLOCATIONS: usize = 1024;
/// Minimum required alignment for guest virtual addresses recorded with allocations.
pub const GUEST_ADDRESS_ALIGNMENT: u64 = 4;

/// Opaque caller-supplied guest GPU virtual address. Never dereferenced or
/// cast to a host pointer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct GuestGpuAddress(pub u64);

impl GuestGpuAddress {
    /// Validate that the guest virtual address is nonzero and aligned, and
    /// return its closed end `start + byte_len` without overflow.
    fn checked_range(self, byte_len: usize) -> Result<u64, MetalError> {
        if self.0 == 0 || !self.0.is_multiple_of(GUEST_ADDRESS_ALIGNMENT) {
            return Err(MetalError::new(
                "guest virtual address",
                "guest virtual address must be nonzero and 4-byte aligned",
            ));
        }
        let span = u64::try_from(byte_len)
            .ok()
            .filter(|&len| len > 0)
            .ok_or_else(|| MetalError::new("allocation bounds", "invalid resource byte length"))?;
        self.0.checked_add(span).ok_or_else(|| {
            MetalError::new("guest virtual address", "guest address range overflows")
        })
    }
}

/// Unique allocation handle issued by [`HeapArena`], checked against release.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct HeapResourceId {
    arena: u64,
    ordinal: u64,
}

// A dropped heap's identity must not be recycled even if its address is reused.
static NEXT_ARENA: AtomicU64 = AtomicU64::new(1);

/// Process-global cumulative live capacity of every placement heap this
/// module creates, in bytes: [`HeapArena`] capacities (reserved in
/// `HeapArena::new`, released in `ArenaState::drop`) plus
/// [`PhoenixV16Msaa`] heap sizes (reserved at placement, released by
/// [`LiveHeapBytesGuard`]). This is the counter the per-heap clamp in
/// `HeapArena::new` lacked: many individually-small heaps used to be
/// unbounded in sum. Admission compares this total against the creating
/// device's [`crate::MetalDeviceMemory::target_bytes`] (see
/// [`heap_cumulative_admits`]); the counter itself is process-global, so
/// with several devices the cumulative leg is device-agnostic while the
/// snapshot leg uses the creating device. Loader-side placement caps
/// remain separate and additional.
static LIVE_PLACEMENT_HEAP_BYTES: AtomicU64 = AtomicU64::new(0);

/// Snapshot of the process-global cumulative live placement-heap bytes.
#[must_use]
pub fn live_placement_heap_bytes() -> u64 {
    LIVE_PLACEMENT_HEAP_BYTES.load(Ordering::Relaxed)
}

/// Whether admitting `incoming` bytes on top of `cumulative_before` live
/// placement-heap bytes stays within the governor target derived from
/// `reading`. Pure, for unit tests.
///
/// Two legs, both required: the cumulative total itself must not exceed
/// [`crate::MetalDeviceMemory::target_bytes`], and
/// [`crate::MetalDeviceMemory::bytes_over_target`] with the cumulative total as
/// growth must be zero. The second leg is conservative by construction:
/// the reading's allocated bytes already include the live heaps counted
/// in `cumulative_before`, so those bytes are counted twice and creation
/// is refused earlier than the target alone would require. A zero target
/// (unknown recommendation, or a budget at/below the least margin)
/// admits everything, matching the `Unknown` semantics of
/// [`crate::MetalDeviceMemory`]: no clamp is derivable and nothing is refused
/// wholesale on tiny-budget devices.
fn heap_cumulative_admits(
    reading: &AllocatedReading,
    cumulative_before: u64,
    incoming: u64,
) -> bool {
    let target = reading.target_bytes(0);
    if target == 0 {
        return true;
    }
    let cumulative_after = cumulative_before.saturating_add(incoming);
    cumulative_after <= target && reading.bytes_over_target(0, cumulative_after) == 0
}

/// Atomically reserve `bytes` against the cumulative registry when
/// [`heap_cumulative_admits`] allows it for `reading`. The compare-
/// exchange loop rechecks admission against the freshly loaded total,
/// so concurrent creators cannot both slip past the target. On refusal
/// the counter is unchanged.
fn try_reserve_live_heap_bytes(reading: &AllocatedReading, bytes: u64) -> bool {
    if bytes == 0 {
        return true;
    }
    let mut current = LIVE_PLACEMENT_HEAP_BYTES.load(Ordering::Relaxed);
    loop {
        if !heap_cumulative_admits(reading, current, bytes) {
            return false;
        }
        let Some(next) = current.checked_add(bytes) else {
            return false;
        };
        match LIVE_PLACEMENT_HEAP_BYTES.compare_exchange_weak(
            current,
            next,
            Ordering::AcqRel,
            Ordering::Relaxed,
        ) {
            Ok(_) => return true,
            Err(actual) => current = actual,
        }
    }
}

/// Release a previous reservation. Saturating, so a bookkeeping bug can
/// under-count towards zero but never wrap the counter up to `u64::MAX`.
fn release_live_heap_bytes(bytes: u64) {
    if bytes == 0 {
        return;
    }
    let _ = LIVE_PLACEMENT_HEAP_BYTES.try_update(Ordering::AcqRel, Ordering::Relaxed, |current| {
        Some(current.saturating_sub(bytes))
    });
}

/// Reservation of one [`PhoenixV16Msaa`] heap's actual size against
/// [`LIVE_PLACEMENT_HEAP_BYTES`]. Held behind an `Arc` shared by every
/// exact-overlap alias of the heap, so the bytes are counted exactly
/// once per heap object and released only when the last alias drops:
/// cloning the `Arc` never reserves again.
struct LiveHeapBytesGuard {
    bytes: u64,
}

impl Drop for LiveHeapBytesGuard {
    fn drop(&mut self) {
        release_live_heap_bytes(self.bytes);
    }
}

/// Heap placement mode selector. Only [`HeapKind::Placement`] is supported.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HeapKind {
    Placement,
    Sparse,
    Automatic,
}

/// Resource storage mode selector for heap placement.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HeapStorageKind {
    Shared,
    Private,
    Managed,
    Memoryless,
}

/// Memory contract selector. Console-specific physical/tiled ABIs are refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MemoryContract {
    NativeMetal,
    ConsoleContiguous,
}

/// Configuration for creating a bounded placement [`HeapArena`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HeapConfig {
    pub size_bytes: usize,
    pub kind: HeapKind,
    pub storage: HeapStorageKind,
    pub contract: MemoryContract,
}

impl HeapConfig {
    /// Default bounded native placement heap with CPU+GPU `Shared` storage.
    #[must_use]
    pub const fn native_shared(size_bytes: usize) -> Self {
        Self {
            size_bytes,
            kind: HeapKind::Placement,
            storage: HeapStorageKind::Shared,
            contract: MemoryContract::NativeMetal,
        }
    }

    /// Bounded native placement heap with GPU-only `Private` storage.
    #[must_use]
    pub const fn native_private(size_bytes: usize) -> Self {
        Self {
            size_bytes,
            kind: HeapKind::Placement,
            storage: HeapStorageKind::Private,
            contract: MemoryContract::NativeMetal,
        }
    }

    fn validate(&self) -> Result<(MTLStorageMode, MTLResourceOptions), MetalError> {
        match self.contract {
            MemoryContract::NativeMetal => {}
            MemoryContract::ConsoleContiguous => {
                return Err(MetalError::new(
                    "memory contract",
                    "console-specific GPU memory ABIs are unsupported",
                ));
            }
        }
        match self.kind {
            HeapKind::Placement => {}
            HeapKind::Sparse => {
                return Err(MetalError::new(
                    "heap kind",
                    "sparse Metal heaps are unsupported",
                ));
            }
            HeapKind::Automatic => {
                return Err(MetalError::new(
                    "heap kind",
                    "automatic heaps do not provide explicit placement offsets",
                ));
            }
        }
        if self.size_bytes == 0 || self.size_bytes > MAX_HEAP_BYTES {
            return Err(MetalError::new(
                "heap size",
                format!("heap size must be between 1 and {MAX_HEAP_BYTES} bytes"),
            ));
        }
        match self.storage {
            HeapStorageKind::Shared => Ok((
                MTLStorageMode::Shared,
                MTLResourceOptions::StorageModeShared,
            )),
            HeapStorageKind::Private => Ok((
                MTLStorageMode::Private,
                MTLResourceOptions::StorageModePrivate,
            )),
            HeapStorageKind::Managed => Err(MetalError::new(
                "storage mode",
                "MTLStorageModeManaged is disallowed on Metal placement heaps",
            )),
            HeapStorageKind::Memoryless => Err(MetalError::new(
                "storage mode",
                "MTLStorageModeMemoryless is disallowed on Metal placement heaps",
            )),
        }
    }
}

/// Allocation type recorded inside the heap arena.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HeapAllocationKind {
    Buffer,
    Texture,
}

/// Snapshot of live accounting in [`HeapArena`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HeapArenaStats {
    pub capacity_bytes: usize,
    pub used_bytes: usize,
    pub available_bytes: usize,
    pub free_range_count: usize,
    pub active_allocations: usize,
    pub residency_allocated_size: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FreeRange {
    offset: usize,
    len: usize,
}

#[derive(Debug, Clone)]
struct LiveAllocation {
    offset: usize,
    aligned_size: usize,
    guest_address: GuestGpuAddress,
    guest_end: u64,
    kind: HeapAllocationKind,
    buffer: Option<SendSync<Retained<ProtocolObject<dyn MTLBuffer>>>>,
}

#[derive(Debug, Clone)]
struct SendSync<T>(T);

// SAFETY: Metal heap, residency set, and buffer objects stored behind the
// arena mutex are retained Objective-C objects; shared CPU buffer mutations
// and arena bookkeeping occur only while holding the mutex or after GPU wait.
unsafe impl<T> Send for SendSync<T> {}
unsafe impl<T> Sync for SendSync<T> {}

/// Count of GPU submissions in flight against one arena's residency set.
///
/// `begin` runs under the arena lock immediately before a command buffer
/// that uses the set is submitted; `end` runs after that command's
/// completion wait (through [`InFlightGuard`]). This counts actual GPU
/// work, unlike the live-handle accounting in `active_allocations`, so it
/// alone decides whether the residency claim may be released or must be
/// kept alive. Transitions saturate: a bookkeeping slip can under-count to
/// zero but never wrap to `usize::MAX`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct InFlight(usize);

impl InFlight {
    /// No submission is outstanding: the residency claim may be released.
    const fn idle(self) -> bool {
        self.0 == 0
    }

    /// At least one submission is outstanding: the lease must be kept.
    const fn busy(self) -> bool {
        self.0 > 0
    }

    fn begin(&mut self) {
        self.0 = self.0.saturating_add(1);
    }

    fn end(&mut self) {
        self.0 = self.0.saturating_sub(1);
    }
}

struct ArenaState {
    resident: bool,
    /// Instant of the last `requestResidency` on `residency_set`, for the
    /// detached-set keepalive (see `refresh_detached_residency_keepalive`).
    /// Only meaningful while `resident` is set; `request_residency_if_due`
    /// re-requests unconditionally when `resident` is false.
    last_residency_refresh: Instant,
    device: SendSync<Retained<ProtocolObject<dyn MTLDevice>>>,
    /// Queue of the `NativeCompute` that created this arena. Retained so
    /// `Drop` can drain it (see the `Drop` impl) before ending residency.
    queue: SendSync<Retained<ProtocolObject<dyn MTLCommandQueue>>>,
    heap: SendSync<Retained<ProtocolObject<dyn MTLHeap>>>,
    residency_set: SendSync<Retained<ProtocolObject<dyn MTLResidencySet>>>,
    storage: MTLStorageMode,
    resource_options: MTLResourceOptions,
    capacity: usize,
    used_bytes: usize,
    staging_count: usize,
    /// GPU submissions in flight against `residency_set`: incremented
    /// under this lock before a command buffer that uses the set is
    /// submitted, decremented after its completion wait. Unlike
    /// `active_allocations` (live handles), this counts actual GPU work,
    /// so it alone decides whether the residency claim may be released.
    in_flight: InFlight,
    identity: u64,
    next_id: u64,
    free_ranges: Vec<FreeRange>,
    live: BTreeMap<u64, LiveAllocation>,
}

struct PlacedBuffer {
    buffer: Retained<ProtocolObject<dyn MTLBuffer>>,
    offset: usize,
    size: usize,
}

impl ArenaState {
    /// Re-request residency when the claim has ended or its lease has
    /// aged past the keepalive cadence, stamping the refresh time.
    /// Called while locked; the check is one timestamp comparison when
    /// the lease is fresh. Returns whether a request was issued.
    fn request_residency_if_due(&mut self, now: Instant) -> bool {
        if !self.resident || residency_refresh_due(self.last_residency_refresh, now) {
            self.residency_set.0.requestResidency();
            self.resident = true;
            self.last_residency_refresh = now;
            true
        } else {
            false
        }
    }

    // Called while locked; advance the counter only after successful placement.
    fn pending_id(&self) -> Result<(HeapResourceId, u64), MetalError> {
        let next = self.next_id.checked_add(1).ok_or_else(|| {
            MetalError::new("heap identity", "resource identifier space exhausted")
        })?;
        Ok((
            HeapResourceId {
                arena: self.identity,
                ordinal: self.next_id,
            },
            next,
        ))
    }

    fn lookup(&self, id: HeapResourceId) -> Result<&LiveAllocation, MetalError> {
        if id.arena != self.identity || !(1..self.next_id).contains(&id.ordinal) {
            return Err(MetalError::new(
                "unknown resource",
                format!("heap resource {id:?} was not issued by this arena"),
            ));
        }
        // Issued ordinals have no gaps. If an issued handle is not live, it was released.
        self.live.get(&id.ordinal).ok_or_else(|| {
            MetalError::new(
                "use-after-release",
                format!("heap resource {id:?} has been released"),
            )
        })
    }

    fn place_buffer(&mut self, byte_len: usize) -> Result<PlacedBuffer, MetalError> {
        let size_align = self
            .device
            .0
            .heapBufferSizeAndAlignWithLength_options(byte_len, self.resource_options);
        if size_align.size == 0 || !size_align.align.is_power_of_two() {
            return Err(MetalError::new(
                "heapBufferSizeAndAlign",
                "device returned invalid buffer size or alignment",
            ));
        }

        let offset = self.alloc_interval(size_align.size, size_align.align)?;
        // SAFETY: `offset + size_align.size <= self.capacity` and `offset % size_align.align == 0`
        // as guaranteed by `alloc_interval` over disjoint ranges of the placement heap, and
        // `self.resource_options` matches the heap storage mode.
        let buffer = match unsafe {
            self.heap
                .0
                .newBufferWithLength_options_offset(byte_len, self.resource_options, offset)
        } {
            Some(buffer) => buffer,
            None => {
                self.free_interval(offset, size_align.size);
                return Err(MetalError::new(
                    "newBufferWithLength_options_offset",
                    "placement buffer allocation failed on heap",
                ));
            }
        };

        Ok(PlacedBuffer {
            buffer,
            offset,
            size: size_align.size,
        })
    }

    fn active_allocations(&self) -> usize {
        self.live.len() + self.staging_count
    }

    fn alloc_interval(&mut self, size: usize, align: usize) -> Result<usize, MetalError> {
        if size == 0 || !align.is_power_of_two() {
            return Err(MetalError::new(
                "heap alignment",
                "allocation size must be nonzero and alignment must be a power of two",
            ));
        }
        if self.active_allocations() >= MAX_HEAP_ALLOCATIONS {
            return Err(MetalError::new(
                "allocation limit",
                format!("at most {MAX_HEAP_ALLOCATIONS} live allocations may share one heap"),
            ));
        }
        for (index, range) in self.free_ranges.iter().copied().enumerate() {
            let aligned = align_up(range.offset, align)?;
            let end = aligned
                .checked_add(size)
                .ok_or_else(|| MetalError::new("heap bounds", "aligned offset overflowed"))?;
            let range_end = range.offset + range.len;
            if end <= range_end {
                // Renew the detached lease when it has ended or aged
                // past the keepalive cadence (placement precedes use).
                self.request_residency_if_due(Instant::now());
                // Split the consumed range in place: rewrite its entry as
                // the tail fragment (or the head fragment when the
                // allocation reaches the range end) and insert at most the
                // head fragment, instead of removing the entry and shifting
                // the tail back in. Sorted order is preserved either way.
                let head = (aligned > range.offset).then_some(FreeRange {
                    offset: range.offset,
                    len: aligned - range.offset,
                });
                if end < range_end {
                    self.free_ranges[index] = FreeRange {
                        offset: end,
                        len: range_end - end,
                    };
                } else if let Some(head) = head {
                    self.free_ranges[index].len = head.len;
                } else {
                    self.free_ranges.remove(index);
                }
                if let Some(head) = head {
                    self.free_ranges.insert(index, head);
                }
                self.used_bytes += size;
                return Ok(aligned);
            }
        }
        Err(MetalError::new(
            "heap exhausted",
            format!(
                "requested {size} bytes aligned to {align} B with {} B used of {} B",
                self.used_bytes, self.capacity
            ),
        ))
    }

    fn free_interval(&mut self, offset: usize, size: usize) {
        self.used_bytes = self.used_bytes.saturating_sub(size);
        let pos = self
            .free_ranges
            .partition_point(|range| range.offset < offset);
        self.free_ranges
            .insert(pos, FreeRange { offset, len: size });
        // Coalesce right neighbor, then left neighbor.
        if pos + 1 < self.free_ranges.len()
            && self.free_ranges[pos].offset + self.free_ranges[pos].len
                == self.free_ranges[pos + 1].offset
        {
            self.free_ranges[pos].len += self.free_ranges[pos + 1].len;
            self.free_ranges.remove(pos + 1);
        }
        if pos > 0
            && self.free_ranges[pos - 1].offset + self.free_ranges[pos - 1].len
                == self.free_ranges[pos].offset
        {
            self.free_ranges[pos - 1].len += self.free_ranges[pos].len;
            self.free_ranges.remove(pos);
        }
    }

    fn check_guest_range(
        &self,
        guest_addr: GuestGpuAddress,
        guest_end: u64,
    ) -> Result<(), MetalError> {
        for alloc in self.live.values() {
            if guest_addr.0 < alloc.guest_end && alloc.guest_address.0 < guest_end {
                return Err(MetalError::new(
                    "guest virtual address",
                    format!(
                        "guest range {:#x}..{:#x} overlaps live allocation at {:#x}..{:#x}",
                        guest_addr.0, guest_end, alloc.guest_address.0, alloc.guest_end
                    ),
                ));
            }
        }
        Ok(())
    }

    fn release_id(&mut self, id: HeapResourceId) {
        if let Some(entry) = self.live.remove(&id.ordinal) {
            self.free_interval(entry.offset, entry.aligned_size);
        }
    }
}

/// Keeps one GPU submission counted in [`ArenaState::in_flight`] until it
/// is dropped, after the completion wait. Owning an `Arc` keeps the state
/// alive even if every resource handle is released while the command
/// buffer still references the residency set.
struct InFlightGuard {
    arena: Arc<Mutex<ArenaState>>,
}

impl InFlightGuard {
    /// Record one submission as in flight. The caller holds the arena lock
    /// (`state`) and passes the same arena, so the count and the residency
    /// request that precedes submission are one critical section: an idle
    /// sweep can never observe zero between the request and the submission.
    fn begin(state: &mut ArenaState, arena: &Arc<Mutex<ArenaState>>) -> Self {
        state.in_flight.begin();
        Self {
            arena: Arc::clone(arena),
        }
    }
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        let mut state = self.arena.lock().unwrap_or_else(PoisonError::into_inner);
        state.in_flight.end();
    }
}

impl Drop for ArenaState {
    fn drop(&mut self) {
        // Drain the creation queue before ending residency: an empty
        // command buffer committed behind all prior work on this queue
        // completes only after that work, so once the wait returns no
        // in-flight command on this queue can still reference the heap
        // through the residency set. The synchronous paths in this module
        // already wait for completion before returning, so this is
        // defence in depth for any asynchronous use of the set on the
        // creation queue. Work submitted through a *different* queue is
        // not drained by this wait (queues are not ordered against each
        // other); such a caller must drain its own queue before dropping
        // the last handle that keeps this state alive.
        autoreleasepool(|_| {
            if let Some(command) = self.queue.0.commandBuffer() {
                command.commit();
                command.waitUntilCompleted();
            }
        });
        if self.resident {
            self.residency_set.0.endResidency();
        }
        self.residency_set.0.removeAllAllocations();
        self.residency_set.0.commit();
        // Release this heap's cumulative reservation exactly once: this
        // Drop runs once per ArenaState, however many Arc clones of the
        // surrounding HeapArena or placed-resource handles exist.
        release_live_heap_bytes(pooled_bytes_u64(self.capacity));
    }
}

// Sweeps share an immutable list of weak handles. Registration copies the
// list only when it races a sweep. A snapshot never pins an idle heap.
struct ArenaRegistry<T>(Mutex<Arc<Vec<std::sync::Weak<T>>>>);

impl<T> ArenaRegistry<T> {
    fn new() -> Self {
        Self(Mutex::new(Arc::new(Vec::new())))
    }

    fn register(&self, arena: &Arc<T>) {
        let mut entries = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let entries = Arc::make_mut(&mut *entries);
        entries.retain(|entry| entry.strong_count() != 0);
        entries.push(Arc::downgrade(arena));
    }

    fn snapshot(&self) -> Arc<Vec<std::sync::Weak<T>>> {
        Arc::clone(&self.0.lock().unwrap_or_else(PoisonError::into_inner))
    }
}

static ARENAS: std::sync::LazyLock<ArenaRegistry<Mutex<ArenaState>>> =
    std::sync::LazyLock::new(ArenaRegistry::new);

/// Whether an idle-arena sweep may end this arena's residency claim:
/// resident with no GPU submission in flight. Cached live handles do not
/// pin the claim; the next placement or use re-requests it. Pure, for
/// unit tests.
fn residency_may_end(resident: bool, in_flight: InFlight) -> bool {
    resident && in_flight.idle()
}

/// Whether the detached-set keepalive should renew this arena's lease:
/// resident with GPU work in flight. Idle sets are left to lapse; the next
/// use re-requests. Pure, for unit tests.
fn residency_should_renew(resident: bool, in_flight: InFlight) -> bool {
    resident && in_flight.busy()
}

/// End idle residency claims without releasing the heap or changing its
/// membership. "Idle" means no GPU submission is in flight; live cached
/// handles do not keep the claim. The next placement requests residency
/// under the same lock.
pub fn relieve_idle_heap_residency() {
    let arenas = ARENAS.snapshot();
    for arena in arenas.iter().filter_map(std::sync::Weak::upgrade) {
        let mut state = arena.lock().unwrap_or_else(PoisonError::into_inner);
        if residency_may_end(state.resident, state.in_flight) {
            autoreleasepool(|_| {
                if let Some(command) = state.queue.0.commandBuffer() {
                    state.residency_set.0.endResidency();
                    state.resident = false;
                    command.commit();
                    command.waitUntilCompleted();
                }
            });
        }
    }
}

/// Cadence, in milliseconds, for detached-residency keepalive
/// re-requests: macOS lets a detached `MTLResidencySet` lease lapse
/// after roughly two seconds without refresh (silently dropping later
/// reads), so live sets are re-requested on this cadence instead of
/// only at creation.
pub(crate) const RESIDENCY_KEEPALIVE_INTERVAL_MS: u64 = 250;
/// [`RESIDENCY_KEEPALIVE_INTERVAL_MS`] as a [`Duration`].
pub(crate) const RESIDENCY_KEEPALIVE_INTERVAL: Duration =
    Duration::from_millis(RESIDENCY_KEEPALIVE_INTERVAL_MS);

/// Whether a detached set last requested at `last_refresh` is due for
/// re-request at `now`: at or past the keepalive cadence. A `now`
/// before `last_refresh` (clock stepped back) is never due —
/// `saturating_duration_since` yields zero rather than wrapping.
/// Pure, for unit tests.
pub(crate) fn residency_refresh_due(last_refresh: Instant, now: Instant) -> bool {
    now.saturating_duration_since(last_refresh) >= RESIDENCY_KEEPALIVE_INTERVAL
}

/// Whether a keepalive sweep is due at `now_ms` given the previous
/// sweep claimed `last_sweep_ms`, on a monotonic-millisecond timebase
/// whose only meaning is differences. Saturating, so a backwards
/// reading is never due and never wraps. Pure, for unit tests.
fn keepalive_sweep_due(last_sweep_ms: u64, now_ms: u64) -> bool {
    now_ms.saturating_sub(last_sweep_ms) >= RESIDENCY_KEEPALIVE_INTERVAL_MS
}

/// Claim the keepalive sweep slot in `last_sweep_ms` for `now_ms`:
/// exactly one caller per cadence window wins; every other caller
/// (e.g. every other present) observes the fresh claim and returns
/// false without waiting. The compare-exchange loop only retries
/// when a concurrent claim changed the value mid-check.
fn try_claim_keepalive_sweep_at(last_sweep_ms: &AtomicU64, now_ms: u64) -> bool {
    let mut last = last_sweep_ms.load(Ordering::Relaxed);
    loop {
        if !keepalive_sweep_due(last, now_ms) {
            return false;
        }
        match last_sweep_ms.compare_exchange_weak(last, now_ms, Ordering::AcqRel, Ordering::Relaxed)
        {
            Ok(_) => return true,
            Err(actual) => last = actual,
        }
    }
}

/// Monotonic-millisecond epoch for the keepalive sweep gate, taken at
/// the first keepalive call; only differences from it are compared.
static KEEPALIVE_EPOCH: OnceLock<Instant> = OnceLock::new();
/// Millisecond stamp of the last claimed keepalive sweep. On the
/// zero-allocation fast path a present only loads/compares this (via
/// [`try_claim_keepalive_sweep_at`]) and returns.
static LAST_KEEPALIVE_SWEEP_MS: AtomicU64 = AtomicU64::new(0);

fn keepalive_now_ms() -> u64 {
    let epoch = KEEPALIVE_EPOCH.get_or_init(Instant::now);
    u64::try_from(epoch.elapsed().as_millis()).unwrap_or(u64::MAX)
}

/// Periodic keepalive for detached residency sets created by this
/// module (the [`HeapArena`] sets, used per command buffer via
/// `useResidencySet:` and never attached to a queue). Called from the
/// present/commit path (`presentation.rs` `finish_inner`, before
/// `commit`): the fast path is a single atomic claim check and
/// allocates nothing; at most one caller per
/// [`RESIDENCY_KEEPALIVE_INTERVAL_MS`] millisecond window sweeps.
///
/// The sweep re-requests residency on every resident arena with a GPU
/// submission in flight whose lease has aged past the cadence (per-arena
/// timestamps are shared with the refresh-if-due use sites, so sites
/// coalesce rather than double-request). There is no timer thread: refresh
/// is lazy, coalesced onto presents/commits, and the next present after
/// any stall renews every lease before its commit. Idle arenas (nothing in
/// flight) are skipped even when cached handles remain, matching
/// `relieve_idle_heap_residency`'s policy of not pinning idle heaps;
/// their next placement re-requests via `alloc_interval`.
///
/// The registry lock is released before any arena lock or final arena
/// drop (which can drain a command queue). Newly registered arenas have
/// already requested residency and join the next sweep.
pub(crate) fn refresh_detached_residency_keepalive() {
    // The first-ever call also initializes the epoch; sweep on it so
    // leases aged before the first present are renewed immediately
    // rather than one cadence later. A racing first caller may also
    // sweep; the per-arena due check coalesces the actual requests.
    let first_call = KEEPALIVE_EPOCH.get().is_none();
    let now_ms = keepalive_now_ms();
    if !first_call && !try_claim_keepalive_sweep_at(&LAST_KEEPALIVE_SWEEP_MS, now_ms) {
        return;
    }
    let now = Instant::now();
    let arenas = ARENAS.snapshot();
    for weak in arenas.iter() {
        let Some(arena) = weak.upgrade() else {
            continue;
        };
        let mut state = arena.lock().unwrap_or_else(PoisonError::into_inner);
        if residency_should_renew(state.resident, state.in_flight) {
            state.request_residency_if_due(now);
        }
    }
}

#[cfg(test)]
mod residency_keepalive_tests {
    use super::*;

    #[test]
    fn registry_snapshots_share_storage_without_pinning_arenas() {
        let registry = ArenaRegistry::new();
        let first = Arc::new(1);
        registry.register(&first);
        let sweep = registry.snapshot();
        assert!(Arc::ptr_eq(&sweep, &registry.snapshot()));
        drop(first);
        let second = Arc::new(2);
        registry.register(&second);
        assert_eq!(sweep.len(), 1);
        assert!(sweep[0].upgrade().is_none());
        let next = registry.snapshot();
        assert_eq!(next.len(), 1);
        assert!(Arc::ptr_eq(&next[0].upgrade().unwrap(), &second));
    }

    #[test]
    fn refresh_is_due_exactly_at_cadence_and_not_before() {
        let last = Instant::now();
        assert_eq!(RESIDENCY_KEEPALIVE_INTERVAL_MS, 250);
        assert_eq!(
            RESIDENCY_KEEPALIVE_INTERVAL,
            Duration::from_millis(RESIDENCY_KEEPALIVE_INTERVAL_MS)
        );
        assert!(!residency_refresh_due(last, last));
        assert!(!residency_refresh_due(
            last,
            last + Duration::from_millis(RESIDENCY_KEEPALIVE_INTERVAL_MS - 1)
        ));
        assert!(residency_refresh_due(
            last,
            last + Duration::from_millis(RESIDENCY_KEEPALIVE_INTERVAL_MS)
        ));
        assert!(residency_refresh_due(last, last + Duration::from_secs(2)));
    }

    #[test]
    fn refresh_is_not_due_when_now_precedes_last_refresh() {
        let last = Instant::now();
        let Some(earlier) = last.checked_sub(Duration::from_millis(1)) else {
            return;
        };
        assert!(!residency_refresh_due(last, earlier));
    }

    #[test]
    fn sweep_gate_uses_the_same_cadence_without_wrapping() {
        assert!(!keepalive_sweep_due(0, 0));
        assert!(!keepalive_sweep_due(1_000, 1_249));
        assert!(keepalive_sweep_due(1_000, 1_250));
        assert!(keepalive_sweep_due(1_000, 5_000));
        assert!(keepalive_sweep_due(0, RESIDENCY_KEEPALIVE_INTERVAL_MS));
        // A backwards reading is never due (no saturating wrap to due).
        assert!(!keepalive_sweep_due(1_000, 999));
    }

    #[test]
    fn sweep_claim_admits_one_caller_per_window() {
        let slot = AtomicU64::new(1_000);
        assert!(!try_claim_keepalive_sweep_at(&slot, 1_249));
        assert_eq!(slot.load(Ordering::Relaxed), 1_000);
        assert!(try_claim_keepalive_sweep_at(&slot, 1_250));
        assert_eq!(slot.load(Ordering::Relaxed), 1_250);
        // The window re-arms from the claimed stamp, so a caller at
        // the same instant cannot also sweep.
        assert!(!try_claim_keepalive_sweep_at(&slot, 1_250));
        assert!(!try_claim_keepalive_sweep_at(&slot, 1_499));
        assert!(try_claim_keepalive_sweep_at(&slot, 1_500));
    }
}

#[cfg(test)]
mod in_flight_tests {
    use super::*;

    #[test]
    fn begin_and_end_transition_table() {
        // (before, is_begin, after): begin from any count stays busy; end
        // from zero saturates instead of wrapping, and end from one
        // returns to idle. Only zero is idle.
        let cases = [
            (0, true, 1),
            (1, true, 2),
            (usize::MAX, true, usize::MAX),
            (0, false, 0),
            (1, false, 0),
            (2, false, 1),
            (usize::MAX, false, usize::MAX - 1),
        ];
        for (before, is_begin, after) in cases {
            let mut count = InFlight(before);
            if is_begin {
                count.begin();
            } else {
                count.end();
            }
            assert_eq!(count, InFlight(after), "before={before} begin={is_begin}");
            assert_eq!(count.idle(), after == 0, "idle after {before}->{after}");
            assert_eq!(count.busy(), after > 0, "busy after {before}->{after}");
        }
    }

    #[test]
    fn residency_decisions_follow_in_flight_not_live_handles() {
        // Both decisions depend only on (resident, in_flight): a cached
        // live handle is represented by in_flight == 0 and must not pin
        // the claim, while any in-flight submission keeps the lease.
        let cases = [
            // resident, in_flight, may_end, should_renew
            (false, 0, false, false),
            (false, 1, false, false),
            (true, 0, true, false),
            (true, 1, false, true),
            (true, 2, false, true),
        ];
        for (resident, count, may_end, should_renew) in cases {
            let in_flight = InFlight(count);
            assert_eq!(
                residency_may_end(resident, in_flight),
                may_end,
                "may_end resident={resident} in_flight={count}"
            );
            assert_eq!(
                residency_should_renew(resident, in_flight),
                should_renew,
                "renew resident={resident} in_flight={count}"
            );
            // A resident set is exactly one of releasable or renewable; a
            // non-resident set is neither.
            assert!(!(may_end && should_renew));
            assert_eq!(may_end || should_renew, resident);
        }
    }
}

/// Bounded native Metal placement heap paired with a committed `MTLResidencySet`.
pub struct HeapArena {
    state: Arc<Mutex<ArenaState>>,
}

impl HeapArena {
    /// Allocate a bounded placement `MTLHeap` and bind it into an `MTLResidencySet`.
    pub fn new(compute: &NativeCompute, config: HeapConfig) -> Result<Self, MetalError> {
        let (storage, resource_options) = config.validate()?;
        // Clamp against the device's recommended working set: a single
        // heap larger than the whole recommendation is refused rather
        // than allocated into a working set the device cannot hold with
        // good performance. An unknown (zero) recommendation cannot
        // clamp. With the current 64 MiB per-heap bound this never fires
        // on Apple Silicon (recommendations are far larger); it closes
        // the gap if the bound ever rises or a device reports a tiny
        // recommendation. Cumulative pressure across arenas is clamped
        // by the process-global registry below against
        // `MetalDeviceMemory::target_bytes`.
        let reading = compute.allocated_reading();
        let recommended = reading.budget_bytes(0);
        if !heap_size_within_budget(config.size_bytes, recommended) {
            return Err(MetalError::new(
                "heap size",
                format!(
                    "heap size {} exceeds the device recommended working set of {recommended} bytes",
                    config.size_bytes
                ),
            ));
        }
        // Cumulative gate: refuse before allocating when the live
        // placement-heap total already counted plus this heap would
        // exceed the governor target. Under budget this changes
        // nothing; the reservation of the actual capacity below is
        // the race backstop.
        let cumulative = live_placement_heap_bytes();
        if !heap_cumulative_admits(&reading, cumulative, pooled_bytes_u64(config.size_bytes)) {
            return Err(MetalError::new(
                "heap budget",
                format!(
                    "cumulative live placement heap bytes {cumulative} + {} would exceed the device memory target of {} bytes (allocated {} bytes)",
                    config.size_bytes,
                    reading.target_bytes(0),
                    reading.allocated_bytes
                ),
            ));
        }
        let device = compute.device();
        verify_heap_and_residency_capabilities(device)?;

        autoreleasepool(|_| {
            let heap_desc = MTLHeapDescriptor::new();
            heap_desc.setType(MTLHeapType::Placement);
            heap_desc.setStorageMode(storage);
            heap_desc.setResourceOptions(resource_options);
            // Hazard tracking left at the heap default (untracked per
            // MTLHeapDescriptor.h); callers synchronize manually via
            // completion waits, as the header recommends for performance.
            heap_desc.setSize(config.size_bytes);

            let heap = device.newHeapWithDescriptor(&heap_desc).ok_or_else(|| {
                MetalError::new(
                    "newHeapWithDescriptor",
                    "failed to allocate placement MTLHeap",
                )
            })?;
            let actual_capacity = heap.size();
            if actual_capacity < config.size_bytes {
                return Err(MetalError::new(
                    "newHeapWithDescriptor",
                    "allocated MTLHeap is smaller than requested",
                ));
            }

            let residency_desc = MTLResidencySetDescriptor::new();
            residency_desc.setLabel(Some(&NSString::from_str("xenora.heap.residency")));
            // SAFETY: capacity 1 is strictly bounded for the heap allocation.
            unsafe {
                residency_desc.setInitialCapacity(1);
            }
            let residency_set = device
                .newResidencySetWithDescriptor_error(&residency_desc)
                .map_err(|error| {
                    MetalError::new(
                        "newResidencySetWithDescriptor",
                        error.localizedDescription().to_string(),
                    )
                })?;

            let identity = NEXT_ARENA
                .try_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_add(1))
                .map_err(|_| {
                    MetalError::new("heap identity", "arena identifier space exhausted")
                })?;
            let heap_alloc: &ProtocolObject<dyn MTLAllocation> = ProtocolObject::from_ref(&*heap);
            // The heap is this set's only allocation for its whole life:
            // one add + one commit here, no later adds to coalesce. The
            // set is detached (never added to a queue), so its lease is
            // kept alive by `refresh_detached_residency_keepalive` and
            // the refresh-if-due use sites, stamped from this request.
            residency_set.addAllocation(heap_alloc);
            residency_set.commit();
            residency_set.requestResidency();

            // Reserve the heap's actual capacity (Metal may round the
            // requested size up) against the cumulative registry,
            // after every other fallible step: on failure nothing was
            // reserved and the half-built residency set drops with
            // the pool, as on the other error paths here. The
            // reservation is released in `ArenaState::drop`.
            let counted_bytes = pooled_bytes_u64(actual_capacity);
            if !try_reserve_live_heap_bytes(&reading, counted_bytes) {
                return Err(MetalError::new(
                    "heap budget",
                    format!(
                        "cumulative live placement heap bytes {} + {counted_bytes} would exceed the device memory target of {} bytes",
                        live_placement_heap_bytes(),
                        reading.target_bytes(0)
                    ),
                ));
            }

            let state = ArenaState {
                resident: true,
                last_residency_refresh: Instant::now(),
                device: SendSync(Retained::from(device)),
                queue: SendSync(Retained::from(compute.queue())),
                heap: SendSync(heap),
                residency_set: SendSync(residency_set),
                storage,
                resource_options,
                capacity: actual_capacity,
                used_bytes: 0,
                staging_count: 0,
                in_flight: InFlight::default(),
                identity,
                next_id: 1,
                free_ranges: vec![FreeRange {
                    offset: 0,
                    len: actual_capacity,
                }],
                live: BTreeMap::new(),
            };
            let state = Arc::new(Mutex::new(state));
            ARENAS.register(&state);
            Ok(Self { state })
        })
    }

    /// Snapshot live heap capacity, used bytes, free ranges, and committed residency footprint.
    #[must_use]
    pub fn stats(&self) -> HeapArenaStats {
        let state = self.lock();
        let available_bytes = state
            .free_ranges
            .iter()
            .map(|range| range.len)
            .max()
            .unwrap_or(0);
        HeapArenaStats {
            capacity_bytes: state.capacity,
            used_bytes: state.used_bytes,
            available_bytes,
            free_range_count: state.free_ranges.len(),
            active_allocations: state.active_allocations(),
            residency_allocated_size: state.residency_set.0.allocatedSize(),
        }
    }

    /// Place an `MTLBuffer` on the heap bound to `guest_address`.
    pub fn allocate_buffer(
        &self,
        guest_address: GuestGpuAddress,
        byte_len: usize,
    ) -> Result<HeapBuffer, MetalError> {
        let guest_end = guest_address.checked_range(byte_len)?;
        let mut state = self.lock();
        state.check_guest_range(guest_address, guest_end)?;
        let (id, next_id) = state.pending_id()?;

        let PlacedBuffer {
            buffer,
            offset,
            size,
        } = state.place_buffer(byte_len)?;
        state.next_id = next_id;
        state.live.insert(
            id.ordinal,
            LiveAllocation {
                offset,
                aligned_size: size,
                guest_address,
                guest_end,
                kind: HeapAllocationKind::Buffer,
                buffer: Some(SendSync(buffer.clone())),
            },
        );

        Ok(HeapBuffer {
            id,
            arena: Arc::clone(&self.state),
            offset,
            aligned_size: size,
            byte_len,
            guest_address,
            storage: state.storage,
            buffer: Some(SendSync(buffer)),
        })
    }

    /// Place an RGBA8 2D `MTLTexture` on the heap bound to `guest_address`.
    ///
    /// Color contract (canonical statement in `presentation.rs`): this
    /// is a non-sRGB `RGBA8Unorm` byte container. Upload, sampling and
    /// read-back move bytes with no sRGB decode or encode, so it models
    /// DXGI 28 content only; DXGI 29 (`_SRGB`) content placed through
    /// this API would be sampled as if linear — use
    /// `phoenix_v370_place_typed` for format-tagged placements.
    pub fn allocate_rgba8_texture(
        &self,
        guest_address: GuestGpuAddress,
        desc: Rgba8TextureDesc,
    ) -> Result<HeapTexture, MetalError> {
        let validated = Rgba8TextureDesc::new(desc.width, desc.height, desc.mips)?;
        // Guest addresses describe tightly packed texels, not the driver's
        // padded placement interval. Each mip belongs to the live texture.
        let guest_bytes = (0..validated.mips).try_fold(0usize, |total, level| {
            let (width, height) = validated.mip_extent(level)?;
            width
                .checked_mul(height)
                .and_then(|pixels| pixels.checked_mul(4))
                .and_then(|bytes| total.checked_add(bytes))
                .ok_or_else(|| MetalError::new("texture size", "texture byte footprint overflow"))
        })?;
        let guest_end = guest_address.checked_range(guest_bytes)?;

        let mut state = self.lock();
        state.check_guest_range(guest_address, guest_end)?;
        let (id, next_id) = state.pending_id()?;

        autoreleasepool(|_| {
            // SAFETY: Dimensions and mip count were validated by `Rgba8TextureDesc::new`.
            let descriptor = unsafe {
                MTLTextureDescriptor::texture2DDescriptorWithPixelFormat_width_height_mipmapped(
                    MTLPixelFormat::RGBA8Unorm,
                    validated.width,
                    validated.height,
                    validated.mips > 1,
                )
            };
            if validated.mips > 1 {
                // SAFETY: `validated.mips` fits `max_mip_levels`.
                unsafe {
                    descriptor.setMipmapLevelCount(validated.mips as usize);
                }
            }
            descriptor.setStorageMode(state.storage);
            descriptor.setResourceOptions(state.resource_options);
            descriptor.setUsage(MTLTextureUsage::ShaderRead);

            let size_align = state
                .device
                .0
                .heapTextureSizeAndAlignWithDescriptor(&descriptor);
            if size_align.size == 0 || !size_align.align.is_power_of_two() {
                return Err(MetalError::new(
                    "heapTextureSizeAndAlign",
                    "device returned invalid texture size or alignment",
                ));
            }

            let offset = state.alloc_interval(size_align.size, size_align.align)?;
            // SAFETY: `offset + size_align.size <= state.capacity` and `offset % size_align.align == 0`
            // as guaranteed by `alloc_interval`, and `descriptor` storage/options match the heap.
            let texture = match unsafe {
                state
                    .heap
                    .0
                    .newTextureWithDescriptor_offset(&descriptor, offset)
            } {
                Some(texture) => texture,
                None => {
                    state.free_interval(offset, size_align.size);
                    return Err(MetalError::new(
                        "newTextureWithDescriptor_offset",
                        "placement texture allocation failed on heap",
                    ));
                }
            };

            state.next_id = next_id;
            state.live.insert(
                id.ordinal,
                LiveAllocation {
                    offset,
                    aligned_size: size_align.size,
                    guest_address,
                    guest_end,
                    kind: HeapAllocationKind::Texture,
                    buffer: None,
                },
            );

            Ok(HeapTexture {
                id,
                arena: Arc::clone(&self.state),
                offset,
                aligned_size: size_align.size,
                guest_address,
                desc: validated,
                storage: state.storage,
                texture: Some(SendSync(texture)),
            })
        })
    }

    /// Look up the live guest virtual address for a resource handle, refusing
    /// use-after-release deterministically.
    pub fn guest_address_of(&self, id: HeapResourceId) -> Result<GuestGpuAddress, MetalError> {
        Ok(self.lock().lookup(id)?.guest_address)
    }

    /// Execute a native Metal compute kernel against two resident buffers in this
    /// arena using `MTLCommandBuffer::useResidencySet:`.
    pub fn run_compute_resident(
        &self,
        compute: &NativeCompute,
        source: &str,
        entry: &str,
        input: HeapResourceId,
        output: HeapResourceId,
        word_count: usize,
    ) -> Result<(), MetalError> {
        if input == output {
            return Err(MetalError::new(
                "aliasing buffers",
                "resident compute input and output handles must not alias",
            ));
        }
        let (in_buf, out_buf, residency_set, _in_flight) = {
            let mut state = self.lock();
            if !std::ptr::eq(Retained::as_ptr(&state.device.0), compute.device()) {
                return Err(MetalError::new(
                    "device mismatch",
                    "heap arena belongs to a different Metal device",
                ));
            }
            let in_alloc = lookup_live_buffer(&state, input)?;
            let out_alloc = lookup_live_buffer(&state, output)?;
            // Renew the detached lease if due, before the set is used
            // on the command buffer below (one comparison when fresh).
            state.request_residency_if_due(Instant::now());
            // Count the submission before releasing the lock so an idle
            // sweep cannot end residency between this request and the
            // dispatch. The guard decrements after the completion wait.
            let in_flight = InFlightGuard::begin(&mut state, &self.state);
            (in_alloc, out_alloc, state.residency_set.clone(), in_flight)
        };
        compute.run_resident_words(
            source,
            entry,
            &in_buf.0,
            &out_buf.0,
            word_count,
            &residency_set.0,
        )
    }

    fn readback_staging(&self, byte_len: usize) -> Result<ReadbackStaging<'_>, MetalError> {
        let mut state = self.lock();
        let PlacedBuffer {
            buffer,
            offset,
            size,
        } = state.place_buffer(byte_len)?;
        state.staging_count += 1;
        Ok(ReadbackStaging {
            buffer,
            _placement: StagingPlacement {
                arena: self,
                offset,
                size,
            },
        })
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, ArenaState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

// Field order matters: release the Metal object before returning its interval.
struct ReadbackStaging<'a> {
    buffer: Retained<ProtocolObject<dyn MTLBuffer>>,
    _placement: StagingPlacement<'a>,
}

struct StagingPlacement<'a> {
    arena: &'a HeapArena,
    offset: usize,
    size: usize,
}

impl Drop for StagingPlacement<'_> {
    fn drop(&mut self) {
        let mut state = self.arena.lock();
        state.free_interval(self.offset, self.size);
        state.staging_count -= 1;
    }
}

fn lookup_live_buffer(
    state: &ArenaState,
    id: HeapResourceId,
) -> Result<SendSync<Retained<ProtocolObject<dyn MTLBuffer>>>, MetalError> {
    let entry = state.lookup(id)?;
    if entry.kind != HeapAllocationKind::Buffer {
        return Err(MetalError::new(
            "resource kind",
            format!("heap resource {id:?} is not a buffer"),
        ));
    }
    entry
        .buffer
        .clone()
        .ok_or_else(|| MetalError::new("use-after-release", "buffer backing missing"))
}

/// Owned Metal `MTLBuffer` placed on a [`HeapArena`]. Releases its heap interval
/// deterministically on drop.
pub struct HeapBuffer {
    id: HeapResourceId,
    arena: Arc<Mutex<ArenaState>>,
    offset: usize,
    aligned_size: usize,
    byte_len: usize,
    guest_address: GuestGpuAddress,
    storage: MTLStorageMode,
    buffer: Option<SendSync<Retained<ProtocolObject<dyn MTLBuffer>>>>,
}

impl HeapBuffer {
    #[must_use]
    pub const fn id(&self) -> HeapResourceId {
        self.id
    }

    #[must_use]
    pub const fn guest_address(&self) -> GuestGpuAddress {
        self.guest_address
    }

    #[must_use]
    pub const fn heap_offset(&self) -> usize {
        self.offset
    }

    #[must_use]
    pub const fn aligned_size(&self) -> usize {
        self.aligned_size
    }

    #[must_use]
    pub const fn byte_len(&self) -> usize {
        self.byte_len
    }

    /// Write little-endian 32-bit words into a `Shared` heap buffer.
    pub fn write_words(&mut self, words: &[u32]) -> Result<(), MetalError> {
        if self.storage != MTLStorageMode::Shared {
            return Err(MetalError::new(
                "buffer storage",
                "CPU writes require a Shared placement heap",
            ));
        }
        let needed = std::mem::size_of_val(words);
        if needed > self.byte_len {
            return Err(MetalError::new(
                "buffer bounds",
                "word slice exceeds allocated heap buffer length",
            ));
        }
        let buffer = self
            .buffer
            .as_ref()
            .ok_or_else(|| MetalError::new("use-after-release", "heap buffer was released"))?;
        let src = NonNull::from(words).cast::<u8>();
        // SAFETY: `self.storage == Shared`, `needed <= self.byte_len <= buffer.length()`,
        // no GPU command is concurrently executing, and `src` is disjoint from Metal storage.
        unsafe {
            copy_nonoverlapping(
                src.as_ptr(),
                buffer.0.contents().cast::<u8>().as_ptr(),
                needed,
            );
        }
        Ok(())
    }

    /// Read `word_count` 32-bit words from a `Shared` heap buffer.
    pub fn read_words(&self, word_count: usize) -> Result<Vec<u32>, MetalError> {
        if self.storage != MTLStorageMode::Shared {
            return Err(MetalError::new(
                "buffer storage",
                "CPU reads require a Shared placement heap",
            ));
        }
        let needed = word_count
            .checked_mul(size_of::<u32>())
            .ok_or_else(|| MetalError::new("buffer bounds", "readback byte count overflow"))?;
        if needed > self.byte_len {
            return Err(MetalError::new(
                "buffer bounds",
                "readback exceeds allocated heap buffer length",
            ));
        }
        let buffer = self
            .buffer
            .as_ref()
            .ok_or_else(|| MetalError::new("use-after-release", "heap buffer was released"))?;
        let mut out = vec![0_u32; word_count];
        // SAFETY: `self.storage == Shared`, `needed <= self.byte_len <= buffer.length()`,
        // and `out` is a distinct initialized host allocation.
        unsafe {
            copy_nonoverlapping(
                buffer.0.contents().cast::<u8>().as_ptr(),
                out.as_mut_ptr().cast::<u8>(),
                needed,
            );
        }
        Ok(out)
    }

    /// Explicitly drop the Metal handle and return its heap interval to the arena.
    pub fn release(mut self) {
        self.release_inner();
    }

    fn release_inner(&mut self) {
        if self.buffer.take().is_some() {
            let mut state = self.arena.lock().unwrap_or_else(PoisonError::into_inner);
            state.release_id(self.id);
        }
    }
}

impl Drop for HeapBuffer {
    fn drop(&mut self) {
        self.release_inner();
    }
}

/// Owned Metal `MTLTexture` placed on a [`HeapArena`]. Releases its heap
/// interval deterministically on drop.
pub struct HeapTexture {
    id: HeapResourceId,
    arena: Arc<Mutex<ArenaState>>,
    offset: usize,
    aligned_size: usize,
    guest_address: GuestGpuAddress,
    desc: Rgba8TextureDesc,
    storage: MTLStorageMode,
    texture: Option<SendSync<Retained<ProtocolObject<dyn MTLTexture>>>>,
}

pub(crate) struct ResidentSample<'a> {
    pub texture: &'a ProtocolObject<dyn MTLTexture>,
    pub residency: Retained<ProtocolObject<dyn MTLResidencySet>>,
    /// Held until the caller's command buffer completed, so the arena's
    /// residency claim cannot be released while the set is in use.
    _in_flight: InFlightGuard,
}

impl HeapTexture {
    pub(crate) fn sample_on(
        &self,
        device: &ProtocolObject<dyn MTLDevice>,
    ) -> Result<ResidentSample<'_>, MetalError> {
        let mut state = self.arena.lock().unwrap_or_else(PoisonError::into_inner);
        if !std::ptr::eq(Retained::as_ptr(&state.device.0), device) {
            return Err(MetalError::new(
                "device mismatch",
                "texture heap belongs to a different Metal device",
            ));
        }
        let texture = self
            .texture
            .as_ref()
            .ok_or_else(|| MetalError::new("use-after-release", "heap texture was released"))?;
        // Renew the detached lease if due before handing the set to the
        // sampling command buffer (one comparison when fresh). The
        // present-path sweep shares this timestamp, so the two coalesce.
        state.request_residency_if_due(Instant::now());
        // The returned guard spans the caller's encoding, submission and
        // completion wait; it drops when the sample does.
        let in_flight = InFlightGuard::begin(&mut state, &self.arena);
        Ok(ResidentSample {
            texture: &texture.0,
            residency: state.residency_set.0.clone(),
            _in_flight: in_flight,
        })
    }

    #[must_use]
    pub const fn id(&self) -> HeapResourceId {
        self.id
    }

    #[must_use]
    pub const fn guest_address(&self) -> GuestGpuAddress {
        self.guest_address
    }

    #[must_use]
    pub const fn heap_offset(&self) -> usize {
        self.offset
    }

    #[must_use]
    pub const fn aligned_size(&self) -> usize {
        self.aligned_size
    }

    #[must_use]
    pub const fn desc(&self) -> Rgba8TextureDesc {
        self.desc
    }

    /// Upload one validated RGBA8 mip level into a `Shared` heap texture.
    pub fn upload_mip(&mut self, mip: &Rgba8MipLevel<'_>) -> Result<(), MetalError> {
        if self.storage != MTLStorageMode::Shared {
            return Err(MetalError::new(
                "texture storage",
                "CPU texture writes require a Shared placement heap",
            ));
        }
        let meta = TextureMetadata::new(self.desc.width, self.desc.height, self.desc.mips)
            .map_err(|e: SamplerError| MetalError::new("texture metadata", e.to_string()))?;
        let _ = meta;
        let (expected_w, expected_h) = self.desc.mip_extent(mip.level)?;
        if mip.width != expected_w || mip.height != expected_h {
            return Err(MetalError::new(
                "mip bounds",
                "mip dimensions do not match placed heap texture",
            ));
        }
        let min_row_bytes = mip
            .width
            .checked_mul(4)
            .ok_or_else(|| MetalError::new("mip bounds", "row pitch overflow"))?;
        if mip.row_pitch < min_row_bytes {
            return Err(MetalError::new(
                "mip bounds",
                "row pitch is smaller than row byte width",
            ));
        }
        let needed = mip
            .row_pitch
            .checked_mul(mip.height)
            .ok_or_else(|| MetalError::new("mip bounds", "mip payload overflow"))?;
        if mip.bytes.len() < needed {
            return Err(MetalError::new(
                "mip bounds",
                "mip payload slice is shorter than expected",
            ));
        }
        let texture = self
            .texture
            .as_ref()
            .ok_or_else(|| MetalError::new("use-after-release", "heap texture was released"))?;

        autoreleasepool(|_| {
            let region = MTLRegion {
                origin: MTLOrigin { x: 0, y: 0, z: 0 },
                size: MTLSize {
                    width: mip.width,
                    height: mip.height,
                    depth: 1,
                },
            };
            let bytes = NonNull::from(mip.bytes).cast::<c_void>();
            // SAFETY: `mip` bounds, dimensions, and `mip.bytes.len() >= needed` are verified above.
            unsafe {
                texture.0.replaceRegion_mipmapLevel_withBytes_bytesPerRow(
                    region,
                    mip.level as usize,
                    bytes,
                    mip.row_pitch,
                );
            }
            Ok(())
        })
    }

    /// Blit a `Shared` heap texture's level 0 bytes back through a resident staging
    /// buffer using the arena's residency set.
    pub fn read_level_zero_rgba8(
        &self,
        compute: &NativeCompute,
        arena: &HeapArena,
    ) -> Result<Vec<u8>, MetalError> {
        self.read_mip_rgba8(compute, arena, 0)
    }

    /// Read one mip of a shared placement texture as tightly packed RGBA8 rows.
    /// The staging buffer and texture must use the same resident heap.
    pub fn read_mip_rgba8(
        &self,
        compute: &NativeCompute,
        arena: &HeapArena,
        level: u32,
    ) -> Result<Vec<u8>, MetalError> {
        let (width, height) = self.desc.mip_extent(level)?;
        if !Arc::ptr_eq(&self.arena, &arena.state) {
            return Err(MetalError::new(
                "heap ownership",
                "texture belongs to a different placement heap",
            ));
        }
        let (residency, _in_flight) = {
            let mut state = arena.lock();
            if state.storage != MTLStorageMode::Shared {
                return Err(MetalError::new(
                    "buffer storage",
                    "staging readback requires a Shared heap",
                ));
            }
            if state.device.0.registryID() != compute.device().registryID() {
                return Err(MetalError::new(
                    "heap device",
                    "command queue and texture must use the same device",
                ));
            }
            // Count the readback before the staging interval is placed and
            // the blit is submitted, so an idle sweep cannot end residency
            // underneath it; the guard decrements after the completion wait.
            let in_flight = InFlightGuard::begin(&mut state, &arena.state);
            (state.residency_set.clone(), in_flight)
        };
        let row_bytes = width
            .checked_mul(4)
            .ok_or_else(|| MetalError::new("texture size", "readback row overflow"))?;
        let byte_len = row_bytes
            .checked_mul(height)
            .ok_or_else(|| MetalError::new("texture size", "readback overflow"))?;
        let texture = self
            .texture
            .as_ref()
            .ok_or_else(|| MetalError::new("use-after-release", "heap texture was released"))?;
        let staging = arena.readback_staging(byte_len)?;
        autoreleasepool(|_| {
            let command = compute
                .queue()
                .commandBuffer()
                .ok_or_else(|| MetalError::new("commandBuffer", "failed to create buffer"))?;
            if !command.respondsToSelector(sel!(useResidencySet:)) {
                return Err(MetalError::new(
                    MetalError::RESIDENCY_UNAVAILABLE,
                    "MTLCommandBuffer lacks useResidencySet:",
                ));
            }
            command.useResidencySet(&residency.0);
            let blit = command.blitCommandEncoder().ok_or_else(|| {
                MetalError::new("blitCommandEncoder", "failed to create blit encoder")
            })?;
            // SAFETY: Dimensions and `byte_len` match the selected RGBA8 mip and staging buffer.
            unsafe {
                blit.copyFromTexture_sourceSlice_sourceLevel_sourceOrigin_sourceSize_toBuffer_destinationOffset_destinationBytesPerRow_destinationBytesPerImage(
                    &texture.0,
                    0,
                    level as usize,
                    MTLOrigin { x: 0, y: 0, z: 0 },
                    MTLSize {
                        width,
                        height,
                        depth: 1,
                    },
                    &staging.buffer,
                    0,
                    row_bytes,
                    byte_len,
                );
            }
            blit.endEncoding();
            crate::compute::complete_command(&command)
        })?;
        // SAFETY: the completed blit initialized exactly byte_len bytes of this
        // shared staging buffer. Its interval is live until the copy finishes.
        Ok(unsafe {
            std::slice::from_raw_parts(staging.buffer.contents().cast::<u8>().as_ptr(), byte_len)
        }
        .to_vec())
    }

    pub fn release(mut self) {
        self.release_inner();
    }

    fn release_inner(&mut self) {
        if self.texture.take().is_some() {
            let mut state = self.arena.lock().unwrap_or_else(PoisonError::into_inner);
            state.release_id(self.id);
        }
    }
}

impl Drop for HeapTexture {
    fn drop(&mut self) {
        self.release_inner();
    }
}

fn align_up(value: usize, align: usize) -> Result<usize, MetalError> {
    if !align.is_power_of_two() {
        return Err(MetalError::new(
            "heap alignment",
            "alignment must be a nonzero power of two",
        ));
    }
    let mask = align - 1;
    value
        .checked_add(mask)
        .map(|v| v & !mask)
        .ok_or_else(|| MetalError::new("heap bounds", "alignment rounded past usize::MAX"))
}

/// Whether one heap of `size_bytes` fits within an effective working-set
/// budget. A zero budget means the recommendation is unknown, so nothing
/// can be clamped and the size is admitted (the existing `Unknown`
/// semantics of [`crate::MetalDeviceMemory`]). Pure, for unit tests.
fn heap_size_within_budget(size_bytes: usize, budget_bytes: u64) -> bool {
    budget_bytes == 0 || u64::try_from(size_bytes).is_ok_and(|size| size <= budget_bytes)
}

fn verify_heap_and_residency_capabilities(
    device: &ProtocolObject<dyn MTLDevice>,
) -> Result<(), MetalError> {
    if !device.respondsToSelector(sel!(newHeapWithDescriptor:))
        || !device.respondsToSelector(sel!(heapBufferSizeAndAlignWithLength:options:))
        || !device.respondsToSelector(sel!(heapTextureSizeAndAlignWithDescriptor:))
    {
        return Err(MetalError::new(
            MetalError::RESIDENCY_UNAVAILABLE,
            "MTLDevice lacks placement heap selectors",
        ));
    }
    if !device.respondsToSelector(sel!(newResidencySetWithDescriptor:error:)) {
        return Err(MetalError::new(
            MetalError::RESIDENCY_UNAVAILABLE,
            "MTLDevice lacks newResidencySetWithDescriptor:error:",
        ));
    }
    Ok(())
}

// Real native placement textures. Exact-overlap aliases share one heap, not
// separate standalone textures. No rendering or CPU coherence is implied.
// SendSync is the existing retained Metal-object wrapper in this module.
pub struct PhoenixV16Msaa {
    heap: Arc<SendSync<Retained<ProtocolObject<dyn MTLHeap>>>>,
    /// Cumulative-budget reservation for `heap`'s actual size, counted
    /// once per heap object: exact-overlap aliases clone this Arc, so
    /// the reservation releases only when the last alias sharing the
    /// heap drops.
    heap_budget: Arc<LiveHeapBytesGuard>,
    _texture: SendSync<Retained<ProtocolObject<dyn MTLTexture>>>,
    bytes: usize,
    // Idle pooled resolve textures for the synchronous resolve path on
    // `NativeCompute` below (staging buffers use the process-global pool;
    // see `GLOBAL_STAGING_BUFFER_POOL`). See `PhoenixStagingPool`.
    staging_pool: Mutex<PhoenixStagingPool>,
}

/// Bounds on idle staging buffers retained by the process-global buffer
/// pool (see `GLOBAL_STAGING_BUFFER_POOL` below); the texture bounds apply
/// per [`PhoenixV16Msaa`]. A single entry can be 64 MiB (4096x4096 RGBA8),
/// so the byte bound, not the count bound, is what limits large entries.
const MAX_POOLED_STAGING_BUFFERS: usize = 4;
const MAX_POOLED_STAGING_BYTES: usize = 128 * 1024 * 1024;
/// Low-water marks for the staging pools (half the high-water bounds
/// above): a return that crosses a high-water mark evicts oldest-first
/// in one batch down to these marks instead of rejecting every return
/// at the cap one at a time, so the pools do not flap at their bounds.
/// Eviction only drops idle pooled objects (see [`PhoenixStagingPool`]);
/// contents are rewritten before any reuse, so this is
/// semantics-preserving.
const LOW_POOLED_STAGING_BUFFERS: usize = 2;
const LOW_POOLED_STAGING_BYTES: usize = 64 * 1024 * 1024;
/// Resolve textures are count-bounded only: at most two are retained, each
/// already validated to at most 4096x4096 RGBA8 (64 MiB).
const MAX_POOLED_STAGING_TEXTURES: usize = 2;
const LOW_POOLED_STAGING_TEXTURES: usize = 1;
/// Largest width/height (inclusive) of a pooled staging texture pinned
/// from eviction (the same UI-atlas size rule as the sampled-texture
/// cache in the CLI runner). Bounded by the two-entry pool cap.
const POOLED_STAGING_TEXTURE_PIN_MAX_DIMENSION: usize = 256;

fn pooled_staging_texture_is_pinned(width: usize, height: usize) -> bool {
    (1..=POOLED_STAGING_TEXTURE_PIN_MAX_DIMENSION).contains(&width)
        && (1..=POOLED_STAGING_TEXTURE_PIN_MAX_DIMENSION).contains(&height)
}

/// Process-global budget for idle pooled staging objects across *every*
/// [`PhoenixStagingPool`] (256 MiB total). The per-pool bounds above
/// (128 MiB of buffers plus up to two 64 MiB resolve textures per pool)
/// do not bound the sum when many `PhoenixV16Msaa` placements are live,
/// so admission to any pool additionally reserves against this counter.
pub const MAX_GLOBAL_POOLED_STAGING_BYTES: u64 = 256 * 1024 * 1024;

/// Live idle pooled staging bytes: added only when an object is actually
/// pushed into a pool, subtracted when it leaves (checkout, eviction,
/// purge, or pool drop). Objects checked out for use are not counted.
static GLOBAL_POOLED_STAGING_BYTES: AtomicU64 = AtomicU64::new(0);

/// Snapshot of the process-global live pooled staging bytes.
#[must_use]
pub fn global_pooled_staging_bytes() -> u64 {
    GLOBAL_POOLED_STAGING_BYTES.load(Ordering::Relaxed)
}

/// Whether `incoming` bytes fit under the global budget given the
/// currently counted bytes. Pure, for unit tests.
fn global_pooled_admits(current: u64, incoming: u64) -> bool {
    current
        .checked_add(incoming)
        .is_some_and(|total| total <= MAX_GLOBAL_POOLED_STAGING_BYTES)
}

/// Atomically reserve `bytes` against the global budget. On failure the
/// counter is unchanged.
fn try_reserve_global_pooled(bytes: u64) -> bool {
    if bytes == 0 {
        return true;
    }
    let mut current = GLOBAL_POOLED_STAGING_BYTES.load(Ordering::Relaxed);
    loop {
        if !global_pooled_admits(current, bytes) {
            return false;
        }
        match GLOBAL_POOLED_STAGING_BYTES.compare_exchange_weak(
            current,
            current + bytes,
            Ordering::AcqRel,
            Ordering::Relaxed,
        ) {
            Ok(_) => return true,
            Err(actual) => current = actual,
        }
    }
}

/// Release a previous reservation. Saturating, so a bookkeeping bug can
/// under-count towards zero but never wrap the counter up to `u64::MAX`.
fn release_global_pooled(bytes: u64) {
    if bytes == 0 {
        return;
    }
    let _ =
        GLOBAL_POOLED_STAGING_BYTES.try_update(Ordering::AcqRel, Ordering::Relaxed, |current| {
            Some(current.saturating_sub(bytes))
        });
}

fn pooled_bytes_u64(bytes: usize) -> u64 {
    u64::try_from(bytes).unwrap_or(u64::MAX)
}

/// How many oldest-first pooled buffers (sizes in insertion order) a
/// return of `incoming_bytes` must evict: zero below the high-water
/// marks, otherwise enough that the pool including the incoming buffer
/// sits at or below the low-water marks. Pure, for unit tests.
fn staging_buffer_eviction_count(sizes_oldest_first: &[usize], incoming_bytes: usize) -> usize {
    let current_bytes: usize = sizes_oldest_first.iter().sum();
    let over_high_water = sizes_oldest_first.len() >= MAX_POOLED_STAGING_BUFFERS
        || current_bytes.saturating_add(incoming_bytes) > MAX_POOLED_STAGING_BYTES;
    if !over_high_water {
        return 0;
    }
    let mut count = 0;
    let mut entries = sizes_oldest_first.len();
    let mut bytes = current_bytes;
    for &size in sizes_oldest_first {
        if entries < LOW_POOLED_STAGING_BUFFERS
            && bytes.saturating_add(incoming_bytes) <= LOW_POOLED_STAGING_BYTES
        {
            break;
        }
        count += 1;
        entries -= 1;
        bytes = bytes.saturating_sub(size);
    }
    count
}

/// Index of the pooled buffer a checkout of `byte_len` takes: the
/// smallest pooled buffer on the same device whose length covers
/// `byte_len` (best fit, so a buffer returned at the largest extent seen
/// so far serves smaller later readbacks/uploads instead of forcing a
/// fresh allocation), earliest on ties, or `None` when no pooled buffer
/// on that device is large enough. Entries are `(device_id, byte_len)`
/// in pool order. Pure, for unit tests.
fn staging_buffer_checkout_index(
    entries: impl Iterator<Item = (u64, usize)>,
    device_id: u64,
    byte_len: usize,
) -> Option<usize> {
    entries
        .enumerate()
        .filter(|(_, (entry_device, entry_len))| {
            *entry_device == device_id && *entry_len >= byte_len
        })
        .min_by_key(|(_, (_, entry_len))| *entry_len)
        .map(|(index, _)| index)
}

/// Indices (oldest-first extents) a pooled-texture return must evict
/// when the pool is at its cap: oldest non-pinned textures until one
/// pooled texture (the low-water mark) remains for the incoming one
/// to join, or none when every pooled texture is pinned. With a
/// two-entry cap a deeper flush would only discard a warm resolve
/// texture without buying a longer eviction-free run. Pure, for unit
/// tests.
fn staging_texture_eviction_indices(extents_oldest_first: &[(usize, usize)]) -> Vec<usize> {
    if extents_oldest_first.len() < MAX_POOLED_STAGING_TEXTURES {
        return Vec::new();
    }
    let mut indices = Vec::new();
    let mut remaining = extents_oldest_first.len();
    for (index, &(width, height)) in extents_oldest_first.iter().enumerate() {
        if remaining <= LOW_POOLED_STAGING_TEXTURES {
            break;
        }
        if pooled_staging_texture_is_pinned(width, height) {
            continue;
        }
        indices.push(index);
        remaining -= 1;
    }
    indices
}

/// Set a pooled staging buffer's purgeable state, guarded on the selector
/// (present on every device that vends `MTLBuffer`; the guard keeps a
/// hypothetical runtime without it from aborting on `msg_send`).
/// `MTLBuffer: MTLResource`, so the generated `setPurgeableState:` binding
/// is reached through the `MTLResource` trait in scope above.
fn set_pooled_buffer_purgeable(buffer: &ProtocolObject<dyn MTLBuffer>, state: MTLPurgeableState) {
    if buffer.respondsToSelector(sel!(setPurgeableState:)) {
        let _ = buffer.setPurgeableState(state);
    }
}

/// Texture counterpart of [`set_pooled_buffer_purgeable`]
/// (`MTLTexture: MTLResource` likewise).
fn set_pooled_texture_purgeable(
    texture: &ProtocolObject<dyn MTLTexture>,
    state: MTLPurgeableState,
) {
    if texture.respondsToSelector(sel!(setPurgeableState:)) {
        let _ = texture.setPurgeableState(state);
    }
}

struct PooledStagingBuffer {
    device_id: u64,
    /// Counted size (`MTLBuffer::length` at return); the exact amount
    /// added to the global counter for this entry, subtracted once on
    /// exit, so global accounting never re-derives it after removal.
    bytes: usize,
    buffer: SendSync<Retained<ProtocolObject<dyn MTLBuffer>>>,
}

struct PooledStagingTexture {
    device_id: u64,
    width: usize,
    height: usize,
    /// `width * height * 4` (the pooled resolve textures are single-mip
    /// RGBA8), checked at return and likewise added/subtracted exactly once.
    bytes: usize,
    texture: SendSync<Retained<ProtocolObject<dyn MTLTexture>>>,
}

/// Idle standalone (`newBufferWithLength`/texture, non-heap) staging objects.
///
/// An object is returned to the pool only after the command buffer that used
/// it completed (`complete_command`), so no pooled object is ever aliased by
/// in-flight GPU work; every error path drops its checkout unpooled, exactly
/// as before this pool existed. Reuse is keyed by creating device and
/// smallest sufficient size (buffers, see
/// [`staging_buffer_checkout_index`]) or exact extent (textures): a
/// `NativeCompute` on another device always misses. Buffers live in the
/// process-global pool (`GLOBAL_STAGING_BUFFER_POOL`) so a staging buffer
/// returned by one placement serves later calls on any other placement on
/// the same device; resolve textures stay pooled per placement. Contents
/// are fully overwritten before reuse is read back:
/// uploads rewrite every tight row byte, readbacks read only blit-written
/// rows, and resolves overwrite every texel before `getBytes`.
///
/// Purgeable state mirrors idleness: an admitted idle buffer is marked
/// `Empty` on return (its contents are provably rewrite-before-read above,
/// and returns happen only after completion and CPU copy-out) and an idle
/// texture `Volatile`; checkout marks the object `NonVolatile` before the
/// caller touches it, so the system may reclaim idle pooled memory under
/// pressure without ever discarding bytes a live operation will read.
///
/// Accounting invariant: `buffer_bytes`/`texture_bytes` are the sums of
/// the `bytes` fields of the entries actually in `buffers`/`textures`,
/// and every entry in those vectors has exactly one outstanding
/// reservation in `GLOBAL_POOLED_STAGING_BYTES`. Each exit path
/// (checkout, hysteresis/global eviction, purge, pool drop) removes the
/// entry, updates the local sums, and releases that one reservation;
/// returns that are refused reserve nothing.
#[derive(Default)]
struct PhoenixStagingPool {
    buffers: Vec<PooledStagingBuffer>,
    buffer_bytes: usize,
    textures: Vec<PooledStagingTexture>,
    texture_bytes: usize,
}

/// Process-global idle staging-buffer pool, shared by every
/// [`PhoenixV16Msaa`] placement (its texture side stays empty; resolve
/// textures are pooled per placement in `PhoenixV16Msaa::staging_pool`).
/// Buffer checkout is best-fit by length on the creating device (see
/// [`staging_buffer_checkout_index`]), so the pool is effectively sized
/// by the largest extent returned so far and smaller later calls reuse
/// it instead of allocating. The pool lock is held only for the
/// checkout/return push-pop, never across GPU work or completion, and a
/// buffer is returned only after its command buffer completed (see
/// [`PhoenixStagingPool`]), so no pooled buffer is ever aliased by
/// in-flight GPU work. Entries carry their one global-budget reservation
/// exactly as per-placement buffers did.
static GLOBAL_STAGING_BUFFER_POOL: Mutex<PhoenixStagingPool> = Mutex::new(PhoenixStagingPool {
    buffers: Vec::new(),
    buffer_bytes: 0,
    textures: Vec::new(),
    texture_bytes: 0,
});

fn lock_global_staging_buffers() -> MutexGuard<'static, PhoenixStagingPool> {
    GLOBAL_STAGING_BUFFER_POOL
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
}

/// Drop every idle buffer in the process-global staging-buffer pool,
/// releasing its bytes against the process-global pooled-staging budget.
/// Intended as a memory-pressure hook; it needs no [`PhoenixV16Msaa`]
/// placement. Buffers checked out by an in-flight staging operation are
/// not in the pool and are unaffected, and contents are rewritten before
/// any reuse, so purging is semantics-preserving. Use
/// [`PhoenixV16Msaa::purge_staging_pool`] to also purge one placement's
/// own resolve-texture pool.
pub fn purge_staging_pool() {
    lock_global_staging_buffers().purge();
}

impl PhoenixStagingPool {
    /// Bytes currently held idle by this pool.
    fn pooled_bytes(&self) -> u64 {
        pooled_bytes_u64(self.buffer_bytes).saturating_add(pooled_bytes_u64(self.texture_bytes))
    }

    /// Drop every idle pooled buffer and texture, releasing their global
    /// reservations after the objects are dropped. Checked-out objects
    /// are not in the pool and are unaffected. Callable under memory
    /// pressure via `PhoenixV16Msaa::purge_staging_pool`.
    fn purge(&mut self) {
        let buffers = std::mem::take(&mut self.buffers);
        let textures = std::mem::take(&mut self.textures);
        let freed_buffers: u64 = buffers
            .iter()
            .map(|entry| pooled_bytes_u64(entry.bytes))
            .fold(0_u64, u64::saturating_add);
        let freed_textures: u64 = textures
            .iter()
            .map(|entry| pooled_bytes_u64(entry.bytes))
            .fold(0_u64, u64::saturating_add);
        self.buffer_bytes = 0;
        self.texture_bytes = 0;
        drop(buffers);
        drop(textures);
        release_global_pooled(freed_buffers.saturating_add(freed_textures));
    }

    /// Remove the oldest pooled buffer, if any, releasing its reservation
    /// after the object drops. Returns the freed byte count.
    fn evict_oldest_buffer(&mut self) -> Option<u64> {
        if self.buffers.is_empty() {
            return None;
        }
        let evicted = self.buffers.remove(0);
        self.buffer_bytes = self.buffer_bytes.saturating_sub(evicted.bytes);
        let bytes = pooled_bytes_u64(evicted.bytes);
        drop(evicted);
        release_global_pooled(bytes);
        Some(bytes)
    }

    /// Remove the oldest non-pinned pooled texture, if any, releasing its
    /// reservation after the object drops. Returns the freed byte count.
    fn evict_oldest_unpinned_texture(&mut self) -> Option<u64> {
        let index = self
            .textures
            .iter()
            .position(|entry| !pooled_staging_texture_is_pinned(entry.width, entry.height))?;
        let evicted = self.textures.remove(index);
        self.texture_bytes = self.texture_bytes.saturating_sub(evicted.bytes);
        let bytes = pooled_bytes_u64(evicted.bytes);
        drop(evicted);
        release_global_pooled(bytes);
        Some(bytes)
    }

    /// Reserve `incoming` against the global budget, evicting this pool's
    /// own idle entries (oldest buffers first, then oldest non-pinned
    /// textures) only when that alone makes the return fit. When this
    /// pool cannot free enough, nothing is evicted and the caller drops
    /// the incoming object unpooled; idle entries of *other* pools are
    /// never touched from here (the pools share no registry).
    fn reserve_global_or_evict_own(&mut self, incoming: u64) -> bool {
        if try_reserve_global_pooled(incoming) {
            return true;
        }
        if incoming > MAX_GLOBAL_POOLED_STAGING_BYTES {
            return false;
        }
        let deficit = global_pooled_staging_bytes()
            .saturating_add(incoming)
            .saturating_sub(MAX_GLOBAL_POOLED_STAGING_BYTES);
        if deficit == 0 {
            return try_reserve_global_pooled(incoming);
        }
        let evictable_textures: u64 = self
            .textures
            .iter()
            .filter(|entry| !pooled_staging_texture_is_pinned(entry.width, entry.height))
            .map(|entry| pooled_bytes_u64(entry.bytes))
            .fold(0_u64, u64::saturating_add);
        let evictable = pooled_bytes_u64(self.buffer_bytes).saturating_add(evictable_textures);
        if evictable < deficit {
            return false;
        }
        let mut freed = 0_u64;
        while freed < deficit {
            let step = match self.evict_oldest_buffer() {
                Some(bytes) => Some(bytes),
                None => self.evict_oldest_unpinned_texture(),
            };
            match step {
                Some(bytes) => freed = freed.saturating_add(bytes),
                None => break,
            }
        }
        freed >= deficit && try_reserve_global_pooled(incoming)
    }

    fn take_buffer(
        &mut self,
        device_id: u64,
        byte_len: usize,
    ) -> Option<Retained<ProtocolObject<dyn MTLBuffer>>> {
        // Best fit: the smallest pooled buffer on this device covering
        // `byte_len` (`entry.bytes` is the buffer length recorded at
        // return). Reusing an oversized buffer is safe: upload and
        // readback callers only touch the first `byte_len` bytes through
        // their row strides, and the whole buffer returns to the pool
        // afterwards at its original length.
        let index = staging_buffer_checkout_index(
            self.buffers
                .iter()
                .map(|entry| (entry.device_id, entry.bytes)),
            device_id,
            byte_len,
        )?;
        let entry = self.buffers.swap_remove(index);
        self.buffer_bytes = self.buffer_bytes.saturating_sub(entry.bytes);
        release_global_pooled(pooled_bytes_u64(entry.bytes));
        // Checkout: re-materialize before the caller writes (upload) or
        // blit-writes (readback) the buffer; `Empty` contents discarded at
        // return are never read (see the pool doc).
        set_pooled_buffer_purgeable(&entry.buffer.0, MTLPurgeableState::NonVolatile);
        Some(entry.buffer.0)
    }

    fn put_buffer(&mut self, device_id: u64, buffer: Retained<ProtocolObject<dyn MTLBuffer>>) {
        let byte_len = buffer.length();
        if byte_len > MAX_POOLED_STAGING_BYTES {
            return;
        }
        // Hysteresis batch eviction (see the low-water constants):
        // below the high-water marks nothing is evicted; at them the
        // oldest pooled buffers drop down to the low-water marks so
        // this and the next returns are accepted without flapping.
        // Pooled buffers are idle by construction, so an evicted
        // buffer was never in flight or sampled.
        let sizes: Vec<usize> = self.buffers.iter().map(|entry| entry.bytes).collect();
        for _ in 0..staging_buffer_eviction_count(&sizes, byte_len) {
            self.evict_oldest_buffer();
        }
        if self.buffers.len() >= MAX_POOLED_STAGING_BUFFERS
            || byte_len > MAX_POOLED_STAGING_BYTES.saturating_sub(self.buffer_bytes)
        {
            return;
        }
        // Global budget: reserve last, immediately before the push that
        // makes the entry pooled. A refusal drops `buffer` unpooled and
        // reserves nothing.
        if !self.reserve_global_or_evict_own(pooled_bytes_u64(byte_len)) {
            return;
        }
        // Return path, admitted only: mark `Empty` (discard contents now,
        // the strongest reclaim) rather than merely `Volatile`. Safe
        // because every caller returns the buffer only after its command
        // buffer completed and any CPU copy-out finished, and every reuse
        // rewrites the bytes it reads before reading them (uploads rewrite
        // every tight row byte; readbacks read only blit-written rows).
        set_pooled_buffer_purgeable(&buffer, MTLPurgeableState::Empty);
        self.buffer_bytes += byte_len;
        self.buffers.push(PooledStagingBuffer {
            device_id,
            bytes: byte_len,
            buffer: SendSync(buffer),
        });
    }

    fn take_texture(
        &mut self,
        device_id: u64,
        width: usize,
        height: usize,
    ) -> Option<Retained<ProtocolObject<dyn MTLTexture>>> {
        let index = self.textures.iter().position(|entry| {
            entry.device_id == device_id && entry.width == width && entry.height == height
        })?;
        let entry = self.textures.swap_remove(index);
        self.texture_bytes = self.texture_bytes.saturating_sub(entry.bytes);
        release_global_pooled(pooled_bytes_u64(entry.bytes));
        // Checkout: protect before the resolve pass renders into the
        // texture; its previous contents were already read out by the
        // returning call and are overwritten texel-for-texel on reuse.
        set_pooled_texture_purgeable(&entry.texture.0, MTLPurgeableState::NonVolatile);
        Some(entry.texture.0)
    }

    fn put_texture(
        &mut self,
        device_id: u64,
        width: usize,
        height: usize,
        texture: Retained<ProtocolObject<dyn MTLTexture>>,
    ) {
        // Checked before any eviction: an uncountable return evicts nothing.
        let Some(byte_len) = width
            .checked_mul(height)
            .and_then(|pixels| pixels.checked_mul(4))
        else {
            return;
        };
        if pooled_bytes_u64(byte_len) > MAX_GLOBAL_POOLED_STAGING_BYTES {
            return;
        }
        if self.textures.len() >= MAX_POOLED_STAGING_TEXTURES {
            // At the cap: evict oldest-first down to the low-water
            // mark (skipping pinned at-most-256x256 textures), or drop
            // the incoming texture when every pooled one is pinned.
            // Pooled textures are idle by construction — returned only
            // after completion, removed on checkout — so none is
            // sampled or in flight.
            let extents: Vec<(usize, usize)> = self
                .textures
                .iter()
                .map(|entry| (entry.width, entry.height))
                .collect();
            let indices = staging_texture_eviction_indices(&extents);
            if indices.is_empty() {
                return;
            }
            for index in indices.iter().rev() {
                let evicted = self.textures.remove(*index);
                self.texture_bytes = self.texture_bytes.saturating_sub(evicted.bytes);
                let bytes = pooled_bytes_u64(evicted.bytes);
                drop(evicted);
                release_global_pooled(bytes);
            }
            if self.textures.len() >= MAX_POOLED_STAGING_TEXTURES {
                return;
            }
        }
        if !self.reserve_global_or_evict_own(pooled_bytes_u64(byte_len)) {
            return;
        }
        // Return path, admitted only: `Volatile` (discardable under
        // pressure), not `Empty` — the conservative choice for a GPU-
        // written result. Safe because the resolve's pixels were copied
        // out via `getBytes` before return and the next resolve overwrites
        // every texel (`StoreAndMultisampleResolve`) before reading.
        set_pooled_texture_purgeable(&texture, MTLPurgeableState::Volatile);
        self.texture_bytes += byte_len;
        self.textures.push(PooledStagingTexture {
            device_id,
            width,
            height,
            bytes: byte_len,
            texture: SendSync(texture),
        });
    }
}

impl Drop for PhoenixStagingPool {
    fn drop(&mut self) {
        // Release exactly the reservations of the entries still pooled at
        // drop (entries already checked out, evicted, or purged released
        // theirs on exit and are no longer in these vectors), after those
        // objects have dropped. Without this, dropping a
        // `PhoenixV16Msaa` would leak its pooled bytes against the global
        // budget for the life of the process.
        let buffers = std::mem::take(&mut self.buffers);
        let textures = std::mem::take(&mut self.textures);
        let freed_buffers: u64 = buffers
            .iter()
            .map(|entry| pooled_bytes_u64(entry.bytes))
            .fold(0_u64, u64::saturating_add);
        let freed_textures: u64 = textures
            .iter()
            .map(|entry| pooled_bytes_u64(entry.bytes))
            .fold(0_u64, u64::saturating_add);
        self.buffer_bytes = 0;
        self.texture_bytes = 0;
        drop(buffers);
        drop(textures);
        release_global_pooled(freed_buffers.saturating_add(freed_textures));
    }
}

impl PhoenixV16Msaa {
    /// The retained native texture (for in-place rendering into it).
    pub fn texture(&self) -> &Retained<ProtocolObject<dyn MTLTexture>> {
        &self._texture.0
    }

    pub fn aliases(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.heap, &other.heap)
    }
    /// Direct retained color draws require exclusive heap ownership, just
    /// like the CPU upload and readback paths.
    ///
    /// Only the non-sRGB formats are accepted: the paired read-back and
    /// upload paths (`phoenix_v370_read_color`, `phoenix_v370_write_bgra`)
    /// are byte-exact containers, so a DXGI 29 `_sRGB` placement is
    /// refused here rather than silently reinterpreted.
    pub fn checked_color_target(
        &self,
    ) -> Result<&Retained<ProtocolObject<dyn MTLTexture>>, MetalError> {
        let texture = self.texture();
        if Arc::strong_count(&self.heap) != 1
            || texture.sampleCount() != 1
            || !matches!(
                texture.pixelFormat(),
                MTLPixelFormat::BGRA8Unorm | MTLPixelFormat::RGBA8Unorm
            )
            || !(1..=4096).contains(&texture.width())
            || !(1..=4096).contains(&texture.height())
        {
            return Err(MetalError::new("retained color", "shape, format or alias"));
        }
        Ok(texture)
    }

    fn take_staging_buffer(
        &self,
        device_id: u64,
        byte_len: usize,
    ) -> Option<Retained<ProtocolObject<dyn MTLBuffer>>> {
        // Buffers are pooled process-globally (see
        // `GLOBAL_STAGING_BUFFER_POOL`), not per placement, so a buffer
        // returned by any placement serves the next checkout on this
        // device; `self` only identifies the caller's placement.
        let _ = self;
        lock_global_staging_buffers().take_buffer(device_id, byte_len)
    }

    /// Return a staging buffer whose command buffer has completed to the
    /// process-global buffer pool. The pool lock is held only for the
    /// push, never across GPU work or completion.
    fn put_staging_buffer(&self, device_id: u64, buffer: Retained<ProtocolObject<dyn MTLBuffer>>) {
        let _ = self;
        lock_global_staging_buffers().put_buffer(device_id, buffer);
    }

    fn take_staging_texture(
        &self,
        device_id: u64,
        width: usize,
        height: usize,
    ) -> Option<Retained<ProtocolObject<dyn MTLTexture>>> {
        self.staging_pool
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take_texture(device_id, width, height)
    }

    fn put_staging_texture(
        &self,
        device_id: u64,
        width: usize,
        height: usize,
        texture: Retained<ProtocolObject<dyn MTLTexture>>,
    ) {
        self.staging_pool
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .put_texture(device_id, width, height, texture);
    }

    /// Drop every idle pooled staging object reachable from this
    /// placement: its own pooled resolve textures and every idle buffer
    /// in the process-global buffer pool, releasing their bytes against
    /// the process-global pooled-staging budget. Intended as the
    /// memory-pressure hook for these pools: objects checked out by an
    /// in-flight staging operation are not in a pool and are unaffected.
    /// Contents are rewritten before any reuse, so purging is
    /// semantics-preserving. The two locks are taken sequentially, never
    /// held together.
    pub fn purge_staging_pool(&self) {
        self.staging_pool
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .purge();
        // The free function is the process-global buffer pool's purge.
        purge_staging_pool();
    }

    /// Idle pooled staging bytes attributable to this placement: its own
    /// pooled resolve textures plus the process-global idle buffer pool.
    #[must_use]
    pub fn staging_pool_bytes(&self) -> u64 {
        let own = self
            .staging_pool
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .pooled_bytes();
        own.saturating_add(lock_global_staging_buffers().pooled_bytes())
    }

    pub(crate) fn phoenix_v368_depth_texture(
        &self,
    ) -> Result<&ProtocolObject<dyn MTLTexture>, MetalError> {
        let t = &self._texture.0;
        if Arc::strong_count(&self.heap) != 1
            || t.sampleCount() != 1
            || t.pixelFormat() != MTLPixelFormat::Depth32Float_Stencil8
        {
            return Err(MetalError::new("V36.8 depth", "invalid retained DSV"));
        }
        Ok(t)
    }

    /// Stencil-only view of this retained depth-stencil texture:
    /// an `X32_Stencil8` texture view sharing the same storage, swizzled
    /// so a sample reads `(0, stencil, 0, 1)` — component 1 (green) is
    /// the stencil value, matching the DXGI `X32_TYPELESS_G8X24_UINT`
    /// (22) / `X24_TYPELESS_G8_UINT` (47) stencil SRV semantics and the
    /// loader's CPU expansion. View-only: the view is never written
    /// through this API (no stencil twin/UAV support). Refuses loudly
    /// when the retained texture is not a sole-owner single-sample
    /// `Depth32Float_Stencil8` texture, or when Metal returns nil for
    /// the view on this device.
    pub fn phoenix_v368_stencil_view(
        &self,
    ) -> Result<Retained<ProtocolObject<dyn MTLTexture>>, MetalError> {
        let texture = self.phoenix_v368_depth_texture()?;
        let swizzle =
            phoenix_stencil_view_plan(texture.pixelFormat(), MTLPixelFormat::X32_Stencil8)?;
        // SAFETY: level and slice ranges are exactly `(0, 1)`, inside
        // this live single-sample 2D texture, and the view shares its
        // storage without outliving it (the caller retains `self`).
        let view = unsafe {
            texture.newTextureViewWithPixelFormat_textureType_levels_slices_swizzle(
                MTLPixelFormat::X32_Stencil8,
                objc2_metal::MTLTextureType::Type2D,
                NSRange::new(0, 1),
                NSRange::new(0, 1),
                swizzle,
            )
        }
        .ok_or_else(|| {
            MetalError::new(
                "V36.8 stencil view",
                "Metal returned nil for an X32_Stencil8 view of a Depth32Float_Stencil8 texture; the stencil SRV cannot be created on this device",
            )
        })?;
        Ok(view)
    }

    /// `R8Uint` view of this depth-stencil texture as a stencil read:
    /// always refused, before any Metal view call. Metal does not
    /// expose the stencil plane (bits 32..40 of a
    /// `Depth32Float_Stencil8` texel) through an `R8Uint` view:
    /// creating that view is rejected as incompatible (on the measured
    /// host it aborts validation rather than returning nil). Use
    /// [`Self::phoenix_v368_stencil_view`] instead. The refusal is
    /// returned, never faked with a depth read.
    pub fn phoenix_v368_r8uint_stencil_view(
        &self,
    ) -> Result<Retained<ProtocolObject<dyn MTLTexture>>, MetalError> {
        let texture = self.phoenix_v368_depth_texture()?;
        match phoenix_stencil_view_plan(texture.pixelFormat(), MTLPixelFormat::R8Uint) {
            Ok(_) => Err(MetalError::new(
                "V36.8 stencil view",
                "R8Uint stencil view unexpectedly planned; refusing to guess",
            )),
            Err(error) => Err(error),
        }
    }

    /// Plain (unswizzled) `X32_Stencil8` view for WRITES through the
    /// stencil plane. Hardware-probed 2026-12-14 (ignored
    /// `stencil_uav_write_probe_on_hardware`): writing
    /// `uint4(0xCD, 0, 0, 1)` as `texture2d<uint, access::write>` at
    /// texel (0,0) of a 0xAB-cleared `Depth32Float_Stencil8` parent
    /// read back `(205, 0, 0, 1)` through this same plain view, so the
    /// write channel is red with NO swizzle. The sampling swizzle
    /// ([`phoenix_stencil_view_swizzle`], `(0, stencil, 0, 1)`) is a
    /// read transform and is deliberately not applied here: writing
    /// through a swizzled view is unprobed and is not guessed at.
    /// Direct writes are therefore possible and no R8Uint stencil twin
    /// (nor barrier sync against one) is created. Refuses loudly when
    /// the retained texture is not a sole-owner single-sample
    /// `Depth32Float_Stencil8`, or when Metal returns nil.
    pub fn phoenix_v368_stencil_uav_view(
        &self,
    ) -> Result<Retained<ProtocolObject<dyn MTLTexture>>, MetalError> {
        let texture = self.phoenix_v368_depth_texture()?;
        // Same live single-sample 2D texture as the SRV view; the
        // caller retains `self`, so the view cannot outlive storage.
        texture.newTextureViewWithPixelFormat(MTLPixelFormat::X32_Stencil8)
            .ok_or_else(|| {
                MetalError::new(
                    "V36.8 stencil UAV view",
                    "Metal returned nil for a plain X32_Stencil8 view of a Depth32Float_Stencil8 texture; stencil UAV writes cannot be created on this device",
                )
            })
    }
}

/// Swizzle for an `X32_Stencil8` stencil view: the sampled result is
/// `(0, stencil, 0, 1)`, i.e. green (component 1) carries the stencil
/// value, as DXGI stencil-plane SRVs (`X32_TYPELESS_G8X24_UINT` (22),
/// `X24_TYPELESS_G8_UINT` (47)) specify. The stencil lives in the
/// view's *red* source channel — measured on hardware (see the
/// ignored `stencil_view_samples_stencil_on_hardware` test: a stencil
/// clear of 0xAB reads back as uint `(171, 0, 0, 1)` through the plain
/// view) — so this swizzle is `(Zero, Red, Zero, One)`, not
/// `(Zero, Green, Zero, One)`. Note the sampled float bits are the raw
/// stencil byte, not a normalized `stencil / 255`: an `X32_Stencil8`
/// view is an integer-typed source, and float-typed shader access
/// would need the loader's RGBA8 expansion instead.
#[must_use]
pub fn phoenix_stencil_view_swizzle() -> MTLTextureSwizzleChannels {
    MTLTextureSwizzleChannels {
        red: MTLTextureSwizzle::Zero,
        green: MTLTextureSwizzle::Red,
        blue: MTLTextureSwizzle::Zero,
        alpha: MTLTextureSwizzle::One,
    }
}

/// Plan a stencil-plane view of a depth-stencil texture. Pure, for
/// unit tests: the only supported pairing is a
/// `Depth32Float_Stencil8` parent viewed as `X32_Stencil8`, returning
/// [`phoenix_stencil_view_swizzle`]. An `R8Uint` view of the
/// depth-stencil parent is refused with the exact reason (Metal does
/// not map the stencil bits through an `R8Uint` view); every other
/// parent/view pairing is refused by name.
pub fn phoenix_stencil_view_plan(
    parent: MTLPixelFormat,
    view: MTLPixelFormat,
) -> Result<MTLTextureSwizzleChannels, MetalError> {
    if parent == MTLPixelFormat::Depth32Float_Stencil8 && view == MTLPixelFormat::X32_Stencil8 {
        return Ok(phoenix_stencil_view_swizzle());
    }
    if parent == MTLPixelFormat::Depth32Float_Stencil8 && view == MTLPixelFormat::R8Uint {
        return Err(MetalError::new(
            "V36.8 stencil view",
            "Metal does not expose the stencil plane of a Depth32Float_Stencil8 texture as R8Uint: creating an R8Uint view of a Depth32Float_Stencil8 texture is rejected as an incompatible texture view (measured on this host: Metal aborts validation with 'source texture pixelFormat (Depth32Float_Stencil8) not compatible with texture view pixelFormat (R8Uint)'), so stencil bits 32..40 cannot be read that way; use an X32_Stencil8 view with swizzle (0, stencil, 0, 1) instead",
        ));
    }
    Err(MetalError::new(
        "V36.8 stencil view",
        format!(
            "unsupported stencil view pairing: parent pixel format {:?} viewed as {:?}; only Depth32Float_Stencil8 viewed as X32_Stencil8 is supported",
            parent, view
        ),
    ))
}

/// Refusal for placing a stencil-plane view format (DXGI 22
/// `X32_TYPELESS_G8X24_UINT` / 47 `X24_TYPELESS_G8_UINT`) as a
/// standalone texture's own format in
/// [`NativeCompute::phoenix_v370_place_typed`], mirroring the
/// reference implementation's `TextureInfo::desc` refusal
/// (ScarlettMac #67). `depth == true` is the DXGI 20
/// `D32_FLOAT_S8X24_UINT` placement and is never refused here; every
/// non-depth-stencil format passes unchanged (`None`).
#[must_use]
pub fn phoenix_standalone_stencil_placement_refusal(
    format: u32,
    depth: bool,
) -> Option<&'static str> {
    if depth {
        return None;
    }
    match format {
        22 => Some(
            "X32_TYPELESS_G8X24_UINT (22) is a stencil-plane view format only and cannot be placed as a standalone texture; place an R32G8X24_TYPELESS (19) / D32_FLOAT_S8X24_UINT (20) depth-stencil texture and view its stencil plane as X32_Stencil8",
        ),
        47 => Some(
            "X24_TYPELESS_G8_UINT (47) is a stencil-plane view format only and cannot be placed as a standalone texture; place a D24_UNORM_S8_UINT (45) depth-stencil texture and view its stencil plane instead",
        ),
        _ => None,
    }
}

/// Packed-texel byte offset of the stencil byte for a stencil-plane
/// view format: DXGI 22 (`X32_TYPELESS_G8X24_UINT`, stencil at byte 4
/// of each 8-byte texel) and DXGI 47 (`X24_TYPELESS_G8_UINT`, stencil
/// at byte 3 of each 4-byte texel) — the same layouts
/// `TextureFormat::stencil_plane_layout` / the CPU
/// `decode_stencil_view_rgba8` use in the loader. Pure, for unit tests.
#[must_use]
pub fn phoenix_stencil_shadow_offset(format: u32, texel: usize) -> Option<usize> {
    match format {
        22 => texel.checked_mul(8)?.checked_add(4),
        47 => texel.checked_mul(4)?.checked_add(3),
        _ => None,
    }
}

/// Apply stencil UAV writes `(texel_index, stencil_byte)` to a CPU
/// shadow of packed depth-stencil texels: every write's stencil byte
/// lands at [`phoenix_stencil_shadow_offset`] and no other byte moves
/// (depth bytes are never touched). The whole batch is validated
/// before any byte is written — an out-of-bounds texel or a
/// non-stencil-plane format refuses with the shadow unchanged, never
/// a partial apply. Returns the number of writes applied; the loader
/// caller bumps its guest-write epoch for the resource when this
/// returns `Ok(n > 0)` (the epoch lives loader-side, not in this
/// crate). Pure, for unit tests.
pub fn phoenix_apply_stencil_shadow_writes(
    shadow: &mut [u8],
    format: u32,
    writes: &[(usize, u8)],
) -> Result<usize, MetalError> {
    let mut offsets = Vec::with_capacity(writes.len());
    for &(texel, _) in writes {
        let offset = phoenix_stencil_shadow_offset(format, texel).ok_or_else(|| {
            MetalError::new(
                "V36.8 stencil shadow",
                format!(
                    "format {format} is not a stencil-plane format (22/47); cannot sync stencil UAV writes into a CPU shadow"
                ),
            )
        })?;
        if offset >= shadow.len() {
            return Err(MetalError::new(
                "V36.8 stencil shadow",
                format!(
                    "stencil texel {texel} byte offset {offset} is outside the {}-byte shadow; no writes applied",
                    shadow.len()
                ),
            ));
        }
        offsets.push(offset);
    }
    for (&offset, &(_, byte)) in offsets.iter().zip(writes.iter()) {
        shadow[offset] = byte;
    }
    Ok(writes.len())
}
impl NativeCompute {
    pub fn phoenix_v16_place_msaa(
        &self,
        width: usize,
        height: usize,
        samples: usize,
        depth: bool,
        bytes: usize,
        alias: Option<&PhoenixV16Msaa>,
    ) -> Result<PhoenixV16Msaa, MetalError> {
        self.phoenix_v370_place_typed(
            width,
            height,
            samples,
            depth,
            bytes,
            alias,
            if depth {
                20
            } else if samples == 1 {
                65
            } else {
                28
            },
            1,
        )
    }
    pub fn phoenix_v370_place_typed(
        &self,
        width: usize,
        height: usize,
        samples: usize,
        depth: bool,
        bytes: usize,
        alias: Option<&PhoenixV16Msaa>,
        format: u32,
        mip_levels: usize,
    ) -> Result<PhoenixV16Msaa, MetalError> {
        // PHOENIX_V70_PLACED_FMT10: single-sample R16G16B16A16_FLOAT (DXGI 10)
        // placed color textures, observed from the guest warmup.
        // PHOENIX_V70_FMT26_STORAGE: DXGI 26 is R11G11B10_FLOAT (verified
        // against Microsoft dxgiformat.h; 67 is R9G9B9E5_SHAREDEXP). Metal
        // has no R11G11B10 equivalent, so fmt26 placements keep their raw
        // 4-byte texels in R32Uint storage; float unpack on sampling is a
        // separate classified gap. Format identity stays 26 in the loader.
        // PHOENIX_V77_FMT34_PLACED: DXGI 34 is R16G16_FLOAT (Microsoft
        // dxgiformat.h), 4 bytes/texel; Metal RG16Float is the exact
        // equivalent. The guest creates a 256x256 single-sample RT of this
        // format during warmup and traps on the resulting DXGI_ERROR_-
        // INVALID_CALL if placement refuses it (run 49 witness).
        // COLOR CONTRACT (canonical statement in presentation.rs): the
        // 8-bit color mappings below keep DXGI semantics and are
        // sampler-visible, so they are documented here and not changed:
        // DXGI 28 (the `_` fallback) -> RGBA8Unorm linear identity;
        // DXGI 29 -> RGBA8Unorm_sRGB (hardware decodes on sample,
        // encodes on write); DXGI 87 -> BGRA8Unorm linear; DXGI 91 is
        // not placeable here at all (refused by the match below).
        // DXGI 65 (A8_UNORM) is special-cased to R8Unorm storage further
        // down: the byte is identical, but it reads back through the R
        // channel (`phoenix_v369_read_alpha`), not alpha — a classified
        // storage reinterpretation, unlike the 28/29 distinction.
        // Stencil-plane view formats (22/47) are refused by name as a
        // standalone texture's own format before the generic whitelist
        // below, mirroring the reference `TextureInfo::desc` refusal.
        if let Some(reason) = phoenix_standalone_stencil_placement_refusal(format, depth) {
            return Err(MetalError::new("V37.0 placement", reason));
        }
        if !matches!(
            (depth, samples, format),
            (true, _, 20)
                | (
                    false,
                    1,
                    2 | 3
                        | 4
                        | 10
                        | 11
                        | 12
                        | 13
                        | 14
                        | 16
                        | 17
                        | 18
                        | 24
                        | 25
                        | 26
                        | 28
                        | 29
                        | 30
                        | 31
                        | 32
                        | 34
                        | 35
                        | 36
                        | 37
                        | 38
                        | 41
                        | 42
                        | 43
                        | 49
                        | 50
                        | 51
                        | 52
                        | 54
                        | 56
                        | 57
                        | 58
                        | 59
                        | 61
                        | 62
                        | 63
                        | 64
                        | 65
                        | 67
                        | 87
                )
                | (false, 2 | 4 | 8, 28)
        ) {
            return Err(MetalError::new("V37.0 placement", "format/sample mismatch"));
        }

        if width == 0
            || height == 0
            || !matches!(samples, 1 | 2 | 4 | 8)
            || mip_levels == 0
            || mip_levels > 16
            || (samples > 1 && mip_levels != 1)
            || bytes == 0
            || bytes > 128 * 1024 * 1024
            || width
                .checked_mul(height)
                .and_then(|p| p.checked_mul(samples))
                .and_then(|p| {
                    p.checked_mul(if depth {
                        8
                    } else {
                        match format {
                            2 | 3 | 4 => 16,
                            10 | 11 | 12 | 13 | 14 | 16 | 17 | 18 => 8,
                            49 | 50 | 51 | 52 | 54 | 56 | 57 | 58 | 59 => 2,
                            61 | 62 | 63 | 64 | 65 => 1,
                            _ => 4,
                        }
                    })
                })
                .is_none_or(|p| p > bytes)
        {
            return Err(MetalError::new("MSAA placement", "invalid shape or budget"));
        }
        let device = self.device();
        if !device.supportsTextureSampleCount(samples) {
            return Err(MetalError::new(
                "MSAA placement",
                "unsupported sample count",
            ));
        }
        let desc = MTLTextureDescriptor::new();
        desc.setTextureType(if samples == 1 {
            objc2_metal::MTLTextureType::Type2D
        } else {
            objc2_metal::MTLTextureType::Type2DMultisample
        });
        desc.setPixelFormat(if depth {
            MTLPixelFormat::Depth32Float_Stencil8
        } else if format == 65 {
            MTLPixelFormat::R8Unorm
        } else if format == 87 {
            MTLPixelFormat::BGRA8Unorm
        } else if format == 10 {
            MTLPixelFormat::RGBA16Float
        } else if format == 34 {
            MTLPixelFormat::RG16Float
        } else if format == 35 {
            MTLPixelFormat::RG16Unorm
        } else if format == 16 {
            MTLPixelFormat::RG32Float
        } else if format == 41 {
            MTLPixelFormat::R32Float
        } else if format == 62 {
            MTLPixelFormat::R8Uint
        } else if format == 42 {
            MTLPixelFormat::R32Uint
        } else if format == 26 {
            MTLPixelFormat::R32Uint
        } else {
            match format {
                2 => MTLPixelFormat::RGBA32Float,
                3 => MTLPixelFormat::RGBA32Uint,
                4 => MTLPixelFormat::RGBA32Sint,
                11 => MTLPixelFormat::RGBA16Unorm,
                12 => MTLPixelFormat::RGBA16Uint,
                13 => MTLPixelFormat::RGBA16Snorm,
                14 => MTLPixelFormat::RGBA16Sint,
                17 => MTLPixelFormat::RG32Uint,
                18 => MTLPixelFormat::RG32Sint,
                24 => MTLPixelFormat::RGB10A2Unorm,
                25 => MTLPixelFormat::RGB10A2Uint,
                29 => MTLPixelFormat::RGBA8Unorm_sRGB,
                30 => MTLPixelFormat::RGBA8Uint,
                31 => MTLPixelFormat::RGBA8Snorm,
                32 => MTLPixelFormat::RGBA8Sint,
                36 => MTLPixelFormat::RG16Uint,
                37 => MTLPixelFormat::RG16Snorm,
                38 => MTLPixelFormat::RG16Sint,
                43 => MTLPixelFormat::R32Sint,
                49 => MTLPixelFormat::RG8Unorm,
                50 => MTLPixelFormat::RG8Uint,
                51 => MTLPixelFormat::RG8Snorm,
                52 => MTLPixelFormat::RG8Sint,
                54 => MTLPixelFormat::R16Float,
                56 => MTLPixelFormat::R16Unorm,
                57 => MTLPixelFormat::R16Uint,
                58 => MTLPixelFormat::R16Snorm,
                59 => MTLPixelFormat::R16Sint,
                63 => MTLPixelFormat::R8Snorm,
                64 => MTLPixelFormat::R8Sint,
                67 => MTLPixelFormat::RGB9E5Float,
                _ => MTLPixelFormat::RGBA8Unorm,
            }
        });
        // SAFETY: positive, bounded dimensions and supported sample count.
        unsafe {
            desc.setWidth(width);
            desc.setHeight(height);
            desc.setSampleCount(samples);
            desc.setMipmapLevelCount(mip_levels);
        }
        desc.setStorageMode(MTLStorageMode::Private);
        desc.setResourceOptions(MTLResourceOptions::StorageModePrivate);
        // Depth-stencil placements also carry ShaderWrite: the
        // hardware probe that proved plain X32_Stencil8 UAV writes
        // (`stencil_uav_write_probe_on_hardware`) ran with ShaderWrite
        // usage on the parent, and a view bound as a write texture
        // without it is unprobed.
        desc.setUsage(
            MTLTextureUsage::RenderTarget
                | MTLTextureUsage::ShaderRead
                | if depth {
                    MTLTextureUsage::ShaderWrite
                } else {
                    MTLTextureUsage::empty()
                },
        );
        let req = device.heapTextureSizeAndAlignWithDescriptor(&desc);
        if req.size == 0
            || !req.align.is_power_of_two()
            || (samples > 1 && req.size > bytes)
            || req.size > 256 * 1024 * 1024
            || (samples == 1 && alias.is_some())
        {
            return Err(MetalError::new("MSAA placement", "host footprint or alias"));
        }
        // Cumulative gate: this placement's heap capacity counts
        // against the same process-global registry as HeapArena, in
        // addition to any loader-side count/byte caps. Refuse before
        // allocating when the counted live total plus this heap would
        // exceed the device target (see `heap_cumulative_admits`);
        // under budget this changes nothing. Aliases reserve nothing
        // new: they share the original heap's reservation.
        let reading = self.allocated_reading();
        let predicted_bytes = pooled_bytes_u64(bytes.max(req.size));
        let cumulative = live_placement_heap_bytes();
        if alias.is_none() && !heap_cumulative_admits(&reading, cumulative, predicted_bytes) {
            return Err(MetalError::new(
                "MSAA placement",
                format!(
                    "cumulative live placement heap bytes {cumulative} + {predicted_bytes} would exceed the device memory target of {} bytes (allocated {} bytes)",
                    reading.target_bytes(0),
                    reading.allocated_bytes
                ),
            ));
        }
        let (heap, heap_budget) = if let Some(a) = alias {
            if a.bytes != bytes {
                return Err(MetalError::new("MSAA placement", "alias extent mismatch"));
            }
            (Arc::clone(&a.heap), Arc::clone(&a.heap_budget))
        } else {
            let hd = MTLHeapDescriptor::new();
            hd.setType(MTLHeapType::Placement);
            hd.setStorageMode(MTLStorageMode::Private);
            hd.setResourceOptions(MTLResourceOptions::StorageModePrivate);
            // Hazard tracking left at the heap default (untracked per
            // MTLHeapDescriptor.h): every use below waits for completion
            // and aliased placements are never submitted concurrently.
            hd.setSize(bytes.max(req.size));
            let heap = Arc::new(SendSync(device.newHeapWithDescriptor(&hd).ok_or_else(
                || MetalError::new("MSAA placement", "heap allocation failed"),
            )?));
            // The heap must cover the texture footprint, not just the
            // guest extent: placement at offset 0 is undefined when
            // `req.size > heap.size` (MTLHeap.h).
            if heap.0.size() < bytes.max(req.size) {
                return Err(MetalError::new("MSAA placement", "heap capacity"));
            }
            // Reserve the heap's actual size (Metal may round the
            // requested extent up), not the requested bytes. On
            // failure the heap drops unused and nothing was reserved;
            // on later placement failure the guard drops likewise.
            let counted_bytes = pooled_bytes_u64(heap.0.size());
            if !try_reserve_live_heap_bytes(&reading, counted_bytes) {
                return Err(MetalError::new(
                    "MSAA placement",
                    format!(
                        "cumulative live placement heap bytes {} + {counted_bytes} would exceed the device memory target of {} bytes",
                        live_placement_heap_bytes(),
                        reading.target_bytes(0)
                    ),
                ));
            }
            (
                heap,
                Arc::new(LiveHeapBytesGuard {
                    bytes: counted_bytes,
                }),
            )
        };
        if heap.0.size() < bytes.max(req.size) {
            return Err(MetalError::new("MSAA placement", "heap capacity"));
        }
        // SAFETY: offset 0 is aligned and the queried footprint fits. Aliased
        // textures are retained but NEVER submitted by this allocation path.
        let texture = unsafe { heap.0.newTextureWithDescriptor_offset(&desc, 0) }
            .ok_or_else(|| MetalError::new("MSAA placement", "texture placement failed"))?;
        if texture.sampleCount() != samples
            || texture.width() != width
            || texture.height() != height
            || texture.mipmapLevelCount() != mip_levels
        {
            return Err(MetalError::new("MSAA placement", "host metadata mismatch"));
        }
        Ok(PhoenixV16Msaa {
            heap,
            heap_budget,
            _texture: SendSync(texture),
            bytes,
            staging_pool: Mutex::new(PhoenixStagingPool::default()),
        })
    }
}

// PHOENIX_FIRST_LIGHT_V16

impl NativeCompute {
    /// Submit a clear on the actual retained placement texture, then wait for
    /// Metal completion. No readback or present is implied. Aliases must be
    /// retired before this bounded path can use their shared storage.
    pub fn phoenix_v18_clear_msaa(
        &self,
        resource: &PhoenixV16Msaa,
        color: Option<[u8; 4]>,
        depth: Option<f32>,
        stencil: Option<u8>,
    ) -> Result<(), MetalError> {
        use objc2_metal::{MTLClearColor, MTLLoadAction, MTLRenderPassDescriptor, MTLStoreAction};
        if Arc::strong_count(&resource.heap) != 1 {
            return Err(MetalError::new("MSAA clear", "alias activation required"));
        }
        let texture = &resource._texture.0;
        let is_depth = texture.pixelFormat() == MTLPixelFormat::Depth32Float_Stencil8;
        if is_depth != (depth.is_some() || stencil.is_some())
            || is_depth == color.is_some()
            || depth.is_some_and(|x| !x.is_finite() || !(0.0..=1.0).contains(&x))
        {
            return Err(MetalError::new("MSAA clear", "attachment kind or value"));
        }
        autoreleasepool(|_| {
            let pass = MTLRenderPassDescriptor::renderPassDescriptor();
            if let Some(c) = color {
                // SAFETY: Metal color attachment index zero is in range.
                let a = unsafe { pass.colorAttachments().objectAtIndexedSubscript(0) };
                a.setTexture(Some(texture));
                a.setLoadAction(MTLLoadAction::Clear);
                a.setStoreAction(MTLStoreAction::Store);
                let [red, green, blue, alpha] = if texture.pixelFormat() == MTLPixelFormat::R8Unorm
                {
                    [c[3], 0, 0, 255]
                } else {
                    c
                }
                .map(|x| f64::from(x) / 255.0);
                a.setClearColor(MTLClearColor {
                    red,
                    green,
                    blue,
                    alpha,
                });
            } else {
                let a = pass.depthAttachment();
                a.setTexture(Some(texture));
                a.setStoreAction(MTLStoreAction::Store);
                if let Some(d) = depth {
                    a.setLoadAction(MTLLoadAction::Clear);
                    a.setClearDepth(f64::from(d));
                } else {
                    a.setLoadAction(MTLLoadAction::Load);
                }
                let a = pass.stencilAttachment();
                a.setTexture(Some(texture));
                a.setStoreAction(MTLStoreAction::Store);
                if let Some(v) = stencil {
                    a.setLoadAction(MTLLoadAction::Clear);
                    a.setClearStencil(u32::from(v));
                } else {
                    a.setLoadAction(MTLLoadAction::Load);
                }
            }
            let cmd = self
                .queue()
                .commandBuffer()
                .ok_or_else(|| MetalError::new("MSAA clear", "command buffer"))?;
            let enc = cmd
                .renderCommandEncoderWithDescriptor(&pass)
                .ok_or_else(|| MetalError::new("MSAA clear", "render encoder"))?;
            enc.endEncoding();
            crate::compute::complete_command(&cmd)
        })
    }
}

// PHOENIX_FIRST_LIGHT_V18

/// Exact-match predicate for an MSAA resolve destination texture:
/// single-sample `RGBA8Unorm` at the source extent. The resolve pass
/// writes level 0 only, and a format or extent mismatch would silently
/// reinterpret channels or drop texels, so anything else refuses.
/// Pure, for unit tests.
fn phoenix_resolve_dst_matches(
    dst_format: MTLPixelFormat,
    dst_extent: [usize; 2],
    dst_sample_count: usize,
    extent: [usize; 2],
) -> bool {
    dst_format == MTLPixelFormat::RGBA8Unorm && dst_extent == extent && dst_sample_count == 1
}

/// Exact-match predicate for a texture-to-texture color copy
/// destination: the destination format must be byte-identical to the
/// source format (a blit between different formats would reinterpret
/// or convert, which this byte-exact path never does), the extent
/// must equal the source extent, and the destination must be
/// single-sample. Pure, for unit tests.
fn phoenix_copy_dst_matches(
    source_format: MTLPixelFormat,
    dst_format: MTLPixelFormat,
    dst_extent: [usize; 2],
    dst_sample_count: usize,
    extent: [usize; 2],
) -> bool {
    dst_format == source_format && dst_extent == extent && dst_sample_count == 1
}

fn pack_stencil_upload(records: &mut [std::mem::MaybeUninit<[u32; 4]>], writes: &[(u32, u32, u8)]) {
    assert!(records.len() >= writes.len());
    for (record, &(x, y, stencil)) in records.iter_mut().zip(writes) {
        record.write([x, y, u32::from(stencil), 0]);
    }
}

impl NativeCompute {
    /// Write stencil bytes at explicit texel coordinates of a retained
    /// depth-stencil placement through its plain `X32_Stencil8` UAV
    /// view ([`PhoenixV16Msaa::phoenix_v368_stencil_uav_view`]):
    /// a synchronous compute dispatch (`texture2d<uint, access::write>`,
    /// red channel = stencil byte, hardware-probed) waited to
    /// completion before returning, so the writes are visible to the
    /// next render-pass use of the same placement. Depth texels are
    /// never written by this kernel. `writes` are `(x, y, stencil)`;
    /// the batch is fully bounds-checked before dispatch (a coordinate
    /// outside the texture or an empty batch refuses without touching
    /// the GPU). The pipeline is compiled per call: this is the
    /// synchronous prototype slice, not a cached hot path. CPU-shadow
    /// sync for the same writes is
    /// [`phoenix_apply_stencil_shadow_writes`] (loader-side epoch bump
    /// remains the caller's).
    pub fn phoenix_v368_write_stencil_texels(
        &self,
        resource: &PhoenixV16Msaa,
        writes: &[(u32, u32, u8)],
    ) -> Result<(), MetalError> {
        use objc2_metal::{MTLComputeCommandEncoder, MTLLibrary};
        if writes.is_empty() || writes.len() > 65536 {
            return Err(MetalError::new(
                "V36.8 stencil UAV write",
                format!(
                    "write batch of {} texels is empty or over the 65536 bound",
                    writes.len()
                ),
            ));
        }
        let (width, height) = {
            let texture = resource.phoenix_v368_depth_texture()?;
            (texture.width() as u64, texture.height() as u64)
        };
        for &(x, y, _) in writes {
            if u64::from(x) >= width || u64::from(y) >= height {
                return Err(MetalError::new(
                    "V36.8 stencil UAV write",
                    format!(
                        "texel ({x}, {y}) is outside the {width}x{height} depth-stencil texture; no writes dispatched"
                    ),
                ));
            }
        }
        let view = resource.phoenix_v368_stencil_uav_view()?;
        autoreleasepool(|_| {
            const MSL: &str = r#"
#include <metal_stdlib>
using namespace metal;
kernel void xenora_stencil_write(texture2d<uint, access::write> t [[texture(0)]], device const uint* w [[buffer(0)]], uint tid [[thread_position_in_grid]]) {
    t.write(uint4(w[tid * 4 + 2], 0, 0, 1), uint2(w[tid * 4], w[tid * 4 + 1]));
}
"#;
            let lib = self
                .device()
                .newLibraryWithSource_options_error(&NSString::from_str(MSL), None)
                .map_err(|e| {
                    MetalError::new(
                        "V36.8 stencil UAV write",
                        format!("kernel compile failed: {}", e.localizedDescription()),
                    )
                })?;
            let function = lib
                .newFunctionWithName(&NSString::from_str("xenora_stencil_write"))
                .ok_or_else(|| {
                    MetalError::new("V36.8 stencil UAV write", "kernel function missing")
                })?;
            let pipeline = self
                .device()
                .newComputePipelineStateWithFunction_error(&function)
                .map_err(|e| {
                    MetalError::new(
                        "V36.8 stencil UAV write",
                        format!("pipeline creation failed: {}", e.localizedDescription()),
                    )
                })?;
            let byte_len = writes.len() * size_of::<[u32; 4]>();
            let device_id = self.device().registryID();
            let buffer = resource
                .take_staging_buffer(device_id, byte_len)
                .or_else(|| {
                    self.device().newBufferWithLength_options(
                        byte_len,
                        MTLResourceOptions::StorageModeShared,
                    )
                })
                .ok_or_else(|| {
                    MetalError::new("V36.8 stencil UAV write", "staging buffer allocation")
                })?;
            let base = buffer.contents().cast::<std::mem::MaybeUninit<[u32; 4]>>();
            if !base.as_ptr().is_aligned() {
                return Err(MetalError::new(
                    "V36.8 stencil UAV write",
                    "unaligned staging buffer",
                ));
            }
            // SAFETY: exclusive Shared checkout covers at least byte_len bytes.
            // Discarded contents may be uninitialized. Fill every dispatched
            // record before encoding and keep the buffer until completion.
            let records = unsafe { std::slice::from_raw_parts_mut(base.as_ptr(), writes.len()) };
            pack_stencil_upload(records, writes);
            let cmd = self
                .queue()
                .commandBuffer()
                .ok_or_else(|| MetalError::new("V36.8 stencil UAV write", "command buffer"))?;
            let enc = cmd
                .computeCommandEncoder()
                .ok_or_else(|| MetalError::new("V36.8 stencil UAV write", "compute encoder"))?;
            enc.setComputePipelineState(&pipeline);
            unsafe {
                enc.setTexture_atIndex(Some(&view), 0);
                enc.setBuffer_offset_atIndex(Some(&buffer), 0, 0);
            }
            enc.dispatchThreads_threadsPerThreadgroup(
                MTLSize {
                    width: writes.len(),
                    height: 1,
                    depth: 1,
                },
                MTLSize {
                    width: writes.len().min(256),
                    height: 1,
                    depth: 1,
                },
            );
            enc.endEncoding();
            crate::compute::complete_command(&cmd)?;
            resource.put_staging_buffer(device_id, buffer);
            Ok(())
        })
    }

    /// Validate an MSAA resolve source and return its extent. Shared by
    /// the CPU-readback and texture-destination resolve paths so both
    /// admit exactly the same sources.
    fn phoenix_v368_resolve_source_extent(
        source: &PhoenixV16Msaa,
    ) -> Result<(usize, usize), MetalError> {
        let src = &source._texture.0;
        let w = src.width();
        let h = src.height();
        if Arc::strong_count(&source.heap) != 1
            || src.pixelFormat() != MTLPixelFormat::RGBA8Unorm
            || src.sampleCount() <= 1
            || w == 0
            || h == 0
            || w > 4096
            || h > 4096
        {
            return Err(MetalError::new("V36.8 resolve", "invalid MSAA source"));
        }
        Ok((w, h))
    }

    /// Run the empty resolve pass from `src` into `dst` and wait for
    /// completion. Callers validate both textures first (source extent
    /// via `phoenix_v368_resolve_source_extent`, destination via
    /// `phoenix_resolve_dst_matches`); the command buffer retains both
    /// textures through completion.
    fn phoenix_v368_resolve_pass(
        &self,
        src: &ProtocolObject<dyn MTLTexture>,
        dst: &ProtocolObject<dyn MTLTexture>,
    ) -> Result<(), MetalError> {
        let cmd = self.phoenix_v368_resolve_pass_queued(src, dst)?;
        crate::compute::wait_and_check_command(&cmd)
    }

    /// Queued form of [`Self::phoenix_v368_resolve_pass`]: encodes the
    /// empty resolve pass and commits it on the shared queue, then
    /// returns the command buffer without waiting. Queue ordering
    /// guarantees the resolve executes before any later-submitted
    /// command buffer that reads `dst` (the present encode included),
    /// so consumers on this queue observe resolved texels without a
    /// CPU wait; the caller must check completion through
    /// `crate::compute::wait_and_check_command` before reusing `dst`
    /// for another resolve and before trusting the destination beyond
    /// same-queue consumers. Callers validate both textures first, as
    /// for the synchronous form.
    fn phoenix_v368_resolve_pass_queued(
        &self,
        src: &ProtocolObject<dyn MTLTexture>,
        dst: &ProtocolObject<dyn MTLTexture>,
    ) -> Result<Retained<ProtocolObject<dyn MTLCommandBuffer>>, MetalError> {
        use objc2_metal::{MTLLoadAction, MTLRenderPassDescriptor, MTLStoreAction};
        autoreleasepool(|_| {
            let pass = MTLRenderPassDescriptor::renderPassDescriptor();
            let c = unsafe { pass.colorAttachments().objectAtIndexedSubscript(0) };
            c.setTexture(Some(src));
            c.setResolveTexture(Some(dst));
            c.setLoadAction(MTLLoadAction::Load);
            c.setStoreAction(MTLStoreAction::StoreAndMultisampleResolve);
            let cmd = self
                .queue()
                .commandBuffer()
                .ok_or_else(|| MetalError::new("V36.8 resolve", "command buffer"))?;
            let enc = cmd
                .renderCommandEncoderWithDescriptor(&pass)
                .ok_or_else(|| MetalError::new("V36.8 resolve", "render encoder"))?;
            enc.endEncoding();
            cmd.commit();
            Ok(cmd)
        })
    }

    /// Resolve the retained RGBA8 MSAA texture into a caller-supplied
    /// single-sample destination texture, synchronously, with no CPU
    /// readback: no staging allocation, no `getBytes` copy and no
    /// result allocation. For present/sampling routes that consume
    /// the resolved texture on the GPU, this replaces the
    /// `phoenix_v368_resolve_rgba8` round-trip (a full-frame CPU copy
    /// at 3840x2160) with the resolve pass alone; the caller retains
    /// `dst` and may reuse it for the next resolve. The destination
    /// must be single-sample `RGBA8Unorm` at the source extent
    /// (`phoenix_resolve_dst_matches`); every texel is overwritten by
    /// the resolve. Source samples are preserved.
    pub fn phoenix_v368_resolve_rgba8_into(
        &self,
        source: &PhoenixV16Msaa,
        dst: &Retained<ProtocolObject<dyn MTLTexture>>,
    ) -> Result<(), MetalError> {
        let cmd = self.phoenix_v368_resolve_rgba8_into_queued(source, dst)?;
        crate::compute::wait_and_check_command(&cmd)
    }

    /// Queued form of [`Self::phoenix_v368_resolve_rgba8_into`]:
    /// validates identically, encodes the resolve pass, commits it on
    /// the shared queue and returns the command buffer without
    /// waiting. The present-resolve hook uses this form so the guest
    /// present thread never drains the queue per frame: same-queue
    /// ordering still runs the resolve before the presenting command
    /// buffer that samples `dst`, and the caller checks completion
    /// with `crate::compute::wait_and_check_command` before reusing
    /// `dst` for the next resolve into it. Every texel is still
    /// overwritten by the resolve before any same-queue consumer can
    /// read it, so no unresolved data is ever sampled.
    pub fn phoenix_v368_resolve_rgba8_into_queued(
        &self,
        source: &PhoenixV16Msaa,
        dst: &Retained<ProtocolObject<dyn MTLTexture>>,
    ) -> Result<Retained<ProtocolObject<dyn MTLCommandBuffer>>, MetalError> {
        let (w, h) = Self::phoenix_v368_resolve_source_extent(source)?;
        if !phoenix_resolve_dst_matches(
            dst.pixelFormat(),
            [dst.width(), dst.height()],
            dst.sampleCount(),
            [w, h],
        ) {
            return Err(MetalError::new(
                "V36.8 resolve",
                "destination format/extent/sample mismatch",
            ));
        }
        self.phoenix_v368_resolve_pass_queued(&source._texture.0, dst)
    }

    /// Resolve the retained RGBA8 MSAA texture into a freshly allocated
    /// single-sample shared texture and return it, with no CPU
    /// readback. The caller owns the texture (it is not pooled, so a
    /// caller that presents repeatedly should prefer
    /// `phoenix_v368_resolve_rgba8_into` with a retained destination
    /// and avoid a fresh allocation per frame). Source samples are
    /// preserved.
    pub fn phoenix_v368_resolve_rgba8_texture(
        &self,
        source: &PhoenixV16Msaa,
    ) -> Result<Retained<ProtocolObject<dyn MTLTexture>>, MetalError> {
        use objc2_metal::MTLTextureType;
        let (w, h) = Self::phoenix_v368_resolve_source_extent(source)?;
        let dst = autoreleasepool(|_| {
            let desc = unsafe {
                MTLTextureDescriptor::texture2DDescriptorWithPixelFormat_width_height_mipmapped(
                    MTLPixelFormat::RGBA8Unorm,
                    w,
                    h,
                    false,
                )
            };
            desc.setTextureType(MTLTextureType::Type2D);
            desc.setStorageMode(MTLStorageMode::Shared);
            desc.setUsage(MTLTextureUsage::RenderTarget);
            self.device()
                .newTextureWithDescriptor(&desc)
                .ok_or_else(|| MetalError::new("V36.8 resolve", "destination allocation"))
        })?;
        self.phoenix_v368_resolve_rgba8_into(source, &dst)?;
        Ok(dst)
    }

    /// Resolve the contents of the retained RGBA8 MSAA texture into a real
    /// single-sample shared texture. Preserve the source samples.
    pub fn phoenix_v368_resolve_rgba8(
        &self,
        source: &PhoenixV16Msaa,
    ) -> Result<Vec<u8>, MetalError> {
        use objc2_metal::MTLTextureType;
        let (w, h) = Self::phoenix_v368_resolve_source_extent(source)?;
        autoreleasepool(|_| {
            let device_id = self.device().registryID();
            // A pooled texture is reused only on its creating device at the
            // same extent; it is returned below only after the resolve
            // completed and its pixels were read out.
            let dst = match source.take_staging_texture(device_id, w, h) {
                Some(texture) => texture,
                None => {
                    let desc = unsafe {
                        MTLTextureDescriptor::texture2DDescriptorWithPixelFormat_width_height_mipmapped(
                            MTLPixelFormat::RGBA8Unorm,
                            w,
                            h,
                            false,
                        )
                    };
                    desc.setTextureType(MTLTextureType::Type2D);
                    desc.setStorageMode(MTLStorageMode::Shared);
                    desc.setUsage(MTLTextureUsage::RenderTarget);
                    self.device()
                        .newTextureWithDescriptor(&desc)
                        .ok_or_else(|| MetalError::new("V36.8 resolve", "destination allocation"))?
                }
            };
            self.phoenix_v368_resolve_pass(&source._texture.0, &dst)?;
            // Read into uninitialized capacity: `getBytes` writes every
            // byte of the tightly packed `w * h * 4` region (extents are
            // validated to at most 4096 per dimension above, so the
            // product cannot overflow), so no zero-fill pass over the
            // result allocation.
            let byte_len = w * h * 4;
            let mut pixels = Vec::with_capacity(byte_len);
            let spare = &mut pixels.spare_capacity_mut()[..byte_len];
            let region = MTLRegion {
                origin: MTLOrigin { x: 0, y: 0, z: 0 },
                size: MTLSize {
                    width: w,
                    height: h,
                    depth: 1,
                },
            };
            // SAFETY: `spare` has exactly `byte_len` initialized-capacity
            // bytes and the region is the whole single-mip RGBA8 texture
            // with tight rows, so the copy stays within both spans.
            unsafe {
                dst.getBytes_bytesPerRow_fromRegion_mipmapLevel(
                    NonNull::new(spare.as_mut_ptr().cast()).expect("non-null readback buffer"),
                    w * 4,
                    region,
                    0,
                );
            }
            // SAFETY: `getBytes` initialized all `byte_len` bytes above.
            unsafe { pixels.set_len(byte_len) };
            source.put_staging_texture(device_id, w, h, dst);
            Ok(pixels)
        })
    }
}

impl NativeCompute {
    /// Read actual R8 storage from a retained single-sample A8 placement.
    /// Caller must establish initialization, state and alias ordering.
    pub fn phoenix_v369_read_alpha(&self, r: &PhoenixV16Msaa) -> Result<Vec<u8>, MetalError> {
        if r._texture.0.pixelFormat() != MTLPixelFormat::R8Unorm {
            return Err(MetalError::new("V36.9 A8", "not alpha storage"));
        }
        self.phoenix_v370_read_color(r)
    }
    pub fn phoenix_v370_read_color(&self, r: &PhoenixV16Msaa) -> Result<Vec<u8>, MetalError> {
        let src = &r._texture.0;
        let w = src.width();
        let h = src.height();
        if Arc::strong_count(&r.heap) != 1
            || !matches!(
                src.pixelFormat(),
                MTLPixelFormat::R8Unorm | MTLPixelFormat::BGRA8Unorm | MTLPixelFormat::RGBA8Unorm
            )
            || src.sampleCount() != 1
            || w == 0
            || h == 0
            || w > 4096
            || h > 4096
        {
            return Err(MetalError::new("V36.9 A8", "incompatible native resource"));
        }
        let tight = w * if src.pixelFormat() == MTLPixelFormat::R8Unorm {
            1
        } else {
            4
        };
        let row = tight
            .checked_add(255)
            .ok_or_else(|| MetalError::new("V36.9 A8", "row overflow"))?
            & !255;
        let len = row
            .checked_mul(h)
            .ok_or_else(|| MetalError::new("V36.9 A8", "length overflow"))?;
        autoreleasepool(|_| {
            let device_id = self.device().registryID();
            // Pooled only after `complete_command` below succeeds and the
            // written rows are copied out; error paths drop the checkout.
            let dst = match r.take_staging_buffer(device_id, len) {
                Some(buffer) => buffer,
                None => self
                    .device()
                    .newBufferWithLength_options(len, MTLResourceOptions::StorageModeShared)
                    .ok_or_else(|| MetalError::new("V36.9 A8", "staging allocation"))?,
            };
            let cmd = self
                .queue()
                .commandBuffer()
                .ok_or_else(|| MetalError::new("V36.9 A8", "command buffer"))?;
            let blit = cmd
                .blitCommandEncoder()
                .ok_or_else(|| MetalError::new("V36.9 A8", "blit encoder"))?;
            // SAFETY: bounded single-level R8 texture, padded row pitch and
            // a staging buffer with the full checked destination extent.
            unsafe {
                blit.copyFromTexture_sourceSlice_sourceLevel_sourceOrigin_sourceSize_toBuffer_destinationOffset_destinationBytesPerRow_destinationBytesPerImage(src,0,0,MTLOrigin{x:0,y:0,z:0},MTLSize{width:w,height:h,depth:1},&dst,0,row,len);
            }
            blit.endEncoding();
            crate::compute::complete_command(&cmd)?;
            // A tight blit (including 3840-wide RGBA8) is one contiguous
            // copy. For padded rows, never read the unwritten padding.
            let base = dst.contents().cast::<u8>().as_ptr();
            let (rows, bytes) = if row == tight { (1, len) } else { (h, tight) };
            let mut pixels = Vec::with_capacity(tight * h);
            for y in 0..rows {
                // SAFETY: the completed blit initialized this span within
                // the checked-out shared buffer, which is still held here.
                unsafe {
                    pixels.extend_from_slice(std::slice::from_raw_parts(base.add(y * row), bytes));
                }
            }
            r.put_staging_buffer(device_id, dst);
            Ok(pixels)
        })
    }

    /// Blit a retained single-sample color texture into a
    /// caller-supplied destination texture of the identical format
    /// and extent, synchronously, with no CPU readback: no staging
    /// buffer checkout, no buffer-to-`Vec` copy and no result
    /// allocation. For present routes that consume the frame as a
    /// GPU texture, this replaces the `phoenix_v370_read_color`
    /// round-trip (blit to a shared staging buffer plus a full-frame
    /// CPU copy out of it, 33,177,600 bytes each at 3840x2160 RGBA8)
    /// with the texture-to-texture blit alone; the caller retains
    /// `dst` and may reuse it for the next frame. Source and
    /// destination formats must be byte-identical
    /// (`phoenix_copy_dst_matches`, so an RGBA8 source never aliases a
    /// BGRA8 destination), both textures must be single-sample, and
    /// every destination texel is overwritten. Admitted source
    /// formats mirror `phoenix_v370_read_color` (R8/BGRA8/RGBA8
    /// unorm); the source must be solely owned, as there.
    pub fn phoenix_v370_copy_color_to_texture(
        &self,
        r: &PhoenixV16Msaa,
        dst: &Retained<ProtocolObject<dyn MTLTexture>>,
    ) -> Result<(), MetalError> {
        let cmd = self.phoenix_v370_copy_color_to_texture_queued(r, dst)?;
        crate::compute::wait_and_check_command(&cmd)
    }

    /// Queued form of [`Self::phoenix_v370_copy_color_to_texture`]:
    /// validates identically, encodes the texture-to-texture blit,
    /// commits it on the shared queue and returns the command buffer
    /// without waiting. Same-queue ordering runs the copy before the
    /// presenting command buffer that samples `dst`; the caller checks
    /// completion with `crate::compute::wait_and_check_command` before
    /// reusing `dst` for the next copy into it. Every destination
    /// texel is still overwritten before any same-queue consumer can
    /// read it.
    pub fn phoenix_v370_copy_color_to_texture_queued(
        &self,
        r: &PhoenixV16Msaa,
        dst: &Retained<ProtocolObject<dyn MTLTexture>>,
    ) -> Result<Retained<ProtocolObject<dyn MTLCommandBuffer>>, MetalError> {
        let src = &r._texture.0;
        let w = src.width();
        let h = src.height();
        if Arc::strong_count(&r.heap) != 1
            || !matches!(
                src.pixelFormat(),
                MTLPixelFormat::R8Unorm | MTLPixelFormat::BGRA8Unorm | MTLPixelFormat::RGBA8Unorm
            )
            || src.sampleCount() != 1
            || w == 0
            || h == 0
            || w > 4096
            || h > 4096
        {
            return Err(MetalError::new("V36.9 A8", "incompatible native resource"));
        }
        if !phoenix_copy_dst_matches(
            src.pixelFormat(),
            dst.pixelFormat(),
            [dst.width(), dst.height()],
            dst.sampleCount(),
            [w, h],
        ) {
            return Err(MetalError::new(
                "V36.9 A8",
                "destination format/extent/sample mismatch",
            ));
        }
        autoreleasepool(|_| {
            let cmd = self
                .queue()
                .commandBuffer()
                .ok_or_else(|| MetalError::new("V36.9 A8", "command buffer"))?;
            let blit = cmd
                .blitCommandEncoder()
                .ok_or_else(|| MetalError::new("V36.9 A8", "blit encoder"))?;
            // SAFETY: extents and formats were matched above, both
            // textures are single-sample 2D level 0, and the command
            // buffer retains both textures through completion.
            unsafe {
                blit.copyFromTexture_sourceSlice_sourceLevel_sourceOrigin_sourceSize_toTexture_destinationSlice_destinationLevel_destinationOrigin(
                    src,
                    0,
                    0,
                    MTLOrigin { x: 0, y: 0, z: 0 },
                    MTLSize {
                        width: w,
                        height: h,
                        depth: 1,
                    },
                    dst,
                    0,
                    0,
                    MTLOrigin { x: 0, y: 0, z: 0 },
                );
            }
            blit.endEncoding();
            cmd.commit();
            Ok(cmd)
        })
    }
}

impl NativeCompute {
    /// Write exact native bytes to a retained texture. No channel
    /// reinterpretation, padding leakage, or CPU-visible guest layout claim.
    /// Accepts BGRA8Unorm and RGBA8Unorm targets (byte-exact either way).
    pub fn phoenix_v370_write_bgra(
        &self,
        r: &PhoenixV16Msaa,
        pixels: &[u8],
    ) -> Result<(), MetalError> {
        let dst = &r._texture.0;
        let w = dst.width();
        let h = dst.height();
        if Arc::strong_count(&r.heap) != 1
            || !matches!(
                dst.pixelFormat(),
                MTLPixelFormat::BGRA8Unorm | MTLPixelFormat::RGBA8Unorm
            )
            || dst.sampleCount() != 1
            || w == 0
            || h == 0
            || w > 4096
            || h > 4096
            || pixels.len() != w * h * 4
        {
            return Err(MetalError::new("V37.0 BGRA upload", "shape or alias"));
        }
        let tight = w * 4;
        let row = (tight + 255) & !255;
        let len = row * h;
        autoreleasepool(|_| {
            let device_id = self.device().registryID();
            // Pooled only after `complete_command` below succeeds; error
            // paths drop the checkout, as a fresh buffer did before.
            let src = match r.take_staging_buffer(device_id, len) {
                Some(buffer) => buffer,
                None => self
                    .device()
                    .newBufferWithLength_options(len, MTLResourceOptions::StorageModeShared)
                    .ok_or_else(|| MetalError::new("V37.0 BGRA upload", "staging"))?,
            };
            let base = src.contents().cast::<u8>().as_ptr();
            let (rows, bytes) = if row == tight { (1, len) } else { (h, tight) };
            for y in 0..rows {
                // SAFETY: the exclusive staging buffer spans row * h. The
                // input spans tight * h and is separate from that buffer.
                unsafe {
                    std::ptr::copy_nonoverlapping(
                        pixels.as_ptr().add(y * tight),
                        base.add(y * row),
                        bytes,
                    );
                }
            }
            let cmd = self
                .queue()
                .commandBuffer()
                .ok_or_else(|| MetalError::new("V37.0 BGRA upload", "command"))?;
            let blit = cmd
                .blitCommandEncoder()
                .ok_or_else(|| MetalError::new("V37.0 BGRA upload", "encoder"))?;
            unsafe {
                blit.copyFromBuffer_sourceOffset_sourceBytesPerRow_sourceBytesPerImage_sourceSize_toTexture_destinationSlice_destinationLevel_destinationOrigin(&src,0,row,len,MTLSize{width:w,height:h,depth:1},dst,0,0,MTLOrigin{x:0,y:0,z:0});
            }
            blit.endEncoding();
            crate::compute::complete_command(&cmd)?;
            r.put_staging_buffer(device_id, src);
            Ok(())
        })
    }
}

// ---------------------------------------------------------------------------
// Sampler creation and caching.
//
// Root-signature blobs carry static samplers as 13-word
// `D3D12_STATIC_SAMPLER_DESC` records. The loader preserves those words, but
// its execution paths reject or drop them, and the only Metal-side sampler
// cache was private to the frame backend, keyed by float equality that
// treats the border colour as significant even when no axis reads it. This
// region extracts and validates the static records without losing any word,
// converts only the subset a Metal sampler can represent (rejecting the
// rest instead of silently dropping it), and caches created samplers under
// a canonical bit-exact key.

/// Upper bound on samplers held by one [`MetalSamplerCache`]. Matches the
/// frame backend's private cache bound.
pub const MAX_CACHED_METAL_SAMPLERS: usize = 64;
/// Low-water mark for [`MetalSamplerCache`] eviction (three quarters
/// of the bound above): an insert at the bound evicts oldest-first in
/// one batch down to this mark instead of one entry per insert, so a
/// cache at its cap does not churn an entry on every new sampler.
/// Eviction drops only the cache's reference; callers hold their own
/// clones, so no in-use sampler is affected.
pub const LOW_CACHED_METAL_SAMPLERS: usize = 48;

/// One static sampler decoded from a root-signature record, with every
/// identity word preserved: filter, the three address modes, LOD bias,
/// maximum anisotropy, comparison function, border colour code, LOD range,
/// and the register, space and visibility it binds.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct StaticSamplerDesc {
    /// `D3D12_FILTER` code: bits 0, 2 and 4 select linear mip, magnification
    /// and minification filtering; 0x15 is anisotropic, 0x40 marks a
    /// comparison filter, and 0x80/0x100 select minimum/maximum reduction.
    pub filter: u32,
    /// Address modes for U, V and W (`D3D12_TEXTURE_ADDRESS_MODE`, 1..=5).
    pub address: [u32; 3],
    /// Bias added to the computed mip level. Finite, but not representable
    /// in `xenora_texture::SamplerDesc`.
    pub mip_lod_bias: f32,
    /// Maximum anisotropy samples, 1..=16. Only an anisotropic filter reads
    /// it; the converted descriptor carries it (clamped) for anisotropic
    /// filters and 1 otherwise.
    pub max_anisotropy: u32,
    /// `D3D12_COMPARISON_FUNC`, 1..=8. Only a comparison filter reads it.
    pub comparison: u32,
    /// `D3D12_STATIC_BORDER_COLOR` code: 0 transparent black, 1 opaque
    /// black, 2 opaque white, 3 a custom colour this layer cannot hold.
    pub border: u32,
    /// Least mip level sampled; never NaN and never above `max_lod`.
    pub min_lod: f32,
    /// Greatest mip level sampled; never NaN.
    pub max_lod: f32,
    /// Shader register (`s#`) the static sampler binds.
    pub shader_register: u32,
    /// Register space the static sampler binds in.
    pub register_space: u32,
    /// `D3D12_SHADER_VISIBILITY` the static sampler is visible to.
    pub shader_visibility: u32,
}

impl StaticSamplerDesc {
    /// Decode and validate one 13-word `D3D12_STATIC_SAMPLER_DESC` record,
    /// using the same field bounds the root-signature codec enforces.
    ///
    /// # Errors
    ///
    /// Returns [`MetalError`] for any out-of-range word.
    pub fn from_words(words: [u32; 13]) -> Result<Self, MetalError> {
        let invalid = |detail: &'static str| MetalError::new("static sampler", detail);
        let filter = words[0];
        // D3D12 basic/anisotropic filters and reduction variants; the base
        // combinations of the mip/magnification/minification bits, the
        // anisotropic value, and the anisotropic comparison value.
        let base_filter = filter & 0x7f;
        if filter & !0x1ff != 0 || !matches!(base_filter, 0 | 1 | 4 | 5 | 16 | 17 | 20 | 21 | 0x55)
        {
            return Err(invalid("filter outside the supported D3D12 set"));
        }
        if !words[1..4].iter().all(|mode| (1..=5).contains(mode)) {
            return Err(invalid("address mode outside 1..=5"));
        }
        let mip_lod_bias = f32::from_bits(words[4]);
        if !mip_lod_bias.is_finite() {
            return Err(invalid("MipLODBias is not finite"));
        }
        if !(1..=16).contains(&words[5]) {
            return Err(invalid("MaxAnisotropy outside 1..=16"));
        }
        if !(1..=8).contains(&words[6]) {
            return Err(invalid("ComparisonFunc outside 1..=8"));
        }
        if words[7] > 3 {
            return Err(invalid("BorderColor outside 0..=3"));
        }
        let (min_lod, max_lod) = (f32::from_bits(words[8]), f32::from_bits(words[9]));
        if min_lod.is_nan() || max_lod.is_nan() || min_lod > max_lod {
            return Err(invalid("LOD range is NaN or inverted"));
        }
        if words[12] > 7 {
            return Err(invalid("ShaderVisibility outside 0..=7"));
        }
        Ok(Self {
            filter,
            address: [words[1], words[2], words[3]],
            mip_lod_bias,
            max_anisotropy: words[5],
            comparison: words[6],
            border: words[7],
            min_lod,
            max_lod,
            shader_register: words[10],
            register_space: words[11],
            shader_visibility: words[12],
        })
    }

    /// The thirteen record words, in `D3D12_STATIC_SAMPLER_DESC` order.
    #[must_use]
    pub fn words(&self) -> [u32; 13] {
        [
            self.filter,
            self.address[0],
            self.address[1],
            self.address[2],
            self.mip_lod_bias.to_bits(),
            self.max_anisotropy,
            self.comparison,
            self.border,
            self.min_lod.to_bits(),
            self.max_lod.to_bits(),
            self.shader_register,
            self.register_space,
            self.shader_visibility,
        ]
    }

    /// The ten identity words that decide whether two static samplers are
    /// the same sampler: everything except the register, space and
    /// visibility they bind. Bit-exact, so `-0.0` bias and `0.0` bias are
    /// distinct identities here even though they sample alike.
    #[must_use]
    pub fn identity_words(&self) -> [u32; 10] {
        self.words()[..10].try_into().expect("ten identity words")
    }

    /// Convert to the 2D sampler descriptor a native Metal sampler is
    /// created from. The W address mode is validated but not carried: the
    /// target descriptor has no W axis, as in the loader's own conversions.
    ///
    /// Fields Metal cannot represent fail closed rather than being dropped:
    /// a nonzero LOD bias, a comparison or reduction filter, and a custom
    /// border colour read by a border axis. An anisotropy above one on
    /// a filter that does not read it is ignored (converted to 1), as
    /// D3D12 ignores it.
    /// A negative minimum LOD clamps to zero, since no mip level lies
    /// below zero.
    ///
    /// # Errors
    ///
    /// Returns [`MetalError`] for any unrepresentable field.
    pub fn to_texture_sampler_desc(&self) -> Result<TextureSamplerDesc, MetalError> {
        let unsupported = |detail: &'static str| MetalError::new("static sampler", detail);
        // Re-check the record bounds here as well: the fields are public,
        // so a caller can construct a record `from_words` would refuse.
        if self.filter & !0x1ff != 0
            || !matches!(self.filter & 0x7f, 0 | 1 | 4 | 5 | 16 | 17 | 20 | 21 | 0x55)
            || self.border > 3
        {
            return Err(unsupported(
                "filter or border colour outside the supported set",
            ));
        }
        // Bits 7-8 are the D3D12 reduction type: comparison (0x80),
        // minimum (0x100) or maximum (0x180). All three are unrepresentable
        // here. The 0x40 bit is the anisotropic marker (D3D12_FILTER_
        // ANISOTROPIC is 0x55), not a comparison flag, so it is carried
        // through MaxAnisotropy below instead of being refused.
        if self.filter & 0x180 != 0 {
            return Err(unsupported("reduction or comparison sampler filter"));
        }
        let max_anisotropy = if matches!(self.filter & 0x7f, 0x54 | 0x55) {
            self.max_anisotropy.clamp(1, 16)
        } else {
            1
        };
        if self.mip_lod_bias != 0.0 {
            return Err(unsupported("nonzero MipLODBias"));
        }
        let address_mode = |code: u32| match code {
            1 => Ok(AddressMode::Wrap),
            2 => Ok(AddressMode::Mirror),
            3 => Ok(AddressMode::ClampToEdge),
            4 => Ok(AddressMode::ClampToBorder),
            5 => Ok(AddressMode::MirrorOnce),
            _ => Err(unsupported("address mode outside 1..=5")),
        };
        // Classify all three axes in one pass. The W mode is not carried
        // by the 2D descriptor, but an invalid code is still a malformed
        // record, not a mode to guess at, so it is classified here too.
        let mut address = [AddressMode::ClampToEdge; 3];
        for (slot, &code) in address.iter_mut().zip(self.address.iter()) {
            *slot = address_mode(code)?;
        }
        let (address_u, address_v) = (address[0], address[1]);
        let reads_border = [address_u, address_v].contains(&AddressMode::ClampToBorder);
        // A custom border colour (code 3) names a table entry this layer
        // does not have; only an axis that reads the border is affected.
        let border_color = match (reads_border, self.border) {
            (false, _) => BorderColor::TransparentBlack,
            (true, 0) => BorderColor::TransparentBlack,
            (true, 1) => BorderColor::OpaqueBlack,
            (true, 2) => BorderColor::OpaqueWhite,
            (true, _) => return Err(unsupported("custom border colour")),
        };
        let linear = |bit: u32| {
            if self.filter & bit == 0 {
                FilterMode::Nearest
            } else {
                FilterMode::Linear
            }
        };
        let desc = TextureSamplerDesc {
            min_filter: linear(0x10),
            mag_filter: linear(0x04),
            mip_filter: linear(0x01),
            address_u,
            address_v,
            min_lod: self.min_lod.max(0.0),
            max_lod: self.max_lod,
            explicit_mip: None,
            border_color,
            max_anisotropy,
        };
        desc.validate()
            .map_err(|err| MetalError::new("static sampler", err.to_string()))?;
        Ok(desc)
    }
}

/// Find the one static sampler bound to `s<shader_register>` in
/// `register_space` and visible to the stage `shader_visibility`
/// (`D3D12_SHADER_VISIBILITY_ALL`, 0, matches every stage).
///
/// # Errors
///
/// Returns [`MetalError`] when no record binds there, or when more than one
/// does; the caller must not guess which sampler a draw used.
pub fn find_static_sampler<'a>(
    samplers: &'a [StaticSamplerDesc],
    shader_register: u32,
    register_space: u32,
    shader_visibility: u32,
) -> Result<&'a StaticSamplerDesc, MetalError> {
    let mut found: Option<&StaticSamplerDesc> = None;
    for sampler in samplers {
        if sampler.shader_register == shader_register
            && sampler.register_space == register_space
            && (sampler.shader_visibility == 0 || sampler.shader_visibility == shader_visibility)
        {
            if found.is_some() {
                return Err(MetalError::new(
                    "static sampler",
                    "more than one static sampler binds the register",
                ));
            }
            found = Some(sampler);
        }
    }
    found.ok_or_else(|| {
        MetalError::new(
            "static sampler",
            format!(
                "no static sampler binds s{shader_register} in space {register_space} \
                 for visibility {shader_visibility}"
            ),
        )
    })
}

/// Canonical identity of one created Metal sampler state. Float fields are
/// keyed by bits, so a cached state is never confused with a different
/// one through float equality quirks, and the border colour counts only
/// when an axis reads it, since Metal ignores it otherwise.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
struct SamplerCacheKey {
    min_filter: u8,
    mag_filter: u8,
    mip_filter: u8,
    address_u: u8,
    address_v: u8,
    border_color: u8,
    min_lod_bits: u32,
    max_lod_bits: u32,
    explicit_mip: Option<u32>,
    max_anisotropy: u32,
}

fn filter_code(filter: FilterMode) -> u8 {
    match filter {
        FilterMode::Nearest => 0,
        FilterMode::Linear => 1,
    }
}

fn filter_mode(code: u8) -> FilterMode {
    match code {
        1 => FilterMode::Linear,
        _ => FilterMode::Nearest,
    }
}

fn address_code(mode: AddressMode) -> u8 {
    match mode {
        AddressMode::ClampToEdge => 0,
        AddressMode::Wrap => 1,
        AddressMode::Mirror => 2,
        AddressMode::MirrorOnce => 3,
        AddressMode::ClampToBorder => 4,
    }
}

fn address_mode(code: u8) -> AddressMode {
    match code {
        1 => AddressMode::Wrap,
        2 => AddressMode::Mirror,
        3 => AddressMode::MirrorOnce,
        4 => AddressMode::ClampToBorder,
        _ => AddressMode::ClampToEdge,
    }
}

fn border_code(color: BorderColor) -> u8 {
    match color {
        BorderColor::TransparentBlack => 0,
        BorderColor::OpaqueBlack => 1,
        BorderColor::OpaqueWhite => 2,
    }
}

fn border_color(code: u8) -> BorderColor {
    match code {
        1 => BorderColor::OpaqueBlack,
        2 => BorderColor::OpaqueWhite,
        _ => BorderColor::TransparentBlack,
    }
}

impl SamplerCacheKey {
    /// Canonical key for `desc`. Fails exactly when descriptor validation
    /// fails, so a NaN LOD never reaches the bit key.
    fn from_desc(desc: &TextureSamplerDesc) -> Result<Self, MetalError> {
        desc.validate()
            .map_err(|err| MetalError::new("sampler validation", err.to_string()))?;
        let reads_border = [desc.address_u, desc.address_v].contains(&AddressMode::ClampToBorder);
        // `-0.0` and `0.0` clamp identically in Metal; key both as `0.0`.
        let lod_bits = |lod: f32| if lod == 0.0 { 0 } else { lod.to_bits() };
        Ok(Self {
            min_filter: filter_code(desc.min_filter),
            mag_filter: filter_code(desc.mag_filter),
            mip_filter: filter_code(desc.mip_filter),
            address_u: address_code(desc.address_u),
            address_v: address_code(desc.address_v),
            border_color: if reads_border {
                border_code(desc.border_color)
            } else {
                border_code(BorderColor::TransparentBlack)
            },
            min_lod_bits: lod_bits(desc.min_lod),
            max_lod_bits: lod_bits(desc.max_lod),
            explicit_mip: desc.explicit_mip,
            max_anisotropy: desc.max_anisotropy,
        })
    }

    /// The canonical descriptor this key creates samplers from.
    fn desc(&self) -> TextureSamplerDesc {
        TextureSamplerDesc {
            min_filter: filter_mode(self.min_filter),
            mag_filter: filter_mode(self.mag_filter),
            mip_filter: filter_mode(self.mip_filter),
            address_u: address_mode(self.address_u),
            address_v: address_mode(self.address_v),
            min_lod: f32::from_bits(self.min_lod_bits),
            max_lod: f32::from_bits(self.max_lod_bits),
            explicit_mip: self.explicit_mip,
            border_color: border_color(self.border_color),
            max_anisotropy: self.max_anisotropy,
        }
    }
}

/// Bounded insertion-ordered sampler entries plus hit accounting. The
/// oldest entries are evicted first, in one hysteresis batch from the
/// bound down to the low-water mark (see `LOW_CACHED_METAL_SAMPLERS`);
/// callers keep their own clone alive.
struct SamplerCacheState<V> {
    entries: BTreeMap<SamplerCacheKey, V>,
    insertion_order: VecDeque<SamplerCacheKey>,
    hits: u64,
    misses: u64,
}

impl<V> SamplerCacheState<V> {
    fn new() -> Self {
        Self {
            entries: BTreeMap::new(),
            insertion_order: VecDeque::new(),
            hits: 0,
            misses: 0,
        }
    }

    fn get(&mut self, key: &SamplerCacheKey) -> Option<&V> {
        match self.entries.get(key) {
            Some(value) => {
                self.hits += 1;
                Some(value)
            }
            None => {
                self.misses += 1;
                None
            }
        }
    }

    fn insert(&mut self, key: SamplerCacheKey, value: V) {
        use std::collections::btree_map::Entry;
        // One entry lookup decides replace-vs-insert on the common paths
        // (an existing key, or a miss below the bound). Only a miss that
        // finds the cache at the bound looks up twice, and that path then
        // evicts a whole hysteresis batch, so the extra walk is amortised.
        let absent = matches!(self.entries.entry(key), Entry::Vacant(_));
        if absent && self.entries.len() >= MAX_CACHED_METAL_SAMPLERS {
            // Hysteresis: only an insert that finds the cache at the bound
            // evicts, and then down to the low-water mark in one batch, so
            // the following inserts evict nothing until the bound is
            // reached again.
            while self.entries.len() > LOW_CACHED_METAL_SAMPLERS {
                match self.insertion_order.pop_front() {
                    Some(oldest) => {
                        self.entries.remove(&oldest);
                    }
                    None => break,
                }
            }
        }
        match self.entries.entry(key) {
            Entry::Occupied(mut slot) => {
                slot.insert(value);
            }
            Entry::Vacant(slot) => {
                self.insertion_order.push_back(key);
                slot.insert(value);
            }
        }
    }

    fn len(&self) -> usize {
        self.entries.len()
    }

    fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

/// Snapshot of one [`MetalSamplerCache`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SamplerCacheStats {
    /// Samplers currently held by the cache.
    pub cached_samplers: usize,
    /// Lookups served from the cache.
    pub hits: u64,
    /// Lookups that created a new sampler.
    pub misses: u64,
}

/// Device-bound cache of created `MTLSamplerState` objects, keyed by
/// canonical sampler state. Equal states share one native sampler; a
/// descriptor for a different device is refused rather than served the
/// wrong device's state.
pub struct MetalSamplerCache {
    device: SendSync<Retained<ProtocolObject<dyn MTLDevice>>>,
    state: Arc<Mutex<SamplerCacheState<MetalSampler>>>,
}

impl MetalSamplerCache {
    /// Create an empty cache whose samplers belong to `device`.
    #[must_use]
    pub fn new(device: &ProtocolObject<dyn MTLDevice>) -> Self {
        Self {
            device: SendSync(Retained::from(device)),
            state: Arc::new(Mutex::new(SamplerCacheState::new())),
        }
    }

    /// The cached sampler for `desc`'s canonical state, creating it on
    /// `device` on a miss. Creation goes through
    /// [`MetalSampler::new`] with the canonical descriptor, so the
    /// returned sampler's descriptor is the canonical form: a border
    /// colour no axis reads becomes transparent black, and `-0.0` LOD
    /// bounds become `0.0`.
    ///
    /// # Errors
    ///
    /// Returns [`MetalError`] if `device` is not the cache's device, if
    /// the descriptor fails validation, or if Metal refuses creation.
    pub fn get_or_create(
        &self,
        device: &ProtocolObject<dyn MTLDevice>,
        desc: TextureSamplerDesc,
    ) -> Result<MetalSampler, MetalError> {
        if !std::ptr::eq(Retained::as_ptr(&self.device.0), device) {
            return Err(MetalError::new(
                "device mismatch",
                "sampler cache belongs to a different Metal device",
            ));
        }
        let key = SamplerCacheKey::from_desc(&desc)?;
        let mut state = self.lock();
        if let Some(held) = state.get(&key) {
            return Ok(held.clone());
        }
        let sampler = MetalSampler::new(device, key.desc())?;
        state.insert(key, sampler.clone());
        Ok(sampler)
    }

    /// The cached sampler for one static root-signature sampler, converting
    /// it first. Unrepresentable static fields fail closed; see
    /// [`StaticSamplerDesc::to_texture_sampler_desc`].
    ///
    /// # Errors
    ///
    /// Returns [`MetalError`] for the same reasons as
    /// [`MetalSamplerCache::get_or_create`] and for any unrepresentable
    /// static field.
    pub fn get_or_create_static(
        &self,
        device: &ProtocolObject<dyn MTLDevice>,
        sampler: &StaticSamplerDesc,
    ) -> Result<MetalSampler, MetalError> {
        self.get_or_create(device, sampler.to_texture_sampler_desc()?)
    }

    /// Snapshot of cached count and hit/miss accounting.
    #[must_use]
    pub fn stats(&self) -> SamplerCacheStats {
        let state = self.lock();
        SamplerCacheStats {
            cached_samplers: state.len(),
            hits: state.hits,
            misses: state.misses,
        }
    }

    /// Whether the cache currently holds no sampler.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.lock().is_empty()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, SamplerCacheState<MetalSampler>> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

#[cfg(test)]
mod sampler_tests {
    use super::*;

    fn static_words(filter: u32) -> [u32; 13] {
        // Clamp on every axis plus a register-free binding; the words a
        // test cares about are overwritten before use.
        [filter, 3, 3, 3, 0, 1, 1, 0, 0, f32::MAX.to_bits(), 0, 0, 0]
    }

    fn key_for(desc: &TextureSamplerDesc) -> SamplerCacheKey {
        SamplerCacheKey::from_desc(desc).expect("valid sampler descriptor")
    }

    #[test]
    fn sampler_static_words_round_trip_and_identity() {
        let mut words = static_words(0x15);
        words[4] = (-0.5f32).to_bits();
        words[5] = 4;
        words[6] = 2;
        words[7] = 2;
        words[8] = 0.5f32.to_bits();
        words[10] = 3;
        words[11] = 1;
        words[12] = 5;
        let sampler = StaticSamplerDesc::from_words(words).expect("valid static sampler");
        assert_eq!(sampler.words(), words);
        assert_eq!(&sampler.identity_words(), &words[..10]);
        assert_eq!(sampler.address, [3, 3, 3]);
        assert_eq!(sampler.mip_lod_bias, -0.5);
    }

    #[test]
    fn sampler_static_words_reject_out_of_range_fields() {
        let cases: &[(&str, [u32; 13])] = &[
            ("filter mask", {
                let mut w = static_words(0);
                w[0] = 0x200;
                w
            }),
            ("filter base", {
                let mut w = static_words(0);
                w[0] = 2;
                w
            }),
            ("address mode", {
                let mut w = static_words(0);
                w[2] = 6;
                w
            }),
            ("non-finite bias", {
                let mut w = static_words(0);
                w[4] = f32::INFINITY.to_bits();
                w
            }),
            ("zero anisotropy", {
                let mut w = static_words(0);
                w[5] = 0;
                w
            }),
            ("comparison zero", {
                let mut w = static_words(0);
                w[6] = 0;
                w
            }),
            ("border code", {
                let mut w = static_words(0);
                w[7] = 4;
                w
            }),
            ("inverted LOD", {
                let mut w = static_words(0);
                w[8] = 2.0f32.to_bits();
                w[9] = 1.0f32.to_bits();
                w
            }),
            ("NaN LOD", {
                let mut w = static_words(0);
                w[9] = f32::NAN.to_bits();
                w
            }),
            ("visibility", {
                let mut w = static_words(0);
                w[12] = 8;
                w
            }),
        ];
        for (name, words) in cases {
            let error = StaticSamplerDesc::from_words(*words)
                .expect_err("out-of-range static sampler accepted");
            assert_eq!(error.operation, "static sampler", "{name}");
        }
    }

    #[test]
    fn sampler_static_conversion_maps_filters_addresses_and_border() {
        // Trilinear (0x15 with one anisotropy sample), wrap/mirror, and an
        // opaque-white border read by the V axis.
        let mut words = static_words(0x15);
        words[1] = 1;
        words[2] = 4;
        words[7] = 2;
        words[8] = (-1.0f32).to_bits();
        words[9] = 3.0f32.to_bits();
        let sampler = StaticSamplerDesc::from_words(words).expect("valid static sampler");
        let desc = sampler
            .to_texture_sampler_desc()
            .expect("representable static sampler");
        assert_eq!(desc.min_filter, FilterMode::Linear);
        assert_eq!(desc.mag_filter, FilterMode::Linear);
        assert_eq!(desc.mip_filter, FilterMode::Linear);
        assert_eq!(desc.address_u, AddressMode::Wrap);
        assert_eq!(desc.address_v, AddressMode::ClampToBorder);
        assert_eq!(desc.border_color, BorderColor::OpaqueWhite);
        // A negative minimum LOD clamps to level zero.
        assert_eq!(desc.min_lod, 0.0);
        assert_eq!(desc.max_lod, 3.0);
        // Trilinear (0x15) does not read MaxAnisotropy: it converts to 1.
        assert_eq!(desc.max_anisotropy, 1);

        let point = StaticSamplerDesc::from_words(static_words(0))
            .expect("valid static sampler")
            .to_texture_sampler_desc()
            .expect("point sampler converts");
        assert_eq!(point.min_filter, FilterMode::Nearest);
        assert_eq!(point.mag_filter, FilterMode::Nearest);
        assert_eq!(point.mip_filter, FilterMode::Nearest);
    }

    #[test]
    fn sampler_static_anisotropic_and_observed_rts0_record_convert() {
        // 0x55 is D3D12_FILTER_ANISOTROPIC: the 0x40 bit marks anisotropy,
        // not comparison, so it converts and carries MaxAnisotropy.
        let mut words = static_words(0x55);
        words[5] = 4;
        let desc = StaticSamplerDesc::from_words(words)
            .expect("valid anisotropic static sampler")
            .to_texture_sampler_desc()
            .expect("anisotropic static sampler is representable");
        assert_eq!(desc.max_anisotropy, 4);

        // The RTS0 record observed for the title's mixed signature:
        // point filtering, clamp on every axis, s0 in space 0, visible to
        // the pixel stage. The V46 sampler plan and this conversion must
        // agree on the sampler a draw binds.
        let observed = [0, 3, 3, 3, 0, 1, 8, 0, 0, 0, 0, 0, 5];
        let metal = StaticSamplerDesc::from_words(observed)
            .expect("valid observed static sampler")
            .to_texture_sampler_desc()
            .expect("observed static sampler is representable");
        assert_eq!(metal.min_filter, FilterMode::Nearest);
        assert_eq!(metal.mag_filter, FilterMode::Nearest);
        assert_eq!(metal.mip_filter, FilterMode::Nearest);
        assert_eq!(metal.address_u, AddressMode::ClampToEdge);
        assert_eq!(metal.address_v, AddressMode::ClampToEdge);
        assert_eq!(metal.max_lod, 0.0);
    }

    #[test]
    fn sampler_static_conversion_rejects_unrepresentable_fields() {
        let mut cases: Vec<[u32; 13]> = Vec::new();
        // Comparison anisotropic filter (0xd5): reduction type 1 is the
        // 0x80 bit on top of the anisotropic 0x55 pattern.
        let mut w = static_words(0xd5);
        w[5] = 4;
        cases.push(w);
        // Minimum-reduction filter.
        cases.push(static_words(0x95));
        // Nonzero LOD bias: Metal has no field for it in this descriptor.
        let mut w = static_words(0);
        w[4] = (-0.5f32).to_bits();
        cases.push(w);
        // Custom border colour read by the U axis.
        let mut w = static_words(0);
        w[1] = 4;
        w[7] = 3;
        cases.push(w);
        for words in cases {
            let sampler = StaticSamplerDesc::from_words(words).expect("valid static sampler");
            let error = sampler
                .to_texture_sampler_desc()
                .expect_err("unrepresentable static sampler converted");
            assert_eq!(error.operation, "static sampler");
        }
    }

    #[test]
    fn sampler_static_conversion_ignores_unused_border_colour() {
        // Code 3 names a custom colour, but no axis reads the border, so
        // D3D12 never reads it and the conversion is transparent black.
        let mut words = static_words(0);
        words[7] = 3;
        let desc = StaticSamplerDesc::from_words(words)
            .expect("valid static sampler")
            .to_texture_sampler_desc()
            .expect("unused custom border converts");
        assert_eq!(desc.border_color, BorderColor::TransparentBlack);
    }

    #[test]
    fn sampler_cache_key_canonicalizes_border_and_zero_lod() {
        let mut white_clamp = TextureSamplerDesc::nearest_clamp();
        white_clamp.border_color = BorderColor::OpaqueWhite;
        let key = key_for(&white_clamp);
        assert_eq!(key, key_for(&TextureSamplerDesc::nearest_clamp()));
        assert_eq!(key.desc().border_color, BorderColor::TransparentBlack);

        // The same colour counts once an axis reads the border.
        let mut white_border = white_clamp;
        white_border.address_v = AddressMode::ClampToBorder;
        assert_ne!(key_for(&white_border), key);
        assert_eq!(
            key_for(&white_border).desc().border_color,
            BorderColor::OpaqueWhite
        );

        // `-0.0` and `0.0` LOD bounds are one canonical state.
        let mut negative_zero = TextureSamplerDesc::nearest_clamp();
        negative_zero.min_lod = -0.0;
        negative_zero.max_lod = -0.0;
        let mut positive_zero = TextureSamplerDesc::nearest_clamp();
        positive_zero.min_lod = 0.0;
        positive_zero.max_lod = 0.0;
        assert_eq!(key_for(&negative_zero), key_for(&positive_zero));
        // The default upper bound allows higher mip levels.
        assert_ne!(
            key_for(&negative_zero),
            key_for(&TextureSamplerDesc::nearest_clamp())
        );

        // An explicit mip is not a Metal state, but the cached sampler's
        // descriptor must still report what the caller asked for.
        let explicit = TextureSamplerDesc::nearest_clamp().with_explicit_mip(2);
        assert_ne!(
            key_for(&explicit),
            key_for(&TextureSamplerDesc::nearest_clamp())
        );
        assert_eq!(key_for(&explicit).desc().explicit_mip, Some(2));
    }

    #[test]
    fn sampler_cache_key_preserves_partial_eq_hits() {
        // The cache lookup moved from a linear `SamplerDesc` equality scan
        // to this canonical key. Every pair the old scan hit must still
        // share a key, or the change would turn hits into misses.
        let base = TextureSamplerDesc::nearest_clamp();
        let mut negative_zero = base;
        negative_zero.min_lod = -0.0;
        let mut wrap = base;
        wrap.address_u = AddressMode::Wrap;
        let mut aniso = base;
        aniso.max_anisotropy = 4;
        let mut border = base;
        border.border_color = BorderColor::OpaqueWhite;
        let descs = [base, negative_zero, wrap, aniso, border];
        for a in descs {
            for b in descs {
                if a == b {
                    assert_eq!(key_for(&a), key_for(&b), "equal descriptors share a key");
                }
            }
        }
        // Canonicalization may only merge descriptors Metal samples the
        // same way: signed zero LOD and an unread border colour.
        assert_eq!(key_for(&base), key_for(&negative_zero));
        assert_eq!(key_for(&base), key_for(&border));
        assert_ne!(key_for(&base), key_for(&wrap));
        assert_ne!(key_for(&base), key_for(&aniso));
    }

    #[test]
    fn sampler_cache_key_distinguishes_anisotropy() {
        let iso = TextureSamplerDesc::nearest_clamp();
        assert_eq!(iso.max_anisotropy, 1);
        let mut aniso4 = iso;
        aniso4.max_anisotropy = 4;
        assert_ne!(key_for(&aniso4), key_for(&iso));
        assert_eq!(key_for(&aniso4).desc().max_anisotropy, 4);
        assert_eq!(key_for(&iso).desc().max_anisotropy, 1);
    }

    #[test]
    fn sampler_cache_key_rejects_invalid_lod_range() {
        let mut desc = TextureSamplerDesc::nearest_clamp();
        desc.min_lod = f32::NAN;
        let error =
            SamplerCacheKey::from_desc(&desc).expect_err("NaN LOD reached the sampler cache key");
        assert_eq!(error.operation, "sampler validation");
    }

    #[test]
    fn sampler_cache_state_evicts_oldest_and_counts() {
        let mut state: SamplerCacheState<u32> = SamplerCacheState::new();
        assert!(state.is_empty());
        for ordinal in 0..(MAX_CACHED_METAL_SAMPLERS as u32 + 1) {
            let mut key = key_for(&TextureSamplerDesc::nearest_clamp());
            key.explicit_mip = Some(ordinal);
            state.insert(key, ordinal);
        }
        // Hysteresis: the insert at the bound evicted one batch down
        // to the low-water mark, so the 65th entry lands at low + 1.
        assert_eq!(state.len(), LOW_CACHED_METAL_SAMPLERS + 1);
        let oldest = {
            let mut key = key_for(&TextureSamplerDesc::nearest_clamp());
            key.explicit_mip = Some(0);
            key
        };
        assert!(state.get(&oldest).is_none());
        let newest = {
            let mut key = key_for(&TextureSamplerDesc::nearest_clamp());
            key.explicit_mip = Some(MAX_CACHED_METAL_SAMPLERS as u32);
            key
        };
        assert_eq!(
            state.get(&newest),
            Some(&(MAX_CACHED_METAL_SAMPLERS as u32))
        );
        assert_eq!((state.hits, state.misses), (1, 1));
    }

    #[test]
    fn sampler_cache_replace_at_bound_evicts_nothing() {
        // Re-inserting an existing key replaces its value in place: the
        // entry count does not grow, so no hysteresis batch is evicted
        // and the replaced key is still served afterwards.
        let mut state: SamplerCacheState<u32> = SamplerCacheState::new();
        for ordinal in 0..MAX_CACHED_METAL_SAMPLERS as u32 {
            let mut key = key_for(&TextureSamplerDesc::nearest_clamp());
            key.explicit_mip = Some(ordinal);
            state.insert(key, ordinal);
        }
        assert_eq!(state.len(), MAX_CACHED_METAL_SAMPLERS);
        let mut oldest = key_for(&TextureSamplerDesc::nearest_clamp());
        oldest.explicit_mip = Some(0);
        state.insert(oldest, 999);
        assert_eq!(state.len(), MAX_CACHED_METAL_SAMPLERS);
        assert_eq!(state.get(&oldest), Some(&999));
    }

    #[test]
    fn sampler_static_conversion_classifies_w_axis() {
        // An invalid W code on a publicly constructed record is a
        // malformed record even though the 2D descriptor drops W.
        let mut bad_w =
            StaticSamplerDesc::from_words(static_words(0)).expect("valid static sampler");
        bad_w.address[2] = 9;
        let error = bad_w
            .to_texture_sampler_desc()
            .expect_err("invalid W mode converted");
        assert_eq!(error.operation, "static sampler");

        // A W axis that reads a custom border does not affect the 2D
        // conversion: no carried axis reads the border, so the colour
        // becomes transparent black exactly as for clamp U/V.
        let mut words = static_words(0);
        words[3] = 4;
        words[7] = 3;
        let desc = StaticSamplerDesc::from_words(words)
            .expect("valid static sampler")
            .to_texture_sampler_desc()
            .expect("W-only custom border converts");
        assert_eq!(desc.border_color, BorderColor::TransparentBlack);
        assert_eq!(desc.address_v, AddressMode::ClampToEdge);
    }

    #[test]
    fn staging_pool_hysteresis_and_texture_pinning() {
        // Below the high-water marks: no eviction on return.
        assert_eq!(staging_buffer_eviction_count(&[32 * 1024 * 1024], 1024), 0);
        // At the caps (4 x 32 MiB, incoming 4 KiB): evict oldest-first
        // until entries and bytes including the incoming buffer sit
        // at or below the low-water marks (2 / 64 MiB) — three of the
        // four buffers go in one batch.
        let mib = 1024 * 1024;
        assert_eq!(staging_buffer_eviction_count(&[32 * mib; 4], 4 * 1024), 3);
        // A byte-only crossing (few, large buffers) evicts just as far
        // as the byte low-water mark requires.
        assert_eq!(staging_buffer_eviction_count(&[100 * mib], 100 * mib), 1);

        // Pinned staging textures (at most 256x256) are skipped.
        assert!(pooled_staging_texture_is_pinned(256, 256));
        assert!(!pooled_staging_texture_is_pinned(257, 256));
        // Below the cap: nothing to evict.
        assert!(staging_texture_eviction_indices(&[(512, 512)]).is_empty());
        // At the cap, oldest non-pinned goes; pinned stays.
        assert_eq!(
            staging_texture_eviction_indices(&[(512, 512), (256, 256)]),
            vec![0]
        );
        assert_eq!(
            staging_texture_eviction_indices(&[(256, 256), (512, 512)]),
            vec![1]
        );
        // Both pinned: nothing evictable, incoming return is dropped.
        assert!(staging_texture_eviction_indices(&[(256, 256), (128, 128)]).is_empty());
    }

    #[test]
    fn stencil_upload_overwrites_padding_and_leaves_unused_capacity_alone() {
        let mut records = [std::mem::MaybeUninit::new([u32::MAX; 4]); 3];
        pack_stencil_upload(&mut records, &[(17, 42, 255), (9, 0, 0)]);
        // SAFETY: all slots started initialized, including the unused tail.
        let words = records.map(|record| unsafe { record.assume_init() });
        assert_eq!(words, [[17, 42, 255, 0], [9, 0, 0, 0], [u32::MAX; 4]]);
    }

    #[test]
    fn staging_buffer_checkout_is_smallest_sufficient_on_device() {
        // (device, byte_len) in pool order: an oversized buffer returned
        // by an earlier large readback serves smaller later calls, but
        // the smallest sufficient one on the same device wins, so a
        // large buffer is not burned on a small checkout while a
        // fitting one sits idle; undersized and other-device entries
        // never match.
        let entries = [(1, 4096), (1, 1024), (2, 2048), (1, 2048)];
        assert_eq!(
            staging_buffer_checkout_index(entries.into_iter(), 1, 1024),
            Some(1)
        );
        assert_eq!(
            staging_buffer_checkout_index(entries.into_iter(), 1, 1500),
            Some(3)
        );
        assert_eq!(
            staging_buffer_checkout_index(entries.into_iter(), 1, 4096),
            Some(0)
        );
        assert_eq!(
            staging_buffer_checkout_index(entries.into_iter(), 1, 4097),
            None
        );
        assert_eq!(
            staging_buffer_checkout_index(entries.into_iter(), 2, 1500),
            Some(2)
        );
        assert_eq!(
            staging_buffer_checkout_index(entries.into_iter(), 2, 4096),
            None
        );
        // Ties resolve to the earliest pooled entry, and an empty pool
        // (or zero-length checkout against no entries) misses.
        let tied = [(7, 2048), (7, 2048)];
        assert_eq!(
            staging_buffer_checkout_index(tied.into_iter(), 7, 1),
            Some(0)
        );
        assert_eq!(staging_buffer_checkout_index([].into_iter(), 7, 1), None);
    }

    #[test]
    fn staging_global_budget_admission_bounds_the_total() {
        // 256 MiB total across all pools: at the budget nothing more is
        // admitted, exactly at it fits, and an over-budget single return
        // or an overflowing sum never fits.
        assert!(global_pooled_admits(0, MAX_GLOBAL_POOLED_STAGING_BYTES));
        assert!(global_pooled_admits(MAX_GLOBAL_POOLED_STAGING_BYTES - 1, 1));
        assert!(!global_pooled_admits(MAX_GLOBAL_POOLED_STAGING_BYTES, 1));
        assert!(!global_pooled_admits(
            0,
            MAX_GLOBAL_POOLED_STAGING_BYTES + 1
        ));
        assert!(!global_pooled_admits(u64::MAX, 1));
        assert!(global_pooled_admits(12345, 0));
    }

    #[test]
    fn sampler_find_static_sampler_is_unique_or_an_error() {
        let mut pixel_words = static_words(0);
        pixel_words[10] = 2;
        pixel_words[12] = 5;
        let mut all_words = pixel_words;
        all_words[12] = 0;
        let mut other_register = pixel_words;
        other_register[10] = 3;
        let samplers = [
            StaticSamplerDesc::from_words(pixel_words).expect("valid static sampler"),
            StaticSamplerDesc::from_words(all_words).expect("valid static sampler"),
            StaticSamplerDesc::from_words(other_register).expect("valid static sampler"),
        ];
        // Register 2 is bound for every stage and for the pixel stage:
        // ambiguous for a pixel-stage lookup, unique for a vertex lookup.
        let ambiguous =
            find_static_sampler(&samplers, 2, 0, 5).expect_err("ambiguous static sampler accepted");
        assert_eq!(ambiguous.operation, "static sampler");
        let vertex = find_static_sampler(&samplers, 2, 0, 1).expect("vertex-visible sampler");
        assert_eq!(vertex.shader_visibility, 0);
        let missing =
            find_static_sampler(&samplers, 9, 0, 5).expect_err("unbound register accepted");
        assert_eq!(missing.operation, "static sampler");
    }

    #[test]
    fn heap_size_budget_clamp_admits_unknown_and_within_budget_only() {
        // Unknown recommendation (zero budget): nothing can be clamped.
        assert!(heap_size_within_budget(64 << 20, 0));
        // At or under the budget fits; past it does not.
        assert!(heap_size_within_budget(64 << 20, 64 << 20));
        assert!(heap_size_within_budget(1, 64 << 20));
        assert!(!heap_size_within_budget((64 << 20) + 1, 64 << 20));
    }

    fn memory_reading(
        allocated_bytes: u64,
        recommended_working_set_bytes: u64,
    ) -> AllocatedReading {
        AllocatedReading {
            allocated_bytes,
            recommended_working_set_bytes,
        }
    }

    #[test]
    fn cumulative_heap_admits_unknown_and_tiny_targets() {
        // Unknown recommendation: target is zero, nothing is clamped.
        let unknown = memory_reading(u64::MAX, 0);
        assert!(heap_cumulative_admits(&unknown, u64::MAX, u64::MAX));
        // Tiny budget at/below the 256 MiB least margin also yields a
        // zero target; admission must not refuse everything there.
        let tiny = memory_reading(0, 128 << 20);
        assert_eq!(tiny.target_bytes(0), 0);
        assert!(heap_cumulative_admits(&tiny, 0, 64 << 20));
    }

    #[test]
    fn cumulative_heap_admission_uses_target_and_reading_allocated() {
        let gib = 1u64 << 30;
        // 16 GiB recommendation gives a 15 GiB target.
        let reading = memory_reading(0, 16 * gib);
        assert_eq!(reading.target_bytes(0), 15 * gib);
        // Cumulative total at the target fits; past it does not.
        assert!(heap_cumulative_admits(&reading, 14 * gib, gib));
        assert!(!heap_cumulative_admits(&reading, 14 * gib, gib + 1));
        assert!(!heap_cumulative_admits(&reading, u64::MAX, 1));
        // The allocated leg: allocated bytes plus the cumulative total
        // (conservatively double-counting live heaps already inside
        // allocated) must also stay at or under the target.
        let busy = memory_reading(14 * gib, 16 * gib);
        assert!(heap_cumulative_admits(&busy, 0, gib));
        assert!(!heap_cumulative_admits(&busy, 0, 2 * gib));
        assert!(heap_cumulative_admits(&busy, 0, 0));
    }
}

#[cfg(test)]
mod stencil_view_tests {
    use super::*;

    #[test]
    fn stencil_view_plan_is_x32_with_green_stencil_swizzle() {
        // `(0, stencil, 0, 1)`: green (component 1) carries stencil.
        let swizzle = phoenix_stencil_view_plan(
            MTLPixelFormat::Depth32Float_Stencil8,
            MTLPixelFormat::X32_Stencil8,
        )
        .expect("Depth32Float_Stencil8 -> X32_Stencil8 view is supported");
        assert_eq!(swizzle.red, MTLTextureSwizzle::Zero);
        // Stencil is the view's red source channel (measured: uint
        // read of a 0xAB-cleared view is `(171, 0, 0, 1)`), so the
        // swizzle placing it in sampled green selects Red.
        assert_eq!(swizzle.green, MTLTextureSwizzle::Red);
        assert_eq!(swizzle.blue, MTLTextureSwizzle::Zero);
        assert_eq!(swizzle.alpha, MTLTextureSwizzle::One);
        assert_eq!(swizzle, phoenix_stencil_view_swizzle());
    }

    #[test]
    fn stencil_view_plan_refuses_r8uint_with_exact_reason() {
        let error = phoenix_stencil_view_plan(
            MTLPixelFormat::Depth32Float_Stencil8,
            MTLPixelFormat::R8Uint,
        )
        .expect_err("R8Uint view of a depth-stencil texture must refuse");
        assert!(error.detail.contains("R8Uint"), "{}", error.detail);
        assert!(error.detail.contains("X32_Stencil8"), "{}", error.detail);
        assert!(
            error.detail.contains("stencil bits 32..40"),
            "{}",
            error.detail
        );
    }

    #[test]
    fn stencil_view_plan_refuses_other_pairings() {
        for (parent, view) in [
            (MTLPixelFormat::RGBA8Unorm, MTLPixelFormat::X32_Stencil8),
            (
                MTLPixelFormat::Depth32Float_Stencil8,
                MTLPixelFormat::R8Unorm,
            ),
            (MTLPixelFormat::X32_Stencil8, MTLPixelFormat::X32_Stencil8),
        ] {
            assert!(
                phoenix_stencil_view_plan(parent, view).is_err(),
                "parent {parent:?} view {view:?} must refuse"
            );
        }
    }

    #[test]
    fn standalone_stencil_format_placement_refusals() {
        // DXGI 22/47 as a standalone texture's own format refuse by name.
        for format in [22, 47] {
            let reason =
                phoenix_standalone_stencil_placement_refusal(format, false).expect("refused");
            assert!(reason.contains("view format only"), "{reason}");
            assert!(reason.contains("standalone texture"), "{reason}");
        }
        // The DXGI 20 depth placement and ordinary colour formats pass.
        assert_eq!(phoenix_standalone_stencil_placement_refusal(20, true), None);
        assert_eq!(
            phoenix_standalone_stencil_placement_refusal(28, false),
            None
        );
        assert_eq!(
            phoenix_standalone_stencil_placement_refusal(19, false),
            None
        );
    }

    #[test]
    fn stencil_shadow_writes_land_at_packed_offsets_only() {
        // DXGI 22: 8-byte texels [depth dword][stencil at byte 4][pad x3].
        let mut shadow22 = [
            0x00, 0x00, 0x80, 0x3f, 0x00, 0xa1, 0xa2, 0xa3, 0x11, 0x22, 0x33, 0x44, 0xab, 0x00,
            0x00, 0x00,
        ];
        assert_eq!(phoenix_stencil_shadow_offset(22, 1), Some(12));
        assert_eq!(
            phoenix_apply_stencil_shadow_writes(&mut shadow22, 22, &[(1, 0x77)])
                .expect("in-bounds write applies"),
            1
        );
        assert_eq!(shadow22[12], 0x77, "texel 1 stencil byte (offset 4)");
        assert_eq!(shadow22[4], 0x00, "texel 0 stencil untouched");
        assert_eq!(
            &shadow22[8..12],
            &[0x11, 0x22, 0x33, 0x44],
            "depth untouched"
        );
        // DXGI 47: 4-byte texels, stencil at byte 3.
        let mut shadow47 = [0x01, 0x02, 0x03, 0xab, 0xff, 0x00, 0x7f, 0x2a];
        assert_eq!(phoenix_stencil_shadow_offset(47, 1), Some(7));
        assert_eq!(
            phoenix_apply_stencil_shadow_writes(&mut shadow47, 47, &[(0, 0x5a)])
                .expect("in-bounds write applies"),
            1
        );
        assert_eq!(shadow47[3], 0x5a, "texel 0 stencil byte (offset 3)");
        assert_eq!(shadow47[7], 0x2a, "texel 1 stencil untouched");
        assert_eq!(&shadow47[0..3], &[0x01, 0x02, 0x03], "depth untouched");
    }

    #[test]
    fn stencil_shadow_writes_refuse_wholesale_on_bad_batch() {
        let mut shadow = [0u8; 16];
        // Out-of-bounds texel: nothing in the batch applies.
        let error = phoenix_apply_stencil_shadow_writes(&mut shadow, 22, &[(0, 0x77), (9, 0x78)])
            .expect_err("out-of-bounds texel must refuse");
        assert!(
            error.detail.contains("no writes applied"),
            "{}",
            error.detail
        );
        assert_eq!(shadow, [0u8; 16], "partial apply must never happen");
        // Non-stencil-plane format and offset overflow refuse by name.
        assert!(phoenix_apply_stencil_shadow_writes(&mut shadow, 28, &[(0, 1)]).is_err());
        assert_eq!(phoenix_stencil_shadow_offset(28, 0), None);
        assert_eq!(phoenix_stencil_shadow_offset(22, usize::MAX), None);
        assert_eq!(phoenix_stencil_shadow_offset(47, usize::MAX), None);
    }

    /// Hardware verification (ignored by default): clear a
    /// `Depth32Float_Stencil8` texture to depth 0.5 / stencil 0xAB and
    /// assert the `X32_Stencil8` view semantics the plan above encodes
    /// — the view is created, an integer read is `(0xAB, 0, 0, 1)`
    /// (stencil in the red source channel), and the planned swizzle
    /// places those bits in sampled green. Measured first as a probe
    /// on 2026-12-14 (macOS 27.3): plain float sample was
    /// bits `(171, 0, 0, 1)`, swizzle `(Zero, Green, Zero, One)` gave
    /// green 0, swizzle `(Zero, Red, Zero, One)` gave green bits 171.
    /// Run explicitly:
    /// `cargo test -p xenora-metal stencil_view_samples_stencil_on_hardware -- --ignored --nocapture`
    #[test]
    #[ignore = "hardware verification; run explicitly with --ignored --nocapture"]
    fn stencil_view_samples_stencil_on_hardware() {
        use objc2_metal::{MTLComputeCommandEncoder, MTLLibrary, MTLTextureSwizzleChannels as Swz};
        let gpu = NativeCompute::new().expect("native Metal device");
        let device = gpu.device();
        // Depth32Float_Stencil8 texture, cleared depth 0.5 stencil 0xAB.
        let desc = unsafe {
            MTLTextureDescriptor::texture2DDescriptorWithPixelFormat_width_height_mipmapped(
                MTLPixelFormat::Depth32Float_Stencil8,
                4,
                4,
                false,
            )
        };
        desc.setStorageMode(MTLStorageMode::Shared);
        desc.setUsage(MTLTextureUsage::RenderTarget | MTLTextureUsage::ShaderRead);
        let ds = device
            .newTextureWithDescriptor(&desc)
            .expect("DS texture allocation");
        {
            use objc2_metal::{MTLLoadAction, MTLRenderPassDescriptor, MTLStoreAction};
            let pass = MTLRenderPassDescriptor::renderPassDescriptor();
            let da = pass.depthAttachment();
            da.setTexture(Some(&ds));
            da.setLoadAction(MTLLoadAction::Clear);
            da.setClearDepth(0.5);
            da.setStoreAction(MTLStoreAction::Store);
            let sa = pass.stencilAttachment();
            sa.setTexture(Some(&ds));
            sa.setLoadAction(MTLLoadAction::Clear);
            sa.setClearStencil(0xab);
            sa.setStoreAction(MTLStoreAction::Store);
            let cmd = gpu.queue().commandBuffer().expect("command buffer");
            let enc = cmd
                .renderCommandEncoderWithDescriptor(&pass)
                .expect("render encoder");
            enc.endEncoding();
            crate::compute::complete_command(&cmd).expect("clear completes");
        }
        // NOTE: an R8Uint/R8Unorm/Stencil8 view of this texture is not
        // attempted here: on this host Metal aborts the process with
        // "source texture pixelFormat (Depth32Float_Stencil8) not
        // compatible with texture view pixelFormat (R8Uint)" instead
        // of returning nil, which is exactly why the R8Uint stencil
        // view is refused before any Metal call in the real API.
        for (name, fmt) in [("X32_Stencil8", MTLPixelFormat::X32_Stencil8)] {
            match ds.newTextureViewWithPixelFormat(fmt) {
                Some(v) => println!(
                    "probe view {name}: created format={:?} swizzle={:?}",
                    v.pixelFormat(),
                    v.swizzle()
                ),
                None => println!("probe view {name}: nil (Metal refused)"),
            }
        }
        // Compute-sample candidate views into RGBA32Float/RGBA32Uint.
        const MSL: &str = r#"
#include <metal_stdlib>
using namespace metal;
kernel void probe_f(texture2d<float> t [[texture(0)]], texture2d<float, access::write> o [[texture(1)]], uint2 gid [[thread_position_in_grid]]) {
    sampler s(address::clamp_to_edge, filter::nearest);
    o.write(t.sample(s, float2(0.0), level(0.0)), gid);
}
kernel void probe_u(texture2d<uint> t [[texture(0)]], texture2d<uint, access::write> o [[texture(1)]], uint2 gid [[thread_position_in_grid]]) {
    o.write(t.read(gid), gid);
}
"#;
        let lib = device
            .newLibraryWithSource_options_error(&NSString::from_str(MSL), None)
            .expect("probe library");
        let pipeline = |kernel: &str| {
            let f = lib
                .newFunctionWithName(&NSString::from_str(kernel))
                .expect("probe function");
            device
                .newComputePipelineStateWithFunction_error(&f)
                .map_err(|e| e.localizedDescription().to_string())
        };
        let out_tex = |fmt: MTLPixelFormat| {
            let d = unsafe {
                MTLTextureDescriptor::texture2DDescriptorWithPixelFormat_width_height_mipmapped(
                    fmt, 1, 1, false,
                )
            };
            d.setStorageMode(MTLStorageMode::Shared);
            d.setUsage(MTLTextureUsage::ShaderWrite);
            device.newTextureWithDescriptor(&d).expect("out texture")
        };
        let run_f = |label: &str, tex: &ProtocolObject<dyn MTLTexture>| -> Option<[f32; 4]> {
            let ps = match pipeline("probe_f") {
                Ok(ps) => ps,
                Err(e) => {
                    println!("probe sample {label}: pipeline error {e}");
                    return None;
                }
            };
            let out = out_tex(MTLPixelFormat::RGBA32Float);
            let cmd = gpu.queue().commandBuffer().expect("command buffer");
            let enc = cmd.computeCommandEncoder().expect("compute encoder");
            enc.setComputePipelineState(&ps);
            unsafe {
                enc.setTexture_atIndex(Some(tex), 0);
                enc.setTexture_atIndex(Some(&out), 1);
            }
            enc.dispatchThreads_threadsPerThreadgroup(
                MTLSize {
                    width: 1,
                    height: 1,
                    depth: 1,
                },
                MTLSize {
                    width: 1,
                    height: 1,
                    depth: 1,
                },
            );
            enc.endEncoding();
            match crate::compute::complete_command(&cmd) {
                Ok(()) => {
                    let mut vals = [0f32; 4];
                    unsafe {
                        out.getBytes_bytesPerRow_fromRegion_mipmapLevel(
                            NonNull::new(vals.as_mut_ptr().cast::<c_void>()).unwrap(),
                            16,
                            MTLRegion {
                                origin: objc2_metal::MTLOrigin { x: 0, y: 0, z: 0 },
                                size: MTLSize {
                                    width: 1,
                                    height: 1,
                                    depth: 1,
                                },
                            },
                            0,
                        )
                    };
                    println!("probe sample {label}: float4={vals:?}");
                    Some(vals)
                }
                Err(e) => {
                    println!("probe sample {label}: command error {e:?}");
                    None
                }
            }
        };
        let run_u = |label: &str, tex: &ProtocolObject<dyn MTLTexture>| -> Option<[u32; 4]> {
            let ps = match pipeline("probe_u") {
                Ok(ps) => ps,
                Err(e) => {
                    println!("probe read {label}: pipeline error {e}");
                    return None;
                }
            };
            let out = out_tex(MTLPixelFormat::RGBA32Uint);
            let cmd = gpu.queue().commandBuffer().expect("command buffer");
            let enc = cmd.computeCommandEncoder().expect("compute encoder");
            enc.setComputePipelineState(&ps);
            unsafe {
                enc.setTexture_atIndex(Some(tex), 0);
                enc.setTexture_atIndex(Some(&out), 1);
            }
            enc.dispatchThreads_threadsPerThreadgroup(
                MTLSize {
                    width: 1,
                    height: 1,
                    depth: 1,
                },
                MTLSize {
                    width: 1,
                    height: 1,
                    depth: 1,
                },
            );
            enc.endEncoding();
            match crate::compute::complete_command(&cmd) {
                Ok(()) => {
                    let mut vals = [0u32; 4];
                    unsafe {
                        out.getBytes_bytesPerRow_fromRegion_mipmapLevel(
                            NonNull::new(vals.as_mut_ptr().cast::<c_void>()).unwrap(),
                            16,
                            MTLRegion {
                                origin: objc2_metal::MTLOrigin { x: 0, y: 0, z: 0 },
                                size: MTLSize {
                                    width: 1,
                                    height: 1,
                                    depth: 1,
                                },
                            },
                            0,
                        )
                    };
                    println!("probe read {label}: uint4={vals:?}");
                    Some(vals)
                }
                Err(e) => {
                    println!("probe read {label}: command error {e:?}");
                    None
                }
            }
        };
        let view = |fmt: MTLPixelFormat, swizzle: Option<Swz>| match swizzle {
            None => ds.newTextureViewWithPixelFormat(fmt),
            Some(swizzle) => unsafe {
                ds.newTextureViewWithPixelFormat_textureType_levels_slices_swizzle(
                    fmt,
                    objc2_metal::MTLTextureType::Type2D,
                    NSRange::new(0, 1),
                    NSRange::new(0, 1),
                    swizzle,
                )
            },
        };
        let plain = view(MTLPixelFormat::X32_Stencil8, None)
            .expect("X32_Stencil8 view of Depth32Float_Stencil8 is created");
        // Integer read: stencil (0xAB) is the red source channel.
        assert_eq!(run_u("X32 plain", &plain), Some([0xab, 0, 0, 1]));
        // Planned swizzle (public API under test): sampled green bits
        // carry the stencil byte, red/blue are zero, alpha bits are 1.
        // Float-typed access passes the byte through as raw bits, not
        // normalized to [0, 1] (see `phoenix_stencil_view_swizzle`).
        let swizzled = view(
            MTLPixelFormat::X32_Stencil8,
            Some(phoenix_stencil_view_swizzle()),
        )
        .expect("swizzled X32_Stencil8 view is created");
        let sampled = run_f("X32 planned swizzle", &swizzled).expect("float sample completes");
        assert_eq!(
            sampled.map(f32::to_bits),
            [0, 0xab, 0, 1],
            "expected (0, stencil, 0, 1) as float bits, got {sampled:?}"
        );
        // R8Uint/R8Unorm views are not attempted (see the view-loop
        // note): Metal aborts on the incompatible view instead of
        // returning nil on this host.
    }

    /// Hardware probe (ignored, run explicitly): can a compute kernel
    /// WRITE through an `X32_Stencil8` view of a
    /// `Depth32Float_Stencil8` texture as `texture2d<uint, access::write>`?
    /// This decides whether stencil UAV writes go direct or need an
    /// R8Uint twin synced at barriers. Clears stencil to 0xAB, writes
    /// 0xCD at texel (0,0) through the plain (unswizzled) view, then
    /// reads texel (0,0) back through the same view as uint. A write
    /// that lands reads `(0xCD, 0, 0, 1)`; a silently dropped write
    /// reads `(0xAB, 0, 0, 1)`. Max writability is probed: the parent
    /// descriptor carries `ShaderWrite` usage. Run explicitly:
    /// `cargo test -p xenora-metal stencil_uav_write_probe_on_hardware -- --ignored --nocapture`
    #[test]
    #[ignore = "hardware probe; run explicitly with --ignored --nocapture"]
    fn stencil_uav_write_probe_on_hardware() {
        use objc2_metal::{MTLComputeCommandEncoder, MTLLibrary};
        let gpu = NativeCompute::new().expect("native Metal device");
        let device = gpu.device();
        let desc = unsafe {
            MTLTextureDescriptor::texture2DDescriptorWithPixelFormat_width_height_mipmapped(
                MTLPixelFormat::Depth32Float_Stencil8,
                4,
                4,
                false,
            )
        };
        desc.setStorageMode(MTLStorageMode::Shared);
        desc.setUsage(
            MTLTextureUsage::RenderTarget
                | MTLTextureUsage::ShaderRead
                | MTLTextureUsage::ShaderWrite,
        );
        let ds = device
            .newTextureWithDescriptor(&desc)
            .expect("DS texture allocation");
        {
            use objc2_metal::{MTLLoadAction, MTLRenderPassDescriptor, MTLStoreAction};
            let pass = MTLRenderPassDescriptor::renderPassDescriptor();
            let da = pass.depthAttachment();
            da.setTexture(Some(&ds));
            da.setLoadAction(MTLLoadAction::Clear);
            da.setClearDepth(0.5);
            da.setStoreAction(MTLStoreAction::Store);
            let sa = pass.stencilAttachment();
            sa.setTexture(Some(&ds));
            sa.setLoadAction(MTLLoadAction::Clear);
            sa.setClearStencil(0xab);
            sa.setStoreAction(MTLStoreAction::Store);
            let cmd = gpu.queue().commandBuffer().expect("command buffer");
            let enc = cmd
                .renderCommandEncoderWithDescriptor(&pass)
                .expect("render encoder");
            enc.endEncoding();
            crate::compute::complete_command(&cmd).expect("clear completes");
        }
        let view = ds
            .newTextureViewWithPixelFormat(MTLPixelFormat::X32_Stencil8)
            .expect("X32_Stencil8 view of Depth32Float_Stencil8 is created");
        println!(
            "probe-write view: created format={:?} usage={:?}",
            view.pixelFormat(),
            view.usage()
        );
        const MSL: &str = r#"
#include <metal_stdlib>
using namespace metal;
kernel void probe_wr(texture2d<uint, access::write> t [[texture(0)]], uint2 gid [[thread_position_in_grid]]) {
    t.write(uint4(0xCD, 0, 0, 1), gid);
}
kernel void probe_rd(texture2d<uint> t [[texture(0)]], texture2d<uint, access::write> o [[texture(1)]], uint2 gid [[thread_position_in_grid]]) {
    o.write(t.read(gid), gid);
}
"#;
        let lib = device
            .newLibraryWithSource_options_error(&NSString::from_str(MSL), None)
            .expect("probe library");
        let pipeline = |kernel: &str| {
            let f = lib
                .newFunctionWithName(&NSString::from_str(kernel))
                .expect("probe function");
            device
                .newComputePipelineStateWithFunction_error(&f)
                .map_err(|e| e.localizedDescription().to_string())
        };
        // Write dispatch through the X32 view at texel (0,0) only.
        match pipeline("probe_wr") {
            Err(e) => println!("probe-write: pipeline error {e}"),
            Ok(ps) => {
                let cmd = gpu.queue().commandBuffer().expect("command buffer");
                let enc = cmd.computeCommandEncoder().expect("compute encoder");
                enc.setComputePipelineState(&ps);
                unsafe {
                    enc.setTexture_atIndex(Some(&view), 0);
                }
                enc.dispatchThreads_threadsPerThreadgroup(
                    MTLSize {
                        width: 1,
                        height: 1,
                        depth: 1,
                    },
                    MTLSize {
                        width: 1,
                        height: 1,
                        depth: 1,
                    },
                );
                enc.endEncoding();
                match crate::compute::complete_command(&cmd) {
                    Ok(()) => println!("probe-write: dispatch completed ok"),
                    Err(e) => println!("probe-write: command error {e:?}"),
                }
            }
        }
        // Read back texel (0,0) through the same plain view.
        let ps = pipeline("probe_rd").expect("read pipeline");
        let out_desc = unsafe {
            MTLTextureDescriptor::texture2DDescriptorWithPixelFormat_width_height_mipmapped(
                MTLPixelFormat::RGBA32Uint,
                1,
                1,
                false,
            )
        };
        out_desc.setStorageMode(MTLStorageMode::Shared);
        out_desc.setUsage(MTLTextureUsage::ShaderWrite);
        let out = device
            .newTextureWithDescriptor(&out_desc)
            .expect("out texture");
        let cmd = gpu.queue().commandBuffer().expect("command buffer");
        let enc = cmd.computeCommandEncoder().expect("compute encoder");
        enc.setComputePipelineState(&ps);
        unsafe {
            enc.setTexture_atIndex(Some(&view), 0);
            enc.setTexture_atIndex(Some(&out), 1);
        }
        enc.dispatchThreads_threadsPerThreadgroup(
            MTLSize {
                width: 1,
                height: 1,
                depth: 1,
            },
            MTLSize {
                width: 1,
                height: 1,
                depth: 1,
            },
        );
        enc.endEncoding();
        crate::compute::complete_command(&cmd).expect("readback dispatch completes");
        let mut vals = [0u32; 4];
        unsafe {
            out.getBytes_bytesPerRow_fromRegion_mipmapLevel(
                NonNull::new(vals.as_mut_ptr().cast::<c_void>()).unwrap(),
                16,
                MTLRegion {
                    origin: objc2_metal::MTLOrigin { x: 0, y: 0, z: 0 },
                    size: MTLSize {
                        width: 1,
                        height: 1,
                        depth: 1,
                    },
                },
                0,
            )
        };
        println!(
            "probe-write readback texel(0,0) via X32 plain view: uint4={vals:?} (0xAB=171 means write did not land, 0xCD=205 means write landed)"
        );
        assert_eq!(
            vals,
            [0xcd, 0, 0, 1],
            "X32_Stencil8 UAV write probe: expected written stencil 0xCD at texel (0,0)"
        );
    }

    /// Hardware verification of the production write slice (ignored):
    /// place a retained DS texture, clear it (depth 0.5 / stencil
    /// 0xAB), write stencil 0x5A at texel (2,1) through
    /// `phoenix_v368_write_stencil_texels`, then read back (a) the
    /// stencil at (2,1) through a plain uint view — expect 0x5A —
    /// (b) a neighbouring texel (0,0) — expect the cleared 0xAB, and
    /// (c) the depth at (2,1) through the parent — expect 0.5
    /// unchanged. Run explicitly:
    /// `cargo test -p xenora-metal stencil_uav_write_fn_on_hardware -- --ignored --nocapture`
    #[test]
    #[ignore = "hardware verification; run explicitly with --ignored --nocapture"]
    fn stencil_uav_write_fn_on_hardware() {
        use objc2_metal::{MTLComputeCommandEncoder, MTLLibrary};
        let gpu = NativeCompute::new().expect("native Metal device");
        // 4x4 single-sample DS: DXGI 20 tags the placement depth.
        let placed = gpu
            .phoenix_v370_place_typed(4, 4, 1, true, 8 * 16, None, 20, 1)
            .expect("DS placement");
        gpu.phoenix_v18_clear_msaa(&placed, None, Some(0.5), Some(0xab))
            .expect("DS clear");
        gpu.phoenix_v368_write_stencil_texels(&placed, &[(2, 1, 0x5a)])
            .expect("stencil UAV write dispatch");
        let device = gpu.device();
        const MSL: &str = r#"
#include <metal_stdlib>
using namespace metal;
kernel void rd_stencil(texture2d<uint> t [[texture(0)]], texture2d<uint, access::write> o [[texture(1)]], uint2 gid [[thread_position_in_grid]]) {
    uint2 c = gid.x == 0 ? uint2(2, 1) : uint2(0, 0);
    o.write(t.read(c), gid);
}
kernel void rd_depth(texture2d<float> t [[texture(0)]], texture2d<float, access::write> o [[texture(1)]], uint2 gid [[thread_position_in_grid]]) {
    o.write(t.read(uint2(2, 1), 0), gid);
}
"#;
        let lib = device
            .newLibraryWithSource_options_error(&NSString::from_str(MSL), None)
            .expect("readback library");
        let out_tex = |fmt: MTLPixelFormat| {
            let d = unsafe {
                MTLTextureDescriptor::texture2DDescriptorWithPixelFormat_width_height_mipmapped(
                    fmt, 2, 1, false,
                )
            };
            d.setStorageMode(MTLStorageMode::Shared);
            d.setUsage(MTLTextureUsage::ShaderWrite);
            device.newTextureWithDescriptor(&d).expect("out texture")
        };
        let run = |kernel: &str, src: &ProtocolObject<dyn MTLTexture>, fmt: MTLPixelFormat| {
            let f = lib
                .newFunctionWithName(&NSString::from_str(kernel))
                .expect("readback function");
            let ps = device
                .newComputePipelineStateWithFunction_error(&f)
                .expect("readback pipeline");
            let out = out_tex(fmt);
            let cmd = gpu.queue().commandBuffer().expect("command buffer");
            let enc = cmd.computeCommandEncoder().expect("compute encoder");
            enc.setComputePipelineState(&ps);
            unsafe {
                enc.setTexture_atIndex(Some(src), 0);
                enc.setTexture_atIndex(Some(&out), 1);
            }
            enc.dispatchThreads_threadsPerThreadgroup(
                MTLSize {
                    width: 2,
                    height: 1,
                    depth: 1,
                },
                MTLSize {
                    width: 2,
                    height: 1,
                    depth: 1,
                },
            );
            enc.endEncoding();
            crate::compute::complete_command(&cmd).expect("readback dispatch");
            out
        };
        let stencil_view = placed
            .phoenix_v368_stencil_uav_view()
            .expect("plain X32 UAV view");
        let stencil_out = run("rd_stencil", &stencil_view, MTLPixelFormat::RGBA32Uint);
        let mut stencil = [0u32; 8];
        unsafe {
            stencil_out.getBytes_bytesPerRow_fromRegion_mipmapLevel(
                NonNull::new(stencil.as_mut_ptr().cast::<c_void>()).unwrap(),
                32,
                MTLRegion {
                    origin: objc2_metal::MTLOrigin { x: 0, y: 0, z: 0 },
                    size: MTLSize {
                        width: 2,
                        height: 1,
                        depth: 1,
                    },
                },
                0,
            )
        };
        println!(
            "write-fn readback: texel(2,1)={:?} texel(0,0)={:?}",
            &stencil[0..4],
            &stencil[4..8]
        );
        assert_eq!(&stencil[0..4], &[0x5a, 0, 0, 1], "written stencil at (2,1)");
        assert_eq!(&stencil[4..8], &[0xab, 0, 0, 1], "neighbour keeps clear");
        let depth_tex = placed.phoenix_v368_depth_texture().expect("parent DS");
        let depth_out = run("rd_depth", depth_tex, MTLPixelFormat::RGBA32Float);
        let mut depth = [0f32; 8];
        unsafe {
            depth_out.getBytes_bytesPerRow_fromRegion_mipmapLevel(
                NonNull::new(depth.as_mut_ptr().cast::<c_void>()).unwrap(),
                32,
                MTLRegion {
                    origin: objc2_metal::MTLOrigin { x: 0, y: 0, z: 0 },
                    size: MTLSize {
                        width: 2,
                        height: 1,
                        depth: 1,
                    },
                },
                0,
            )
        };
        println!("write-fn depth readback at (2,1): {:?}", &depth[0..4]);
        assert_eq!(depth[0], 0.5, "depth at written texel unchanged");
    }
}

#[cfg(test)]
mod staging_readback_tests {
    use super::*;

    /// Serializes the device tests that share the process-global staging
    /// buffer pool: Cargo runs a module's tests on parallel threads, so a
    /// purge in one test could otherwise empty the pool another test is
    /// asserting reuse against. A poisoned lock still serializes.
    static STAGING_POOL_TEST_LOCK: Mutex<()> = Mutex::new(());

    fn lock_staging_pool_tests() -> MutexGuard<'static, ()> {
        STAGING_POOL_TEST_LOCK
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    #[test]
    fn placed_shared_exponent_preserves_native_format() {
        let gpu = NativeCompute::new().expect("native Metal device");
        let place = |samples, bytes| {
            gpu.phoenix_v370_place_typed(1920, 1080, samples, false, bytes, None, 67, 1)
        };
        assert!(place(1, 1920 * 1080 * 4 - 1).is_err());
        assert!(place(2, 0xfe0000).is_err());
        let placed = place(1, 0x7f0000).expect("shared-exponent placement");
        assert_eq!(placed._texture.0.pixelFormat(), MTLPixelFormat::RGB9E5Float);
    }

    #[test]
    fn resolve_rgba8_reads_cleared_msaa_into_uninitialized_capacity() {
        let _guard = lock_staging_pool_tests();
        let gpu = NativeCompute::new().expect("native Metal device");
        let msaa = gpu
            .phoenix_v16_place_msaa(8, 8, 4, false, 4194304, None)
            .expect("MSAA placement");
        gpu.phoenix_v18_clear_msaa(&msaa, Some([64, 128, 192, 255]), None, None)
            .expect("clear");
        // The result Vec is read into uninitialized capacity (no
        // zero-fill); every returned byte must be the resolved texel,
        // on the first call and on the pooled-texture second call.
        let pixels = gpu.phoenix_v368_resolve_rgba8(&msaa).expect("resolve");
        assert_eq!(pixels.len(), 8 * 8 * 4);
        assert!(pixels.chunks_exact(4).all(|p| p == [64, 128, 192, 255]));
        assert_eq!(
            gpu.phoenix_v368_resolve_rgba8(&msaa)
                .expect("resolve again"),
            pixels
        );
    }

    #[test]
    fn staging_buffers_reuse_across_resources_at_different_extents() {
        let _guard = lock_staging_pool_tests();
        let gpu = NativeCompute::new().expect("native Metal device");
        // Large readback first: its staging buffer returns to the
        // process-global pool sized 256*9 bytes.
        let big = gpu
            .phoenix_v370_place_typed(64, 9, 1, false, 65536, None, 87, 1)
            .expect("large placement");
        gpu.phoenix_v18_clear_msaa(&big, Some([255, 64, 32, 127]), None, None)
            .expect("clear large");
        assert_eq!(
            gpu.phoenix_v370_read_color(&big).expect("read large"),
            [32, 64, 255, 127].repeat(64 * 9)
        );
        // A smaller placement (512-byte staging need) on a different
        // retained resource then uploads and reads back through a
        // pooled oversized buffer; bytes must stay exact across two
        // upload/readback cycles with distinct patterns.
        let small = gpu
            .phoenix_v370_place_typed(17, 2, 1, false, 65536, None, 87, 1)
            .expect("small placement");
        for tag in [3u8, 197u8] {
            let pixels: Vec<u8> = (0..2)
                .flat_map(|y| (0..17).flat_map(move |x| [x, y, tag, 255]))
                .collect();
            gpu.phoenix_v370_write_bgra(&small, &pixels)
                .expect("upload small");
            assert_eq!(
                gpu.phoenix_v370_read_color(&small).expect("read small"),
                pixels
            );
        }
        // And the large resource still reads back byte-exact afterwards.
        assert_eq!(
            gpu.phoenix_v370_read_color(&big).expect("read large again"),
            [32, 64, 255, 127].repeat(64 * 9)
        );
    }

    fn shared_test_texture(
        gpu: &NativeCompute,
        format: MTLPixelFormat,
        width: usize,
        height: usize,
    ) -> Retained<ProtocolObject<dyn MTLTexture>> {
        autoreleasepool(|_| {
            // SAFETY: test dimensions are small positive constants.
            let desc = unsafe {
                MTLTextureDescriptor::texture2DDescriptorWithPixelFormat_width_height_mipmapped(
                    format, width, height, false,
                )
            };
            desc.setStorageMode(MTLStorageMode::Shared);
            desc.setUsage(MTLTextureUsage::RenderTarget | MTLTextureUsage::ShaderRead);
            gpu.device()
                .newTextureWithDescriptor(&desc)
                .expect("shared test texture")
        })
    }

    fn shared_texture_bytes(
        texture: &ProtocolObject<dyn MTLTexture>,
        width: usize,
        height: usize,
        bpp: usize,
    ) -> Vec<u8> {
        let byte_len = width * height * bpp;
        let mut bytes = Vec::with_capacity(byte_len);
        let spare = &mut bytes.spare_capacity_mut()[..byte_len];
        // SAFETY: spare has byte_len writable slots and the region is
        // the whole single-mip texture with tight rows.
        unsafe {
            texture.getBytes_bytesPerRow_fromRegion_mipmapLevel(
                NonNull::new(spare.as_mut_ptr().cast()).expect("non-null readback buffer"),
                width * bpp,
                MTLRegion {
                    origin: MTLOrigin { x: 0, y: 0, z: 0 },
                    size: MTLSize {
                        width,
                        height,
                        depth: 1,
                    },
                },
                0,
            );
        }
        // SAFETY: getBytes initialized all byte_len bytes above.
        unsafe { bytes.set_len(byte_len) };
        bytes
    }

    #[test]
    fn resolve_and_copy_destination_predicates_require_exact_match() {
        use MTLPixelFormat as F;
        // Resolve destination: RGBA8Unorm, source extent, single sample.
        assert!(phoenix_resolve_dst_matches(
            F::RGBA8Unorm,
            [8, 4],
            1,
            [8, 4]
        ));
        assert!(!phoenix_resolve_dst_matches(
            F::BGRA8Unorm,
            [8, 4],
            1,
            [8, 4]
        ));
        assert!(!phoenix_resolve_dst_matches(
            F::RGBA8Unorm,
            [8, 5],
            1,
            [8, 4]
        ));
        assert!(!phoenix_resolve_dst_matches(
            F::RGBA8Unorm,
            [8, 4],
            4,
            [8, 4]
        ));
        // Copy destination: format identity with the source, extent,
        // single sample. RGBA8 into BGRA8 (or the reverse) is refused.
        assert!(phoenix_copy_dst_matches(
            F::RGBA8Unorm,
            F::RGBA8Unorm,
            [8, 4],
            1,
            [8, 4]
        ));
        assert!(phoenix_copy_dst_matches(
            F::BGRA8Unorm,
            F::BGRA8Unorm,
            [8, 4],
            1,
            [8, 4]
        ));
        assert!(!phoenix_copy_dst_matches(
            F::RGBA8Unorm,
            F::BGRA8Unorm,
            [8, 4],
            1,
            [8, 4]
        ));
        assert!(!phoenix_copy_dst_matches(
            F::BGRA8Unorm,
            F::RGBA8Unorm,
            [8, 4],
            1,
            [8, 4]
        ));
        assert!(!phoenix_copy_dst_matches(
            F::RGBA8Unorm,
            F::RGBA8Unorm,
            [4, 4],
            1,
            [8, 4]
        ));
        assert!(!phoenix_copy_dst_matches(
            F::RGBA8Unorm,
            F::RGBA8Unorm,
            [8, 4],
            2,
            [8, 4]
        ));
    }

    #[test]
    fn resolve_into_texture_matches_cpu_readback_without_readback() {
        let _guard = lock_staging_pool_tests();
        let gpu = NativeCompute::new().expect("native Metal device");
        let msaa = gpu
            .phoenix_v16_place_msaa(8, 8, 4, false, 4194304, None)
            .expect("MSAA placement");
        gpu.phoenix_v18_clear_msaa(&msaa, Some([64, 128, 192, 255]), None, None)
            .expect("clear");
        let expected = gpu
            .phoenix_v368_resolve_rgba8(&msaa)
            .expect("resolve to CPU bytes");
        // Caller-retained destination: resolved texels are exact and
        // equal to the CPU-readback route's bytes.
        let dst = shared_test_texture(&gpu, MTLPixelFormat::RGBA8Unorm, 8, 8);
        gpu.phoenix_v368_resolve_rgba8_into(&msaa, &dst)
            .expect("resolve into texture");
        assert_eq!(shared_texture_bytes(&dst, 8, 8, 4), expected);
        // Queued variant: commit-only resolve, completion checked
        // through the shared wait helper before the bytes are read;
        // the resolved texels are byte-identical to the sync route.
        let queued_dst = shared_test_texture(&gpu, MTLPixelFormat::RGBA8Unorm, 8, 8);
        let queued_cmd = gpu
            .phoenix_v368_resolve_rgba8_into_queued(&msaa, &queued_dst)
            .expect("queued resolve into texture");
        crate::compute::wait_and_check_command(&queued_cmd).expect("queued resolve completion");
        assert_eq!(shared_texture_bytes(&queued_dst, 8, 8, 4), expected);
        // Fresh-texture variant resolves the same bytes.
        let owned = gpu
            .phoenix_v368_resolve_rgba8_texture(&msaa)
            .expect("resolve to owned texture");
        assert_eq!(shared_texture_bytes(&owned, 8, 8, 4), expected);
        // Refusals: mismatched destination extent, and a
        // single-sample source (not an MSAA texture at all).
        let short = shared_test_texture(&gpu, MTLPixelFormat::RGBA8Unorm, 8, 4);
        assert!(gpu.phoenix_v368_resolve_rgba8_into(&msaa, &short).is_err());
        assert!(
            gpu.phoenix_v368_resolve_rgba8_into_queued(&msaa, &short)
                .is_err()
        );
        let single = gpu
            .phoenix_v370_place_typed(8, 8, 1, false, 65536, None, 28, 1)
            .expect("single-sample placement");
        assert!(gpu.phoenix_v368_resolve_rgba8_into(&single, &dst).is_err());
        assert!(gpu.phoenix_v368_resolve_rgba8_texture(&single).is_err());
    }

    #[test]
    fn copy_color_to_texture_matches_cpu_readback_without_readback() {
        let _guard = lock_staging_pool_tests();
        let gpu = NativeCompute::new().expect("native Metal device");
        let src = gpu
            .phoenix_v370_place_typed(17, 2, 1, false, 65536, None, 28, 1)
            .expect("RGBA8 placement");
        gpu.phoenix_v18_clear_msaa(&src, Some([10, 20, 30, 255]), None, None)
            .expect("clear");
        let expected = gpu.phoenix_v370_read_color(&src).expect("read color");
        assert_eq!(expected, [10, 20, 30, 255].repeat(17 * 2));
        let dst = shared_test_texture(&gpu, MTLPixelFormat::RGBA8Unorm, 17, 2);
        gpu.phoenix_v370_copy_color_to_texture(&src, &dst)
            .expect("copy into texture");
        assert_eq!(shared_texture_bytes(&dst, 17, 2, 4), expected);
        // Queued variant: commit-only copy, completion checked through
        // the shared wait helper; bytes identical to the sync route.
        let queued_dst = shared_test_texture(&gpu, MTLPixelFormat::RGBA8Unorm, 17, 2);
        let queued_cmd = gpu
            .phoenix_v370_copy_color_to_texture_queued(&src, &queued_dst)
            .expect("queued copy into texture");
        crate::compute::wait_and_check_command(&queued_cmd).expect("queued copy completion");
        assert_eq!(shared_texture_bytes(&queued_dst, 17, 2, 4), expected);
        // Refusals: channel-swapped destination format and a
        // mismatched destination extent never receive a blit.
        let swapped = shared_test_texture(&gpu, MTLPixelFormat::BGRA8Unorm, 17, 2);
        assert!(
            gpu.phoenix_v370_copy_color_to_texture(&src, &swapped)
                .is_err()
        );
        let short = shared_test_texture(&gpu, MTLPixelFormat::RGBA8Unorm, 17, 1);
        assert!(
            gpu.phoenix_v370_copy_color_to_texture(&src, &short)
                .is_err()
        );
    }

    #[test]
    fn purge_staging_pool_drops_pooled_bytes_and_resolve_stays_exact() {
        let _guard = lock_staging_pool_tests();
        let gpu = NativeCompute::new().expect("native Metal device");
        let msaa = gpu
            .phoenix_v16_place_msaa(8, 8, 4, false, 4194304, None)
            .expect("MSAA placement");
        gpu.phoenix_v18_clear_msaa(&msaa, Some([64, 128, 192, 255]), None, None)
            .expect("clear");
        // The synchronous resolve returns its destination texture to the
        // placement's resolve-texture pool.
        let expected = gpu.phoenix_v368_resolve_rgba8(&msaa).expect("resolve");
        // An upload/readback pair returns its staging buffer to the
        // process-global buffer pool.
        let single = gpu
            .phoenix_v370_place_typed(8, 8, 1, false, 65536, None, 87, 1)
            .expect("single-sample placement");
        let pixels: Vec<u8> = (0..8)
            .flat_map(|y| (0..8).flat_map(move |x| [x, y, 9, 255]))
            .collect();
        gpu.phoenix_v370_write_bgra(&single, &pixels)
            .expect("upload");
        assert_eq!(
            gpu.phoenix_v370_read_color(&single).expect("read color"),
            pixels
        );
        assert!(
            global_pooled_staging_bytes() > 0,
            "readback pools a staging buffer"
        );
        assert!(
            msaa.staging_pool_bytes() > 0,
            "resolve pools a resolve texture"
        );
        // The free purge needs no placement and empties the process-global
        // buffer pool; the placement's purge delegates to it and also
        // empties its own resolve-texture pool.
        purge_staging_pool();
        assert_eq!(global_pooled_staging_bytes(), 0, "global pooled bytes");
        msaa.purge_staging_pool();
        assert_eq!(msaa.staging_pool_bytes(), 0, "placement pooled bytes");
        // Purging is semantics-preserving: the next resolve allocates
        // fresh staging objects and returns byte-identical pixels.
        assert_eq!(
            gpu.phoenix_v368_resolve_rgba8(&msaa)
                .expect("resolve after purge"),
            expected
        );
    }
}
