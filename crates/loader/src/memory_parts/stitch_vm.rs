#![expect(
    deprecated,
    reason = "Use the existing libc Mach bindings for task and VM flags; Darwin still exports these interfaces"
)]

// Darwin mach/mach_vm.h. The _new variant accepts requested current and
// maximum protections, avoiding inheritance of a possibly executable maximum.
unsafe extern "C" {
    fn mach_vm_remap_new(
        task: u32,
        target: *mut u64,
        size: u64,
        mask: u64,
        flags: i32,
        source_task: u32,
        source: u64,
        copy: i32,
        current: *mut i32,
        maximum: *mut i32,
        inheritance: i32,
    ) -> i32;
}

pub struct Window {
    base: usize,
    len: usize,
}

impl Window {
    pub fn base(&self) -> usize {
        self.base
    }

    /// # Safety
    /// Sources must identify disjoint live initialized RW allocations covering
    /// `size` bytes each, pinned through teardown and synchronized by the owner.
    pub unsafe fn map(sources: &[usize], size: usize, alignment: usize) -> Option<Self> {
        let len = sources.len().checked_mul(size)?;
        // SAFETY: sysconf takes only a selector.
        let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
        if page <= 0
            || alignment != page as usize
            || len == 0
            || !size.is_multiple_of(alignment)
            || sources
                .iter()
                .any(|&p| p == 0 || !p.is_multiple_of(alignment) || p.checked_add(size).is_none())
        {
            return None;
        }
        // SAFETY: allocate a fresh kernel-selected range in our own task.
        let task = unsafe { libc::mach_task_self() };
        let mut base = 0;
        // SAFETY: base is writable and len is a nonzero whole-page count in bytes.
        if unsafe { libc::vm_allocate(task, &mut base, len, libc::VM_FLAGS_ANYWHERE) } != 0 {
            return None;
        }
        let window = Self { base, len };
        base.checked_add(len)?;
        if base == 0 || !base.is_multiple_of(alignment) {
            return None;
        }
        for (index, &source) in sources.iter().enumerate() {
            let expected = (base + index * size) as u64;
            let mut target = expected;
            let rw = libc::VM_PROT_READ | libc::VM_PROT_WRITE;
            let (mut current, mut maximum) = (rw, rw);
            // SAFETY: checked total length bounds this exact whole-page slot
            // inside our still-owned reservation. Never unmap before replacing.
            // The caller pins source; copy=false shares the original storage.
            let status = unsafe {
                mach_vm_remap_new(
                    task,
                    &mut target,
                    size as u64,
                    0,
                    libc::VM_FLAGS_FIXED | libc::VM_FLAGS_OVERWRITE,
                    task,
                    source as u64,
                    0,
                    &mut current,
                    &mut maximum,
                    libc::VM_INHERIT_NONE,
                )
            };
            if status != 0 || target != expected || current != rw || maximum != rw {
                return None;
            }
        }
        Some(window)
    }
}

impl Drop for Window {
    fn drop(&mut self) {
        // SAFETY: release only the original reservation, including any prefix
        // replaced before a later slot failed. No source range is deallocated.
        let status = unsafe { libc::vm_deallocate(libc::mach_task_self(), self.base, self.len) };
        if status != 0 {
            eprintln!("guest alias vm_deallocate failed: {status}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reversed_pages_share_bytes_and_survive_window_teardown() {
        const SIZE: usize = 65536;
        const ALIGN: usize = 16384;
        let mut bytes = vec![0u8; 3 * SIZE + ALIGN];
        let start = bytes.as_mut_ptr() as usize;
        let first = start.next_multiple_of(ALIGN);
        let last = first + 2 * SIZE;
        bytes[last - start + SIZE - 1] = 17;
        // SAFETY: both disjoint pages lie inside bytes and all access is serial.
        let window = unsafe { Window::map(&[last, first], SIZE, ALIGN) }.unwrap();
        let alias = window.base() as *mut u8;
        // SAFETY: both offsets are inside the live two-page RW window.
        unsafe {
            assert_eq!(alias.add(SIZE - 1).read_volatile(), 17);
            alias.add(SIZE).write_volatile(42);
        }
        drop(window);
        assert_eq!(bytes[first - start], 42);
        assert_eq!(bytes[first - start + SIZE], 0);
    }
}
