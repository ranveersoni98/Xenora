// SPDX-License-Identifier: GPL-3.0-or-later
//! DirectStorage factory IUnknown subset and independent uncompressed queue core.
//! Public contract: Microsoft Learn DStorageGetFactory and DirectStorage Overview.
//! The console-specific factory, file and queue interface IDs and method ordering
//! must be independently established before exposing those interfaces.
use crate::cpu::ExitReason;
use crate::imports::{ImportRegistry, ServiceHandler, ServiceStatus, Win64Args};
use crate::memory::{GuestMemory, PROCESS_HEAP};
use std::sync::{Arc, Mutex};

const DLL: &str = "xcrdapi.dll";
const PRIVATE: &str = "xenora_dstorage_identity.dll";
const UNKNOWN: [u8; 16] = [0, 0, 0, 0, 0, 0, 0, 0, 0xc0, 0, 0, 0, 0, 0, 0, 0x46];
const E_POINTER: u64 = 0x80004003;
const E_NOINTERFACE: u64 = 0x80004002;
const E_OUTOFMEMORY: u64 = 0x8007000e;
const LIMIT: ExitReason = ExitReason::IllegalInstruction(0xfe);

// PHOENIX CIV: witnessed factory identity and staging-buffer subset.
const CIV_FACTORY: [u8; 16] = [
    0x11, 0x9d, 0x95, 0x62, 0x5f, 0xd4, 0x84, 0x48, 0xa0, 0xa3, 0xf7, 0x86, 0x2e, 0xa2, 0x43, 0xae,
];
const CIV_MIB: usize = 1024 * 1024;
const CIV_DEFAULT: usize = 32 * CIV_MIB;
const CIV_INVALIDARG: u64 = 0x80070057;

fn civ_supported(requested: Option<[u8; 16]>, enabled: bool) -> bool {
    requested == Some(UNKNOWN) || (enabled && requested == Some(CIV_FACTORY))
}

// Zero releases staging. The guest may request any byte count between the bounds.
// Only the size is recorded: the drain path never reads staging bytes, so
// no buffer is allocated; the size feeds the scheduler budget below.
fn civ_staging(f: &mut Factory, size: u32) -> u64 {
    // Resize is allowed until the first Submit (precise latch:
    // `State::note_guest_submit`), so opening a file or creating a
    // queue in the guest prologue must not refuse this sizing call.
    // After the first Submit the staging size is fixed: refuse loudly
    // (the handler below also logs the HRESULT) and leave the size
    // and the scheduler budget untouched instead of silently
    // resizing under submitted work.
    if f.storage_batch.has_submitted() {
        eprintln!(
            "[civ-dstorage] staging resize refused after first Submit: requested={size:#x} current={:#x} hr={CIV_INVALIDARG:#x}",
            f.staging_size
        );
        return CIV_INVALIDARG;
    }
    let size = match size {
        0 => 0,
        n => (n as usize).clamp(16 * CIV_MIB, 512 * CIV_MIB),
    };
    if f.staging_size == size {
        return 0;
    }
    f.staging_size = size;
    // The guest staging size is the scheduler's in-flight byte budget
    // (32 MiB by default, matching CIV_DEFAULT below). Zero releases
    // the size and the budget with it; the scheduler still admits a
    // first request at staged == 0, so this cannot deadlock.
    f.storage_batch.set_staging_budget(size as u64);
    0
}

/// Cancellation-tag match: `(tag & mask) == (value & mask)`. Bits of
/// `value` outside `mask` are ignored, as in the independent queue core
/// (`queue_core::Queue::cancel`); the batch path previously compared
/// against the unmasked value, so a caller passing stray bits kept
/// requests it meant to cancel (the XCL check-46 shape passes
/// mask `0xFFFF_0000`, value `0xCAFE_0000`).
fn ds_tag_matches(tag: u64, mask: u64, value: u64) -> bool {
    tag & mask == value & mask
}

// Queue slot 5 is the console's SignalFence(fence, value): the fence is
// signaled after every request enqueued before it on the queue completes
// (the ScarlettMac check-46 shape: copy, status, SignalFence, Submit,
// then the guest waits on the fence event). Larp leaves this slot
// unimplemented because its title never calls it; Xenora titles do, and
// a trap there stalls streaming. The queued signal retains a reference
// on the fence from enqueue until drain, so a guest release in between
// cannot free the object first. Signaling itself goes through the
// d3d12 module's own FenceSignal handler (captured below) so its
// Objects/GraphicsContext invariants, completed-cell sync and fence
// event polling stay in exactly one place. Production registration
// order (services_parts/registration.rs) registers d3d12 before
// dstorage, so the handlers are present; a dstorage-only registration
// captures none and slot 5 queues a skipped fence.
const D3D12_PRIVATE: &str = "xenora_d3d12_com.dll";

