// SPDX-License-Identifier: GPL-3.0-or-later

//! Bounded Apple Silicon Unified Memory Architecture (UMA) zero-copy host buffers.
//!
//! Allocates 16 KiB VM-page-aligned host memory and wraps it directly into a
//! `StorageModeShared` `MTLBuffer` via `newBufferWithBytesNoCopy:length:options:deallocator:`,
//! avoiding host-to-device copies on Apple Silicon while pinning the backing
//! allocation until the wrapping `MTLBuffer` is dropped. The same wrapping also
//! serves caller-owned regions (for example dense guest physical pools): a
//! [`SharedHostRegion`] aliases the caller's bytes and retains the owner's
//! keeper until the last wrapper drops, so the guest mapping stays pinned.
//!
//! Direct-read audit: every host view on [`UmaSharedBuffer`] is bounded by
//! the *logical* byte count, never the page-rounded backing size —
//! `as_bytes`/`as_u32_slice` stop at `logical_bytes()`, and the
//! `*_range` views stop at the caller's subrange of it. The padding up to
//! the 16 KiB page boundary is Metal-visible (it is part of the wrapped
//! length) but never host-exposed, so no reader pays to touch pages that
//! hold no logical data. Callers that consume only part of a buffer
//! should prefer a range view over the whole-logical view. The one
//! unavoidable copy is [`UmaSharedBuffer::from_bytes`]'s seed (the source
//! is a borrowed slice); the allocation itself zero-fills via
//! `alloc_zeroed` with no explicit fill loop.

use std::alloc::{Layout, alloc_zeroed, dealloc};
use std::any::Any;
use std::ffi::c_void;
use std::ops::Range;
use std::ptr::NonNull;
use std::sync::Arc;

use objc2::msg_send;
use objc2::rc::{Retained, autoreleasepool};
use objc2::runtime::{AnyObject, ProtocolObject};
use objc2::sel;
use objc2_foundation::NSObjectProtocol;
use objc2_metal::{MTLBuffer, MTLDevice, MTLResourceOptions};

use crate::compute::MetalError;

/// Apple Silicon virtual memory page size required for zero-copy Metal wrapping.
pub const APPLE_VM_PAGE_SIZE: usize = 16 * 1024;

/// Upper bound on a single zero-copy UMA host buffer (`64 MiB`).
pub const MAX_UMA_BUFFER_BYTES: usize = 64 * 1024 * 1024;

struct PageAlignedBacking {
    ptr: NonNull<u8>,
    layout: Layout,
}

// SAFETY: `PageAlignedBacking` owns an exclusively allocated heap block with no
// interior sharing outside the enclosing `UmaSharedBuffer`.
unsafe impl Send for PageAlignedBacking {}
// SAFETY: Shared references only allow read-only host access while synchronized
// with GPU command completion via `&UmaSharedBuffer` / `&mut UmaSharedBuffer`.
unsafe impl Sync for PageAlignedBacking {}

impl PageAlignedBacking {
    fn allocate(aligned_bytes: usize) -> Result<Self, MetalError> {
        if aligned_bytes == 0
            || aligned_bytes > MAX_UMA_BUFFER_BYTES
            || !aligned_bytes.is_multiple_of(APPLE_VM_PAGE_SIZE)
        {
            return Err(MetalError::new(
                "UmaSharedBuffer::allocate",
                "byte length must be a non-zero multiple of 16 KiB within 64 MiB",
            ));
        }
        let layout = Layout::from_size_align(aligned_bytes, APPLE_VM_PAGE_SIZE).map_err(|_| {
            MetalError::new(
                "UmaSharedBuffer::allocate",
                "invalid page-aligned allocation layout",
            )
        })?;
        // SAFETY: `layout.size()` is non-zero and `layout.align()` is a power of two.
        // Zero-initialization guarantees every padding byte up to the page boundary is initialized.
        let raw = unsafe { alloc_zeroed(layout) };
        let ptr = NonNull::new(raw).ok_or_else(|| {
            MetalError::new(
                "UmaSharedBuffer::allocate",
                "page-aligned allocation failed",
            )
        })?;
        Ok(Self { ptr, layout })
    }
}

impl Drop for PageAlignedBacking {
    fn drop(&mut self) {
        // SAFETY: `self.ptr` was allocated via `alloc_zeroed(self.layout)`, and
        // `UmaSharedBuffer` declares `buffer` before `_backing` so Metal drops
        // its `MTLBuffer` wrapper before this allocation is freed.
        unsafe {
            dealloc(self.ptr.as_ptr(), self.layout);
        }
    }
}

