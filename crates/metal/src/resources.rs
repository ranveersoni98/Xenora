// SPDX-License-Identifier: GPL-3.0-or-later

//! Heap-backed resident GPU resources with explicit ownership (`MTLHeap` +
//! `MTLResidencySet`).
//!
//! Provides a bounded `MTLHeapType::Placement` allocator that creates
//! `MTLBuffer` and `MTLTexture` resources at device-aligned heap offsets, tracks
//! caller-supplied guest virtual addresses without treating them as host
//! pointers, adds the backing heap to an `MTLResidencySet`, and releases heap
//! intervals deterministically when owned handles drop.

use std::collections::BTreeMap;
use std::ffi::c_void;
use std::ptr::{NonNull, copy_nonoverlapping};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use objc2::rc::{Retained, autoreleasepool};
use objc2::runtime::{NSObjectProtocol, ProtocolObject};
use objc2::sel;
use objc2_foundation::NSString;
use objc2_metal::{
    MTLAllocation, MTLBlitCommandEncoder, MTLBuffer, MTLCommandBuffer, MTLCommandEncoder,
    MTLCommandQueue, MTLDevice, MTLHeap, MTLHeapDescriptor, MTLHeapType, MTLOrigin, MTLPixelFormat,
    MTLRegion, MTLResidencySet, MTLResidencySetDescriptor, MTLResourceOptions, MTLSize,
    MTLStorageMode, MTLTexture, MTLTextureDescriptor, MTLTextureUsage,
};
use xenora_texture::{SamplerError, TextureMetadata};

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

