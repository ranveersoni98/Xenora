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
//! A byte-bounded explicit flush reconciles only its requested span; unmap
//! and spawn still reconcile whole snapshots. This is a Xenora byte-range
//! policy, with no native dirty-page tracking.
//! Writes a process makes while another process's view of the same object
//! stays mapped do not propagate until those points, which is exact for
//! the spawn-then-wait hand-off shells use and documented as the limit.
//! A `FILE_MAP_COPY` view starts from that same snapshot model, but its
//! writes are private and never reconcile into the backing store. Because
//! Xenora cannot fault and copy individual pages, the unwritten part of a
//! copy view does not track later shared writes either; that is the remaining
//! copy-on-write approximation. Aligned offset views use this private snapshot
//! path; shared offset and placed views require a separate ownership model.
//! The backing reserves capacity up front and stores the initialized prefix;
//! its implicit suffix is zero until a shared view writes it back.

use super::{GuestObject, ObjectState, ServicesState};
use crate::cpu::ExitReason;
use crate::memory::{ALLOCATION_GRANULARITY, GuestMemory, PROCESS_HEAP};
use std::collections::BTreeSet;
use std::ops::Range;
use std::sync::Arc;

const ERROR_INVALID_HANDLE: u32 = 6;
const ERROR_FILE_INVALID: u32 = 1006;
const ERROR_INVALID_PARAMETER: u32 = 87;
const ERROR_NOT_SUPPORTED: u32 = 50;
const ERROR_NOT_ENOUGH_MEMORY: u32 = 8;
const ERROR_INVALID_ADDRESS: u32 = 487;
const INVALID_HANDLE_VALUE_FILE: u64 = u64::MAX;
const PAGE_WRITECOPY: u32 = 0x8;
const PAGE_PROTECTIONS: u32 = 0x2 | 0x4 | 0x8 | 0x10 | 0x20 | 0x40;
/// FILE_MAP_COPY: a copy-on-write view. Copy access never writes through.
const FILE_MAP_COPY: u64 = 1;
/// Per-object ceiling and conservative aggregate policy for this bounded
/// paging-file model. One sixteenth of detected RAM, capped at 1 GiB, is
/// available for reserved section backing capacity across the machine. If
/// detection fails, use the existing single-object ceiling. Guest heap and
/// other subsystem budgets remain separate; this is not a pressure estimate.
const MAX_BACKING_SIZE: u64 = 256 * 1024 * 1024;
const MAX_TOTAL_BACKING_SIZE: u64 = 1024 * 1024 * 1024;

/// The shared content of one mapping object.
type Backing = Arc<std::sync::Mutex<Vec<u8>>>;
fn mapping_backing_budget(physical_memory: Option<u64>) -> u64 {
    physical_memory.map_or(MAX_BACKING_SIZE, |bytes| {
        (bytes / 16).min(MAX_TOTAL_BACKING_SIZE)
    })
}

/// Count each reserved backing once, even when both a handle and a live
/// view retain it, and even after all its handles have closed.
fn backing_capacity(objects: &ObjectState) -> u64 {
    let handles = objects.handles.values().filter_map(|object| match object {
        GuestObject::FileMapping { backing, .. } => Some(backing),
        _ => None,
    });
    let views = objects
        .mapping_views
        .values()
        .map(|(_, backing, _)| backing);
    let mut seen = BTreeSet::new();
    handles
        .chain(views)
        .filter(|backing| seen.insert(Arc::as_ptr(backing)))
        .map(|backing| backing.lock().expect("file mapping backing").capacity() as u64)
        .sum()
}

/// Called with the object-table lock held so the accounting and insertion
/// cannot race another creation. Capacity is reserved without touching the
/// zero suffix or allocating a second full-view staging buffer.
fn reserve_backing(objects: &ObjectState, size: u64, limit: u64) -> Option<Backing> {
    let remaining = limit.saturating_sub(backing_capacity(objects));
    if size > remaining {
        return None;
    }
    let mut bytes = Vec::new();
    bytes.try_reserve_exact(usize::try_from(size).ok()?).ok()?;
    if bytes.capacity() as u64 > remaining {
        return None;
    }
    Some(Arc::new(std::sync::Mutex::new(bytes)))
}