/// Receives the span a completed GPU command touched in a wrapped host region.
///
/// A guest-memory owner installs one on a [`SharedHostRegion`] with
/// [`SharedHostRegion::with_completion_hook`] so GPU writes reach the same
/// bookkeeping as CPU stores. The loader's hook forwards the span to the
/// existing guest-write notification (`GraphicsContext::note_guest_write`, or
/// the counted CPU-write scope for spans already bound there) and to a sparse
/// reservation's write-watch `mark_written` once that metadata is integrated
/// with `GuestMemory`.
///
/// The hook runs on the submitting thread after the command buffer reaches a
/// terminal status, including an error status: a failed command may still have
/// written part of the span, and dirty tracking must not miss those bytes. It
/// must be fast and must not retain a pointer into the region.
pub trait CompletionHook: Send + Sync {
    /// Report that a completed command touched `span`, relative to the
    /// wrapped region's start. The span is a conservative bound: a read-only
    /// access is reported as touched, which over-approximates dirtiness but
    /// never misses a write.
    fn gpu_span_completed(&self, span: Range<usize>);
}

impl<F> CompletionHook for F
where
    F: Fn(Range<usize>) + Send + Sync,
{
    fn gpu_span_completed(&self, span: Range<usize>) {
        self(span);
    }
}

/// Zero-copy view of a caller-owned host region, for example one dense guest
/// physical pool. The region is neither copied nor owned: `keeper` is retained
/// until the last clone (one per wrapping `MTLBuffer`) is dropped, so the guest
/// mapping cannot go away while a command still references it.
///
/// The keeper is a plain `Any` payload: this module never inspects it, it only
/// keeps it alive. A guest-memory owner passes its pool handle, and a test can
/// pass a drop-counting probe. A guest-memory owner also attaches a
/// [`CompletionHook`], shared by every clone, which is notified with the
/// touched span after a command using the wrapping buffer completes.
pub struct SharedHostRegion {
    ptr: NonNull<u8>,
    len: usize,
    keeper: Arc<dyn Any + Send + Sync>,
    completion_hook: Option<Arc<dyn CompletionHook>>,
}

// SAFETY: the keeper is `Send + Sync` and the region is only mutated through
// `&mut self`; the pointer is a borrowed guest mapping the keeper pins.
unsafe impl Send for SharedHostRegion {}
// SAFETY: shared references expose read-only views; mutation requires `&mut`.
unsafe impl Sync for SharedHostRegion {}

impl SharedHostRegion {
    /// Wrap `ptr..ptr + len` without copying.
    ///
    /// # Safety
    ///
    /// `ptr` must point to `len` initialized, readable bytes that stay valid
    /// for as long as any clone of the returned region lives, and `keeper` must
    /// keep that memory mapped and free of unsynchronized mutation until it is
    /// dropped. `len` must be a nonzero multiple of [`APPLE_VM_PAGE_SIZE`] no
    /// larger than [`MAX_UMA_BUFFER_BYTES`], and `ptr` must be
    /// [`APPLE_VM_PAGE_SIZE`]-aligned.
    pub unsafe fn new<K>(ptr: NonNull<u8>, len: usize, keeper: K) -> Result<Self, MetalError>
    where
        K: Any + Send + Sync,
    {
        if len == 0 || len > MAX_UMA_BUFFER_BYTES || !len.is_multiple_of(APPLE_VM_PAGE_SIZE) {
            return Err(MetalError::new(
                "SharedHostRegion::new",
                "byte length must be a non-zero multiple of 16 KiB within 64 MiB",
            ));
        }
        if !(ptr.as_ptr() as usize).is_multiple_of(APPLE_VM_PAGE_SIZE) {
            return Err(MetalError::new(
                "SharedHostRegion::new",
                "host region must be 16 KiB aligned for zero-copy Metal wrapping",
            ));
        }
        Ok(Self {
            ptr,
            len,
            keeper: Arc::new(keeper),
            completion_hook: None,
        })
    }

    /// Wrap the largest page-aligned interior of `ptr..ptr + len` (capped at
    /// [`MAX_UMA_BUFFER_BYTES`]) without copying, returning the region and the
    /// byte offset of the window from `ptr`.
    ///
    /// Apple documents `newBufferWithBytesNoCopy:length:options:deallocator:`
    /// as requiring a page-aligned pointer, a length that is a page multiple
    /// and an allocation inside one VM region. A dense guest pool is not
    /// guaranteed to start or end on a page boundary, so this rounds the start
    /// up and the end down: the head and tail bytes that do not fill a whole
    /// page are never wrapped or exposed by the returned region. Returns
    /// `None` when no whole page fits or the address range overflows.
    ///
    /// # Safety
    ///
    /// `ptr` must point to `len` initialized, readable bytes that stay valid
    /// for as long as the returned region lives, and `keeper` must keep that
    /// memory mapped and free of unsynchronized mutation until it is dropped.
    pub unsafe fn interior_of<K>(ptr: NonNull<u8>, len: usize, keeper: K) -> Option<(Self, usize)>
    where
        K: Any + Send + Sync,
    {
        let (offset, window) = aligned_uma_window(ptr.as_ptr() as usize, len)?;
        // SAFETY: the window lies inside `ptr..ptr + len` by construction, is
        // 16 KiB aligned and a page multiple, and the caller's contract covers
        // the whole range. `offset < len` so the pointer stays in bounds.
        let region =
            unsafe { Self::new(NonNull::new(ptr.as_ptr().add(offset))?, window, keeper) }.ok()?;
        Some((region, offset))
    }