#[derive(Clone)]
struct D3dFenceHandlers {
    signal: ServiceHandler,
    add_ref: ServiceHandler,
    release: ServiceHandler,
}

impl D3dFenceHandlers {
    fn capture(registry: &ImportRegistry) -> Option<Self> {
        let get = |name: &str| {
            registry
                .binding(D3D12_PRIVATE, name)
                .map(|d| d.handler.clone())
        };
        Some(Self {
            signal: get("FenceSignal")?,
            add_ref: get("AddRef")?,
            release: get("Release")?,
        })
    }

    /// Retain the fence for a queued signal. The d3d12 AddRef handler
    /// returns 0 for an object it does not track, which is the
    /// untracked-fence rejection; a tracked fence returns its new
    /// reference count.
    fn retain(&self, fence: u64, memory: &mut GuestMemory) -> bool {
        let mut cpu = crate::cpu::CpuState::new(0, 0);
        let args = Win64Args {
            rcx: fence,
            rdx: 0,
            r8: 0,
            r9: 0,
            rsp: 0,
        };
        matches!((self.add_ref)(&args, &mut cpu, memory), Ok(refs) if refs != 0)
    }

    /// Signal via the fence's own Signal entry point (rcx=fence,
    /// rdx=value). `Ok(0)` means completed; a nonzero HRESULT is the
    /// graphics layer's rejection (e.g. a decreasing value).
    fn signal(&self, fence: u64, value: u64, memory: &mut GuestMemory) -> Result<u64, ExitReason> {
        let mut cpu = crate::cpu::CpuState::new(0, 0);
        let args = Win64Args {
            rcx: fence,
            rdx: value,
            r8: 0,
            r9: 0,
            rsp: 0,
        };
        (self.signal)(&args, &mut cpu, memory)
    }

    /// Drop one retained reference (the queued signal's hold).
    fn release_ref(&self, fence: u64, memory: &mut GuestMemory) -> Result<u64, ExitReason> {
        let mut cpu = crate::cpu::CpuState::new(0, 0);
        let args = Win64Args {
            rcx: fence,
            rdx: 0,
            r8: 0,
            r9: 0,
            rsp: 0,
        };
        (self.release)(&args, &mut cpu, memory)
    }
}

include!("dstorage_identity_parts/cvii_file.rs");

#[derive(Default)]
struct Factory {
    address: u64,
    refs: u32,
    span: u64,
    staging_size: usize,
    files: std::collections::BTreeMap<u64, CviiFile>,
    storage_batch: phoenix_storage_batch::State,
    d3d_fence: Option<D3dFenceHandlers>,
}
fn iid(memory: &GuestMemory, p: u64) -> Result<[u8; 16], ExitReason> {
    let mut value = [0; 16];
    memory
        .read_bytes(p, &mut value)
        .map_err(ExitReason::MemoryFault)?;
    Ok(value)
}
fn output(memory: &GuestMemory, address: u64, f: &Factory) -> Result<(), ExitReason> {
    let object = f.address;
    if object != 0 && address < object.saturating_add(f.span) && address.saturating_add(8) > object
    {
        return Err(LIMIT);
    }
    if !phoenix_storage_batch::range_free(f, address, 8) {
        return Err(LIMIT);
    }
    memory
        .validate_access(address, 8, "write")
        .map_err(ExitReason::MemoryFault)
}
fn addref(f: &mut Factory) -> Result<u64, ExitReason> {
    f.refs = f.refs.checked_add(1).ok_or(LIMIT)?;
    Ok(u64::from(f.refs))
}
fn live(f: &Factory, object: u64) -> Result<(), ExitReason> {
    if object == 0 || object != f.address || f.refs == 0 {
        return Err(LIMIT);
    }
    Ok(())
}
pub(super) fn register(registry: &mut ImportRegistry, state: &Arc<super::ServicesState>) {
    let enabled =
        std::env::var_os("XENORA_DSTORAGE_FACTORY_X").as_deref() == Some(std::ffi::OsStr::new("1"));
    register_configured(
        registry,
        enabled,
        Arc::clone(state),
        phoenix_storage_batch::FileWorkerConfig::from_env(),
    );
}

