// SPDX-License-Identifier: GPL-3.0-or-later

//! Allocation-failure injection at a real fallible allocation site.
//!
//! A counting global allocator can refuse the next allocation of at least a
//! chosen size. `GuestMemory::map_region` reserves its backing store with
//! `try_reserve_exact`, so the refusal must surface as
//! `MemoryError::AllocationFailed` and leave the address space unchanged: the
//! same base can be mapped again once allocation works. This proves the error
//! path recovers; it does not claim anything about an allocation failure that
//! is not behind a fallible API.

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering};

use xenora_loader::memory::{GuestMemory, MemoryError, MemoryPermissions};

struct SelectiveAllocator;

static FAIL_AT_OR_ABOVE: AtomicUsize = AtomicUsize::new(usize::MAX);
static FAIL_BUDGET: AtomicUsize = AtomicUsize::new(0);

fn arm(minimum_size: usize, failures: usize) {
    FAIL_BUDGET.store(failures, Ordering::SeqCst);
    FAIL_AT_OR_ABOVE.store(minimum_size, Ordering::SeqCst);
}

fn disarm() {
    FAIL_AT_OR_ABOVE.store(usize::MAX, Ordering::SeqCst);
    FAIL_BUDGET.store(0, Ordering::SeqCst);
}

fn should_fail(size: usize) -> bool {
    if size < FAIL_AT_OR_ABOVE.load(Ordering::SeqCst) {
        return false;
    }
    let mut budget = FAIL_BUDGET.load(Ordering::SeqCst);
    while budget > 0 {
        match FAIL_BUDGET.compare_exchange(budget, budget - 1, Ordering::SeqCst, Ordering::SeqCst) {
            Ok(_) => return true,
            Err(current) => budget = current,
        }
    }
    false
}

unsafe impl GlobalAlloc for SelectiveAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        if should_fail(layout.size()) {
            return std::ptr::null_mut();
        }
        // SAFETY: forwards the same layout to the system allocator.
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, pointer: *mut u8, layout: Layout) {
        // SAFETY: the pointer came from this allocator with the same layout.
        unsafe { System.dealloc(pointer, layout) }
    }

    unsafe fn realloc(&self, pointer: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        if should_fail(new_size) {
            return std::ptr::null_mut();
        }
        // SAFETY: forwards the same pointer and layout to the system allocator.
        unsafe { System.realloc(pointer, layout, new_size) }
    }
}

#[global_allocator]
static ALLOCATOR: SelectiveAllocator = SelectiveAllocator;

#[test]
fn a_refused_backing_allocation_reports_and_leaves_the_range_free() {
    const BASE: u64 = 0x1000_0000;
    const SIZE: usize = 8 << 20;
    let mut memory = GuestMemory::new();

    arm(SIZE, 1);
    let refused = memory.map_region(BASE, SIZE, MemoryPermissions::READ_WRITE);
    disarm();
    assert_eq!(
        refused,
        Err(MemoryError::AllocationFailed),
        "the fallible allocation site must report instead of aborting"
    );

    // The failed insertion must not have left a region or reservation behind.
    memory
        .map_region(BASE, SIZE, MemoryPermissions::READ_WRITE)
        .expect("the same range maps once allocation works");
    // A second mapping of the same base is an overlap, proving the first one
    // is live and the failed attempt inserted nothing.
    assert_eq!(
        memory.map_region(BASE, SIZE, MemoryPermissions::READ_WRITE),
        Err(MemoryError::OverlappingRegion {
            base: BASE,
            size: SIZE as u64,
        })
    );
}
