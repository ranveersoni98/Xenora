// SPDX-License-Identifier: GPL-3.0-or-later

//! W^X-compliant native executable JIT memory allocator for Apple Silicon.
//!
//! Uses macOS `MAP_JIT` with `pthread_jit_write_protect_np` and cache invalidation.

use std::fmt;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicU64, Ordering};

const NOP: u32 = 0xD503_201F;
const B: u32 = 0x1400_0000;
static NEXT_EPOCH: AtomicU64 = AtomicU64::new(1);

unsafe extern "C" {
    fn pthread_jit_write_protect_np(enabled: i32);
    // Prepares written memory for execution; on Apple silicon this already
    // brackets the instruction-cache invalidation with data barriers.
    fn sys_icache_invalidate(start: *mut libc::c_void, len: usize);
}

/// Errors relating to JIT memory allocation and protection.
#[derive(Debug, PartialEq, Eq)]
pub enum JitError {
    AllocationFailed(i32),
    CapacityExceeded,
    InvalidMemoryProfile,
    ProtectionFailed,
    InvalidCodeHandle,
    InvalidBranchSite,
    BranchOutOfRange,
    UnexpectedInstruction,
}

impl fmt::Display for JitError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::AllocationFailed(err) => write!(f, "mmap MAP_JIT failed with errno {err}"),
            Self::CapacityExceeded => write!(f, "JIT code cache capacity exceeded"),
            Self::InvalidMemoryProfile => {
                write!(
                    f,
                    "XENORA_MEMORY_PROFILE must be auto, 8gib, 16gib, or 24gib"
                )
            }
            Self::ProtectionFailed => write!(f, "failed to alter JIT memory protection"),
            Self::InvalidCodeHandle => write!(f, "invalid, foreign or stale JIT code handle"),
            Self::InvalidBranchSite => write!(f, "invalid JIT branch site"),
            Self::BranchOutOfRange => write!(f, "JIT direct branch target out of range"),
            Self::UnexpectedInstruction => write!(f, "unexpected instruction at JIT branch site"),
        }
    }
}

impl std::error::Error for JitError {}

/// An emitted, nonempty block in one generation of a JIT allocation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct JitBlock {
    epoch: u64,
    offset: usize,
    len: usize,
}

/// A unique patch site reserved as an ARM64 NOP during block emission.
/// The unlinked instruction falls through to the block's existing exit path.
#[derive(Debug, PartialEq, Eq)]
pub struct JitBranchSite {
    epoch: u64,
    offset: usize,
    current_word: u32,
}

fn next_epoch() -> u64 {
    NEXT_EPOCH
        .try_update(Ordering::Relaxed, Ordering::Relaxed, |epoch| {
            epoch.checked_add(1)
        })
        .expect("JIT allocation epoch exhausted")
}

/// W^X-compliant JIT code buffer on macOS ARM64.
pub struct JitMemory {
    ptr: NonNull<u8>,
    capacity: usize,
    page_size: usize,
    publication_limit: usize,
    grow_on_demand: bool,
    used: usize,
    written_since_discard: usize,
    epoch: u64,
}

// JitMemory manages thread-independent JIT code memory (functions can be invoked across threads)
unsafe impl Send for JitMemory {}
unsafe impl Sync for JitMemory {}

