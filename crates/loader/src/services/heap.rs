// SPDX-License-Identifier: GPL-3.0-or-later

//! Guest heap services backed by owned guest memory regions.

use super::{
    ERROR_INVALID_ADDRESS, ERROR_INVALID_HANDLE, ERROR_INVALID_PARAMETER, ERROR_NOACCESS,
    ERROR_NOT_ENOUGH_MEMORY, ERROR_NOT_SUPPORTED, KERNEL32, ServicesState,
};
use crate::cpu::ExitReason;
use crate::imports::{ImportRegistry, ServiceStatus};
use std::sync::Arc;
use std::sync::atomic::Ordering;

use crate::memory::{GuestMemory, PROCESS_HEAP};

mod local;

const HEAP_NO_SERIALIZE: u32 = 1;
const HEAP_ZERO_MEMORY: u32 = 8;
const HEAP_REALLOC_IN_PLACE_ONLY: u32 = 16;
const HEAP_OBSOLETE_API: &str = "api-ms-win-core-heap-obsolete-l1-1-0.dll";
// The legacy allocation services accept the movable and zero-initialization
// flags, plus the obsolete discardable, nocompact and nodiscard hints.
const GMEM_MOVEABLE: u32 = 0x2;
const GMEM_ZEROINIT: u32 = 0x40;
const LEGACY_INERT_HINTS: u32 = 0x0f00 | 0x10 | 0x20;
const LEGACY_ACCEPTED: u32 = GMEM_MOVEABLE | GMEM_ZEROINIT | LEGACY_INERT_HINTS;

fn heap_flags_supported(handle: u64, flags: u32, allowed: u32) -> bool {
    // Guest heap operations already run with exclusive access to GuestMemory.
    // Private heaps can accept the caller's request to omit native heap locking.
    let private_flags = if handle == PROCESS_HEAP {
        0
    } else {
        HEAP_NO_SERIALIZE
    };
    flags & !(allowed | private_flags) == 0
}

// ---- typed heap services, one per catalog handler ----

fn backing(state: &ServicesState) -> u64 {
    state.local_heap_backing.load(Ordering::Relaxed)
}

fn is_public_heap(state: &ServicesState, memory: &crate::memory::GuestMemory, handle: u64) -> bool {
    handle != backing(state) && memory.has_heap(handle)
}

/// GetProcessHeap answers the process heap handle exactly as documented.
pub(super) fn get_process_heap_typed() -> Result<u64, ExitReason> {
    Ok(PROCESS_HEAP)
}

/// HeapAlloc allocates from a public heap, refusing the hidden backing heap
/// of the movable local-memory path and any unsupported flags exactly as the
/// handwritten implementation documented.
pub(super) fn heap_alloc_typed(
    state: &ServicesState,
    memory: &mut crate::memory::GuestMemory,
    handle: u64,
    flags: u64,
    size: u64,
) -> Result<u64, ExitReason> {
    let flags = flags as u32;
    if !is_public_heap(state, memory, handle)
        || !heap_flags_supported(handle, flags, HEAP_ZERO_MEMORY)
    {
        return Ok(0);
    }
    Ok(memory
        .map_heap_allocation(handle, size.max(1) as usize)
        .unwrap_or(0))
}

/// HeapReAlloc resizes a live allocation of a public heap with the same
/// refusals as HeapAlloc plus the in-place-only flag exactly as documented.
pub(super) fn heap_realloc_typed(
    state: &ServicesState,
    memory: &mut crate::memory::GuestMemory,
    handle: u64,
    flags: u64,
    address: u64,
    size: u64,
) -> Result<u64, ExitReason> {
    let flags = flags as u32;
    if !is_public_heap(state, memory, handle)
        || !heap_flags_supported(handle, flags, HEAP_ZERO_MEMORY | HEAP_REALLOC_IN_PLACE_ONLY)
    {
        return Ok(0);
    }
    let in_place_only = flags & HEAP_REALLOC_IN_PLACE_ONLY != 0;
    Ok(memory
        .resize_heap_allocation(handle, address, size.max(1) as usize, in_place_only)
        .unwrap_or(0))
}

/// HeapCompact answers zero: allocations use separate guest memory regions,
/// with no free-block list to compact, for valid heaps and invalid handles
/// alike.
pub(super) fn heap_compact_typed() -> Result<u64, ExitReason> {
    Ok(0)
}