fn backing_of(objects: &ObjectState, object: u64) -> Option<(u64, Backing, u32)> {
    match objects.handles.get(&object) {
        Some(GuestObject::FileMapping {
            size,
            backing,
            protection,
        }) => Some((*size, Arc::clone(backing), *protection)),
        _ => None,
    }
}

/// Reconcile checked bytes from a live shared view. Keep the original heap
/// allocation identity separate from the requested byte span. Only the new
/// initialized prefix (including any implicit-zero gap) is materialized.
fn copy_view_range_to_backing(
    memory: &GuestMemory,
    base: u64,
    length: u64,
    range: Range<u64>,
    backing: &Backing,
) -> bool {
    if range.start >= range.end || range.end > length {
        return false;
    }
    let (Ok(length), Ok(start), Ok(end)) = (
        usize::try_from(length),
        usize::try_from(range.start),
        usize::try_from(range.end),
    ) else {
        return false;
    };
    let Some(address) = base.checked_add(range.start) else {
        return false;
    };
    let count = end - start;
    if memory.heap_allocation_size(PROCESS_HEAP, base) != Some(length)
        || !memory.can_read(address, count)
    {
        return false;
    }
    let mut backing = backing.lock().expect("file mapping backing");
    if end > backing.capacity() {
        return false;
    }
    if end > backing.len() {
        backing.resize(end, 0);
    }
    memory.read_bytes(address, &mut backing[start..end]).is_ok()
}

/// Full reconciliation remains the unmap/spawn snapshot policy.
fn copy_view_to_backing(memory: &GuestMemory, base: u64, length: u64, backing: &Backing) -> bool {
    copy_view_range_to_backing(memory, base, length, 0..length, backing)
}