#[cfg(test)]
fn register_impl(registry: &mut ImportRegistry, enabled: bool, state: Arc<super::ServicesState>) {
    register_configured(registry, enabled, state, Default::default());
}

fn register_configured(
    registry: &mut ImportRegistry,
    enabled: bool,
    state: Arc<super::ServicesState>,
    file_workers: phoenix_storage_batch::FileWorkerConfig,
) {
    let factory = Arc::new(Mutex::new(Factory {
        storage_batch: phoenix_storage_batch::State::new(file_workers),
        d3d_fence: D3dFenceHandlers::capture(registry),
        ..Factory::default()
    }));
    let shared = Arc::clone(&factory);
    registry.register_with_status(
        PRIVATE,
        "StorageQueryInterface",
        ServiceStatus::Partial,
        move |a, _, m| {
            let mut f = shared.lock().expect("storage factory");
            live(&f, a.rcx)?;
            if a.r8 == 0 {
                return Ok(E_POINTER);
            }
            let requested = if a.rdx == 0 {
                None
            } else {
                Some(iid(m, a.rdx)?)
            };
            output(m, a.r8, &f)?;
            m.write_u64(a.r8, 0).map_err(ExitReason::MemoryFault)?;
            if requested.is_none() {
                return Ok(E_POINTER);
            }
            if !civ_supported(requested, enabled) {
                return Ok(E_NOINTERFACE);
            }
            addref(&mut f)?;
            m.write_u64(a.r8, f.address)
                .map_err(ExitReason::MemoryFault)?;
            Ok(0)
        },
    );
    let shared = Arc::clone(&factory);
    registry.register_with_status(
        PRIVATE,
        "StorageAddRef",
        ServiceStatus::Partial,
        move |a, _, _| {
            let mut f = shared.lock().expect("storage factory");
            live(&f, a.rcx)?;
            addref(&mut f)
        },
    );
    let shared = Arc::clone(&factory);
    registry.register_with_status(
        PRIVATE,
        "StorageRelease",
        ServiceStatus::Partial,
        move |a, _, _| {
            let mut f = shared.lock().expect("storage factory");
            live(&f, a.rcx)?;
            f.refs -= 1; // static singleton storage remains valid for later factory acquisition
            Ok(u64::from(f.refs))
        },
    );
    let entries = ["StorageQueryInterface", "StorageAddRef", "StorageRelease"].map(|name| {
        registry.dynamic_trampolines().expose(
            registry
                .service_index(PRIVATE, name)
                .expect("storage identity method"),
        )
    });
    let mut entries = entries.to_vec();
    if enabled {
        let file_entries = cvii_register(registry, &factory, &state);
        let (status_entries, queue_entries) =
            phoenix_storage_batch::register(registry, &factory, &state);
        // Slots 3, 5--7 are deliberately not claimed. Refuse rather than invent
        // queue/file ABI contracts. Slot 8 is the observed size setter.
        for (slot, name) in [
            "FactorySlot3",
            "FactorySlot4",
            "FactorySlot5",
            "FactorySlot6",
            "FactorySlot7",
        ]
        .into_iter()
        .enumerate()
        {
            if slot == 2 {
                let shared = Arc::clone(&factory);
                registry.register_with_status(
                    PRIVATE,
                    name,
                    ServiceStatus::Partial,
                    move |a, _, m| {
                        phoenix_storage_batch::create_status(&shared, a, m, &status_entries)
                    },
                );
                entries.push(
                    registry.dynamic_trampolines().expose(
                        registry
                            .service_index(PRIVATE, name)
                            .expect("status factory slot"),
                    ),
                );
                continue;
            }
            if slot == 0 {
                let shared = Arc::clone(&factory);
                registry.register_with_status(
                    PRIVATE,
                    name,
                    ServiceStatus::Partial,
                    move |a, _, m| {
                        // Keep the previous null-descriptor trap contract.
                        if a.rdx == 0 {
                            return Err(LIMIT);
                        }
                        phoenix_storage_batch::create_queue(&shared, a, m, &queue_entries, false)
                    },
                );
                entries.push(
                    registry.dynamic_trampolines().expose(
                        registry
                            .service_index(PRIVATE, name)
                            .expect("queue factory slot"),
                    ),
                );
                continue;
            }
            if slot == 1 {
                let shared = Arc::clone(&factory);
                let service = Arc::clone(&state);
                registry.register_with_status(
                    PRIVATE,
                    name,
                    ServiceStatus::Partial,
                    move |a, cpu, m| {
                        let mut f = shared.lock().expect("storage factory");
                        live(&f, a.rcx)?;
                        if a.r9 == 0 {
                            return Ok(E_POINTER);
                        }
                        let requested = if a.r8 == 0 { None } else { Some(iid(m, a.r8)?) };
                        let path = cvii_path(m, a.rdx)?;
                        cvii_output(m, &f, a.r9)?;
                        m.write_u64(a.r9, 0).map_err(ExitReason::MemoryFault)?;
                        if requested.is_none() || a.rdx == 0 {
                            return Ok(E_POINTER);
                        }
                        if requested != Some(CVII_FILE) && requested != Some(UNKNOWN) {
                            return Ok(E_NOINTERFACE);
                        }
                        let Some(path) = path else {
                            return Ok(CIV_INVALIDARG);
                        };
                        if f.files.len() >= 64 {
                            return Ok(E_OUTOFMEMORY);
                        }
                        let h = cvii_open(&service, cpu.gs_base, m, &path)?;
                        if h == CVII_HANDLE {
                            let code = service.last_error(cpu.gs_base);
                            return Ok(
                                0x80070000 | u64::from(if code == 0 { 2 } else { code & 0xffff })
                            );
                        }
                        let address = match m.map_heap_allocation(PROCESS_HEAP, CVII_FILE_SPAN) {
                            Ok(p) => p,
                            Err(_) => {
                                cvii_close(&service, h);
                                return Ok(E_OUTOFMEMORY);
                            }
                        };
                        let mut bytes = [0u8; CVII_FILE_SPAN];
                        bytes[..8].copy_from_slice(&(address + 8).to_le_bytes());
                        for (chunk, entry) in bytes[8..]
                            .as_chunks_mut::<8>()
                            .0
                            .iter_mut()
                            .zip(file_entries)
                        {
                            chunk.copy_from_slice(&entry.to_le_bytes());
                        }
                        if let Err(e) = m.write_bytes(address, &bytes) {
                            cvii_close(&service, h);
                            m.release_heap_allocation(PROCESS_HEAP, address);
                            return Err(ExitReason::MemoryFault(e));
                        }
                        if let Err(e) = m.write_u64(a.r9, address) {
                            cvii_close(&service, h);
                            m.release_heap_allocation(PROCESS_HEAP, address);
                            return Err(ExitReason::MemoryFault(e));
                        }
                        f.files.insert(
                            address,
                            CviiFile {
                                refs: 1,
                                handle: Some(h),
                                path,
                                pinned: None,
                            },
                        );
                        eprintln!(
                            "[phoenix-cvii] OpenFile object={:#x} handle={:#x} refs=1",
                            address, h
                        );
                        Ok(0)
                    },
                );
                entries.push(
                    registry.dynamic_trampolines().expose(
                        registry
                            .service_index(PRIVATE, name)
                            .expect("OpenFile slot"),
                    ),
                );
                continue;
            }
            let shared = Arc::clone(&factory);
            registry.register_with_status(PRIVATE, name, ServiceStatus::Partial,
                move |a, _, _| {
                    let f = shared.lock().expect("storage factory");
                    live(&f, a.rcx)?;
                    eprintln!("[civ-dstorage] unsupported factory slot={} this={:#x} rdx={:#x} r8={:#x} r9={:#x}", slot+3, a.rcx, a.rdx, a.r8, a.r9);
                    Err(LIMIT)
                });
            entries.push(
                registry
                    .dynamic_trampolines()
                    .expose(registry.service_index(PRIVATE, name).expect("factory slot")),
            );
        }
        let shared = Arc::clone(&factory);
        registry.register_with_status(
            PRIVATE,
            "SetStagingBufferSize",
            ServiceStatus::Partial,
            move |a, _, _| {
                let mut f = shared.lock().expect("storage factory");
                live(&f, a.rcx)?;
                let answer = if a.rdx <= u32::MAX as u64 {
                    civ_staging(&mut f, a.rdx as u32)
                } else {
                    CIV_INVALIDARG
                };
                eprintln!(
                    "[civ-dstorage] staging requested={:#x} current={:#x} hr={:#x}",
                    a.rdx as u32, f.staging_size, answer
                );
                Ok(answer)
            },
        );
        entries.push(
            registry.dynamic_trampolines().expose(
                registry
                    .service_index(PRIVATE, "SetStagingBufferSize")
                    .expect("factory staging slot"),
            ),
        );
        for slot in 9..16 {
            let name = format!("FactorySlot{slot}");
            let shared = Arc::clone(&factory);
            registry.register_with_status(
                PRIVATE,
                &name,
                ServiceStatus::Partial,
                move |a, _, m| {
                    if slot == 10 {
                        return phoenix_storage_batch::create_queue(
                            &shared,
                            a,
                            m,
                            &queue_entries,
                            true,
                        );
                    }
                    live(&shared.lock().expect("storage factory"), a.rcx)?;
                    eprintln!("[DS-BATCH] unsupported factory slot={slot}");
                    Err(LIMIT)
                },
            );
            entries.push(
                registry.dynamic_trampolines().expose(
                    registry
                        .service_index(PRIVATE, &name)
                        .expect("extended factory slot"),
                ),
            );
        }
    }
    registry.register_with_status(
        DLL,
        "DStorageGetFactory",
        ServiceStatus::Partial,
        move |a, _, m| {
            if a.rdx == 0 {
                return Ok(E_POINTER);
            }
            let requested = if a.rcx == 0 {
                None
            } else {
                Some(iid(m, a.rcx)?)
            };
            let mut f = factory.lock().expect("storage factory");
            output(m, a.rdx, &f)?;
            m.write_u64(a.rdx, 0).map_err(ExitReason::MemoryFault)?;
            if requested.is_none() {
                return Ok(E_POINTER);
            }
            if !civ_supported(requested, enabled) {
                return Ok(E_NOINTERFACE);
            }
            if f.address == 0 {
                let span = 8 + entries.len() * 8;
                let address = match m.map_heap_allocation(PROCESS_HEAP, span) {
                    Ok(p) => p,
                    Err(_) => return Ok(E_OUTOFMEMORY),
                };
                let mut bytes = vec![0u8; span];
                bytes[..8].copy_from_slice(&(address + 8).to_le_bytes());
                for (slot, entry) in bytes[8..]
                    .as_chunks_mut::<8>()
                    .0
                    .iter_mut()
                    .zip(entries.iter().copied())
                {
                    slot.copy_from_slice(&entry.to_le_bytes());
                }
                if let Err(e) = m.write_bytes(address, &bytes) {
                    m.release_heap_allocation(PROCESS_HEAP, address);
                    return Err(ExitReason::MemoryFault(e));
                }
                if enabled {
                    let hr = civ_staging(&mut f, CIV_DEFAULT as u32);
                    if hr != 0 {
                        m.release_heap_allocation(PROCESS_HEAP, address);
                        return Ok(hr);
                    }
                }
                f.span = span as u64;
                f.address = address;
            }
            addref(&mut f)?;
            m.write_u64(a.rdx, f.address)
                .map_err(ExitReason::MemoryFault)?;
            if enabled {
                eprintln!(
                    "[civ-dstorage] factory={:#x} refs={} staging={:#x} staging_budget={:#x} slots={}",
                    f.address,
                    f.refs,
                    f.staging_size,
                    f.storage_batch.staging_budget(),
                    entries.len()
                );
            }
            Ok(0)
        },
    );
}