    /// Attach the guest-write completion hook. Every clone shares it, exactly
    /// like the keeper, so a hook installed before wrapping is still notified
    /// when the last in-flight wrapper completes.
    pub fn with_completion_hook(mut self, hook: Arc<dyn CompletionHook>) -> Self {
        self.completion_hook = Some(hook);
        self
    }

    /// Report that a GPU command touching `span` (relative to the region
    /// start) has completed, forwarding it to the completion hook if one is
    /// installed.
    ///
    /// The span is bounds-checked against the wrapped length and an empty span
    /// is ignored. Without a hook this is a no-op: a caller-owned region that
    /// is not guest memory has nothing to mark.
    pub fn note_gpu_completion(&self, span: Range<usize>) -> Result<(), MetalError> {
        if span.start > span.end || span.end > self.len {
            return Err(MetalError::new(
                "SharedHostRegion::note_gpu_completion",
                format!(
                    "completed span {}..{} outside wrapped length {}",
                    span.start, span.end, self.len
                ),
            ));
        }
        if span.is_empty() {
            return Ok(());
        }
        if let Some(hook) = &self.completion_hook {
            hook.gpu_span_completed(span);
        }
        Ok(())
    }

    /// Byte length of the wrapped region.
    pub const fn len(&self) -> usize {
        self.len
    }

    /// Whether the region has no bytes. Always false: lengths are validated
    /// as nonzero by [`Self::new`].
    pub const fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Host virtual address of the wrapped region.
    pub fn host_address(&self) -> usize {
        self.ptr.as_ptr() as usize
    }

    /// Read-only view over the region: the caller's exact bytes, no copy.
    pub fn as_bytes(&self) -> &[u8] {
        // SAFETY: `new` requires `len` initialized bytes kept valid by `keeper`.
        unsafe { std::slice::from_raw_parts(self.ptr.as_ptr(), self.len) }
    }

    /// Mutable view over the region. `&mut self` guarantees exclusive host
    /// access; callers must not hold it across GPU work that reads the region.
    pub fn as_bytes_mut(&mut self) -> &mut [u8] {
        // SAFETY: as `as_bytes`, plus `&mut self` exclusivity.
        unsafe { std::slice::from_raw_parts_mut(self.ptr.as_ptr(), self.len) }
    }
}

impl Clone for SharedHostRegion {
    fn clone(&self) -> Self {
        Self {
            ptr: self.ptr,
            len: self.len,
            keeper: Arc::clone(&self.keeper),
            completion_hook: self.completion_hook.as_ref().map(Arc::clone),
        }
    }
}

/// Storage behind a zero-copy `MTLBuffer`: either a host allocation this type
/// owns, or a caller-owned region pinned by a shared keeper.
enum BufferBacking {
    Owned(PageAlignedBacking),
    Shared(SharedHostRegion),
}

impl BufferBacking {
    fn host_ptr(&self) -> NonNull<u8> {
        match self {
            Self::Owned(backing) => backing.ptr,
            Self::Shared(region) => region.ptr,
        }
    }
}

/// Timing breakdown for a synchronous zero-copy UMA compute dispatch.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct UmaRunTiming {
    pub library_seconds: f64,
    pub pipeline_seconds: f64,
    pub gpu_seconds: f64,
    pub host_seconds: f64,
}

/// Page-aligned Apple Silicon UMA allocation wrapped directly by a `StorageModeShared` `MTLBuffer`.
///
/// Field declaration order matters: `buffer` is dropped BEFORE `_backing` so
/// Metal releases the zero-copy wrapper before the host allocation is freed.
pub struct UmaSharedBuffer {
    buffer: Retained<ProtocolObject<dyn MTLBuffer>>,
    _backing: BufferBacking,
    logical_bytes: usize,
    aligned_bytes: usize,
}

// SAFETY: `UmaSharedBuffer` owns both its `MTLBuffer` handle (not cloned externally)
// and its page-aligned host allocation, synchronizing mutable access via `&mut self`.
unsafe impl Send for UmaSharedBuffer {}

impl UmaSharedBuffer {
    /// Allocates at least `min_bytes` rounded up to [`APPLE_VM_PAGE_SIZE`] and
    /// wraps the allocation zero-copy for `device`.
    pub fn allocate_aligned(
        device: &ProtocolObject<dyn MTLDevice>,
        min_bytes: usize,
    ) -> Result<Self, MetalError> {
        if !device.hasUnifiedMemory() {
            return Err(MetalError::new(
                "hasUnifiedMemory",
                "zero-copy UMA buffers require Unified Memory Architecture",
            ));
        }
        if min_bytes == 0 || min_bytes > MAX_UMA_BUFFER_BYTES {
            return Err(MetalError::new(
                "UmaSharedBuffer::allocate_aligned",
                format!("byte length {min_bytes} outside 1..={MAX_UMA_BUFFER_BYTES}"),
            ));
        }
        let aligned_bytes = min_bytes
            .checked_next_multiple_of(APPLE_VM_PAGE_SIZE)
            .filter(|&len| len <= MAX_UMA_BUFFER_BYTES)
            .ok_or_else(|| {
                MetalError::new(
                    "UmaSharedBuffer::allocate_aligned",
                    "page-aligned byte length exceeds 64 MiB limit",
                )
            })?;
        Self::allocate_with_logical(device, min_bytes, aligned_bytes)
    }