/// Every live view belongs to the running process, since only one process
/// executes at a time: copy them all out before a spawn suspends it.
pub(super) fn sync_views_to_backings(state: &ServicesState, memory: &GuestMemory) {
    let objects = state.objects.lock().expect("guest object state");
    for (&base, (length, backing, copy_on_write)) in &objects.mapping_views {
        if !copy_on_write {
            // Foreign/suspended-process views may not be in this address space.
            copy_view_to_backing(memory, base, *length, backing);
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
    let limit = mapping_backing_budget(super::sysinfo::HostCapabilities::detect().physical_memory);
    let mut objects = state.objects.lock().expect("guest object state");
    let Some(handle) = objects.next_handle() else {
        return state.fail(teb, ERROR_NOT_ENOUGH_MEMORY, 0);
    };
    let Some(backing) = reserve_backing(&objects, size, limit) else {
        return state.fail(teb, ERROR_NOT_ENOUGH_MEMORY, 0);
    };
    objects.insert_handle(
        handle,
        GuestObject::FileMapping {
            size,
            backing,
            protection: protect,
        },
    );
    Ok(handle)
}

/// MapViewOfFile and its Ex form: the view opens with the backing store's
/// content, as shared memory the process is only now joining would.
/// Aligned offsets are supported for private snapshots, whose bytes never
/// write back; shared offset and placed views remain unsupported.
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
    // Keep backing references in the accounting table until the new view
    // has been published; all mapping locks use objects, then backing.
    let mut objects = state.objects.lock().expect("guest object state");
    let Some((size, backing, protection)) = backing_of(&objects, object) else {
        return state.fail(teb, ERROR_INVALID_HANDLE, 0);
    };
    // Named mappings cannot model execute or read-only guest permissions.
    if objects.named_mappings203.values().any(|(_,w,_)|w.upgrade().is_some_and(|v|Arc::ptr_eq(&v,&backing))) && !matches!(access,1|2|0x000f001f){return state.fail(teb,ERROR_NOT_SUPPORTED,0);}
    if protection == PAGE_WRITECOPY && access != FILE_MAP_COPY {
        // PAGE_WRITECOPY permits read or copy views. This model
        // cannot enforce read-only memory, so only the exact copy
        // access is accepted rather than guessing a write-through.
        return state.fail(teb, ERROR_INVALID_PARAMETER, 0);
    }
    let copy_on_write = access == FILE_MAP_COPY;
    let offset = (u64::from(offset_high as u32) << 32) | u64::from(offset_low as u32);
    if placed != 0 || (!copy_on_write && offset != 0) {
        return state.fail(teb, ERROR_NOT_SUPPORTED, 0);
    }
    if !offset.is_multiple_of(ALLOCATION_GRANULARITY) || offset >= size || requested > size - offset
    {
        return state.fail(teb, ERROR_INVALID_PARAMETER, 0);
    }
    let length = if requested == 0 {
        size - offset
    } else {
        requested
    };
    let address = memory.map_heap_allocation(PROCESS_HEAP, length as usize);
    let Ok(address) = address else {
        return state.fail(teb, ERROR_NOT_ENOUGH_MEMORY, 0);
    };
    {
        let backing = backing.lock().expect("file mapping backing");
        let start = offset as usize;
        let count = backing.len().saturating_sub(start).min(length as usize);
        if count > 0
            && memory
                .write_bytes(address, &backing[start..start + count])
                .is_err()
        {
            memory.release_heap_allocation(PROCESS_HEAP, address);
            return state.fail(teb, ERROR_NOT_ENOUGH_MEMORY, 0);
        }
    }
    objects
        .mapping_views
        .insert(address, (length, backing, copy_on_write));
    Ok(address)
}

/// FlushViewOfFile reconciles the requested byte range, or the remainder of
/// the view when size is zero. Private snapshots never write back.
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
        .and_then(|(&base, (length, backing, copy_on_write))| {
            let length = *length;
            let offset = base_address - base;
            if offset >= length || size > length - offset {
                return None;
            }
            let end = if size == 0 { length } else { offset + size };
            Some((base, length, offset..end, backing, *copy_on_write))
        });
    let Some((base, length, range, backing, copy_on_write)) = found else {
        return state.fail(teb, ERROR_INVALID_PARAMETER, 0);
    };
    let valid = if copy_on_write {
        usize::try_from(length)
            .is_ok_and(|length| memory.heap_allocation_size(PROCESS_HEAP, base) == Some(length))
    } else {
        copy_view_range_to_backing(memory, base, length, range, backing)
    };
    if !valid {
        return state.fail(teb, ERROR_INVALID_ADDRESS, 0);
    }
    Ok(1)
}

