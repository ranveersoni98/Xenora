// SPDX-License-Identifier: GPL-3.0-or-later
//! DirectStorage factory IUnknown subset and independent uncompressed queue core.
//! Public contract: Microsoft Learn DStorageGetFactory and DirectStorage Overview.
//! The console-specific factory, file and queue interface IDs and method ordering
//! must be independently established before exposing those interfaces.
use crate::cpu::ExitReason;
use crate::imports::{ImportRegistry, ServiceStatus};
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

// Actual bounded host staging allocation. No queue or file object is exposed yet,
// so this subset cannot have outstanding storage work. Future queue/file adapters
// must enforce the no-live-objects rule before resizing or releasing the buffer.
fn civ_staging(f: &mut Factory, size: u32) -> u64 {
    let size = size as usize;
    if ![
        0,
        16 * CIV_MIB,
        20 * CIV_MIB,
        24 * CIV_MIB,
        28 * CIV_MIB,
        CIV_DEFAULT,
    ]
    .contains(&size)
    {
        return CIV_INVALIDARG;
    }
    if f.staging.len() == size {
        return 0;
    }
    let mut next = Vec::new();
    if next.try_reserve_exact(size).is_err() {
        return E_OUTOFMEMORY;
    }
    next.resize(size, 0u8);
    f.staging = next;
    0
}

include!("dstorage_identity_parts/cvii_file.rs");

#[derive(Default)]
struct Factory {
    address: u64,
    refs: u32,
    span: u64,
    staging: Vec<u8>,
    files: std::collections::BTreeMap<u64, CviiFile>,
    storage_batch: phoenix_storage_batch::State,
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
                        for (chunk, entry) in bytes[8..].chunks_exact_mut(8).zip(file_entries) {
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
                let answer = if f.files.is_empty()
                    && f.storage_batch.queues.is_empty()
                    && a.rdx <= u32::MAX as u64
                {
                    civ_staging(&mut f, a.rdx as u32)
                } else {
                    CIV_INVALIDARG
                };
                eprintln!(
                    "[civ-dstorage] staging requested={:#x} current={:#x} hr={:#x}",
                    a.rdx as u32,
                    f.staging.len(),
                    answer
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
            let queue_entries = queue_entries;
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
                    "[civ-dstorage] factory={:#x} refs={} staging={:#x} slots={}",
                    f.address,
                    f.refs,
                    f.staging.len(),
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