    /// Allocates an exact page-multiple byte count and wraps it zero-copy.
    pub fn allocate_exact_pages(
        device: &ProtocolObject<dyn MTLDevice>,
        byte_len: usize,
    ) -> Result<Self, MetalError> {
        if !device.hasUnifiedMemory() {
            return Err(MetalError::new(
                "hasUnifiedMemory",
                "zero-copy UMA buffers require Unified Memory Architecture",
            ));
        }
        Self::allocate_with_logical(device, byte_len, byte_len)
    }

    /// Allocates a page-aligned zero-copy UMA buffer seeded with `bytes`.
    pub fn from_bytes(
        device: &ProtocolObject<dyn MTLDevice>,
        bytes: &[u8],
    ) -> Result<Self, MetalError> {
        let mut uma = Self::allocate_aligned(device, bytes.len())?;
        uma.as_bytes_mut_range(0..bytes.len())?
            .copy_from_slice(bytes);
        Ok(uma)
    }

    /// Wrap a caller-owned dense host region (for example one guest physical
    /// pool) as a no-copy `StorageModeShared` `MTLBuffer`.
    ///
    /// The region's keeper is retained for as long as this buffer lives, so the
    /// guest mapping stays pinned until every in-flight command that could
    /// reference it has finished and this handle drops. Callers must keep the
    /// handle alive until command completion, exactly like
    /// [`NativeCompute::dispatch_uma_words`](crate::NativeCompute::dispatch_uma_words).
    pub fn wrap_shared_region(
        device: &ProtocolObject<dyn MTLDevice>,
        region: SharedHostRegion,
    ) -> Result<Self, MetalError> {
        if !device.hasUnifiedMemory() {
            return Err(MetalError::new(
                "hasUnifiedMemory",
                "zero-copy UMA buffers require Unified Memory Architecture",
            ));
        }
        let bytes = region.len();
        Self::wrap_backing(device, bytes, bytes, BufferBacking::Shared(region))
    }

    fn allocate_with_logical(
        device: &ProtocolObject<dyn MTLDevice>,
        logical_bytes: usize,
        aligned_bytes: usize,
    ) -> Result<Self, MetalError> {
        let backing = BufferBacking::Owned(PageAlignedBacking::allocate(aligned_bytes)?);
        Self::wrap_backing(device, logical_bytes, aligned_bytes, backing)
    }

    fn wrap_backing(
        device: &ProtocolObject<dyn MTLDevice>,
        logical_bytes: usize,
        aligned_bytes: usize,
        backing: BufferBacking,
    ) -> Result<Self, MetalError> {
        let selector = sel!(newBufferWithBytesNoCopy:length:options:deallocator:);
        if !device.respondsToSelector(selector) {
            return Err(MetalError::new(
                "newBufferWithBytesNoCopy",
                "Metal device does not expose newBufferWithBytesNoCopy:length:options:deallocator:",
            ));
        }

        let buffer: Retained<ProtocolObject<dyn MTLBuffer>> = autoreleasepool(|_| {
            let raw_ptr = backing.host_ptr().as_ptr().cast::<c_void>();
            // SAFETY: `raw_ptr` points to `aligned_bytes` initialized bytes aligned
            // to `APPLE_VM_PAGE_SIZE` (16 KiB), kept valid by `_backing` which
            // outlives `buffer` in this struct. Passing `deallocator: None` tells
            // Metal not to free the pointer when `MTLBuffer` is released.
            let wrapped: Option<Retained<ProtocolObject<dyn MTLBuffer>>> = unsafe {
                msg_send![
                    device,
                    newBufferWithBytesNoCopy: raw_ptr,
                    length: aligned_bytes,
                    options: MTLResourceOptions::StorageModeShared,
                    deallocator: None::<&AnyObject>
                ]
            };
            wrapped.ok_or_else(|| {
                MetalError::new(
                    "newBufferWithBytesNoCopy",
                    "Metal refused zero-copy buffer wrapping",
                )
            })
        })?;

        Ok(Self {
            buffer,
            _backing: backing,
            logical_bytes,
            aligned_bytes,
        })
    }

    /// Logical caller-requested byte count.
    pub const fn logical_bytes(&self) -> usize {
        self.logical_bytes
    }

    /// Page-aligned backing byte length registered with Metal.
    pub const fn aligned_bytes(&self) -> usize {
        self.aligned_bytes
    }

    /// Page padding past the logical bytes (`aligned - logical`, always
    /// below one 16 KiB page): Metal-visible but never host-exposed by
    /// this type's views.
    pub const fn padding_bytes(&self) -> usize {
        self.aligned_bytes - self.logical_bytes
    }