/// UnmapViewOfFile copies the view out and releases its memory. If a
/// recorded view is unavailable or could not be reconciled, retire its
/// record and report failure. Distinct mapped-view ownership remains pending.
pub(super) fn unmap_view_of_file_typed(
    state: &ServicesState,
    teb: u64,
    memory: &mut GuestMemory,
    address: u64,
) -> Result<u64, ExitReason> {
    let mut objects = state.objects.lock().expect("guest object state");
    let Some((length, backing, copy_on_write)) = objects.mapping_views.remove(&address) else {
        return state.fail(teb, ERROR_INVALID_HANDLE, 0);
    };
    if memory.heap_allocation_size(PROCESS_HEAP, address) != Some(length as usize) {
        return state.fail(teb, ERROR_INVALID_ADDRESS, 0);
    }
    let copied = copy_on_write || copy_view_to_backing(memory, address, length, &backing);
    let released = memory.release_heap_allocation(PROCESS_HEAP, address);
    if copied && released {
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
        assert_eq!(backing.lock().unwrap().len(), 0);
        for handle in [4, 8] {
            objects.insert_handle(
                handle,
                GuestObject::FileMapping {
                    size: 4096,
                    backing: Arc::clone(&backing),
                    protection: 4,
                },
            );
        }
        objects
            .mapping_views
            .insert(0x10000, (4096, Arc::clone(&backing), false));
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
    fn partial_writeback_materializes_only_its_prefix_and_preserves_other_bytes() {
        let objects = ObjectState::default();
        let backing = reserve_backing(&objects, 8192, 8192).unwrap();
        let mut memory = GuestMemory::new();
        let base = memory.map_heap_allocation(PROCESS_HEAP, 8192).unwrap();
        memory.write_u8(base + 8, 0x11).unwrap();
        memory.write_u8(base + 9, 0x99).unwrap();
        assert!(copy_view_range_to_backing(
            &memory,
            base,
            8192,
            8..9,
            &backing
        ));
        {
            let bytes = backing.lock().unwrap();
            assert_eq!(bytes.len(), 9);
            assert_eq!(&bytes[..8], &[0; 8]);
            assert_eq!(bytes[8], 0x11);
        }
        memory.write_u8(base + 4097, 0x22).unwrap();
        assert!(copy_view_range_to_backing(
            &memory,
            base,
            8192,
            4097..4098,
            &backing
        ));
        {
            let bytes = backing.lock().unwrap();
            assert_eq!(bytes.len(), 4098);
            assert_eq!(bytes[8], 0x11);
            assert!(bytes[9..4097].iter().all(|&byte| byte == 0));
            assert_eq!(bytes[4097], 0x22);
        }
        memory.write_u8(base + 8, 0x33).unwrap();
        assert!(copy_view_range_to_backing(
            &memory,
            base,
            8192,
            8..9,
            &backing
        ));
        assert!(!copy_view_range_to_backing(
            &memory,
            base,
            8192,
            8191..8193,
            &backing
        ));
        assert!(!copy_view_range_to_backing(
            &GuestMemory::new(),
            base,
            8192,
            0..1,
            &backing
        ));
        let bytes = backing.lock().unwrap();
        assert_eq!(bytes.len(), 4098);
        assert_eq!(bytes[8], 0x33);
        assert_eq!(bytes[4097], 0x22);
    }

    #[test]
    fn unavailable_view_never_initializes_or_changes_backing_bytes() {
        let objects = ObjectState::default();
        let backing = reserve_backing(&objects, 4096, 4096).unwrap();
        let mut memory = GuestMemory::new();
        assert!(!copy_view_to_backing(&memory, 0x10000, 4096, &backing));
        assert_eq!(backing.lock().unwrap().len(), 0);
        let base = memory.map_heap_allocation(PROCESS_HEAP, 4096).unwrap();
        memory.write_u8(base, 0x42).unwrap();
        assert!(copy_view_to_backing(&memory, base, 4096, &backing));
        assert_eq!(backing.lock().unwrap()[0], 0x42);
        assert!(!copy_view_to_backing(
            &GuestMemory::new(),
            base,
            4096,
            &backing
        ));
        let bytes = backing.lock().unwrap();
        assert_eq!(bytes.len(), 4096);
        assert_eq!(bytes[0], 0x42);
    }

    #[test]
    fn unavailable_view_is_retired_with_an_explicit_error() {
        let state = ServicesState::new(Arc::new(crate::services::MockClock::new(0)));
        let address = 0x10000;
        let teb = 0x70000;
        {
            let mut objects = state.objects.lock().unwrap();
            let backing = reserve_backing(&objects, 4096, 4096).unwrap();
            objects
                .mapping_views
                .insert(address, (4096, backing, false));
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


// PHOENIX 203: named paging-file mappings share the existing backing/budget.
// Local process namespace only; no host objects, custom security, or read-only
// handles (the current mapping engine cannot enforce read-only guest pages).
pub(super) fn named_mapping203(o:&ObjectState,s:&ServicesState,name:&str)->Option<(u64,Backing,u32)>{
    let (size,weak,protection)=o.named_mappings203.get(&(s.process_id,name.to_owned()))?;
    Some((*size,weak.upgrade()?,*protection))
}
fn mapping_name203(m:&GuestMemory,p:u64,wide:bool)->Result<String,u32>{
    if p==0{return Err(123);}
    super::events::read_waitable_name(m,p,wide,true)
}
fn insert_mapping203(o:&mut ObjectState,s:&ServicesState,teb:u64,size:u64,backing:Backing,protection:u32)->Result<u64,ExitReason>{
    let Some(h)=o.next_handle()else{return s.fail(teb,ERROR_NOT_ENOUGH_MEMORY,0);};
    o.insert_handle(h,GuestObject::FileMapping{size,backing,protection});Ok(h)
}
#[allow(clippy::too_many_arguments)]
pub(super) fn create_named_mapping203(s:&ServicesState,m:&GuestMemory,teb:u64,file:u64,attrs:u64,protect:u64,hi:u64,lo:u64,p:u64,wide:bool)->Result<u64,ExitReason>{
    if attrs!=0||file!=INVALID_HANDLE_VALUE_FILE||protect as u32!=4{return s.fail(teb,ERROR_NOT_SUPPORTED,0);}
    let name=match mapping_name203(m,p,wide){Ok(v)=>v,Err(e)=>return s.fail(teb,e,0)};
    let size=(u64::from(hi as u32)<<32)|u64::from(lo as u32);
    let limit=mapping_backing_budget(super::sysinfo::HostCapabilities::detect().physical_memory);
    let mut o=s.objects.lock().expect("guest object state");
    if super::events::named_waitable_exists203(&o,s,&name){return s.fail(teb,ERROR_INVALID_HANDLE,0);}
    if let Some((size,backing,protection))=named_mapping203(&o,s,&name){
        let h=insert_mapping203(&mut o,s,teb,size,backing,protection)?;
        if h!=0{s.set_last_error(teb,183);}return Ok(h);
    }
    if size==0{return s.fail(teb,ERROR_FILE_INVALID,0);}
    if size>MAX_BACKING_SIZE{return s.fail(teb,ERROR_NOT_ENOUGH_MEMORY,0);}
    o.named_mappings203.retain(|_,(_,w,_)|w.strong_count()!=0);
    if o.named_mappings203.len()>=128{return s.fail(teb,ERROR_NOT_ENOUGH_MEMORY,0);}
    let Some(backing)=reserve_backing(&o,size,limit)else{return s.fail(teb,ERROR_NOT_ENOUGH_MEMORY,0);};
    let weak=Arc::downgrade(&backing);
    let h=insert_mapping203(&mut o,s,teb,size,backing,4)?;
    if h!=0{o.named_mappings203.insert((s.process_id,name),(size,weak,4));s.set_last_error(teb,0);}Ok(h)
}
pub(super) fn register_named_mapping203(r:&mut crate::imports::ImportRegistry,s:&Arc<ServicesState>){
    const API:&str="api-ms-win-core-memory-l1-1-0.dll";
    if r.binding("kernel32.dll","OpenFileMappingW").is_none(){
        let st=Arc::clone(s);
        r.register_with_status("kernel32.dll","OpenFileMappingW",crate::imports::ServiceStatus::Partial,move |a,c,m|{
            // FILE_MAP_WRITE and FILE_MAP_ALL_ACCESS permit read/write. The
            // model cannot enforce weaker rights, so do not issue such handles.
            if a.rdx!=0||!matches!(a.rcx as u32,2|0x000f001f){return st.fail(c.gs_base,ERROR_NOT_SUPPORTED,0);}
            let name=match mapping_name203(m,a.r8,true){Ok(v)=>v,Err(e)=>return st.fail(c.gs_base,e,0)};
            let mut o=st.objects.lock().expect("guest object state");
            let Some((size,backing,protection))=named_mapping203(&o,&st,&name)else{return st.fail(c.gs_base,2,0);};
            insert_mapping203(&mut o,&st,c.gs_base,size,backing,protection)
        });
    }
    if r.binding(API,"OpenFileMappingW").is_none(){r.try_alias(API,"kernel32.dll","OpenFileMappingW").expect("named mapping alias");}
}