impl JitMemory {
    /// Allocate a new JIT memory region using `MAP_JIT`.
    pub fn new(capacity: usize) -> Result<Self, JitError> {
        let page_size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
        let aligned_capacity = aligned_capacity(capacity, page_size)?;

        let ptr = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                aligned_capacity,
                libc::PROT_READ | libc::PROT_WRITE | libc::PROT_EXEC,
                libc::MAP_ANON | libc::MAP_PRIVATE | libc::MAP_JIT,
                -1,
                0,
            )
        };

        if ptr == libc::MAP_FAILED {
            let errno = unsafe { *libc::__error() };
            return Err(JitError::AllocationFailed(errno));
        }

        // Initialize to executable state by default (write-protected)
        unsafe {
            pthread_jit_write_protect_np(1);
        }

        Ok(Self {
            ptr: NonNull::new(ptr as *mut u8).unwrap(),
            capacity: aligned_capacity,
            page_size: page_size as usize,
            publication_limit: aligned_capacity,
            grow_on_demand: false,
            used: 0,
            written_since_discard: 0,
            epoch: next_epoch(),
        })
    }

    /// Base pointer of the JIT allocation.
    pub fn as_ptr(&self) -> *const u8 {
        self.ptr.as_ptr()
    }

    /// Total capacity in bytes.
    pub fn capacity(&self) -> usize {
        self.capacity
    }

    pub(crate) fn publication_limit(&self) -> usize {
        self.publication_limit
    }

    pub(crate) fn set_publication_limit(&mut self, limit: usize) {
        assert!(limit <= self.capacity && self.used <= limit);
        self.publication_limit = limit;
        // Pressure limits are hard ceilings, even on a staged arena.
        self.grow_on_demand = false;
    }

    fn reserve_emission(&mut self, count: usize) -> Result<usize, JitError> {
        if count == 0 {
            return Err(JitError::InvalidCodeHandle);
        }
        let ceiling = if self.grow_on_demand {
            self.capacity
        } else {
            self.publication_limit
        };
        let len = emit_len(self.used, count, ceiling)?;
        if self.used + len > self.publication_limit {
            // The full mapping already exists. Expanding publication in place
            // preserves every outstanding entry pointer and branch handle.
            self.set_publication_limit(self.capacity);
        }
        Ok(len)
    }

    /// Bytes emitted in the current epoch.
    pub fn used(&self) -> usize {
        self.used
    }

    /// Emit a nonempty ARM64 machine code block into the JIT memory.
    ///
    /// Automatically manages `pthread_jit_write_protect_np`, copies bytes
    /// and invalidates the instruction cache.
    pub fn emit_block(&mut self, instructions: &[u32]) -> Result<*const u8, JitError> {
        let bytes_len = self.reserve_emission(instructions.len())?;

        let emit_offset = self.used;
        let dst_ptr = unsafe { self.ptr.as_ptr().add(emit_offset) };

        unsafe {
            // 1. Enable write permission for this thread
            pthread_jit_write_protect_np(0);

            // 2. Copy machine instructions
            std::ptr::copy_nonoverlapping(instructions.as_ptr() as *const u8, dst_ptr, bytes_len);

            // 3. Invalidate I-cache (also syncs the D-cache on Apple silicon)
            sys_icache_invalidate(dst_ptr as *mut libc::c_void, bytes_len);

            // 4. Restore write-protection (executable only)
            pthread_jit_write_protect_np(1);
        }

        self.used += bytes_len;
        self.written_since_discard = self.written_since_discard.max(self.used);
        Ok(dst_ptr as *const u8)
    }

    /// Emit a nonempty block with explicitly reserved direct-branch sites.
    /// Each site must be an existing NOP, with strictly increasing word indices.
    /// Pass an empty site array to emit a block that is only a branch target.
    /// Return site handles inline so a short block needs no extra allocation.
    pub fn emit_linkable_block<const N: usize>(
        &mut self,
        instructions: &[u32],
        branch_word_indices: [usize; N],
    ) -> Result<(JitBlock, [JitBranchSite; N]), JitError> {
        if instructions.is_empty() {
            return Err(JitError::InvalidCodeHandle);
        }
        if branch_word_indices
            .windows(2)
            .any(|pair| pair[0] >= pair[1])
            || branch_word_indices
                .iter()
                .any(|&index| instructions.get(index) != Some(&NOP))
        {
            return Err(JitError::InvalidBranchSite);
        }
        let offset = self.used;
        self.emit_block(instructions)?;
        let block = JitBlock {
            epoch: self.epoch,
            offset,
            len: self.used - offset,
        };
        let sites = branch_word_indices.map(|index| JitBranchSite {
            epoch: self.epoch,
            offset: offset + index * 4,
            current_word: NOP,
        });
        Ok((block, sites))
    }

    /// Return a validated block entry. Invoking the resulting pointer remains unsafe.
    pub fn entry_ptr(&self, block: JitBlock) -> Result<*const u8, JitError> {
        self.validate_span(block.epoch, block.offset, block.len)?;
        Ok(unsafe { self.ptr.as_ptr().add(block.offset) })
    }

    /// Link a reserved site to the designated instruction within an emitted block.
    /// The target word index is relative to the block start.
    ///
    /// # Safety
    ///
    /// The caller must ensure no thread is executing or can enter this allocation
    /// during the patch. The writer must not be in a nested JIT write-protection
    /// scope, because protection is per thread. Synchronize with any other
    /// execution threads before permitting them to reenter. The source and
    /// target must obey compatible calling conventions. Guest-code validation
    /// and link lifetime management remain the caller's responsibility.
    pub unsafe fn link_branch(
        &mut self,
        site: &mut JitBranchSite,
        target: JitBlock,
        target_word_index: usize,
    ) -> Result<(), JitError> {
        self.validate_span(target.epoch, target.offset, target.len)?;
        self.validate_span(site.epoch, site.offset, 4)?;
        // The validated span bounds multiplication and addition after this check.
        if target_word_index >= target.len / 4 {
            return Err(JitError::InvalidCodeHandle);
        }
        let target_offset = target.offset + target_word_index * 4;
        let word = encode_direct_branch(site.offset, target_offset)?;
        self.patch_branch(site, word)
    }

    /// Restore the NOP and its original fallthrough path.
    ///
    /// # Safety
    ///
    /// The same quiescence, writer-thread and publication requirements as
    /// [`Self::link_branch`] apply.
    pub unsafe fn unlink_branch(&mut self, site: &mut JitBranchSite) -> Result<(), JitError> {
        self.validate_span(site.epoch, site.offset, 4)?;
        self.patch_branch(site, NOP)
    }

    fn validate_span(&self, epoch: u64, offset: usize, len: usize) -> Result<(), JitError> {
        if epoch != self.epoch
            || !offset.is_multiple_of(4)
            || len == 0
            || !len.is_multiple_of(4)
            || offset.checked_add(len).is_none_or(|end| end > self.used)
        {
            return Err(JitError::InvalidCodeHandle);
        }
        Ok(())
    }

    fn patch_branch(&mut self, site: &mut JitBranchSite, word: u32) -> Result<(), JitError> {
        let ptr = unsafe { self.ptr.as_ptr().add(site.offset).cast::<u32>() };
        if unsafe { ptr.read() } != site.current_word {
            return Err(JitError::UnexpectedInstruction);
        }
        if word != site.current_word {
            unsafe {
                // The caller guarantees quiescence. No fallible operations occur
                // between changing the thread protection and restoring it.
                pthread_jit_write_protect_np(0);
                ptr.write(word);
                sys_icache_invalidate(ptr.cast(), 4);
                pthread_jit_write_protect_np(1);
            }
            site.current_word = word;
        }
        Ok(())
    }

    /// Clear the JIT cache buffer for reuse, invalidating all typed handles.
    /// Callers must ensure old raw entry pointers cannot be entered after reuse.
    pub fn clear(&mut self) {
        self.epoch = next_epoch();
        self.used = 0;
    }

    /// Offer pages written in earlier epochs beyond the current live prefix.
    pub(crate) fn discard_inactive_suffix(&mut self) -> std::io::Result<usize> {
        let start = self.used.next_multiple_of(self.page_size);
        let end = self.written_since_discard.next_multiple_of(self.page_size);
        if start >= end {
            return Ok(0);
        }

        // SAFETY: Both offsets are within the page-aligned mapping. The first
        // page starts after the last live byte, and older epochs have retired.
        let result = unsafe {
            libc::madvise(
                self.ptr.as_ptr().add(start).cast(),
                end - start,
                libc::MADV_FREE,
            )
        };
        if result != 0 {
            return Err(std::io::Error::last_os_error());
        }
        self.written_since_discard = self.used;
        Ok(end - start)
    }

    /// Retire the epoch and offer old code pages to the system for reuse.
    /// The caller must first retire every route into the retired epoch.
    pub(crate) fn discard_code(&mut self) -> std::io::Result<usize> {
        // Ordinary clear() recycles the current epoch without discarding its
        // pages. Include bytes written since the last successful advice.
        let written = self.written_since_discard;
        self.clear();
        if written != 0 {
            // SAFETY: the mapping starts on a page boundary. `written` is at most
            // its page-aligned capacity, and the retired bytes are never read.
            let result =
                unsafe { libc::madvise(self.ptr.as_ptr().cast(), written, libc::MADV_FREE) };
            if result != 0 {
                return Err(std::io::Error::last_os_error());
            }
        }
        self.written_since_discard = 0;
        Ok(written)
    }
}

