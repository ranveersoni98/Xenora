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

use super::session_namespace::{NamedObject, read_name};
use super::{
    ERROR_ACCESS_DENIED, ERROR_NOT_SUPPORTED, GuestObject, MappingViewEntry, ObjectState,
    ServicesState,
};
use crate::cpu::ExitReason;
use crate::memory::{
    ALLOCATION_GRANULARITY, GuestMemory, MemoryError, MemoryPermissions, SparsePageStorage,
};
use std::sync::{Arc, Mutex, Weak};

const ERROR_INVALID_HANDLE: u32 = 6;
const ERROR_FILE_NOT_FOUND: u32 = 2;
const ERROR_ALREADY_EXISTS: u32 = 183;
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

pub(super) struct NamedMapping {
    size: u64,
    backing: Backing,
    protection: u32,
    path: Option<Arc<str>>,
}

impl NamedMapping {
    fn handle(self: &Arc<Self>, access: u64) -> GuestObject {
        GuestObject::FileMapping {
            size: self.size,
            backing: Arc::clone(&self.backing),
            protection: self.protection,
            access,
            section: Some(Arc::clone(self)),
            path: self.path.clone(),
        }
    }
}

fn mapping_access(protection: u32, access: u64) -> bool {
    match access {
        FILE_MAP_COPY | FILE_MAP_READ => true,
        FILE_MAP_WRITE | FILE_MAP_READ_WRITE | FILE_MAP_ALL_ACCESS => {
            matches!(protection, 0x04 | 0x40)
        }
        _ => false,
    }
}

fn mapping_backing_budget(physical_memory: Option<u64>) -> u64 {
    physical_memory.map_or(MAX_BACKING_SIZE, |bytes| {
        (bytes / 16).min(MAX_TOTAL_BACKING_SIZE)
    })
}

/// Weak references account for each reserved paging-file backing once across
/// the session, including sections retained only by a process's live view.
#[derive(Default)]
pub(super) struct BackingReservations {
    backings: Vec<(Weak<Mutex<SparsePageStorage>>, u64)>,
}

impl BackingReservations {
    fn capacity(&mut self) -> u64 {
        self.backings
            .retain(|(backing, _)| backing.strong_count() != 0);
        self.backings.iter().map(|(_, charge)| *charge).sum()
    }

    fn reserve(&mut self, size: u64, limit: u64) -> Option<Backing> {
        if size > limit.saturating_sub(self.capacity()) {
            return None;
        }
        let backing = Arc::new(Mutex::new(SparsePageStorage {
            len: size,
            ..SparsePageStorage::default()
        }));
        self.backings.push((Arc::downgrade(&backing), size));
        Some(backing)
    }
}

// ---- typed file-mapping services, one per catalog handler ----

