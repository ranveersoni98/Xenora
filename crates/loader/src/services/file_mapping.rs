// SPDX-License-Identifier: GPL-3.0-or-later

//! Guest virtual and file-backed section mappings.
//!
//! Documented (Microsoft Learn, "CreateFileMappingA", "MapViewOfFile",
//! "MapViewOfFileEx", "UnmapViewOfFile"): a file mapping object describes a
//! region of memory backed either by the synthetic drive or by the paging file,
//! views map aligned windows into the section, and closing the last handle
//! preserves live views until unmapped.
//!
//! Every view of a section stores an `Arc<Mutex<SparsePageStorage>>` inside
//! `GuestMemory` (`RegionData::MappedView`):
//! - Shared writable (`FILE_MAP_WRITE`) and read-only (`FILE_MAP_READ`) views
//!   read and write the shared `SparsePageStorage` live, so interleaved guest
//!   threads and processes observe writes immediately and file-backed sections
//!   share storage directly with `ObjectState::files`.
//! - Copy-on-write (`FILE_MAP_COPY`) views pass unwritten 4 KiB pages through to
//!   the live shared `SparsePageStorage` and materialize private per-page
//!   copies inside the view on the first write.
//! - Paging-file-backed sections still reserve logical capacity against
//!   Xenora's conservative 1/16 RAM (1 GiB cap) policy while backing pages
//!   sparsely on first write.

use super::{ERROR_ACCESS_DENIED, GuestObject, MappingViewEntry, ObjectState, ServicesState};
use crate::cpu::ExitReason;
use crate::memory::{
    ALLOCATION_GRANULARITY, GuestMemory, MemoryError, MemoryPermissions, SparsePageStorage,
};
use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};

const ERROR_INVALID_HANDLE: u32 = 6;
const ERROR_FILE_INVALID: u32 = 1006;
const ERROR_INVALID_PARAMETER: u32 = 87;
const ERROR_NOT_ENOUGH_MEMORY: u32 = 8;
const ERROR_INVALID_ADDRESS: u32 = 487;
const INVALID_HANDLE_VALUE_FILE: u64 = u64::MAX;
const PAGE_READONLY: u32 = 0x2;
const PAGE_READWRITE: u32 = 0x4;
const PAGE_WRITECOPY: u32 = 0x8;
const PAGE_PROTECTIONS: u32 = 0x2 | 0x4 | 0x8 | 0x10 | 0x20 | 0x40;
/// FILE_MAP_COPY: a copy-on-write view. Copy access never writes through.
const FILE_MAP_COPY: u64 = 1;
const FILE_MAP_WRITE: u64 = 2;
const FILE_MAP_READ: u64 = 4;
const FILE_MAP_READ_WRITE: u64 = FILE_MAP_WRITE | FILE_MAP_READ;
const FILE_MAP_ALL_ACCESS: u64 = 0x000f_001f;
const FILE_READ_RIGHTS: u32 = 0x8000_0000 | 0x1000_0000 | 0x1;
const FILE_WRITE_RIGHTS: u32 = 0x4000_0000 | 0x1000_0000 | 0x2;
/// Per-object ceiling and conservative aggregate policy for bounded anonymous
/// paging-file sections. File-backed sections extend up to `i64::MAX` sparsely
/// without charging this anonymous capacity budget.
const MAX_BACKING_SIZE: u64 = 256 * 1024 * 1024;
const MAX_TOTAL_BACKING_SIZE: u64 = 1024 * 1024 * 1024;
const MAX_LOGICAL_FILE_SIZE: u64 = i64::MAX as u64;

/// The shared content of one mapping object.
type Backing = Arc<Mutex<SparsePageStorage>>;

fn mapping_backing_budget(physical_memory: Option<u64>) -> u64 {
    physical_memory.map_or(MAX_BACKING_SIZE, |bytes| {
        (bytes / 16).min(MAX_TOTAL_BACKING_SIZE)
    })
}