/// HeapValidate checks the heap handle or the exact base of a live
/// allocation owned by that heap exactly as documented.
pub(super) fn heap_validate_typed(
    state: &ServicesState,
    memory: &mut crate::memory::GuestMemory,
    handle: u64,
    address: u64,
) -> Result<u64, ExitReason> {
    let valid = is_public_heap(state, memory, handle)
        && (address == 0 || memory.heap_allocation_size(handle, address).is_some());
    Ok(u64::from(valid))
}

/// HeapSize answers the size of a live allocation, or u64::MAX for invalid
/// handles and unsupported flags exactly as documented.
pub(super) fn heap_size_typed(
    state: &ServicesState,
    memory: &mut crate::memory::GuestMemory,
    handle: u64,
    flags: u64,
    address: u64,
) -> Result<u64, ExitReason> {
    let flags = flags as u32;
    if !is_public_heap(state, memory, handle) || !heap_flags_supported(handle, flags, 0) {
        return Ok(u64::MAX);
    }
    Ok(memory
        .heap_allocation_size(handle, address)
        .map_or(u64::MAX, |size| size as u64))
}

/// HeapCreate creates a private heap, refusing flags beyond no-serialize and
/// any maximum size exactly as documented.
pub(super) fn heap_create_typed(
    state: &ServicesState,
    memory: &mut crate::memory::GuestMemory,
    teb: u64,
    flags: u64,
    initial: u64,
    maximum: u64,
) -> Result<u64, ExitReason> {
    let flags = flags as u32;
    if flags & !HEAP_NO_SERIALIZE != 0 || maximum != 0 {
        return state.fail(teb, ERROR_NOT_SUPPORTED, 0);
    }
    match memory.create_private_heap(initial) {
        Some(handle) => Ok(handle),
        None => state.fail(teb, ERROR_NOT_ENOUGH_MEMORY, 0),
    }
}

/// HeapDestroy destroys a private heap exactly as documented.
pub(super) fn heap_destroy_typed(
    state: &ServicesState,
    memory: &mut crate::memory::GuestMemory,
    teb: u64,
    handle: u64,
) -> Result<u64, ExitReason> {
    if !is_public_heap(state, memory, handle) || !memory.destroy_private_heap(handle) {
        return state.fail(teb, ERROR_INVALID_HANDLE, 0);
    }
    Ok(1)
}

/// HeapFree releases a live allocation of a public heap exactly as
/// documented.
pub(super) fn heap_free_typed(
    state: &ServicesState,
    memory: &mut crate::memory::GuestMemory,
    teb: u64,
    handle: u64,
    flags: u64,
    address: u64,
) -> Result<u64, ExitReason> {
    let flags = flags as u32;
    if !is_public_heap(state, memory, handle) {
        return state.fail(teb, ERROR_INVALID_HANDLE, 0);
    }
    if !heap_flags_supported(handle, flags, 0) {
        return state.fail(teb, ERROR_NOT_SUPPORTED, 0);
    }
    if address != 0 && !memory.release_heap_allocation(handle, address) {
        return state.fail(teb, ERROR_INVALID_ADDRESS, 0);
    }
    Ok(1)
}

/// GlobalAlloc allocates a fixed block of the process heap: Xenora's bounded
/// compatibility path accepts the movable and zero-initialization flags plus
/// the obsolete inert hints exactly as documented.
pub(super) fn global_alloc_typed(
    state: &ServicesState,
    memory: &mut crate::memory::GuestMemory,
    teb: u64,
    flags: u64,
    size: u64,
) -> Result<u64, ExitReason> {
    let flags = flags as u32;
    if flags & !LEGACY_ACCEPTED != 0 {
        return state.fail(teb, ERROR_INVALID_PARAMETER, 0);
    }
    match memory.map_heap_allocation(PROCESS_HEAP, size.max(1) as usize) {
        Ok(address) => Ok(address),
        Err(_) => state.fail(teb, ERROR_NOT_ENOUGH_MEMORY, 0),
    }
}

/// GlobalFree releases a fixed process-heap block exactly as documented,
/// answering zero for the null handle.
pub(super) fn global_free_typed(
    state: &ServicesState,
    memory: &mut crate::memory::GuestMemory,
    teb: u64,
    handle: u64,
) -> Result<u64, ExitReason> {
    if handle == 0 || memory.release_heap_allocation(PROCESS_HEAP, handle) {
        Ok(0)
    } else {
        state.fail(teb, ERROR_INVALID_HANDLE, handle)
    }
}