/// ARM A64 B uses a signed 26-bit word displacement relative to the instruction.
/// The byte displacement range is -128 MiB through +128 MiB minus four bytes.
fn encode_direct_branch(site: usize, target: usize) -> Result<u32, JitError> {
    if !site.is_multiple_of(4) || !target.is_multiple_of(4) {
        return Err(JitError::InvalidBranchSite);
    }
    let displacement = (target as i128 - site as i128) / 4;
    if !(-(1 << 25)..(1 << 25)).contains(&displacement) {
        return Err(JitError::BranchOutOfRange);
    }
    Ok(B | (displacement as u32 & 0x03FF_FFFF))
}

/// Round `capacity` up to a whole number of pages, rejecting an invalid page size
/// (`sysconf` failure, zero or not a power of two) and arithmetic overflow.
fn aligned_capacity(capacity: usize, page_size: libc::c_long) -> Result<usize, JitError> {
    let page_size = usize::try_from(page_size)
        .ok()
        .filter(|p| p.is_power_of_two())
        .ok_or(JitError::AllocationFailed(libc::EINVAL))?;
    capacity
        .checked_add(page_size - 1)
        .map(|c| c & !(page_size - 1))
        .ok_or(JitError::CapacityExceeded)
}

/// Byte length of `count` 4-byte instructions, if they fit after `used` bytes.
fn emit_len(used: usize, count: usize, capacity: usize) -> Result<usize, JitError> {
    count
        .checked_mul(4)
        .filter(|len| used.checked_add(*len).is_some_and(|end| end <= capacity))
        .ok_or(JitError::CapacityExceeded)
}