/// Count each reserved anonymous backing once, even when both a handle and a
/// live view retain it, and even after all its handles have closed.
fn backing_capacity(objects: &ObjectState) -> u64 {
    let handles = objects.handles.values().filter_map(|object| match object {
        GuestObject::FileMapping {
            backing,
            charged_capacity,
            ..
        } => Some((backing, *charged_capacity)),
        _ => None,
    });
    let views = objects
        .mapping_views
        .values()
        .map(|entry| (&entry.backing, entry.charged_capacity));
    let mut seen = BTreeSet::new();
    handles
        .chain(views)
        .filter(|(backing, _)| seen.insert(Arc::as_ptr(backing)))
        .map(|(_, charged)| charged)
        .sum()
}

/// Called with the object-table lock held so the accounting and insertion
/// cannot race another creation.
fn reserve_backing(objects: &ObjectState, size: u64, limit: u64) -> Option<Backing> {
    let remaining = limit.saturating_sub(backing_capacity(objects));
    if size > remaining {
        return None;
    }
    Some(Arc::new(Mutex::new(SparsePageStorage {
        len: size,
        ..SparsePageStorage::default()
    })))
}

fn backing_of(objects: &ObjectState, object: u64) -> Option<(u64, Backing, u32, u64)> {
    match objects.handles.get(&object) {
        Some(GuestObject::FileMapping {
            size,
            backing,
            protection,
            charged_capacity,
        }) => Some((*size, Arc::clone(backing), *protection, *charged_capacity)),
        _ => None,
    }
}

/// Live views reconcile directly into `SparsePageStorage`, so suspending at
/// spawn does not require copying views out.
pub(super) fn sync_views_to_backings(_state: &ServicesState, _memory: &GuestMemory) {}

/// The addresses of the live views, for a spawn to tell apart what the
/// child creates from what the parent already held.
pub(super) fn live_view_addresses(state: &ServicesState) -> Vec<u64> {
    state
        .objects
        .lock()
        .expect("guest object state")
        .mapping_views
        .keys()
        .copied()
        .collect()
}

/// Drop every live view whose address is not in `keep`. A finished child
/// never unmaps cleanly - its shell memory is sticky - and its guest
/// memory no longer exists, so its entries would only collide with the
/// next process's allocations.
pub(super) fn drop_views_except(state: &ServicesState, keep: &[u64]) {
    let mut objects = state.objects.lock().expect("guest object state");
    objects.mapping_views.retain(|base, _| keep.contains(base));
}

// ---- typed file-mapping services, one per catalog handler ----

