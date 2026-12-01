// SPDX-License-Identifier: GPL-3.0-or-later

//! Guest memory-region queries and paging-file-backed mappings.
//!
//! Documented (Microsoft Learn, "CreateFileMappingA", "MapViewOfFile",
//! "UnmapViewOfFile"): a file mapping object describes a region of memory
//! backed by a file or by the paging file, a view of it is memory the
//! program can use, and closing the object's last handle destroys it once
//! every view is gone. A fresh view of paging-file-backed memory reads as
//! zero, and every view of one object shares the same content.
//!
//! Xenora's choice, because there is no host file content to share
//! coherently: only paging-file-backed mappings - `INVALID_HANDLE_VALUE`
//! as the file - are supported. Mapping a real file fails honestly with
//! ERROR_NOT_SUPPORTED rather than serving content that writes could not
//! reach. Each object carries one backing byte store shared across the
//! machine, so a child process mapping the same handle - the numeric
//! handles being machine-wide here, as inherited handles are on Windows -
//! reads what the parent wrote. Because guest memory is private to each
//! process and only one process executes at a time, the backing store and
//! the views reconcile at the synchronization points a suspended parent
//! can observe: mapping copies the backing in, unmapping and flushing copy
//! the view out, and spawning a child copies every live view out first.
//! Writes a process makes while another process's view of the same object
//! stays mapped do not propagate until those points, which is exact for
//! the spawn-then-wait hand-off shells use and documented as the limit.
//! A `FILE_MAP_COPY` view starts from that same snapshot model, but its
//! writes are private and never reconcile into the backing store. Because
//! Xenora cannot fault and copy individual pages, the unwritten part of a
//! copy view does not track later shared writes either; that is the remaining
//! copy-on-write approximation.

use super::{GuestObject, ServicesState};
use crate::cpu::ExitReason;
use crate::memory::{GuestMemory, PROCESS_HEAP};
use std::sync::Arc;

const ERROR_INVALID_HANDLE: u32 = 6;
const ERROR_FILE_INVALID: u32 = 1006;
const ERROR_INVALID_PARAMETER: u32 = 87;
const ERROR_NOT_SUPPORTED: u32 = 50;
const ERROR_NOT_ENOUGH_MEMORY: u32 = 8;
const INVALID_HANDLE_VALUE_FILE: u64 = u64::MAX;
const PAGE_WRITECOPY: u32 = 0x8;
const PAGE_PROTECTIONS: u32 = 0x2 | 0x4 | 0x8 | 0x10 | 0x20 | 0x40;
/// FILE_MAP_COPY: a copy-on-write view. Copy access never writes through.
const FILE_MAP_COPY: u64 = 1;
/// Paging-file-backed memory commits lazily on Windows; Xenora allocates
/// the backing eagerly, so an upper bound keeps a hostile size from
/// exhausting the host. 256 MiB is far beyond any shared-memory hand-off.
const MAX_BACKING_SIZE: u64 = 256 * 1024 * 1024;

/// The shared content of one mapping object.
type Backing = Arc<std::sync::Mutex<Vec<u8>>>;
/// A live view: guest base, length and backing store.
type ViewEntry = (u64, u64, Backing, bool);

fn backing_of(
    state: &ServicesState,
    object: u64,
) -> Option<(u64, Arc<std::sync::Mutex<Vec<u8>>>, u32)> {
    let objects = state.objects.lock().expect("guest object state");
    match objects.handles.get(&object) {
        Some(GuestObject::FileMapping {
            size,
            backing,
            protection,
        }) => Some((*size, Arc::clone(backing), *protection)),
        _ => None,
    }
}

/// Copy the view's guest bytes back into its backing store. A view whose
/// memory is gone - the process that owned it has exited - is skipped.
fn copy_view_to_backing(memory: &GuestMemory, base: u64, length: u64, backing: &Backing) {
    let mut bytes = vec![0u8; length as usize];
    if memory.read_bytes(base, &mut bytes).is_err() {
        return;
    }
    let mut backing = backing.lock().expect("file mapping backing");
    let count = backing.len().min(bytes.len());
    backing[..count].copy_from_slice(&bytes[..count]);
}

/// Every live view belongs to the running process, since only one process
/// executes at a time: copy them all out before a spawn suspends it.
pub(super) fn sync_views_to_backings(state: &ServicesState, memory: &GuestMemory) {
    let views: Vec<ViewEntry> = {
        let objects = state.objects.lock().expect("guest object state");
        objects
            .mapping_views
            .iter()
            .map(|(&base, (length, backing, copy_on_write))| {
                (base, *length, Arc::clone(backing), *copy_on_write)
            })
            .collect()
    };
    for (base, length, backing, copy_on_write) in views {
        if !copy_on_write {
            copy_view_to_backing(memory, base, length, &backing);
        }
    }
}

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