    /// The logical byte range (`0..logical_bytes()`): the only range any
    /// host view on this buffer can expose.
    pub const fn used_range(&self) -> Range<usize> {
        0..self.logical_bytes
    }

    /// Host virtual address of the page-aligned backing allocation.
    pub fn host_address(&self) -> usize {
        self._backing.host_ptr().as_ptr() as usize
    }

    /// Metal virtual pointer reported by `[MTLBuffer contents]`.
    pub fn metal_address(&self) -> usize {
        self.buffer.contents().as_ptr() as usize
    }

    /// Returns true if Metal mapped the exact host allocation without copying.
    pub fn is_zero_copy(&self) -> bool {
        self.host_address() == self.metal_address()
    }

    /// Read-only view over the logical byte range (`0..logical_bytes()`).
    pub fn as_bytes(&self) -> &[u8] {
        // SAFETY: `self._backing` keeps `aligned_bytes >= logical_bytes` initialized bytes valid.
        unsafe { std::slice::from_raw_parts(self._backing.host_ptr().as_ptr(), self.logical_bytes) }
    }

    /// Mutable view over the logical byte range (`0..logical_bytes()`).
    pub fn as_bytes_mut(&mut self) -> &mut [u8] {
        // SAFETY: `&mut self` guarantees exclusive host access while no synchronous
        // Metal command using this buffer is active.
        unsafe {
            std::slice::from_raw_parts_mut(self._backing.host_ptr().as_ptr(), self.logical_bytes)
        }
    }

    /// Read-only view over a subrange of the logical bytes. The range
    /// must lie within `0..logical_bytes()`; page padding is never
    /// reachable through any view of this buffer.
    pub fn as_bytes_range(&self, range: Range<usize>) -> Result<&[u8], MetalError> {
        let range = checked_logical_range(self.logical_bytes, range)?;
        // SAFETY: `range.end <= logical_bytes <= aligned_bytes`, and the
        // backing keeps `aligned_bytes` initialized bytes valid.
        Ok(unsafe {
            std::slice::from_raw_parts(
                self._backing.host_ptr().as_ptr().add(range.start),
                range.len(),
            )
        })
    }

    /// Mutable view over a subrange of the logical bytes; same bounds as
    /// [`Self::as_bytes_range`]. `&mut self` guarantees exclusive host
    /// access while no synchronous Metal command is active.
    pub fn as_bytes_mut_range(&mut self, range: Range<usize>) -> Result<&mut [u8], MetalError> {
        let range = checked_logical_range(self.logical_bytes, range)?;
        // SAFETY: as `as_bytes_range`, plus `&mut self` exclusivity.
        Ok(unsafe {
            std::slice::from_raw_parts_mut(
                self._backing.host_ptr().as_ptr().add(range.start),
                range.len(),
            )
        })
    }

    /// Convenience `u32` view over the logical bytes when byte length is a multiple of 4.
    pub fn as_u32_slice(&self) -> Result<&[u32], MetalError> {
        if !self
            .logical_bytes
            .is_multiple_of(std::mem::size_of::<u32>())
        {
            return Err(MetalError::new(
                "UmaSharedBuffer::as_u32_slice",
                "logical byte length is not a multiple of 4",
            ));
        }
        let words = self.logical_bytes / std::mem::size_of::<u32>();
        // SAFETY: Backing alignment is `16 KiB` (4-byte aligned), initialized, and
        // `words * 4 <= logical_bytes <= aligned_bytes`.
        Ok(unsafe {
            std::slice::from_raw_parts(self._backing.host_ptr().as_ptr().cast::<u32>(), words)
        })
    }

    /// Convenience mutable `u32` view over the logical bytes when byte length is a multiple of 4.
    pub fn as_u32_slice_mut(&mut self) -> Result<&mut [u32], MetalError> {
        if !self
            .logical_bytes
            .is_multiple_of(std::mem::size_of::<u32>())
        {
            return Err(MetalError::new(
                "UmaSharedBuffer::as_u32_slice_mut",
                "logical byte length is not a multiple of 4",
            ));
        }
        let words = self.logical_bytes / std::mem::size_of::<u32>();
        // SAFETY: `&mut self` ensures exclusive host access, 16 KiB alignment satisfies
        // `u32`, and `words * 4 <= logical_bytes <= aligned_bytes`.
        Ok(unsafe {
            std::slice::from_raw_parts_mut(self._backing.host_ptr().as_ptr().cast::<u32>(), words)
        })
    }

    /// Report that a GPU command touching `span` of this buffer has
    /// completed. For a buffer wrapping a caller-owned region the span is
    /// forwarded to that region's [`CompletionHook`], which is how GPU writes
    /// into guest memory reach the guest-write notification and reservation
    /// write-watch. Owned (non-guest) buffers have no observer: they return
    /// `Ok(())` after the same bounds check.
    pub fn note_gpu_completion(&self, span: Range<usize>) -> Result<(), MetalError> {
        let span = checked_logical_range(self.logical_bytes, span)?;
        match &self._backing {
            BufferBacking::Shared(region) => region.note_gpu_completion(span),
            BufferBacking::Owned(_) => Ok(()),
        }
    }