/// CreateFileMapping in either width: supports anonymous paging-file sections
/// as well as sparse synthetic `C:` file handles.
pub(super) fn create_file_mapping_typed(
    state: &ServicesState,
    teb: u64,
    file: u64,
    protect: u64,
    size_high: u64,
    size_low: u64,
) -> Result<u64, ExitReason> {
    let protect = protect as u32;
    if protect == 0 || protect & !PAGE_PROTECTIONS != 0 {
        return state.fail(teb, ERROR_INVALID_PARAMETER, 0);
    }
    let requested_size = (u64::from(size_high as u32) << 32) | u64::from(size_low as u32);
    let limit = mapping_backing_budget(super::sysinfo::HostCapabilities::detect().physical_memory);
    let mut objects = state.objects.lock().expect("guest object state");
    let Some(handle) = objects.next_handle() else {
        return state.fail(teb, ERROR_NOT_ENOUGH_MEMORY, 0);
    };
    let (size, backing, charged_capacity) = if file == INVALID_HANDLE_VALUE_FILE {
        if requested_size == 0 {
            return state.fail(teb, ERROR_FILE_INVALID, 0);
        }
        if requested_size > MAX_BACKING_SIZE {
            return state.fail(teb, ERROR_NOT_ENOUGH_MEMORY, 0);
        }
        let Some(backing) = reserve_backing(&objects, requested_size, limit) else {
            return state.fail(teb, ERROR_NOT_ENOUGH_MEMORY, 0);
        };
        (requested_size, backing, requested_size)
    } else {
        let open_file = match objects.handles.get(&file) {
            Some(GuestObject::File(open_file)) => open_file.clone(),
            _ => return state.fail(teb, ERROR_INVALID_HANDLE, 0),
        };
        if open_file.directory || open_file.reparse {
            return state.fail(teb, ERROR_INVALID_HANDLE, 0);
        }
        if open_file.access & FILE_READ_RIGHTS == 0 {
            return state.fail(teb, ERROR_ACCESS_DENIED, 0);
        }
        let needs_write = matches!(protect, 0x04 | 0x40);
        let writable_handle = open_file.access & FILE_WRITE_RIGHTS != 0
            && !objects.readonly.contains(&open_file.path);
        if needs_write && !writable_handle {
            return state.fail(teb, ERROR_ACCESS_DENIED, 0);
        }
        let Some(backing) = objects.drive_file_arc(&open_file.path) else {
            return state.fail(teb, ERROR_INVALID_HANDLE, 0);
        };
        let size = {
            let mut storage = backing.lock().expect("file mapping backing");
            let current_len = storage.len();
            let size = if requested_size == 0 {
                current_len
            } else {
                requested_size
            };
            if size == 0 {
                return state.fail(teb, ERROR_FILE_INVALID, 0);
            }
            if size > MAX_LOGICAL_FILE_SIZE {
                return state.fail(teb, ERROR_NOT_ENOUGH_MEMORY, 0);
            }
            if size > current_len {
                if !writable_handle {
                    return state.fail(teb, ERROR_ACCESS_DENIED, 0);
                }
                storage.set_len(size);
            }
            size
        };
        (size, backing, 0)
    };
    objects.insert_handle(
        handle,
        GuestObject::FileMapping {
            size,
            backing,
            protection: protect,
            charged_capacity,
        },
    );
    Ok(handle)
}

/// MapViewOfFile and its Ex form: maps live shared, read-only, or
/// page-local copy-on-write views at dynamic or exact aligned addresses.
#[allow(clippy::too_many_arguments)]
pub(super) fn map_view_of_file_typed(
    state: &ServicesState,
    teb: u64,
    memory: &mut GuestMemory,
    object: u64,
    access: u64,
    offset_high: u64,
    offset_low: u64,
    requested: u64,
    placed: u64,
) -> Result<u64, ExitReason> {
    let mut objects = state.objects.lock().expect("guest object state");
    let Some((size, backing, protection, charged_capacity)) = backing_of(&objects, object) else {
        return state.fail(teb, ERROR_INVALID_HANDLE, 0);
    };
    let (permissions, allocation_protect, copy_on_write) = match access {
        FILE_MAP_COPY => (MemoryPermissions::READ_WRITE, PAGE_WRITECOPY, true),
        FILE_MAP_READ => (MemoryPermissions::READ_ONLY, PAGE_READONLY, false),
        FILE_MAP_WRITE | FILE_MAP_READ_WRITE | FILE_MAP_ALL_ACCESS => {
            if protection == PAGE_WRITECOPY {
                return state.fail(teb, ERROR_INVALID_PARAMETER, 0);
            }
            if !matches!(protection, 0x04 | 0x40) {
                return state.fail(teb, ERROR_ACCESS_DENIED, 0);
            }
            (MemoryPermissions::READ_WRITE, PAGE_READWRITE, false)
        }
        _ => return state.fail(teb, ERROR_INVALID_PARAMETER, 0),
    };
    let offset = (u64::from(offset_high as u32) << 32) | u64::from(offset_low as u32);
    if !offset.is_multiple_of(ALLOCATION_GRANULARITY) || offset >= size || requested > size - offset
    {
        return state.fail(teb, ERROR_INVALID_PARAMETER, 0);
    }
    let length = if requested == 0 {
        size - offset
    } else {
        requested
    };
    let Ok(logical_len) = usize::try_from(length) else {
        return state.fail(teb, ERROR_NOT_ENOUGH_MEMORY, 0);
    };
    let address = match memory.map_view(
        placed,
        logical_len,
        offset,
        Arc::clone(&backing),
        permissions,
        allocation_protect,
        copy_on_write,
    ) {
        Ok(address) => address,
        Err(MemoryError::OverlappingRegion { .. } | MemoryError::AllocationFailed) => {
            return state.fail(teb, ERROR_INVALID_ADDRESS, 0);
        }
        Err(MemoryError::Overflow) => {
            return state.fail(teb, ERROR_INVALID_PARAMETER, 0);
        }
        Err(_) => {
            return state.fail(teb, ERROR_NOT_ENOUGH_MEMORY, 0);
        }
    };
    objects.mapping_views.insert(
        address,
        MappingViewEntry {
            length,
            backing,
            charged_capacity,
        },
    );
    Ok(address)
}