// The public Win64 PROCESS_HEAP_ENTRY layout (minwinbase.h).
const HEAP_ENTRY_BYTES: usize = 40;
const PROCESS_HEAP_ENTRY_BUSY: u16 = 4;
const ERROR_NO_MORE_ITEMS: u32 = 259;

/// Find the next distinct live address owned by this heap. The region scan
/// cannot assume that every committed region belongs to a heap or that every
/// heap block has nonzero length. Exact ownership and size come from the
/// existing heap metadata, even when several region markers share a base.
fn next_heap_block(memory: &GuestMemory, heap: u64, previous: u64) -> Option<(u64, usize)> {
    let mut search = if previous == 0 {
        0
    } else {
        previous.checked_add(1)?
    };
    while let Some((base, end)) = memory.first_region_overlap(search, u64::MAX) {
        if base >= search
            && let Some(size) = memory.heap_allocation_size(heap, base)
        {
            return Some((base, size));
        }
        // The sorted region table has no distinct base strictly inside a
        // region. Empty markers can share a base with other mappings, so
        // advance at least one byte even when the returned region is empty.
        search = end.max(base.checked_add(1)?);
    }
    None
}

/// A stateless walk of live fixed blocks in the existing synthetic heap model.
/// Only busy entries exist: there are no native heap arenas or free blocks to
/// report. Callers must keep the selected heap stable between successive calls.
fn heap_walk(
    state: &ServicesState,
    memory: &mut GuestMemory,
    teb: u64,
    heap: u64,
    entry: u64,
) -> Result<u64, ExitReason> {
    if !is_public_heap(state, memory, heap) {
        return state.fail(teb, ERROR_INVALID_HANDLE, 0);
    }
    if entry == 0 {
        return state.fail(teb, ERROR_INVALID_PARAMETER, 0);
    }
    if !memory.can_write(entry, HEAP_ENTRY_BYTES) {
        return state.fail(teb, ERROR_NOACCESS, 0);
    }
    let Ok(previous) = memory.read_u64(entry) else {
        return state.fail(teb, ERROR_NOACCESS, 0);
    };
    if previous != 0 {
        // A continuation uses the busy entry returned for the same heap.
        // A resized or freed block no longer describes that entry.
        let (Ok(size), Ok(flags)) = (memory.read_u32(entry + 8), memory.read_u16(entry + 14))
        else {
            return state.fail(teb, ERROR_NOACCESS, 0);
        };
        if flags != PROCESS_HEAP_ENTRY_BUSY
            || memory.heap_allocation_size(heap, previous) != Some(size as usize)
        {
            return state.fail(teb, ERROR_INVALID_PARAMETER, 0);
        }
    }
    let Some((address, size)) = next_heap_block(memory, heap, previous) else {
        return state.fail(teb, ERROR_NO_MORE_ITEMS, 0);
    };
    let Ok(size) = u32::try_from(size) else {
        return state.fail(teb, ERROR_NOT_SUPPORTED, 0);
    };
    // The model has no heap header overhead or arena indices. Only the
    // busy fixed-block fields are meaningful; the unused union stays zero.
    let mut bytes = [0; HEAP_ENTRY_BYTES];
    bytes[0..8].copy_from_slice(&address.to_le_bytes());
    bytes[8..12].copy_from_slice(&size.to_le_bytes());
    bytes[14..16].copy_from_slice(&PROCESS_HEAP_ENTRY_BUSY.to_le_bytes());
    if memory.write_bytes(entry, &bytes).is_err() {
        return state.fail(teb, ERROR_NOACCESS, 0);
    }
    Ok(1)
}

pub(super) fn register(registry: &mut ImportRegistry, state: &Arc<ServicesState>) {
    // The movable local-memory machinery stays handwritten; it shares its
    // hidden backing heap with the cataloged public heap services through
    // the state cell so neither side ever accepts the other's handles.
    local::register(registry, state, Arc::clone(&state.local_heap_backing));

    let walk_state = Arc::clone(state);
    registry.register_with_status(
        KERNEL32,
        "HeapWalk",
        ServiceStatus::Partial,
        move |args, cpu, memory| heap_walk(&walk_state, memory, cpu.gs_base, args.rcx, args.rdx),
    );
}