    pub(crate) fn metal_buffer(&self) -> &ProtocolObject<dyn MTLBuffer> {
        &self.buffer
    }
}

/// Largest 16 KiB-page-aligned window inside `base..base + len`, capped at
/// [`MAX_UMA_BUFFER_BYTES`], as `(offset_from_base, window_len)`.
///
/// Metal's zero-copy buffer wrapper requires a page-aligned pointer and a
/// page-multiple length, so the window starts at the next page boundary and
/// ends at the last complete page before `base + len`. `None` when no whole
/// page fits or the range overflows `usize`. Pure, for unit tests.
fn aligned_uma_window(base: usize, len: usize) -> Option<(usize, usize)> {
    let start = base.checked_next_multiple_of(APPLE_VM_PAGE_SIZE)?;
    let end = base.checked_add(len)? & !(APPLE_VM_PAGE_SIZE - 1);
    let end = end.min(start.checked_add(MAX_UMA_BUFFER_BYTES)?);
    if start >= end {
        return None;
    }
    Some((start - base, end - start))
}

/// Validate a caller range against a logical byte count: the range must
/// be ordered and end at or before `logical_bytes`. Pure, for unit tests.
fn checked_logical_range(
    logical_bytes: usize,
    range: Range<usize>,
) -> Result<Range<usize>, MetalError> {
    if range.start > range.end || range.end > logical_bytes {
        return Err(MetalError::new(
            "UmaSharedBuffer range",
            format!(
                "range {}..{} outside logical byte length {logical_bytes}",
                range.start, range.end
            ),
        ));
    }
    Ok(range)
}

#[cfg(test)]
mod tests {
    use super::{
        APPLE_VM_PAGE_SIZE, CompletionHook, MAX_UMA_BUFFER_BYTES, SharedHostRegion,
        aligned_uma_window, checked_logical_range,
    };
    use std::alloc::{Layout, alloc_zeroed, dealloc};
    use std::ops::Range;
    use std::ptr::NonNull;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    /// Keeper probe: counts how many times the retained payload was dropped.
    struct KeeperProbe(Arc<AtomicUsize>);

    impl Drop for KeeperProbe {
        fn drop(&mut self) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    #[test]
    fn shared_region_aliases_exact_host_bytes_and_releases_the_keeper_last() {
        let len = APPLE_VM_PAGE_SIZE;
        let layout = Layout::from_size_align(len, APPLE_VM_PAGE_SIZE).unwrap();
        // SAFETY: nonzero size with a power-of-two alignment.
        let raw = unsafe { alloc_zeroed(layout) };
        let ptr = NonNull::new(raw).expect("page-aligned host allocation");
        // SAFETY: `raw` is a live allocation of `len` bytes.
        unsafe { std::slice::from_raw_parts_mut(raw, len).fill(0xA5) };

        let drops = Arc::new(AtomicUsize::new(0));
        // SAFETY: the allocation outlives the region (freed after every clone
        // is dropped), is 16 KiB aligned, and is not mutated while shared.
        let region = unsafe {
            SharedHostRegion::new(ptr, len, KeeperProbe(Arc::clone(&drops)))
                .expect("wrap page-aligned host region")
        };

        // Exact bytes, not a copy: same address, same length, same contents.
        assert_eq!(region.host_address(), raw as usize);
        assert_eq!(region.as_bytes().as_ptr(), raw);
        assert_eq!(region.len(), len);
        assert!(!region.is_empty());
        assert!(region.as_bytes().iter().all(|&byte| byte == 0xA5));

        // A clone models a second in-flight command. A write through one view is
        // visible through the other and in the original allocation because they
        // alias the same bytes.
        let mut alias = region.clone();
        alias.as_bytes_mut()[0] = 0x5A;
        assert_eq!(region.as_bytes()[0], 0x5A);
        // SAFETY: `raw` is still a live `len`-byte allocation.
        assert_eq!(unsafe { *raw }, 0x5A);

        // The keeper is retained until the last alias is gone.
        assert_eq!(drops.load(Ordering::SeqCst), 0);
        drop(alias);
        assert_eq!(drops.load(Ordering::SeqCst), 0);
        drop(region);
        assert_eq!(drops.load(Ordering::SeqCst), 1);

        // The region never owned the allocation: the test still frees it.
        // SAFETY: allocated above with the same layout, and no region remains.
        unsafe { dealloc(raw, layout) };
    }