impl Drop for JitMemory {
    fn drop(&mut self) {
        unsafe {
            libc::munmap(self.ptr.as_ptr() as *mut libc::c_void, self.capacity);
        }
    }
}

/// Executable code memory shareable by guest engines: one [`JitMemory`]
/// behind a lock for emission. Published block code is immutable, so an
/// engine may execute it after the lock is released; the lock only orders
/// emission and the bump pointer.
#[derive(Clone)]
pub struct SharedCodeArena {
    inner: std::sync::Arc<std::sync::Mutex<JitMemory>>,
}

impl SharedCodeArena {
    /// Configure a fresh arena before sharing it with sibling engines.
    pub(crate) fn stage_publication(&mut self, initial: usize) {
        let mut jit = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        assert_eq!(jit.used(), 0);
        jit.set_publication_limit(initial);
        jit.grow_on_demand = initial < jit.capacity();
    }

    pub fn new(capacity: usize) -> Result<Self, JitError> {
        Ok(Self {
            inner: std::sync::Arc::new(std::sync::Mutex::new(JitMemory::new(capacity)?)),
        })
    }

    /// Emit one block; the returned pointer stays valid for the arena's
    /// life and is never handed out twice.
    pub fn emit_block(&self, instructions: &[u32]) -> Result<*const u8, JitError> {
        if instructions.is_empty() {
            return Err(JitError::InvalidCodeHandle);
        }
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .emit_block(instructions)
    }

