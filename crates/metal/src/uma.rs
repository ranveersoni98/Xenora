// SPDX-License-Identifier: GPL-3.0-or-later

//! Bounded Apple Silicon Unified Memory Architecture (UMA) zero-copy host buffers.
//!
//! Allocates 16 KiB VM-page-aligned host memory and wraps it directly into a
//! `StorageModeShared` `MTLBuffer` via `newBufferWithBytesNoCopy:length:options:deallocator:`,
//! avoiding host-to-device copies on Apple Silicon while pinning the backing
//! allocation until the wrapping `MTLBuffer` is dropped.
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
use std::ffi::c_void;
use std::ops::Range;
use std::ptr::NonNull;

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
    _backing: PageAlignedBacking,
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
        uma.as_bytes_mut()[..bytes.len()].copy_from_slice(bytes);
        Ok(uma)
    }

    fn allocate_with_logical(
        device: &ProtocolObject<dyn MTLDevice>,
        logical_bytes: usize,
        aligned_bytes: usize,
    ) -> Result<Self, MetalError> {
        let backing = PageAlignedBacking::allocate(aligned_bytes)?;
        let selector = sel!(newBufferWithBytesNoCopy:length:options:deallocator:);
        if !device.respondsToSelector(selector) {
            return Err(MetalError::new(
                "newBufferWithBytesNoCopy",
                "Metal device does not expose newBufferWithBytesNoCopy:length:options:deallocator:",
            ));
        }

        let buffer: Retained<ProtocolObject<dyn MTLBuffer>> = autoreleasepool(|_| {
            let raw_ptr = backing.ptr.as_ptr().cast::<c_void>();
            // SAFETY: `raw_ptr` points to `aligned_bytes` initialized bytes aligned
            // to `APPLE_VM_PAGE_SIZE` (16 KiB), owned by `_backing` which outlives
            // `buffer` in this struct. Passing `deallocator: None` tells Metal not
            // to free the pointer when `MTLBuffer` is released.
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
        self._backing.ptr.as_ptr() as usize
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
        // SAFETY: `self._backing` owns `aligned_bytes >= logical_bytes` initialized bytes.
        unsafe { std::slice::from_raw_parts(self._backing.ptr.as_ptr(), self.logical_bytes) }
    }

    /// Mutable view over the logical byte range (`0..logical_bytes()`).
    pub fn as_bytes_mut(&mut self) -> &mut [u8] {
        // SAFETY: `&mut self` guarantees exclusive host access while no synchronous
        // Metal command using this buffer is active.
        unsafe { std::slice::from_raw_parts_mut(self._backing.ptr.as_ptr(), self.logical_bytes) }
    }

    /// Read-only view over a subrange of the logical bytes. The range
    /// must lie within `0..logical_bytes()`; page padding is never
    /// reachable through any view of this buffer.
    pub fn as_bytes_range(&self, range: Range<usize>) -> Result<&[u8], MetalError> {
        let range = checked_logical_range(self.logical_bytes, range)?;
        // SAFETY: `range.end <= logical_bytes <= aligned_bytes`, and the
        // backing owns `aligned_bytes` initialized bytes.
        Ok(unsafe {
            std::slice::from_raw_parts(self._backing.ptr.as_ptr().add(range.start), range.len())
        })
    }

    /// Mutable view over a subrange of the logical bytes; same bounds as
    /// [`Self::as_bytes_range`]. `&mut self` guarantees exclusive host
    /// access while no synchronous Metal command is active.
    pub fn as_bytes_mut_range(&mut self, range: Range<usize>) -> Result<&mut [u8], MetalError> {
        let range = checked_logical_range(self.logical_bytes, range)?;
        // SAFETY: as `as_bytes_range`, plus `&mut self` exclusivity.
        Ok(unsafe {
            std::slice::from_raw_parts_mut(self._backing.ptr.as_ptr().add(range.start), range.len())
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
        Ok(unsafe { std::slice::from_raw_parts(self._backing.ptr.as_ptr().cast::<u32>(), words) })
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
            std::slice::from_raw_parts_mut(self._backing.ptr.as_ptr().cast::<u32>(), words)
        })
    }

    pub(crate) fn metal_buffer(&self) -> &ProtocolObject<dyn MTLBuffer> {
        &self.buffer
    }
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
    use super::checked_logical_range;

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
