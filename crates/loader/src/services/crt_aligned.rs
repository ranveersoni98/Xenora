// SPDX-License-Identifier: GPL-3.0-or-later

//! Bounded aligned allocation pair adapted from Xenora PR #535's crt_heap.rs.
//! See docs/coordination/system-runtime-handoff.md for source and limitations.

use super::{ServicesState, crt};
use crate::cpu::ExitReason;
use crate::memory::{GuestMemory, MemoryError, PROCESS_HEAP};

pub(super) fn malloc(
    state: &ServicesState,
    memory: &mut GuestMemory,
    teb: u64,
    size: u64,
    alignment: u64,
) -> Result<u64, ExitReason> {
    if size == 0 || !alignment.is_power_of_two() {
        crt::set_errno(memory, teb, crt::EINVAL)?;
        return Ok(0);
    }
    let allocation = usize::try_from(size)
        .map_err(|_| MemoryError::AllocationFailed)
        .and_then(|size| memory.map_heap_allocation_aligned(PROCESS_HEAP, size, alignment));
    match allocation {
        Ok(block) => {
            state
                .crt_aligned_blocks
                .lock()
                .expect("aligned blocks")
                .insert(block);
            Ok(block)
        }
        Err(_) => {
            crt::set_errno(memory, teb, 12)?; // ENOMEM
            Ok(0)
        }
    }
}

pub(super) fn free(
    state: &ServicesState,
    memory: &mut GuestMemory,
    block: u64,
) -> Result<(), ExitReason> {
    if block == 0 {
        return Ok(());
    }
    let mut blocks = state.crt_aligned_blocks.lock().expect("aligned blocks");
    if !blocks.contains(&block) || !memory.release_heap_allocation(PROCESS_HEAP, block) {
        return Err(ExitReason::MemoryFault(MemoryError::UnmappedAddress(block)));
    }
    blocks.remove(&block);
    Ok(())
}