/// CreateFileMapping in either width: supports anonymous paging-file sections
/// as well as sparse synthetic `C:` file handles.
#[allow(clippy::too_many_arguments)]
pub(super) fn create_file_mapping_typed(
    state: &ServicesState,
    memory: &GuestMemory,
    teb: u64,
    file: u64,
    protect: u64,
    size_high: u64,
    size_low: u64,
    name: u64,
    wide: bool,
) -> Result<u64, ExitReason> {
    let protect = protect as u32;
    if protect == 0 || protect & !PAGE_PROTECTIONS != 0 {
        return state.fail(teb, ERROR_INVALID_PARAMETER, 0);
    }
    let requested_size = (u64::from(size_high as u32) << 32) | u64::from(size_low as u32);
    let limit = mapping_backing_budget(super::sysinfo::HostCapabilities::detect().physical_memory);
    let name = if name == 0 {
        None
    } else {
        match read_name(memory, name, wide) {
            Ok(name) => Some(name),
            Err(error) => return state.fail(teb, error, 0),
        }
    };
    let mut names = state.session.named.lock().expect("session namespace");
    let mut objects = state.objects.lock().expect("guest object state");
    let Some(handle) = objects.next_handle() else {
        return state.fail(teb, ERROR_NOT_ENOUGH_MEMORY, 0);
    };
    if let Some(name) = &name
        && let Some(existing) = names.get(name)
    {
        let NamedObject::Mapping(existing) = existing else {
            return state.fail(teb, ERROR_INVALID_HANDLE, 0);
        };
        if let Some(existing) = existing.upgrade() {
            // Existing sections retain their original size and protection.
            if existing.protection != protect {
                return state.fail(teb, ERROR_ACCESS_DENIED, 0);
            }
            objects.insert_handle(handle, existing.handle(FILE_MAP_ALL_ACCESS));
            state.set_last_error(teb, ERROR_ALREADY_EXISTS);
            return Ok(handle);
        }
    }
    if name.is_some()
        && let Err(error) = names.check_capacity()
    {
        return state.fail(teb, error, 0);
    }
    let (size, backing, path) = if file == INVALID_HANDLE_VALUE_FILE {
        if requested_size == 0 {
            return state.fail(teb, ERROR_FILE_INVALID, 0);
        }
        if requested_size > MAX_BACKING_SIZE {
            return state.fail(teb, ERROR_NOT_ENOUGH_MEMORY, 0);
        }
        let Some(backing) = state
            .session
            .backings
            .lock()
            .expect("section reservations")
            .reserve(requested_size, limit)
        else {
            return state.fail(teb, ERROR_NOT_ENOUGH_MEMORY, 0);
        };
        (requested_size, backing, None)
    } else {
        let open_file = match objects.owned_handle(file, state.process_id) {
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
        // File objects store canonical VFS keys, retaining the drive only
        // for package files. Capture that guest path at section creation.
        let path = if super::files::overlay_mount::is_package_key(&open_file.path) {
            open_file.path
        } else {
            format!("c:\\{}", open_file.path)
        };
        (size, backing, Some(Arc::<str>::from(path)))
    };
    let object = if let Some(name) = name {
        let section = Arc::new(NamedMapping {
            size,
            backing,
            protection: protect,
            path,
        });
        if let Err(error) = names.insert(name, NamedObject::Mapping(Arc::downgrade(&section))) {
            return state.fail(teb, error, 0);
        }
        state.set_last_error(teb, 0);
        section.handle(FILE_MAP_ALL_ACCESS)
    } else {
        GuestObject::FileMapping {
            size,
            backing,
            protection: protect,
            access: FILE_MAP_ALL_ACCESS,
            section: None,
            path,
        }
    };
    objects.insert_handle(handle, object);
    Ok(handle)
}

pub(super) fn open_file_mapping_typed(
    state: &ServicesState,
    memory: &GuestMemory,
    teb: u64,
    access: u64,
    inherit: u64,
    name: u64,
    wide: bool,
) -> Result<u64, ExitReason> {
    if inherit != 0 {
        return state.fail(teb, super::ERROR_NOT_SUPPORTED, 0);
    }
    let name = match read_name(memory, name, wide) {
        Ok(name) => name,
        Err(error) => return state.fail(teb, error, 0),
    };
    let existing = {
        let mut names = state.session.named.lock().expect("session namespace");
        names.get(&name)
    };
    let Some(existing) = existing else {
        // Paging-file mappings created through the batch203 service surface
        // live in their own object-state table rather than the session
        // namespace; fall back to it so opens find what creates published.
        let mut objects = state.objects.lock().expect("guest object state");
        return match named_mapping203(&objects, state, &name) {
            Some((size, backing, protection)) => {
                insert_mapping203(&mut objects, state, teb, size, backing, protection)
            }
            None => state.fail(teb, ERROR_FILE_NOT_FOUND, 0),
        };
    };
    let NamedObject::Mapping(existing) = existing else {
        return state.fail(teb, ERROR_INVALID_HANDLE, 0);
    };
    let Some(existing) = existing.upgrade() else {
        return state.fail(teb, ERROR_FILE_NOT_FOUND, 0);
    };
    if !mapping_access(existing.protection, access) {
        return state.fail(teb, ERROR_ACCESS_DENIED, 0);
    }
    let mut objects = state.objects.lock().expect("guest object state");
    let Some(handle) = objects.next_handle() else {
        return state.fail(teb, ERROR_NOT_ENOUGH_MEMORY, 0);
    };
    objects.insert_handle(handle, existing.handle(access));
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
    let objects = state.objects.lock().expect("guest object state");
    let Some(GuestObject::FileMapping {
        size,
        backing,
        protection,
        access: granted,
        section,
        path,
    }) = objects.owned_handle(object, state.process_id)
    else {
        return state.fail(teb, ERROR_INVALID_HANDLE, 0);
    };
    let (size, backing, protection, section, path) = (
        *size,
        Arc::clone(backing),
        *protection,
        section.clone(),
        path.clone(),
    );
    // FILE_MAP_WRITE also allows a read view; FILE_MAP_COPY only allows a
    // private writable or read-only view.
    let permitted = match *granted {
        FILE_MAP_ALL_ACCESS => true,
        FILE_MAP_WRITE | FILE_MAP_READ_WRITE => matches!(
            access,
            FILE_MAP_WRITE
                | FILE_MAP_READ_WRITE
                | FILE_MAP_READ
                | FILE_MAP_COPY
                | FILE_MAP_ALL_ACCESS
        ),
        FILE_MAP_READ | FILE_MAP_COPY => matches!(access, FILE_MAP_READ | FILE_MAP_COPY),
        _ => false,
    };
    if !permitted {
        return state.fail(teb, ERROR_ACCESS_DENIED, 0);
    }
    // Preserve the existing named-mapping access subset during backing migration.
    if objects
        .named_mappings203
        .values()
        .any(|(_, w, _)| w.upgrade().is_some_and(|v| Arc::ptr_eq(&v, &backing)))
        && !matches!(access, 1 | 2 | 0x000f001f)
    {
        return state.fail(teb, ERROR_NOT_SUPPORTED, 0);
    }
    drop(objects);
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
    state
        .mapping_views
        .lock()
        .expect("process mapping views")
        .insert(
            address,
            MappingViewEntry {
                length,
                _backing: backing,
                _section: section,
                path,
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
    let views = state.mapping_views.lock().expect("process mapping views");
    let found = views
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
    let mut views = state.mapping_views.lock().expect("process mapping views");
    let Some(entry) = views.remove(&address) else {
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
    use super::super::ObjectState;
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
        let mut reservations = BackingReservations::default();
        let backing = reservations.reserve(4096, budget).unwrap();
        assert_eq!(backing.lock().unwrap().allocated_bytes(), 0);
        for handle in [4, 8] {
            objects.insert_handle(
                handle,
                GuestObject::FileMapping {
                    size: 4096,
                    backing: Arc::clone(&backing),
                    protection: 4,
                    access: FILE_MAP_ALL_ACCESS,
                    section: None,
                    path: None,
                },
            );
        }
        let view = MappingViewEntry {
            length: 4096,
            _backing: Arc::clone(&backing),
            _section: None,
            path: None,
        };
        assert_eq!(reservations.capacity(), 4096);
        assert!(reservations.reserve(4097, budget).is_none());
        assert!(reservations.reserve(4096, budget).is_some());
        objects.handles.clear();
        assert_eq!(reservations.capacity(), 4096);
        assert!(reservations.reserve(budget, budget).is_none());
        drop(view);
        drop(backing);
        assert_eq!(reservations.capacity(), 0);
        assert!(reservations.reserve(budget, budget).is_some());
    }

    #[test]
    fn live_shared_and_cow_views_cohere_and_keep_writes_isolated() {
        let mut reservations = BackingReservations::default();
        let backing = reservations.reserve(8192, 8192).unwrap();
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
            let mut reservations = state.session.backings.lock().unwrap();
            let backing = reservations.reserve(4096, 4096).unwrap();
            state.mapping_views.lock().unwrap().insert(
                address,
                MappingViewEntry {
                    length: 4096,
                    _backing: backing,
                    _section: None,
                    path: None,
                },
            );
            assert_eq!(reservations.capacity(), 4096);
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
        assert_eq!(state.session.backings.lock().unwrap().capacity(), 0);
        assert_eq!(
            unmap_view_of_file_typed(&state, teb, &mut memory, address).unwrap(),
            0
        );
        assert_eq!(state.last_error(teb), ERROR_INVALID_HANDLE);
    }

    #[test]
    fn serialized_object_creations_cannot_overbook_backing_capacity() {
        let objects = std::sync::Mutex::new(ObjectState::default());
        let reservations = std::sync::Mutex::new(BackingReservations::default());
        let successes = std::thread::scope(|scope| {
            let workers: Vec<_> = (0..8)
                .map(|_| {
                    let objects = &objects;
                    let reservations = &reservations;
                    scope.spawn(move || {
                        let mut objects = objects.lock().unwrap();
                        let Some(backing) = reservations.lock().unwrap().reserve(4096, 16384)
                        else {
                            return false;
                        };
                        let handle = objects.next_handle().unwrap();
                        objects.insert_handle(
                            handle,
                            GuestObject::FileMapping {
                                size: 4096,
                                backing,
                                protection: 4,
                                access: FILE_MAP_ALL_ACCESS,
                                section: None,
                                path: None,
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
        assert_eq!(reservations.lock().unwrap().capacity(), 16384);
    }
    #[test]
    fn child_opens_mapping_with_separate_views_at_the_same_address() {
        let parent = Arc::new(ServicesState::new(Arc::new(
            crate::services::MockClock::new(0),
        )));
        let child = parent.child_for_spawn();
        let mut parent_memory = GuestMemory::new();
        let mut child_memory = GuestMemory::new();
        for memory in [&mut parent_memory, &mut child_memory] {
            memory
                .map_region(0x1000, 4096, MemoryPermissions::READ_WRITE)
                .unwrap();
            memory.write_bytes(0x1000, b"Local\\Section\0").unwrap();
        }
        parent.activate_process();
        let created = create_file_mapping_typed(
            &parent,
            &parent_memory,
            0,
            u64::MAX,
            4,
            0,
            4096,
            0x1000,
            false,
        )
        .unwrap();
        assert_ne!(created, 0);
        assert_eq!(
            map_view_of_file_typed(
                &child,
                0,
                &mut child_memory,
                created,
                FILE_MAP_READ,
                0,
                0,
                0,
                0
            )
            .unwrap(),
            0
        );
        assert_eq!(child.last_error(0), ERROR_INVALID_HANDLE);
        child.activate_process();
        let opened =
            open_file_mapping_typed(&child, &child_memory, 0, FILE_MAP_WRITE, 0, 0x1000, false)
                .unwrap();
        assert_ne!(opened, 0);
        let parent_view = map_view_of_file_typed(
            &parent,
            0,
            &mut parent_memory,
            created,
            FILE_MAP_WRITE,
            0,
            0,
            0,
            0x20000,
        )
        .unwrap();
        let child_view = map_view_of_file_typed(
            &child,
            0,
            &mut child_memory,
            opened,
            FILE_MAP_WRITE,
            0,
            0,
            0,
            0x20000,
        )
        .unwrap();
        assert_eq!(parent_view, 0x20000);
        assert_eq!(child_view, parent_view);
        child_memory.write_u8(child_view, 42).unwrap();
        assert_eq!(parent_memory.read_u8(parent_view).unwrap(), 42);
        let read_handle =
            open_file_mapping_typed(&child, &child_memory, 0, FILE_MAP_READ, 0, 0x1000, false)
                .unwrap();
        assert_ne!(read_handle, 0);
        assert_eq!(
            map_view_of_file_typed(
                &child,
                0,
                &mut child_memory,
                read_handle,
                FILE_MAP_WRITE,
                0,
                0,
                0,
                0
            )
            .unwrap(),
            0
        );
        assert_eq!(child.last_error(0), ERROR_ACCESS_DENIED);
        let copy = map_view_of_file_typed(
            &child,
            0,
            &mut child_memory,
            read_handle,
            FILE_MAP_COPY,
            0,
            0,
            0,
            0x40000,
        )
        .unwrap();
        assert_eq!(copy, 0x40000);
        assert_eq!(child_memory.read_u8(copy).unwrap(), 42);
        child_memory.write_u8(copy, 99).unwrap();
        assert_eq!(parent_memory.read_u8(parent_view).unwrap(), 42);
        assert_eq!(
            unmap_view_of_file_typed(&child, 0, &mut child_memory, copy).unwrap(),
            1
        );
        let same = create_file_mapping_typed(
            &child,
            &child_memory,
            0,
            u64::MAX,
            4,
            0,
            8192,
            0x1000,
            false,
        )
        .unwrap();
        assert_ne!(same, 0);
        assert_eq!(child.last_error(0), ERROR_ALREADY_EXISTS);
        assert_eq!(
            map_view_of_file_typed(
                &child,
                0,
                &mut child_memory,
                same,
                FILE_MAP_WRITE,
                0,
                0,
                8192,
                0
            )
            .unwrap(),
            0
        );
        assert_eq!(child.last_error(0), ERROR_INVALID_PARAMETER);
        assert_eq!(
            super::super::events::create_event_typed(
                &child,
                &child_memory,
                0,
                0,
                0,
                0,
                0x1000,
                false
            )
            .unwrap(),
            0
        );
        assert_eq!(child.last_error(0), ERROR_INVALID_HANDLE);
        assert_eq!(
            unmap_view_of_file_typed(&child, 0, &mut child_memory, child_view).unwrap(),
            1
        );
        assert_eq!(
            flush_view_of_file_typed(&parent, 0, &mut parent_memory, parent_view, 0).unwrap(),
            1
        );
        assert_eq!(parent_memory.read_u8(parent_view).unwrap(), 42);
        let separate = ServicesState::new(Arc::new(crate::services::MockClock::new(0)));
        assert_eq!(
            open_file_mapping_typed(&separate, &child_memory, 0, FILE_MAP_READ, 0, 0x1000, false)
                .unwrap(),
            0
        );
        assert_eq!(separate.last_error(0), ERROR_FILE_NOT_FOUND);
    }
}

// PHOENIX 203: named paging-file mappings share the existing backing/budget.
// Local process namespace only; no host objects, custom security, or read-only
// handles (the current mapping engine cannot enforce read-only guest pages).
pub(super) fn named_mapping203(
    o: &ObjectState,
    s: &ServicesState,
    name: &str,
) -> Option<(u64, Backing, u32)> {
    let (size, weak, protection) = o.named_mappings203.get(&(s.process_id, name.to_owned()))?;
    Some((*size, weak.upgrade()?, *protection))
}
fn mapping_name203(m: &GuestMemory, p: u64, wide: bool) -> Result<String, u32> {
    if p == 0 {
        return Err(123);
    }
    super::events::read_waitable_name(m, p, wide, true)
}
fn insert_mapping203(
    o: &mut ObjectState,
    s: &ServicesState,
    teb: u64,
    size: u64,
    backing: Backing,
    protection: u32,
) -> Result<u64, ExitReason> {
    let Some(h) = o.next_handle() else {
        return s.fail(teb, ERROR_NOT_ENOUGH_MEMORY, 0);
    };
    o.insert_handle(
        h,
        GuestObject::FileMapping {
            size,
            backing,
            protection,
            access: FILE_MAP_ALL_ACCESS,
            section: None,
            path: None,
        },
    );
    Ok(h)
}
pub(super) fn register_named_mapping203(
    r: &mut crate::imports::ImportRegistry,
    s: &Arc<ServicesState>,
) {
    const API: &str = "api-ms-win-core-memory-l1-1-0.dll";
    if r.binding("kernel32.dll", "OpenFileMappingW").is_none() {
        let st = Arc::clone(s);
        r.register_with_status(
            "kernel32.dll",
            "OpenFileMappingW",
            crate::imports::ServiceStatus::Partial,
            move |a, c, m| {
                // FILE_MAP_WRITE and FILE_MAP_ALL_ACCESS permit read/write. The
                // model cannot enforce weaker rights, so do not issue such handles.
                if a.rdx != 0 || !matches!(a.rcx as u32, 2 | 0x000f001f) {
                    return st.fail(c.gs_base, ERROR_NOT_SUPPORTED, 0);
                }
                let name = match mapping_name203(m, a.r8, true) {
                    Ok(v) => v,
                    Err(e) => return st.fail(c.gs_base, e, 0),
                };
                let mut o = st.objects.lock().expect("guest object state");
                let Some((size, backing, protection)) = named_mapping203(&o, &st, &name) else {
                    return st.fail(c.gs_base, 2, 0);
                };
                insert_mapping203(&mut o, &st, c.gs_base, size, backing, protection)
            },
        );
    }
    if r.binding(API, "OpenFileMappingW").is_none() {
        r.try_alias(API, "kernel32.dll", "OpenFileMappingW")
            .expect("named mapping alias");
    }
}