/// FlushViewOfFile validates the live view range. Shared views write directly
/// to their `SparsePageStorage` backing, and copy-on-write views never write back.
pub(super) fn flush_view_of_file_typed(
    state: &ServicesState,
    teb: u64,
    memory: &mut GuestMemory,
    base_address: u64,
    size: u64,
) -> Result<u64, ExitReason> {
    let objects = state.objects.lock().expect("guest object state");
    let found = objects
        .mapping_views
        .range(..=base_address)
        .next_back()
        .and_then(|(&base, entry)| {
            let offset = base_address - base;
            if offset >= entry.length || size > entry.length - offset {
                return None;
            }
            Some((base, entry.length))
        });
    let Some((base, length)) = found else {
        return state.fail(teb, ERROR_INVALID_PARAMETER, 0);
    };
    if !usize::try_from(length).is_ok_and(|len| memory.view_logical_len(base) == Some(len)) {
        return state.fail(teb, ERROR_INVALID_ADDRESS, 0);
    }
    Ok(1)
}

/// UnmapViewOfFile removes the view record and unmaps its `MappedView` region.
pub(super) fn unmap_view_of_file_typed(
    state: &ServicesState,
    teb: u64,
    memory: &mut GuestMemory,
    address: u64,
) -> Result<u64, ExitReason> {
    let mut objects = state.objects.lock().expect("guest object state");
    let Some(entry) = objects.mapping_views.remove(&address) else {
        return state.fail(teb, ERROR_INVALID_HANDLE, 0);
    };
    let valid_len = usize::try_from(entry.length)
        .is_ok_and(|len| memory.view_logical_len(address) == Some(len));
    let unmapped = memory.unmap_view(address);
    if valid_len && unmapped {
        Ok(1)
    } else {
        state.fail(teb, ERROR_INVALID_ADDRESS, 0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backing_budget_is_derived_from_detected_capacity() {
        assert_eq!(mapping_backing_budget(Some(8 << 30)), 512 << 20);
        assert_eq!(mapping_backing_budget(Some(32 << 30)), 1 << 30);
        assert_eq!(mapping_backing_budget(None), 256 << 20);
        assert_eq!(mapping_backing_budget(Some(0)), 0);
    }

    #[test]
    fn backing_charge_deduplicates_references_and_recovers_after_retirement() {
        let mut objects = ObjectState::default();
        let budget = 8192;
        let backing = reserve_backing(&objects, 4096, budget).unwrap();
        assert_eq!(backing.lock().unwrap().allocated_bytes(), 0);
        for handle in [4, 8] {
            objects.insert_handle(
                handle,
                GuestObject::FileMapping {
                    size: 4096,
                    backing: Arc::clone(&backing),
                    protection: 4,
                    charged_capacity: 4096,
                },
            );
        }
        objects.mapping_views.insert(
            0x10000,
            MappingViewEntry {
                length: 4096,
                backing: Arc::clone(&backing),
                charged_capacity: 4096,
            },
        );
        assert_eq!(backing_capacity(&objects), 4096);
        assert!(reserve_backing(&objects, 4097, budget).is_none());
        assert!(reserve_backing(&objects, 4096, budget).is_some());
        objects.handles.clear();
        assert_eq!(backing_capacity(&objects), 4096);
        assert!(reserve_backing(&objects, budget, budget).is_none());
        objects.mapping_views.clear();
        drop(backing);
        assert_eq!(backing_capacity(&objects), 0);
        assert!(reserve_backing(&objects, budget, budget).is_some());
    }

    #[test]
    fn live_shared_and_cow_views_cohere_and_keep_writes_isolated() {
        let objects = ObjectState::default();
        let backing = reserve_backing(&objects, 8192, 8192).unwrap();
        let mut memory = GuestMemory::new();
        let shared = memory
            .map_view(
                0,
                8192,
                0,
                Arc::clone(&backing),
                MemoryPermissions::READ_WRITE,
                PAGE_READWRITE,
                false,
            )
            .unwrap();
        let cow = memory
            .map_view(
                0,
                8192,
                0,
                Arc::clone(&backing),
                MemoryPermissions::READ_WRITE,
                PAGE_WRITECOPY,
                true,
            )
            .unwrap();
        memory.write_u8(shared + 8, 0x11).unwrap();
        assert_eq!(memory.read_u8(cow + 8).unwrap(), 0x11);
        memory.write_u8(cow + 9, 0x99).unwrap();
        memory.write_u8(shared + 4097, 0x22).unwrap();
        assert_eq!(memory.read_u8(shared + 9).unwrap(), 0);
        assert_eq!(memory.read_u8(cow + 4097).unwrap(), 0x22);
        assert_eq!(backing.lock().unwrap().read_byte(8), Some(0x11));
        assert_eq!(backing.lock().unwrap().read_byte(9), Some(0));
        assert_eq!(backing.lock().unwrap().read_byte(4097), Some(0x22));
    }

    #[test]
    fn unavailable_view_is_retired_with_an_explicit_error() {
        let state = ServicesState::new(Arc::new(crate::services::MockClock::new(0)));
        let address = 0x10000;
        let teb = 0x70000;
        {
            let mut objects = state.objects.lock().unwrap();
            let backing = reserve_backing(&objects, 4096, 4096).unwrap();
            objects.mapping_views.insert(
                address,
                MappingViewEntry {
                    length: 4096,
                    backing,
                    charged_capacity: 4096,
                },
            );
            assert_eq!(backing_capacity(&objects), 4096);
        }
        let mut memory = GuestMemory::new();
        assert_eq!(
            flush_view_of_file_typed(&state, teb, &mut memory, address, 0).unwrap(),
            0
        );
        assert_eq!(state.last_error(teb), ERROR_INVALID_ADDRESS);
        assert_eq!(
            unmap_view_of_file_typed(&state, teb, &mut memory, address).unwrap(),
            0
        );
        assert_eq!(state.last_error(teb), ERROR_INVALID_ADDRESS);
        assert_eq!(backing_capacity(&state.objects.lock().unwrap()), 0);
        assert_eq!(
            unmap_view_of_file_typed(&state, teb, &mut memory, address).unwrap(),
            0
        );
        assert_eq!(state.last_error(teb), ERROR_INVALID_HANDLE);
    }

    #[test]
    fn serialized_object_creations_cannot_overbook_backing_capacity() {
        let objects = std::sync::Mutex::new(ObjectState::default());
        let successes = std::thread::scope(|scope| {
            let workers: Vec<_> = (0..8)
                .map(|_| {
                    let objects = &objects;
                    scope.spawn(move || {
                        let mut objects = objects.lock().unwrap();
                        let Some(backing) = reserve_backing(&objects, 4096, 16384) else {
                            return false;
                        };
                        let handle = objects.next_handle().unwrap();
                        objects.insert_handle(
                            handle,
                            GuestObject::FileMapping {
                                size: 4096,
                                backing,
                                protection: 4,
                                charged_capacity: 4096,
                            },
                        );
                        true
                    })
                })
                .collect();
            workers
                .into_iter()
                .map(|worker| worker.join().unwrap())
                .filter(|success| *success)
                .count()
        });
        assert_eq!(successes, 4);
        assert_eq!(backing_capacity(&objects.lock().unwrap()), 16384);
    }
}