#[cfg(test)]
#[test]
fn walk_uses_owner_metadata_at_shared_region_bases() {
    use crate::memory::MemoryPermissions;

    const BASE: u64 = 0x3_0000_0000;
    let mut memory = GuestMemory::new();
    memory
        .map_region(BASE, 4, MemoryPermissions::READ_ONLY)
        .unwrap();
    let private = memory.create_private_heap(0).unwrap();
    assert_eq!(memory.map_heap_allocation(PROCESS_HEAP, 0), Ok(BASE));
    assert_eq!(memory.map_heap_allocation(private, 0), Ok(BASE));
    assert_eq!(
        memory.resize_heap_allocation(private, BASE, 8, true),
        Ok(BASE)
    );
    let next = memory.map_heap_allocation(private, 17).unwrap();
    assert!(next > BASE);

    // The static mapping and empty process-heap marker precede the live
    // private region at BASE. Only exact-owner metadata selects each one.
    assert_eq!(next_heap_block(&memory, PROCESS_HEAP, 0), Some((BASE, 0)));
    assert_eq!(next_heap_block(&memory, PROCESS_HEAP, BASE), None);
    assert_eq!(next_heap_block(&memory, private, 0), Some((BASE, 8)));
    assert_eq!(next_heap_block(&memory, private, BASE), Some((next, 17)));
    assert_eq!(next_heap_block(&memory, private, next), None);
}

#[cfg(test)]
#[test]
fn public_heap_calls_cannot_access_movable_local_backing() {
    use crate::cpu::CpuState;
    use crate::import_table::ImportName;
    use crate::imports::Win64Args;
    use crate::memory::GuestMemory;
    use crate::services::{KERNEL32, MockClock};

    let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
    let mut registry = ImportRegistry::new();
    crate::services::register_standard_services(&mut registry, Arc::clone(&state));
    let mut memory = GuestMemory::new();
    let call = |memory: &mut GuestMemory, name: &str, [rcx, rdx, r8, r9]: [u64; 4]| {
        let entry = registry
            .resolve(KERNEL32, &ImportName::Name(name.into()))
            .unwrap();
        let args = Win64Args {
            rcx,
            rdx,
            r8,
            r9,
            rsp: 0,
        };
        (entry.handler)(&args, &mut CpuState::default(), memory).unwrap()
    };

    let public = call(&mut memory, "HeapCreate", [0, 0, 0, 0]);
    assert_ne!(public, 0);
    let local = call(
        &mut memory,
        "LocalAlloc",
        [u64::from(GMEM_MOVEABLE), 16, 0, 0],
    );
    let address = call(&mut memory, "LocalLock", [local, 0, 0, 0]);
    assert_ne!(address, 0);
    // Guest private-heap IDs are currently sequential. Pin the case where
    // a guest passes a valid but undisclosed allocator ID to public APIs.
    let hidden = public - 1;
    assert_eq!(memory.heap_allocation_size(hidden, address), Some(16));
    assert_eq!(call(&mut memory, "HeapValidate", [hidden, 0, 0, 0]), 0);
    assert_eq!(call(&mut memory, "HeapAlloc", [hidden, 0, 8, 0]), 0);
    assert_eq!(
        call(&mut memory, "HeapSize", [hidden, 0, address, 0]),
        u64::MAX
    );
    assert_eq!(call(&mut memory, "HeapReAlloc", [hidden, 0, address, 8]), 0);
    assert_eq!(call(&mut memory, "HeapFree", [hidden, 0, address, 0]), 0);
    assert_eq!(call(&mut memory, "HeapDestroy", [hidden, 0, 0, 0]), 0);
    let walk_entry = call(&mut memory, "HeapAlloc", [public, 0, 40, 0]);
    assert_ne!(walk_entry, 0);
    assert_eq!(call(&mut memory, "HeapWalk", [hidden, walk_entry, 0, 0]), 0);
    assert_eq!(memory.read_u64(walk_entry).unwrap(), 0);
    assert_eq!(call(&mut memory, "HeapWalk", [public, walk_entry, 0, 0]), 1);
    assert_eq!(memory.read_u64(walk_entry).unwrap(), walk_entry);
    assert_eq!(call(&mut memory, "LocalFree", [address, 0, 0, 0]), address);
    assert_eq!(call(&mut memory, "LocalSize", [local, 0, 0, 0]), 16);
    assert_eq!(call(&mut memory, "LocalFree", [local, 0, 0, 0]), 0);
    assert!(!memory.has_heap(hidden));
    assert_eq!(call(&mut memory, "HeapDestroy", [public, 0, 0, 0]), 1);
}