// Independent backend: not an asserted Xbox ABI. No host filesystem access,
// decompression or GPU writes. A future verified adapter can supply guest
// memory and virtual-drive byte ranges to this bounded FIFO.
#[allow(dead_code)]
mod queue {
    include!("dstorage_identity_parts/queue_core.rs");
}

#[cfg(test)]
mod phoenix_civ_tests {
    include!("dstorage_identity_parts/civ_tests.rs");
}

mod phoenix_storage_batch {
    include!("dstorage_identity_parts/storage_batch_workers.rs");

    include!("dstorage_identity_parts/bcpack_decoder.rs");
    include!("dstorage_identity_parts/storage_batch_create.rs");
    include!("dstorage_identity_parts/storage_batch_drain.rs");
    include!("dstorage_identity_parts/storage_batch_register.rs");
}

#[cfg(test)]
mod phoenix_storage_batch_tests {
    include!("dstorage_identity_parts/storage_batch_tests_queues.rs");

    include!("dstorage_identity_parts/storage_batch_tests_stream.rs");

    include!("dstorage_identity_parts/storage_batch_tests_events.rs");
}

#[cfg(test)]
mod dstorage_fence_unit_tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn ds_tag_match_masks_both_operands() {
        // The check-46 cancel shape: stray bits below the mask in the
        // value must not defeat the match.
        assert!(ds_tag_matches(0xCAFE_0001, 0xFFFF_0000, 0xCAFE_0000));
        assert!(ds_tag_matches(0xCAFE_0001, 0xFFFF_0000, 0xCAFE_FFFF));
        assert!(!ds_tag_matches(0xCAFE_0001, 0xFFFF_0000, 0xCAFF_0000));
        assert!(!ds_tag_matches(0x0000_0001, 0xFFFF_0000, 0xCAFE_0000));
        // Mask zero cancels everything, as the queue core documents.
        assert!(ds_tag_matches(0xDEAD_BEEF, 0, 0x1234_5678));
        // Full mask is an exact-tag match.
        assert!(ds_tag_matches(7, u64::MAX, 7));
        assert!(!ds_tag_matches(7, u64::MAX, 8));
    }

    #[test]
    fn civ_staging_size_sets_scheduler_budget() {
        let mut f = Factory::default();
        // Default budget is the console staging size before any setter.
        assert_eq!(
            f.storage_batch.staging_budget(),
            phoenix_storage_batch::STAGING_BUDGET_DEFAULT
        );
        assert_eq!(civ_staging(&mut f, 16 * CIV_MIB as u32), 0);
        assert_eq!(f.storage_batch.staging_budget(), 16 * CIV_MIB as u64);
        // Nonzero sizes clamp into the documented 16..512 MiB range and
        // the clamped size is what the budget adopts.
        assert_eq!(civ_staging(&mut f, 1), 0);
        assert_eq!(f.storage_batch.staging_budget(), 16 * CIV_MIB as u64);
        // Zero releases the size and budget together.
        assert_eq!(civ_staging(&mut f, 0), 0);
        assert_eq!(f.storage_batch.staging_budget(), 0);
        assert_eq!(f.staging_size, 0);
    }

    #[test]
    fn ds_fence_capture_is_none_without_d3d12_handlers() {
        let registry = ImportRegistry::new();
        assert!(D3dFenceHandlers::capture(&registry).is_none());
    }

    #[test]
    fn ds_fence_retain_signal_release_round_trip() {
        let retained = Arc::new(AtomicUsize::new(0));
        let signaled = Arc::new(AtomicUsize::new(0));
        let released = Arc::new(AtomicUsize::new(0));
        let mut registry = ImportRegistry::new();
        {
            let retained = Arc::clone(&retained);
            registry.register(D3D12_PRIVATE, "AddRef", move |args, _, _| {
                retained.fetch_add(1, Ordering::SeqCst);
                Ok(if args.rcx == 0x1234 { 2 } else { 0 })
            });
        }
        {
            let signaled = Arc::clone(&signaled);
            registry.register(D3D12_PRIVATE, "FenceSignal", move |args, _, _| {
                signaled.fetch_add(1, Ordering::SeqCst);
                assert_eq!(args.rcx, 0x1234);
                assert_eq!(args.rdx, 7);
                Ok(0)
            });
        }
        {
            let released = Arc::clone(&released);
            registry.register(D3D12_PRIVATE, "Release", move |args, _, _| {
                released.fetch_add(1, Ordering::SeqCst);
                assert_eq!(args.rcx, 0x1234);
                Ok(1)
            });
        }
        let handlers = D3dFenceHandlers::capture(&registry).expect("handlers captured");
        let mut memory = GuestMemory::new();
        // Tracked fence: AddRef reports a nonzero count and retains.
        assert!(handlers.retain(0x1234, &mut memory));
        // Untracked object: AddRef reports 0 and nothing is retained.
        assert!(!handlers.retain(0x9999, &mut memory));
        assert_eq!(handlers.signal(0x1234, 7, &mut memory), Ok(0));
        assert_eq!(handlers.release_ref(0x1234, &mut memory), Ok(1));
        assert_eq!(retained.load(Ordering::SeqCst), 2);
        assert_eq!(signaled.load(Ordering::SeqCst), 1);
        assert_eq!(released.load(Ordering::SeqCst), 1);
    }
}