struct ArenaState {
    device: SendSync<Retained<ProtocolObject<dyn MTLDevice>>>,
    heap: SendSync<Retained<ProtocolObject<dyn MTLHeap>>>,
    residency_set: SendSync<Retained<ProtocolObject<dyn MTLResidencySet>>>,
    storage: MTLStorageMode,
    resource_options: MTLResourceOptions,
    capacity: usize,
    used_bytes: usize,
    staging_count: usize,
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
                self.free_ranges.remove(index);
                let mut insert_at = index;
                if aligned > range.offset {
                    self.free_ranges.insert(
                        insert_at,
                        FreeRange {
                            offset: range.offset,
                            len: aligned - range.offset,
                        },
                    );
                    insert_at += 1;
                }
                if end < range_end {
                    self.free_ranges.insert(
                        insert_at,
                        FreeRange {
                            offset: end,
                            len: range_end - end,
                        },
                    );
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

impl Drop for ArenaState {
    fn drop(&mut self) {
        self.residency_set.0.endResidency();
        self.residency_set.0.removeAllAllocations();
        self.residency_set.0.commit();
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
        let device = compute.device();
        verify_heap_and_residency_capabilities(device)?;

        autoreleasepool(|_| {
            let heap_desc = MTLHeapDescriptor::new();
            heap_desc.setType(MTLHeapType::Placement);
            heap_desc.setStorageMode(storage);
            heap_desc.setResourceOptions(resource_options);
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
            residency_set.addAllocation(heap_alloc);
            residency_set.commit();
            residency_set.requestResidency();

            let state = ArenaState {
                device: SendSync(Retained::from(device)),
                heap: SendSync(heap),
                residency_set: SendSync(residency_set),
                storage,
                resource_options,
                capacity: actual_capacity,
                used_bytes: 0,
                staging_count: 0,
                identity,
                next_id: 1,
                free_ranges: vec![FreeRange {
                    offset: 0,
                    len: actual_capacity,
                }],
                live: BTreeMap::new(),
            };
            Ok(Self {
                state: Arc::new(Mutex::new(state)),
            })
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
        let (in_buf, out_buf, residency_set) = {
            let state = self.lock();
            if !std::ptr::eq(Retained::as_ptr(&state.device.0), compute.device()) {
                return Err(MetalError::new(
                    "device mismatch",
                    "heap arena belongs to a different Metal device",
                ));
            }
            let in_alloc = lookup_live_buffer(&state, input)?;
            let out_alloc = lookup_live_buffer(&state, output)?;
            (in_alloc, out_alloc, state.residency_set.clone())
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
}

impl HeapTexture {
    pub(crate) fn sample_on(
        &self,
        device: &ProtocolObject<dyn MTLDevice>,
    ) -> Result<ResidentSample<'_>, MetalError> {
        let state = self.arena.lock().unwrap_or_else(PoisonError::into_inner);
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
        Ok(ResidentSample {
            texture: &texture.0,
            residency: state.residency_set.0.clone(),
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
        let residency = {
            let state = arena.lock();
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
            state.residency_set.clone()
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
    _texture: SendSync<Retained<ProtocolObject<dyn MTLTexture>>>,
    bytes: usize,
}
impl PhoenixV16Msaa {
    /// The retained native texture (for in-place rendering into it).
    pub fn texture(&self) -> &Retained<ProtocolObject<dyn MTLTexture>> {
        &self._texture.0
    }

    pub fn aliases(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.heap, &other.heap)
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
        desc.setUsage(MTLTextureUsage::RenderTarget | MTLTextureUsage::ShaderRead);
        let req = device.heapTextureSizeAndAlignWithDescriptor(&desc);
        if req.size == 0
            || !req.align.is_power_of_two()
            || (samples > 1 && req.size > bytes)
            || req.size > 256 * 1024 * 1024
            || (samples == 1 && alias.is_some())
        {
            return Err(MetalError::new("MSAA placement", "host footprint or alias"));
        }
        let heap = if let Some(a) = alias {
            if a.bytes != bytes {
                return Err(MetalError::new("MSAA placement", "alias extent mismatch"));
            }
            Arc::clone(&a.heap)
        } else {
            let hd = MTLHeapDescriptor::new();
            hd.setType(MTLHeapType::Placement);
            hd.setStorageMode(MTLStorageMode::Private);
            hd.setResourceOptions(MTLResourceOptions::StorageModePrivate);
            hd.setSize(bytes.max(req.size));
            Arc::new(SendSync(device.newHeapWithDescriptor(&hd).ok_or_else(
                || MetalError::new("MSAA placement", "heap allocation failed"),
            )?))
        };
        if heap.0.size() < bytes {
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
            _texture: SendSync(texture),
            bytes,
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

impl NativeCompute {
    /// Resolve the contents of the retained RGBA8 MSAA texture into a real
    /// single-sample shared texture. Preserve the source samples.
    pub fn phoenix_v368_resolve_rgba8(
        &self,
        source: &PhoenixV16Msaa,
    ) -> Result<Vec<u8>, MetalError> {
        use objc2_metal::{MTLLoadAction, MTLRenderPassDescriptor, MTLStoreAction, MTLTextureType};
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
        autoreleasepool(|_| {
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
            let dst = self
                .device()
                .newTextureWithDescriptor(&desc)
                .ok_or_else(|| MetalError::new("V36.8 resolve", "destination allocation"))?;
            let pass = MTLRenderPassDescriptor::renderPassDescriptor();
            let c = unsafe { pass.colorAttachments().objectAtIndexedSubscript(0) };
            c.setTexture(Some(src));
            c.setResolveTexture(Some(&dst));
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
            crate::compute::complete_command(&cmd)?;
            let mut pixels = vec![0u8; w * h * 4];
            let region = MTLRegion {
                origin: MTLOrigin { x: 0, y: 0, z: 0 },
                size: MTLSize {
                    width: w,
                    height: h,
                    depth: 1,
                },
            };
            unsafe {
                dst.getBytes_bytesPerRow_fromRegion_mipmapLevel(
                    NonNull::from(pixels.as_mut_slice()).cast(),
                    w * 4,
                    region,
                    0,
                );
            }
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
        let tight = w
            * if src.pixelFormat() == MTLPixelFormat::R8Unorm {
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
            let dst = self
                .device()
                .newBufferWithLength_options(len, MTLResourceOptions::StorageModeShared)
                .ok_or_else(|| MetalError::new("V36.9 A8", "staging allocation"))?;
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
            // Only read bytes written by the blit, not row padding.
            let mut pixels = Vec::with_capacity(tight * h);
            for y in 0..h {
                unsafe {
                    pixels.extend_from_slice(std::slice::from_raw_parts(
                        dst.contents().cast::<u8>().as_ptr().add(y * row),
                        tight,
                    ));
                }
            }
            Ok(pixels)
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
            let src = self
                .device()
                .newBufferWithLength_options(len, MTLResourceOptions::StorageModeShared)
                .ok_or_else(|| MetalError::new("V37.0 BGRA upload", "staging"))?;
            for y in 0..h {
                unsafe {
                    std::ptr::copy_nonoverlapping(
                        pixels.as_ptr().add(y * tight),
                        src.contents().cast::<u8>().as_ptr().add(y * row),
                        tight,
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
            crate::compute::complete_command(&cmd)
        })
    }
}