    pub fn used(&self) -> usize {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).used()
    }

    pub fn capacity(&self) -> usize {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .capacity()
    }

    pub fn emit_linkable_block<const N: usize>(
        &self,
        instructions: &[u32],
        branch_word_indices: [usize; N],
    ) -> Result<(JitBlock, [JitBranchSite; N]), JitError> {
        if instructions.is_empty() {
            return Err(JitError::InvalidCodeHandle);
        }
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .emit_linkable_block(instructions, branch_word_indices)
    }

    pub(crate) fn publication_limit(&self) -> usize {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .publication_limit()
    }

    pub(crate) fn set_publication_limit(&self, limit: usize) {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .set_publication_limit(limit);
    }

    pub fn entry_ptr(&self, block: JitBlock) -> Result<*const u8, JitError> {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entry_ptr(block)
    }

    /// # Safety
    /// As [`JitMemory::link_branch`]: the site and target spans must be
    /// live in this arena, which the lock now also guarantees.
    pub unsafe fn link_branch(
        &self,
        site: &mut JitBranchSite,
        target: JitBlock,
        target_word_index: usize,
    ) -> Result<(), JitError> {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        // SAFETY: forwarded from the caller under the arena lock.
        unsafe { inner.link_branch(site, target, target_word_index) }
    }

    /// # Safety
    /// As [`JitMemory::unlink_branch`].
    pub unsafe fn unlink_branch(&self, site: &mut JitBranchSite) -> Result<(), JitError> {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        // SAFETY: forwarded from the caller under the arena lock.
        unsafe { inner.unlink_branch(site) }
    }

    pub fn clear(&self) {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).clear();
    }

    pub(crate) fn discard_inactive_suffix(&self) -> std::io::Result<usize> {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .discard_inactive_suffix()
    }

    pub(crate) fn discard_code(&self) -> std::io::Result<usize> {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .discard_code()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn staged_arena_grows_once_without_retiring_live_handles() {
        let mut arena = SharedCodeArena::new(64 * 1024).unwrap();
        arena.stage_publication(4);
        let sibling = arena.clone();
        let (first, _) = arena.emit_linkable_block(&[NOP], []).unwrap();
        let entry = arena.entry_ptr(first).unwrap();
        assert_eq!(sibling.emit_block(&[]), Err(JitError::InvalidCodeHandle));
        assert_eq!(
            sibling.emit_block(&vec![NOP; arena.capacity() / 4]),
            Err(JitError::CapacityExceeded)
        );
        assert_eq!(arena.publication_limit(), 4);
        let (second, _) = sibling.emit_linkable_block(&[NOP], [0]).unwrap();
        assert_eq!(arena.publication_limit(), arena.capacity());
        assert_eq!(arena.entry_ptr(first).unwrap(), entry);
        assert_eq!(arena.entry_ptr(second).unwrap(), entry.wrapping_add(4));
    }

    #[test]
    fn staged_arena_respects_a_subsequent_pressure_limit() {
        let mut arena = SharedCodeArena::new(64 * 1024).unwrap();
        arena.stage_publication(8);
        arena.set_publication_limit(4);
        arena.emit_block(&[NOP]).unwrap();
        assert_eq!(arena.emit_block(&[NOP]), Err(JitError::CapacityExceeded));
        assert_eq!(arena.used(), 4);
    }

    #[test]
    fn dbt_pressure_publication_limit_applies_to_both_jit_entries() {
        let mut jit = JitMemory::new(64 * 1024).unwrap();
        let capacity = jit.capacity();
        let old_len = 32 * 1024;
        jit.emit_block(&vec![NOP; old_len / size_of::<u32>()])
            .unwrap();
        jit.clear();
        jit.set_publication_limit(4);
        assert_eq!(jit.emit_block(&[NOP, NOP]), Err(JitError::CapacityExceeded));
        assert_eq!(
            jit.emit_linkable_block::<0>(&[NOP, NOP], []),
            Err(JitError::CapacityExceeded)
        );
        assert_eq!(jit.used(), 0);

        let (old, []) = jit.emit_linkable_block::<0>(&[NOP], []).unwrap();
        assert!(jit.entry_ptr(old).is_ok());
        assert_eq!(jit.discard_code().unwrap(), old_len);
        assert_eq!(jit.discard_code().unwrap(), 0);
        assert_eq!(jit.entry_ptr(old), Err(JitError::InvalidCodeHandle));
        assert_eq!(jit.capacity(), capacity);
        assert_eq!(jit.publication_limit(), 4);

        jit.set_publication_limit(capacity);
        assert!(jit.emit_block(&[NOP, NOP]).is_ok());
    }

    #[test]
    fn republishing_at_nonzero_byte_offset_executes_replacement() {
        let mut jit = JitMemory::new(64 * 1024).unwrap();
        let offset = jit.page_size + 12;
        let padding = vec![NOP; offset / size_of::<u32>()];
        for value in [7, 19] {
            jit.clear();
            jit.emit_block(&padding).unwrap();
            let mut code = crate::arm64::Arm64Assembler::new();
            code.movz_64(crate::arm64::X0, value, 0);
            code.ret();
            let entry = jit.emit_block(code.instructions()).unwrap();
            assert_eq!(entry, jit.as_ptr().wrapping_add(offset));
            // SAFETY: the published function returns the immediate in X0.
            // No entry escapes this iteration or runs during the next write.
            let run: unsafe extern "C" fn() -> u64 = unsafe { std::mem::transmute(entry) };
            assert_eq!(unsafe { run() }, u64::from(value));
        }
    }

    #[test]
    fn dbt_pressure_advises_only_whole_inactive_suffix_pages() {
        let mut jit = JitMemory::new(4 * 1024 * 1024).unwrap();
        let page = jit.page_size;
        jit.emit_block(&vec![NOP; (3 * page + 4) / size_of::<u32>()])
            .unwrap();
        jit.clear();
        // Keep the partially used second page live.
        jit.emit_block(&vec![NOP; page / size_of::<u32>()]).unwrap();
        let (live, []) = jit.emit_linkable_block::<0>(&[NOP], []).unwrap();

        // The earlier epoch touched pages 0 through 3. Only pages 2 and 3
        // may be advised. The live block stays at offset one page.
        assert_eq!(jit.discard_inactive_suffix().unwrap(), 2 * page);
        // SAFETY: one page is inside the allocated region.
        let expected = unsafe { jit.as_ptr().add(page) };
        let entry = jit.entry_ptr(live).unwrap();
        assert_eq!(entry, expected);
        // SAFETY: this live entry still holds an aligned initialized word.
        assert_eq!(unsafe { entry.cast::<u32>().read() }, NOP);
        assert_eq!(jit.used(), page + 4);
        assert_eq!(jit.discard_inactive_suffix().unwrap(), 0);

        // The current epoch can publish new code into an advised page.
        jit.emit_block(&vec![NOP; (page - 4) / size_of::<u32>()])
            .unwrap();
        let mut code = crate::arm64::Arm64Assembler::new();
        code.movz_64(crate::arm64::X0, 7, 0);
        code.ret();
        let (replacement, []) = jit
            .emit_linkable_block::<0>(code.instructions(), [])
            .unwrap();
        let entry = jit.entry_ptr(replacement).unwrap();
        // SAFETY: Publication wrote a native A64 function that returns 7 in X0.
        let run: unsafe extern "C" fn() -> u64 = unsafe { std::mem::transmute(entry) };
        assert_eq!(unsafe { run() }, 7);
        assert_eq!(jit.discard_code().unwrap(), 2 * page + 8);
        assert_eq!(jit.entry_ptr(live), Err(JitError::InvalidCodeHandle));
        assert_eq!(jit.entry_ptr(replacement), Err(JitError::InvalidCodeHandle));
    }

    #[test]
    fn capacity_rounds_up_to_whole_pages() {
        assert_eq!(aligned_capacity(1, 16384), Ok(16384));
        assert_eq!(aligned_capacity(16384, 16384), Ok(16384));
        assert_eq!(aligned_capacity(16385, 16384), Ok(32768));
        assert_eq!(aligned_capacity(0, 4096), Ok(0));
    }

    #[test]
    fn invalid_page_size_is_rejected() {
        for page in [-1, 0, 3, 12288] {
            assert_eq!(
                aligned_capacity(4096, page),
                Err(JitError::AllocationFailed(libc::EINVAL)),
                "page size {page}"
            );
        }
    }

    #[test]
    fn capacity_rounding_overflow_is_rejected() {
        assert_eq!(
            aligned_capacity(usize::MAX, 16384),
            Err(JitError::CapacityExceeded)
        );
        assert_eq!(
            aligned_capacity(usize::MAX - 16382, 16384),
            Err(JitError::CapacityExceeded)
        );
    }

    #[test]
    fn emit_length_is_checked() {
        assert_eq!(emit_len(0, 4, 16), Ok(16));
        assert_eq!(emit_len(4, 3, 16), Ok(12));
        assert_eq!(emit_len(4, 4, 16), Err(JitError::CapacityExceeded));
        // count * 4 overflows usize.
        assert_eq!(
            emit_len(0, usize::MAX / 2, usize::MAX),
            Err(JitError::CapacityExceeded)
        );
        // used + len overflows usize.
        assert_eq!(
            emit_len(usize::MAX - 3, 2, usize::MAX),
            Err(JitError::CapacityExceeded)
        );
    }

    #[test]
    fn emit_past_capacity_fails_and_leaves_usage_unchanged() {
        let mut jit = JitMemory::new(1).expect("MAP_JIT allocation");
        let words = jit.capacity() / 4;
        assert!(jit.emit_block(&vec![0xD503_201F; words]).is_ok()); // NOP fills the page
        assert_eq!(
            jit.emit_block(&[0xD503_201F]),
            Err(JitError::CapacityExceeded)
        );
        assert_eq!(jit.used(), jit.capacity());
    }

    #[test]
    fn direct_branch_encoding_checks_alignment_and_signed_range() {
        // A64 B imm26 sign-extends its word displacement relative to this PC.
        let limit = 128 * 1024 * 1024;
        assert_eq!(encode_direct_branch(0, 4), Ok(0x1400_0001));
        assert_eq!(encode_direct_branch(4, 0), Ok(0x17FF_FFFF));
        assert_eq!(encode_direct_branch(0, limit - 4), Ok(0x15FF_FFFF));
        assert_eq!(encode_direct_branch(limit, 0), Ok(0x1600_0000));
        assert_eq!(
            encode_direct_branch(0, limit),
            Err(JitError::BranchOutOfRange)
        );
        assert_eq!(
            encode_direct_branch(limit + 4, 0),
            Err(JitError::BranchOutOfRange)
        );
        assert_eq!(encode_direct_branch(1, 4), Err(JitError::InvalidBranchSite));
        assert_eq!(encode_direct_branch(4, 3), Err(JitError::InvalidBranchSite));
    }

    #[test]
    fn reserves_only_distinct_emitted_nops_and_validates_handles() {
        const RET: u32 = 0xD65F_03C0;
        let mut jit = JitMemory::new(4096).unwrap();
        let mut other = JitMemory::new(4096).unwrap();
        for indices in [[1], [2], [usize::MAX]] {
            assert_eq!(
                jit.emit_linkable_block(&[NOP, RET], indices),
                Err(JitError::InvalidBranchSite)
            );
            assert_eq!(jit.used(), 0);
        }
        assert_eq!(
            jit.emit_linkable_block(&[NOP, RET], [0, 0]),
            Err(JitError::InvalidBranchSite)
        );
        assert_eq!(jit.used(), 0);
        assert_eq!(
            jit.emit_linkable_block(&[], []),
            Err(JitError::InvalidCodeHandle)
        );
        let (block, mut sites) = jit.emit_linkable_block(&[NOP, RET], [0]).unwrap();
        let (foreign, mut foreign_sites) = other.emit_linkable_block(&[NOP, RET], [0]).unwrap();
        let site = &mut sites[0];
        // Neither allocation has executing threads.
        unsafe {
            assert_eq!(
                jit.link_branch(site, foreign, 0),
                Err(JitError::InvalidCodeHandle)
            );
            assert_eq!(
                jit.link_branch(&mut foreign_sites[0], block, 0),
                Err(JitError::InvalidCodeHandle)
            );
            assert_eq!(
                jit.link_branch(site, JitBlock { offset: 1, ..block }, 0),
                Err(JitError::InvalidCodeHandle)
            );
            assert_eq!(
                jit.link_branch(
                    site,
                    JitBlock {
                        offset: jit.used(),
                        ..block
                    },
                    0
                ),
                Err(JitError::InvalidCodeHandle)
            );
            assert_eq!(
                jit.link_branch(
                    site,
                    JitBlock {
                        len: usize::MAX - 3,
                        ..block
                    },
                    0
                ),
                Err(JitError::InvalidCodeHandle)
            );
            for index in [block.len / 4, usize::MAX] {
                assert_eq!(
                    jit.link_branch(site, block, index),
                    Err(JitError::InvalidCodeHandle)
                );
            }
            assert_eq!(
                jit.unlink_branch(&mut JitBranchSite {
                    epoch: block.epoch,
                    offset: 1,
                    current_word: NOP
                }),
                Err(JitError::InvalidCodeHandle)
            );
            assert_eq!(
                jit.unlink_branch(&mut JitBranchSite {
                    epoch: block.epoch,
                    offset: 4,
                    current_word: NOP
                }),
                Err(JitError::UnexpectedInstruction)
            );
        }
        assert_eq!(jit.entry_ptr(foreign), Err(JitError::InvalidCodeHandle));
        assert_eq!(site.current_word, NOP);
        jit.clear();
        let (replacement, _) = jit.emit_linkable_block(&[NOP, RET], []).unwrap();
        assert_eq!(replacement.offset, block.offset);
        assert_eq!(jit.entry_ptr(block), Err(JitError::InvalidCodeHandle));
        unsafe {
            assert_eq!(
                jit.link_branch(site, replacement, 0),
                Err(JitError::InvalidCodeHandle)
            );
            assert_eq!(jit.unlink_branch(site), Err(JitError::InvalidCodeHandle));
        }
    }

    #[test]
    fn native_link_relink_and_unlink_publish_only_reserved_words() {
        // Original leaf functions with a shared C ABI, using only W0 and LR.
        const MOV_W0_1: u32 = 0x5280_0020;
        const MOV_W0_2: u32 = 0x5280_0040;
        const MOV_W0_3: u32 = 0x5280_0060;
        const RET: u32 = 0xD65F_03C0;
        let mut jit = JitMemory::new(4096).unwrap();
        let (backward, _) = jit.emit_linkable_block(&[MOV_W0_2, RET], []).unwrap();
        let (source, mut sites) = jit.emit_linkable_block(&[NOP, MOV_W0_1, RET], [0]).unwrap();
        // The target's normal entry returns 1; its separate interior entry returns 3.
        let (forward, _) = jit
            .emit_linkable_block(&[MOV_W0_1, RET, MOV_W0_3, RET], [])
            .unwrap();
        let entry = jit.entry_ptr(source).unwrap();
        // Each call returns before the next patch. The test owns the allocation,
        // all three entries have the same ABI, and no other thread can enter it.
        unsafe {
            let run: extern "C" fn() -> u32 = std::mem::transmute(entry);
            let run_forward: extern "C" fn() -> u32 =
                std::mem::transmute(jit.entry_ptr(forward).unwrap());
            assert_eq!(run(), 1);
            assert_eq!(run_forward(), 1);
            jit.link_branch(&mut sites[0], forward, 2).unwrap();
            assert_eq!(run(), 3);
            jit.link_branch(&mut sites[0], backward, 0).unwrap();
            assert_eq!(run(), 2);
            jit.unlink_branch(&mut sites[0]).unwrap();
            assert_eq!(run(), 1);
            assert_eq!(entry.cast::<u32>().read(), NOP);
            assert_eq!(entry.cast::<u32>().add(1).read(), MOV_W0_1);
            assert_eq!(entry.cast::<u32>().add(2).read(), RET);
        }
    }

    /// On Apple Silicon `sys_dcache_flush` is only `dsb ish; ret`: the data
    /// cache is coherent, and `sys_icache_invalidate` already brackets its
    /// `ic ivau` loop with `dsb ish` (plus `isb`). Calling both for every
    /// emitted block or patched word therefore pays for one redundant call
    /// and barrier. This times a one-word invalidation with and without the
    /// extra flush; the sign test tolerates scheduler noise but fails if the
    /// flush is free.
    #[test]
    fn dcache_flush_before_icache_invalidate_is_redundant() {
        unsafe extern "C" {
            fn sys_dcache_flush(start: *mut libc::c_void, len: usize);
            fn sys_icache_invalidate(start: *mut libc::c_void, len: usize);
        }
        let mut word = NOP;
        let ptr = std::ptr::addr_of_mut!(word).cast::<libc::c_void>();
        const CALLS: usize = 4096;
        const SAMPLES: usize = 21;

        let time = |flush: bool| {
            let start = std::time::Instant::now();
            for _ in 0..CALLS {
                // SAFETY: `ptr` is one aligned, initialized word for the whole
                // call; both functions only perform cache maintenance on it.
                unsafe {
                    if flush {
                        sys_dcache_flush(ptr, 4);
                    }
                    sys_icache_invalidate(ptr, 4);
                }
            }
            start.elapsed()
        };

        // Warm both paths so no sample pays first-call costs.
        time(false);
        time(true);
        let mut flushed_slower = 0;
        let mut invalidate_only = std::time::Duration::ZERO;
        let mut invalidate_and_flush = std::time::Duration::ZERO;
        for sample in 0..SAMPLES {
            // Alternate the order to cancel frequency and thermal drift.
            let (one, two) = if sample % 2 == 0 {
                (time(false), time(true))
            } else {
                (time(true), time(false))
            };
            let (only, both) = if sample % 2 == 0 {
                (one, two)
            } else {
                (two, one)
            };
            invalidate_only += only;
            invalidate_and_flush += both;
            flushed_slower += usize::from(both > only);
        }
        eprintln!(
            "icache only: {:?}/call, dcache+icache: {:?}/call",
            invalidate_only / (CALLS * SAMPLES) as u32,
            invalidate_and_flush / (CALLS * SAMPLES) as u32
        );
        assert!(
            flushed_slower >= 18,
            "redundant dcache flush was not slower ({flushed_slower}/{SAMPLES} samples)"
        );
    }
}