    #[test]
    fn completion_hook_receives_the_bounded_touched_span_through_clones() {
        let len = APPLE_VM_PAGE_SIZE;
        let layout = Layout::from_size_align(len, APPLE_VM_PAGE_SIZE).unwrap();
        // SAFETY: nonzero size with a power-of-two alignment.
        let raw = unsafe { alloc_zeroed(layout) };
        let ptr = NonNull::new(raw).expect("page-aligned host allocation");

        let seen: Arc<Mutex<Vec<Range<usize>>>> = Arc::new(Mutex::new(Vec::new()));
        let hook: Arc<dyn CompletionHook> = {
            let seen = Arc::clone(&seen);
            Arc::new(move |span: Range<usize>| seen.lock().unwrap().push(span))
        };
        // SAFETY: the allocation outlives the region, is 16 KiB aligned, and is
        // not mutated while the region is shared.
        let region =
            unsafe { SharedHostRegion::new(ptr, len, ()).unwrap() }.with_completion_hook(hook);
        // A clone models a second in-flight command wrapper: it shares the hook.
        let alias = region.clone();

        region.note_gpu_completion(32..96).unwrap();
        alias.note_gpu_completion(0..4).unwrap();
        // Empty spans touch nothing and are not reported.
        region.note_gpu_completion(64..64).unwrap();
        // Reversed and past-the-end spans are rejected before the hook runs.
        assert!(region.note_gpu_completion(8..4).is_err());
        assert!(region.note_gpu_completion(0..len + 1).is_err());
        assert_eq!(*seen.lock().unwrap(), vec![32..96, 0..4]);

        // No hook: the same bounds checks apply, but there is nothing to mark.
        // SAFETY: as above; the allocation is still live.
        let plain = unsafe { SharedHostRegion::new(ptr, len, ()).unwrap() };
        plain.note_gpu_completion(0..len).unwrap();
        assert!(plain.note_gpu_completion(0..len + 1).is_err());
        assert_eq!(*seen.lock().unwrap(), vec![32..96, 0..4]);

        drop(plain);
        drop(alias);
        drop(region);
        // SAFETY: allocated above with the same layout, and no region remains.
        unsafe { dealloc(raw, layout) };
    }

    #[test]
    fn shared_region_rejects_zero_misaligned_and_oversized_lengths() {
        let len = APPLE_VM_PAGE_SIZE;
        let layout = Layout::from_size_align(len, APPLE_VM_PAGE_SIZE).unwrap();
        // SAFETY: nonzero size with a power-of-two alignment.
        let raw = unsafe { alloc_zeroed(layout) };
        let ptr = NonNull::new(raw).expect("page-aligned host allocation");
        // SAFETY: `raw` is a live allocation of `len` bytes, and every rejected
        // call returns before reading the region.
        unsafe {
            assert!(SharedHostRegion::new(ptr, 0, ()).is_err());
            assert!(SharedHostRegion::new(ptr, len + 1, ()).is_err());
            assert!(
                SharedHostRegion::new(ptr, MAX_UMA_BUFFER_BYTES + APPLE_VM_PAGE_SIZE, ()).is_err()
            );
            let unaligned = NonNull::new(raw.add(4)).unwrap();
            assert!(SharedHostRegion::new(unaligned, len, ()).is_err());
            assert!(SharedHostRegion::new(ptr, len, ()).is_ok());
        }
        // SAFETY: allocated above with the same layout, and no region remains.
        unsafe { dealloc(raw, layout) };
    }

    #[test]
    fn aligned_window_keeps_whole_pages_and_caps_at_the_metal_limit() {
        let page = APPLE_VM_PAGE_SIZE;
        // Already aligned: the whole page multiple is usable.
        assert_eq!(aligned_uma_window(page, 3 * page), Some((0, 3 * page)));
        // A misaligned start drops the head; a ragged end drops the tail.
        assert_eq!(
            aligned_uma_window(page + 100, 3 * page),
            Some((page - 100, 2 * page))
        );
        // Exactly the cap is kept; anything past it is clipped, not wrapped.
        assert_eq!(
            aligned_uma_window(page, MAX_UMA_BUFFER_BYTES),
            Some((0, MAX_UMA_BUFFER_BYTES))
        );
        assert_eq!(
            aligned_uma_window(page, MAX_UMA_BUFFER_BYTES + page),
            Some((0, MAX_UMA_BUFFER_BYTES))
        );
        // No whole page fits.
        assert_eq!(aligned_uma_window(1, page - 1), None);
        assert_eq!(aligned_uma_window(page, 0), None);
        // Overflowing address arithmetic is rejected, never wrapped.
        assert_eq!(aligned_uma_window(usize::MAX - 10, 100), None);
    }