/// CreateFileMapping in either width: paging-file-backed mappings only.
/// File-backed content is not served honestly yet, so a real file fails
/// with ERROR_NOT_SUPPORTED rather than serving content writes could not
/// reach.
pub(super) fn create_file_mapping_typed(
    state: &ServicesState,
    teb: u64,
    file: u64,
    protect: u64,
    size_high: u64,
    size_low: u64,
) -> Result<u64, ExitReason> {
    let protect = protect as u32;
    if protect & !PAGE_PROTECTIONS != 0 {
        return state.fail(teb, ERROR_INVALID_PARAMETER, 0);
    }
    if file != INVALID_HANDLE_VALUE_FILE {
        return state.fail(teb, ERROR_NOT_SUPPORTED, 0);
    }
    let size = (u64::from(size_high as u32) << 32) | u64::from(size_low as u32);
    if size == 0 {
        return state.fail(teb, ERROR_FILE_INVALID, 0);
    }
    if size > MAX_BACKING_SIZE {
        return state.fail(teb, ERROR_NOT_ENOUGH_MEMORY, 0);
    }
    let mut objects = state.objects.lock().expect("guest object state");
    let Some(handle) = objects.next_handle() else {
        return state.fail(teb, ERROR_NOT_ENOUGH_MEMORY, 0);
    };
    objects.insert_handle(
        handle,
        GuestObject::FileMapping {
            size,
            backing: Arc::new(std::sync::Mutex::new(vec![0u8; size as usize])),
            protection: protect,
        },
    );
    Ok(handle)
}

/// MapViewOfFile and its Ex form: the view opens with the backing store's
/// content, as shared memory the process is only now joining would.
/// Offset views and placed views are not modelled.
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
    let Some((size, backing, protection)) = backing_of(state, object) else {
        return state.fail(teb, ERROR_INVALID_HANDLE, 0);
    };
    if protection == PAGE_WRITECOPY && access != FILE_MAP_COPY {
        // PAGE_WRITECOPY permits read or copy views. This model
        // cannot enforce read-only memory, so only the exact copy
        // access is accepted rather than guessing a write-through.
        return state.fail(teb, ERROR_INVALID_PARAMETER, 0);
    }
    let copy_on_write = access == FILE_MAP_COPY;
    let offset = (u64::from(offset_high as u32) << 32) | u64::from(offset_low as u32);
    if offset != 0 || placed != 0 {
        return state.fail(teb, ERROR_NOT_SUPPORTED, 0);
    }
    if requested > size {
        return state.fail(teb, ERROR_INVALID_PARAMETER, 0);
    }
    let length = if requested == 0 { size } else { requested };
    let address = memory.map_heap_allocation(PROCESS_HEAP, length as usize);
    let Ok(address) = address else {
        return state.fail(teb, ERROR_NOT_ENOUGH_MEMORY, 0);
    };
    {
        let backing = backing.lock().expect("file mapping backing");
        let count = backing.len().min(length as usize);
        if count > 0 && memory.write_bytes(address, &backing[..count]).is_err() {
            memory.release_heap_allocation(PROCESS_HEAP, address);
            return state.fail(teb, ERROR_NOT_ENOUGH_MEMORY, 0);
        }
    }
    state
        .objects
        .lock()
        .expect("guest object state")
        .mapping_views
        .insert(address, (length, backing, copy_on_write));
    Ok(address)
}

/// FlushViewOfFile copies the containing view out to its backing store.
pub(super) fn flush_view_of_file_typed(
    state: &ServicesState,
    teb: u64,
    memory: &mut GuestMemory,
    base_address: u64,
    size: u64,
) -> Result<u64, ExitReason> {
    let found = {
        let objects = state.objects.lock().expect("guest object state");
        objects
            .mapping_views
            .range(..=base_address)
            .next_back()
            .and_then(|(&base, (length, backing, copy_on_write))| {
                let offset = base_address - base;
                (offset < *length && size <= length - offset)
                    .then(|| (base, *length, Arc::clone(backing), *copy_on_write))
            })
    };
    let Some((base, length, backing, copy_on_write)) = found else {
        return state.fail(teb, ERROR_INVALID_PARAMETER, 0);
    };
    if !copy_on_write {
        copy_view_to_backing(memory, base, length, &backing);
    }
    Ok(1)
}

/// UnmapViewOfFile copies the view out and releases its memory.
pub(super) fn unmap_view_of_file_typed(
    state: &ServicesState,
    teb: u64,
    memory: &mut GuestMemory,
    address: u64,
) -> Result<u64, ExitReason> {
    let view = state
        .objects
        .lock()
        .expect("guest object state")
        .mapping_views
        .remove(&address);
    match view {
        Some((length, backing, copy_on_write)) => {
            if !copy_on_write {
                copy_view_to_backing(memory, address, length, &backing);
            }
            memory.release_heap_allocation(PROCESS_HEAP, address);
            Ok(1)
        }
        None => state.fail(teb, ERROR_INVALID_HANDLE, 0),
    }
}