#[cfg(test)]
mod shared_arena_tests {
    use super::SharedCodeArena;

    #[test]
    fn concurrent_emission_hands_out_distinct_intact_blocks() {
        let arena = SharedCodeArena::new(1 << 20).unwrap();
        let mut handles = Vec::new();
        for thread in 0..4u32 {
            let arena = arena.clone();
            handles.push(std::thread::spawn(move || {
                let mut mine = Vec::new();
                for block in 0..32u32 {
                    let word = (thread << 24) | block | 0xD503_201F;
                    let insns = [word, word ^ 0xFFFF_FFFF, word];
                    let ptr = arena.emit_block(&insns).unwrap();
                    mine.push((ptr as usize, insns));
                }
                mine
            }));
        }
        let mut all = Vec::new();
        for handle in handles {
            all.extend(handle.join().unwrap());
        }
        let mut seen = std::collections::BTreeSet::new();
        for (ptr, insns) in &all {
            assert!(seen.insert(*ptr), "pointer handed out twice: {ptr:#x}");
            // Read the emitted bytes back: a racy bump pointer would let
            // another thread's block overwrite this one.
            // SAFETY: the arena owns the mapping for its life and the
            // block was published before this thread joined the emitter.
            let bytes = unsafe { std::slice::from_raw_parts(*ptr as *const u8, insns.len() * 4) };
            for (index, word) in insns.iter().enumerate() {
                let got = u32::from_le_bytes(bytes[index * 4..index * 4 + 4].try_into().unwrap());
                assert_eq!(got, *word, "block at {ptr:#x} corrupted");
            }
        }
        assert!(arena.used() >= all.len() * 12);
    }
}