    #[test]
    fn interior_of_aliases_only_whole_pages_and_pins_the_keeper() {
        let page = APPLE_VM_PAGE_SIZE;
        let total = 4 * page;
        let layout = Layout::from_size_align(total, page).unwrap();
        // SAFETY: nonzero size with a power-of-two alignment.
        let raw = unsafe { alloc_zeroed(layout) };
        let ptr = NonNull::new(raw).expect("page-aligned host allocation");
        // SAFETY: `raw` is a live allocation of `total` bytes.
        unsafe { std::slice::from_raw_parts_mut(raw, total).fill(0x3C) };

        let drops = Arc::new(AtomicUsize::new(0));
        // Start 100 bytes into the allocation and span three pages: the window
        // must begin at the next boundary and end at the last complete page.
        // SAFETY: the range stays inside the allocation and nothing mutates it
        // while the region is shared; the probe keeper outlives the region.
        let head = unsafe { NonNull::new(raw.add(100)).unwrap() };
        let (region, offset) = unsafe {
            SharedHostRegion::interior_of(head, 3 * page, KeeperProbe(Arc::clone(&drops)))
                .expect("page-aligned interior")
        };
        assert_eq!(offset, page - 100);
        assert_eq!(region.host_address(), raw as usize + page);
        assert_eq!(region.len(), 2 * page);
        // Exact bytes, not a copy: the window aliases the original pages.
        // SAFETY: `raw` is a live `total`-byte allocation.
        assert_eq!(region.as_bytes(), unsafe {
            std::slice::from_raw_parts(raw.add(page), 2 * page)
        });

        // Too short for one whole page: nothing is wrapped.
        // SAFETY: the allocation is still live and the call reads nothing.
        assert!(unsafe { SharedHostRegion::interior_of(ptr, page - 1, ()) }.is_none());

        // The keeper is retained until the last wrapper drops.
        assert_eq!(drops.load(Ordering::SeqCst), 0);
        drop(region);
        assert_eq!(drops.load(Ordering::SeqCst), 1);
        // SAFETY: allocated above with the same layout, and no region remains.
        unsafe { dealloc(raw, layout) };
    }

    /// Hardware verification (ignored by default): wrap one dense host region
    /// (standing in for a guest pool) as a no-copy Shared `MTLBuffer`, write it
    /// from the CPU, and prove the GPU reads those exact bytes with no upload.
    ///
    /// `cargo test -p xenora-metal --lib shared_region_gpu_reads_guest_written_bytes -- --ignored --nocapture`
    #[test]
    #[ignore = "requires a Metal device; run explicitly with --ignored --nocapture"]
    fn shared_region_gpu_reads_guest_written_bytes() {
        const SCALE_ADD: &str = r#"
#include <metal_stdlib>
using namespace metal;
kernel void scale_add(device const uint *input [[buffer(0)]],
                      device uint *output [[buffer(1)]],
                      uint index [[thread_position_in_grid]]) {
    output[index] = input[index] * 3u + 7u;
}
"#;
        let ctx = crate::NativeCompute::new().expect("Metal context should open");
        let words = 256usize;
        let len = (words * std::mem::size_of::<u32>()).next_multiple_of(APPLE_VM_PAGE_SIZE);
        let backing = super::PageAlignedBacking::allocate(len).expect("page-aligned region");
        let host = backing.ptr.as_ptr();
        // SAFETY: `backing` owns `len` initialized bytes and outlives `guest`.
        let guest = unsafe { std::slice::from_raw_parts_mut(host, len) };
        for (index, word) in guest.chunks_exact_mut(4).enumerate() {
            word.copy_from_slice(
                &(index as u32)
                    .wrapping_mul(17)
                    .wrapping_add(1)
                    .to_le_bytes(),
            );
        }
        // SAFETY: `backing` is 16 KiB aligned, `len` is a page multiple, and it
        // is moved into the keeper so it outlives every wrapper of the region.
        let region = unsafe {
            SharedHostRegion::new(NonNull::new(host).unwrap(), len, backing)
                .expect("wrap host region")
        };
        let input = super::UmaSharedBuffer::wrap_shared_region(ctx.device(), region)
            .expect("zero-copy wrap");
        let mut output = ctx
            .allocate_uma_buffer(words * std::mem::size_of::<u32>())
            .expect("output UMA buffer");

        assert!(input.is_zero_copy(), "Metal must not copy the guest region");
        assert_eq!(input.host_address(), input.metal_address());

        ctx.dispatch_uma_words(SCALE_ADD, "scale_add", &input, &mut output, words)
            .expect("synchronous UMA compute");
        let expected: Vec<u32> = (0..words as u32)
            .map(|i| {
                i.wrapping_mul(17)
                    .wrapping_add(1)
                    .wrapping_mul(3)
                    .wrapping_add(7)
            })
            .collect();
        assert_eq!(
            output.as_u32_slice().expect("output words"),
            expected.as_slice()
        );
    }

    #[test]
    fn logical_range_accepts_ordered_in_bounds_ranges() {
        assert_eq!(checked_logical_range(100, 0..100).unwrap(), 0..100);
        assert_eq!(checked_logical_range(100, 10..42).unwrap(), 10..42);
        // Empty ranges, including at the logical end, are in bounds.
        assert_eq!(checked_logical_range(100, 100..100).unwrap(), 100..100);
        assert_eq!(checked_logical_range(0, 0..0).unwrap(), 0..0);
    }

    #[test]
    fn logical_range_rejects_past_end_and_reversed_ranges() {
        assert!(checked_logical_range(100, 0..101).is_err());
        assert!(checked_logical_range(100, 99..101).is_err());
        assert!(checked_logical_range(100, 50..49).is_err());
        assert!(checked_logical_range(100, 0..usize::MAX).is_err());
        assert!(checked_logical_range(0, 0..1).is_err());
    }
}
