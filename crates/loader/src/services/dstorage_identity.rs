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

// PHOENIX CVII: synthetic file adapter. No access to host paths.
const CVII_FILE: [u8; 16] = [
    0x9f, 0x4f, 0x70, 0x43, 0xc6, 0x27, 0x9f, 0x4a, 0x88, 0x15, 0xd1, 0x65, 0x27, 0x89, 0x4d, 0xf4,
];
const CVII_HANDLE: u64 = u64::MAX;
const CVII_FILE_SPAN: usize = 48;
struct CviiFile {
    refs: u32,
    handle: Option<u64>,
    path: Vec<u8>,
    // PHOENIX_STREAM_BATCH_V2: one backing owner per open file object.
    pinned: Option<Arc<super::files::PhoenixReadSource>>,
}
fn cvii_path(m: &GuestMemory, p: u64) -> Result<Option<Vec<u8>>, ExitReason> {
    if p == 0 {
        return Ok(None);
    }
    let mut units = Vec::new();
    for i in 0..260u64 {
        let address = p.checked_add(i * 2).ok_or(LIMIT)?;
        let u = m.read_u16(address).map_err(ExitReason::MemoryFault)?;
        if u == 0 {
            let Ok(s) = String::from_utf16(&units) else {
                return Ok(None);
            };
            // This first slice serves existing ordinary root snapshots only.
            // No devices, arbitrary host paths, parent traversal or creation.
            let lower = s.replace('/', "\\").to_ascii_lowercase();
            let key = lower
                .strip_prefix("c:\\")
                .or_else(|| lower.strip_prefix("g:\\"))
                .unwrap_or(&lower);
            if key.is_empty()
                || key.starts_with('.')
                || !key
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
            {
                return Ok(None);
            }
            return Ok(Some(
                format!("c:\\{key}")
                    .encode_utf16()
                    .chain(std::iter::once(0))
                    .flat_map(u16::to_le_bytes)
                    .collect(),
            ));
        }
        units.push(u);
    }
    Ok(None)
}
fn cvii_open(
    state: &super::ServicesState,
    teb: u64,
    m: &mut GuestMemory,
    path: &[u8],
) -> Result<u64, ExitReason> {
    let scratch = m
        .map_heap_allocation(PROCESS_HEAP, path.len())
        .map_err(|_| LIMIT)?;
    let result = (|| {
        m.write_bytes(scratch, path)
            .map_err(ExitReason::MemoryFault)?;
        super::files::create_file_typed(state, teb, m, scratch, 0x80000000, 1, 0, 3, 0x80, 0, false)
    })();
    m.release_heap_allocation(PROCESS_HEAP, scratch);
    result
}
fn cvii_close(state: &super::ServicesState, handle: u64) {
    let mut objects = state.objects.lock().expect("guest object state");
    if let Some(super::GuestObject::File(file)) = objects.handles.remove(&handle) {
        if let Some(ranges) = objects.locks.get_mut(&file.path) {
            ranges.retain(|&(owner, ..)| owner != handle);
            if ranges.is_empty() {
                objects.locks.remove(&file.path);
            }
        }
    }
}
fn cvii_output(m: &GuestMemory, f: &Factory, out: u64) -> Result<(), ExitReason> {
    output(m, out, f)?;
    if f.files
        .keys()
        .any(|&p| out < p.saturating_add(CVII_FILE_SPAN as u64) && out.saturating_add(8) > p)
    {
        return Err(LIMIT);
    }
    Ok(())
}
fn cvii_register(
    registry: &mut ImportRegistry,
    factory: &Arc<Mutex<Factory>>,
    state: &Arc<super::ServicesState>,
) -> [u64; 5] {
    let shared = Arc::clone(factory);
    registry.register_with_status(
        PRIVATE,
        "FileQueryInterface",
        ServiceStatus::Partial,
        move |a, _, m| {
            let mut f = shared.lock().expect("storage factory");
            if !f.files.contains_key(&a.rcx) {
                return Err(LIMIT);
            }
            if a.r8 == 0 {
                return Ok(E_POINTER);
            }
            let requested = if a.rdx == 0 {
                None
            } else {
                Some(iid(m, a.rdx)?)
            };
            cvii_output(m, &f, a.r8)?;
            m.write_u64(a.r8, 0).map_err(ExitReason::MemoryFault)?;
            if requested.is_none() {
                return Ok(E_POINTER);
            }
            if requested != Some(UNKNOWN) && requested != Some(CVII_FILE) {
                return Ok(E_NOINTERFACE);
            }
            let file = f.files.get_mut(&a.rcx).ok_or(LIMIT)?;
            file.refs = file.refs.checked_add(1).ok_or(LIMIT)?;
            m.write_u64(a.r8, a.rcx).map_err(ExitReason::MemoryFault)?;
            Ok(0)
        },
    );
    let shared = Arc::clone(factory);
    registry.register_with_status(
        PRIVATE,
        "FileAddRef",
        ServiceStatus::Partial,
        move |a, _, _| {
            let mut f = shared.lock().expect("storage factory");
            let file = f.files.get_mut(&a.rcx).ok_or(LIMIT)?;
            file.refs = file.refs.checked_add(1).ok_or(LIMIT)?;
            Ok(u64::from(file.refs))
        },
    );
    let shared = Arc::clone(factory);
    let service = Arc::clone(state);
    registry.register_with_status(
        PRIVATE,
        "FileRelease",
        ServiceStatus::Partial,
        move |a, _, m| {
            let mut f = shared.lock().expect("storage factory");
            let file = f.files.get_mut(&a.rcx).ok_or(LIMIT)?;
            file.refs = file.refs.checked_sub(1).ok_or(LIMIT)?;
            let refs = file.refs;
            if refs == 0 {
                let file = f.files.remove(&a.rcx).ok_or(LIMIT)?;
                if let Some(h) = file.handle {
                    cvii_close(&service, h);
                }
                m.release_heap_allocation(PROCESS_HEAP, a.rcx);
            }
            Ok(u64::from(refs))
        },
    );
    let shared = Arc::clone(factory);
    let service = Arc::clone(state);
    registry.register_with_status(
        PRIVATE,
        "FileClose",
        ServiceStatus::Partial,
        move |a, _, _| {
            let mut f = shared.lock().expect("storage factory");
            let file = f.files.get_mut(&a.rcx).ok_or(LIMIT)?;
            file.pinned = None;
            if let Some(h) = file.handle.take() {
                cvii_close(&service, h);
            }
            eprintln!("[phoenix-cvii] FileClose object={:#x}", a.rcx);
            Ok(0)
        },
    );
    let shared = Arc::clone(factory);
    let service = Arc::clone(state);
    registry.register_with_status(
        PRIVATE,
        "FileGetHandle",
        ServiceStatus::Partial,
        move |a, cpu, m| {
            let f = shared.lock().expect("storage factory");
            let file = f.files.get(&a.rcx).ok_or(LIMIT)?;
            if file.handle.is_none() {
                return Ok(CVII_HANDLE);
            }
            let handle = cvii_open(&service, cpu.gs_base, m, &file.path)?;
            eprintln!(
                "[phoenix-cvii] FileGetHandle object={:#x} handle={:#x}",
                a.rcx, handle
            );
            Ok(handle)
        },
    );
    [
        "FileQueryInterface",
        "FileAddRef",
        "FileRelease",
        "FileClose",
        "FileGetHandle",
    ]
    .map(|name| {
        registry
            .dynamic_trampolines()
            .expose(registry.service_index(PRIVATE, name).expect("file method"))
    })
}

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
    if registry.binding(DLL, "DStorageGetFactory").is_none() {
        // When the console surface is not enabled the registration is a
        // bounded stand-in — the console-specific interface is refused — so
        // it keeps the stub classification the desktop witness pins; the
        // enabled surface is a genuine partial implementation.
        registry.register_with_status(
            DLL,
            "DStorageGetFactory",
            if enabled {
                ServiceStatus::Partial
            } else {
                ServiceStatus::Stub
            },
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
}

// Independent backend: not an asserted Xbox ABI. No host filesystem access,
// decompression or GPU writes. A future verified adapter can supply guest
// memory and virtual-drive byte ranges to this bounded FIFO.
#[allow(dead_code)]
mod queue {
    use std::collections::VecDeque;
    const MAX_REQUEST: usize = 1024 * 1024;
    const MAX_BATCH: usize = 16 * 1024 * 1024;
    const MAX_CAPACITY: usize = 256;
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(super) enum Error {
        Capacity,
        Full,
        Size,
        Range,
        Write,
        Read,
        Cancelled,
    }
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub(super) struct Request {
        pub source: u64,
        pub destination: u64,
        pub size: usize,
        pub tag: u64,
    }
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(super) struct Completion {
        pub tag: u64,
        pub result: Result<usize, Error>,
    }
    pub(super) struct Queue {
        capacity: usize,
        bytes: usize,
        pending: VecDeque<Request>,
    }
    impl Queue {
        pub fn new(capacity: usize) -> Result<Self, Error> {
            if capacity == 0 || capacity > MAX_CAPACITY {
                return Err(Error::Capacity);
            }
            Ok(Self {
                capacity,
                bytes: 0,
                pending: VecDeque::new(),
            })
        }
        pub fn enqueue(&mut self, r: Request) -> Result<(), Error> {
            if self.pending.len() == self.capacity {
                return Err(Error::Full);
            }
            if r.size == 0
                || r.size > MAX_REQUEST
                || self.bytes.checked_add(r.size).is_none_or(|n| n > MAX_BATCH)
            {
                return Err(Error::Size);
            }
            if r.source.checked_add(r.size as u64).is_none()
                || r.destination.checked_add(r.size as u64).is_none()
            {
                return Err(Error::Range);
            }
            self.bytes += r.size;
            self.pending.push_back(r);
            Ok(())
        }
        pub fn available(&self) -> usize {
            self.capacity - self.pending.len()
        }
        pub fn cancel(&mut self, mask: u64, value: u64) -> Vec<Completion> {
            let mut kept = VecDeque::new();
            let mut out = Vec::new();
            while let Some(r) = self.pending.pop_front() {
                if r.tag & mask == value & mask {
                    self.bytes -= r.size;
                    out.push(Completion {
                        tag: r.tag,
                        result: Err(Error::Cancelled),
                    });
                } else {
                    kept.push_back(r);
                }
            }
            self.pending = kept;
            out
        }
        pub fn submit(
            &mut self,
            mut copy: impl FnMut(&Request) -> Result<(), Error>,
        ) -> Vec<Completion> {
            let mut out = Vec::with_capacity(self.pending.len());
            while let Some(r) = self.pending.pop_front() {
                self.bytes -= r.size;
                out.push(Completion {
                    tag: r.tag,
                    result: copy(&r).map(|_| r.size),
                });
            }
            out
        }
    }
    // Adapter for original synthetic guest buffers. Read before write gives
    // memmove behavior on overlap; full destination validation precedes mutation.
    pub(super) fn memory_copy(memory: &mut super::GuestMemory, r: &Request) -> Result<(), Error> {
        if r.size == 0 || r.size > MAX_REQUEST {
            return Err(Error::Size);
        }
        memory
            .validate_access(r.source, r.size, "read")
            .map_err(|_| Error::Read)?;
        memory
            .validate_access(r.destination, r.size, "write")
            .map_err(|_| Error::Write)?;
        let mut data = vec![0; r.size];
        memory
            .read_bytes(r.source, &mut data)
            .map_err(|_| Error::Read)?;
        memory
            .write_bytes(r.destination, &data)
            .map_err(|_| Error::Write)
    }
    #[cfg(test)]
    mod tests {
        use super::*;
        fn req(tag: u64) -> Request {
            Request {
                source: 32,
                destination: 64,
                size: 4,
                tag,
            }
        }
        #[test]
        fn wave17_queue_limits() {
            assert!(matches!(Queue::new(0), Err(Error::Capacity)));
            assert!(matches!(Queue::new(257), Err(Error::Capacity)));
            let mut q = Queue::new(1).unwrap();
            q.enqueue(req(0)).unwrap();
            assert_eq!(q.available(), 0);
            assert_eq!(q.enqueue(req(1)), Err(Error::Full));
        }
        #[test]
        fn wave17_range_validation() {
            let mut q = Queue::new(3).unwrap();
            let mut r = req(1);
            r.source = u64::MAX;
            assert_eq!(q.enqueue(r), Err(Error::Range));
            let mut r = req(1);
            r.size = 0;
            assert_eq!(q.enqueue(r), Err(Error::Size));
            assert_eq!(q.available(), 3);
        }
        #[test]
        fn wave17_fifo_and_failure() {
            let mut q = Queue::new(3).unwrap();
            for i in 0..3 {
                q.enqueue(req(i)).unwrap();
            }
            let mut seen = vec![];
            let c = q.submit(|r| {
                seen.push(r.tag);
                if r.tag == 1 { Err(Error::Read) } else { Ok(()) }
            });
            assert_eq!(seen, vec![0, 1, 2]);
            assert_eq!(c[0].result, Ok(4));
            assert_eq!(c[1].result, Err(Error::Read));
            assert_eq!(c[2].result, Ok(4));
            assert_eq!(q.available(), 3);
        }
        #[test]
        fn wave17_cancel_mask() {
            let mut q = Queue::new(4).unwrap();
            for i in 0..4 {
                q.enqueue(req(i)).unwrap();
            }
            let c = q.cancel(1, 1);
            assert_eq!(c.iter().map(|x| x.tag).collect::<Vec<_>>(), vec![1, 3]);
            assert!(c.iter().all(|x| x.result == Err(Error::Cancelled)));
            let c = q.submit(|_| Ok(()));
            assert_eq!(c.iter().map(|x| x.tag).collect::<Vec<_>>(), vec![0, 2]);
        }
        #[test]
        fn wave17_batch_budget() {
            let mut q = Queue::new(32).unwrap();
            let mut r = req(1);
            r.size = MAX_REQUEST;
            for _ in 0..16 {
                q.enqueue(r.clone()).unwrap();
            }
            assert_eq!(q.enqueue(r.clone()), Err(Error::Size));
            q.cancel(0, 0);
            q.enqueue(r).unwrap();
        }
    }
}

#[cfg(test)]
mod phoenix_civ_tests {
    use super::*;
    use crate::cpu::CpuState;
    use crate::imports::Win64Args;
    fn call(
        reg: &ImportRegistry,
        m: &mut GuestMemory,
        dll: &str,
        symbol: &str,
        rcx: u64,
        rdx: u64,
        r8: u64,
    ) -> Result<u64, ExitReason> {
        let binding = reg.binding(dll, symbol).expect("registered");
        (binding.handler)(
            &Win64Args {
                rcx,
                rdx,
                r8,
                r9: 0,
                rsp: 0,
            },
            &mut CpuState::new(0, 0),
            m,
        )
    }
    #[test]
    fn cvii_open_file_lifetime() {
        let state = Arc::new(super::super::ServicesState::new(Arc::new(
            super::super::MockClock::new(0),
        )));
        state
            .provision_asset_snapshot("sample.rpf", b"authored test bytes")
            .unwrap();
        let mut reg = ImportRegistry::new();
        register_impl(&mut reg, true, Arc::clone(&state));
        let mut m = GuestMemory::new();
        let scratch = m.map_heap_allocation(PROCESS_HEAP, 256).unwrap();
        let out = scratch + 32;
        m.write_bytes(scratch, &CIV_FACTORY).unwrap();
        assert_eq!(
            call(&reg, &mut m, DLL, "DStorageGetFactory", scratch, out, 0),
            Ok(0)
        );
        let factory = m.read_u64(out).unwrap();
        m.write_bytes(scratch, &CVII_FILE).unwrap();
        let path: Vec<u8> = "G:/sample.rpf\0"
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect();
        m.write_bytes(scratch + 64, &path).unwrap();
        let open = reg.binding(PRIVATE, "FactorySlot4").unwrap();
        let args = Win64Args {
            rcx: factory,
            rdx: scratch + 64,
            r8: scratch,
            r9: out,
            rsp: 0,
        };
        assert_eq!(
            (open.handler)(&args, &mut CpuState::new(0, 0), &mut m),
            Ok(0)
        );
        let file = m.read_u64(out).unwrap();
        assert_ne!(file, 0);
        let h = call(&reg, &mut m, PRIVATE, "FileGetHandle", file, 0, 0).unwrap();
        assert_ne!(h, CVII_HANDLE);
        assert!(state.objects.lock().unwrap().handles.contains_key(&h));
        cvii_close(&state, h);
        assert_eq!(call(&reg, &mut m, PRIVATE, "FileAddRef", file, 0, 0), Ok(2));
        assert_eq!(
            call(&reg, &mut m, PRIVATE, "SetStagingBufferSize", factory, 0, 0),
            Ok(CIV_INVALIDARG)
        );
        assert_eq!(call(&reg, &mut m, PRIVATE, "FileClose", file, 0, 0), Ok(0));
        assert_eq!(
            call(&reg, &mut m, PRIVATE, "FileGetHandle", file, 0, 0),
            Ok(CVII_HANDLE)
        );
        assert_eq!(
            call(&reg, &mut m, PRIVATE, "FileRelease", file, 0, 0),
            Ok(1)
        );
        assert_eq!(
            call(&reg, &mut m, PRIVATE, "FileRelease", file, 0, 0),
            Ok(0)
        );
        assert_eq!(
            call(&reg, &mut m, PRIVATE, "FileAddRef", file, 0, 0),
            Err(LIMIT)
        );
        m.write_bytes(scratch, &[0xff; 16]).unwrap();
        assert_eq!(
            (open.handler)(&args, &mut CpuState::new(0, 0), &mut m),
            Ok(E_NOINTERFACE)
        );
        assert_eq!(m.read_u64(out).unwrap(), 0);
    }
    #[test]
    fn civ_staging_sizes_and_rejections() {
        let mut f = Factory::default();
        assert_eq!(civ_staging(&mut f, CIV_DEFAULT as u32), 0);
        assert_eq!(f.staging.len(), CIV_DEFAULT);
        assert_eq!(civ_staging(&mut f, 1), CIV_INVALIDARG);
        assert_eq!(f.staging.len(), CIV_DEFAULT);
        assert_eq!(civ_staging(&mut f, (16 * CIV_MIB) as u32), 0);
        assert_eq!(f.staging.len(), 16 * CIV_MIB);
        assert_eq!(civ_staging(&mut f, 0), 0);
        assert!(f.staging.is_empty());
    }
    #[test]
    fn civ_factory_identity_and_vtable() {
        for enabled in [false, true] {
            let mut reg = ImportRegistry::new();
            register_impl(
                &mut reg,
                enabled,
                Arc::new(super::super::ServicesState::new(Arc::new(
                    super::super::MockClock::new(0),
                ))),
            );
            let mut m = GuestMemory::new();
            let scratch = m.map_heap_allocation(PROCESS_HEAP, 64).unwrap();
            m.write_bytes(scratch, &CIV_FACTORY).unwrap();
            let out = scratch + 32;
            let hr = call(&reg, &mut m, DLL, "DStorageGetFactory", scratch, out, 0).unwrap();
            if !enabled {
                assert_eq!(hr, E_NOINTERFACE);
                assert_eq!(m.read_u64(out).unwrap(), 0);
                continue;
            }
            assert_eq!(hr, 0);
            let object = m.read_u64(out).unwrap();
            let table = m.read_u64(object).unwrap();
            for slot in 0..9 {
                assert_ne!(m.read_u64(table + slot * 8).unwrap(), 0);
            }
            assert_eq!(
                call(
                    &reg,
                    &mut m,
                    PRIVATE,
                    "SetStagingBufferSize",
                    object,
                    CIV_DEFAULT as u64,
                    0
                ),
                Ok(0)
            );
            assert_eq!(
                call(&reg, &mut m, PRIVATE, "FactorySlot3", object, 0, 0),
                Err(LIMIT)
            );
            assert_eq!(
                call(
                    &reg,
                    &mut m,
                    PRIVATE,
                    "StorageQueryInterface",
                    object,
                    scratch,
                    out
                ),
                Ok(0)
            );
            assert_eq!(m.read_u64(out).unwrap(), object);
            m.write_bytes(scratch, &[0xff; 16]).unwrap();
            assert_eq!(
                call(&reg, &mut m, DLL, "DStorageGetFactory", scratch, out, 0),
                Ok(E_NOINTERFACE)
            );
            assert_eq!(m.read_u64(out).unwrap(), 0);
            assert_eq!(
                call(&reg, &mut m, PRIVATE, "StorageRelease", object, 0, 0),
                Ok(1)
            );
            assert_eq!(
                call(&reg, &mut m, PRIVATE, "StorageRelease", object, 0, 0),
                Ok(0)
            );
            assert_eq!(
                call(&reg, &mut m, PRIVATE, "SetStagingBufferSize", object, 0, 0),
                Err(LIMIT)
            );
        }
    }
}

mod phoenix_storage_batch {
    use super::super::events::{EVENT_MODIFY_STATE, Waitable};
    use super::super::{GuestObject, ServicesState};
    use super::*;
    use crate::imports::Win64Args;
    use std::collections::{BTreeMap, VecDeque};
    use std::sync::mpsc::{self, Receiver, SyncSender};
    use std::thread::{self, JoinHandle};
    use std::time::{Duration, Instant};

    const PENDING: u64 = 0x8000000a;
    const ABORT: u64 = 0x80004004;
    const FAIL: u64 = 0x80004005;
    const STATUS_SPAN: usize = 48;
    const QUEUE_SPAN: usize = 120;
    const MAX_STATUS: usize = 1024;
    const MAX_QUEUE: usize = 8192;
    const MAX_LIVE_QUEUES: usize = 64;
    const MAX_LIVE_STATUS_ARRAYS: usize = 128;
    // Queued descriptors do not hold input/output allocations. Charge only
    // conservative metadata; per-transfer scratch is separately bounded by MAX_COPY.
    const PENDING_REQUEST_BYTES: usize = 256;
    const MAX_BYTES: usize = MAX_QUEUE * PENDING_REQUEST_BYTES;
    const MAX_COPY: usize = 16 * 1024 * 1024;

    const MAX_FILE_WORKERS: usize = 4;
    type ReadSource = super::super::files::PhoenixReadSource;

    #[derive(Clone, Copy, Default)]
    pub(super) enum FileWorkerConfig {
        #[default]
        Inline,
        Parallel(usize),
        Invalid,
    }

    impl FileWorkerConfig {
        pub(super) fn from_env() -> Self {
            match std::env::var("XENORA_DS_FILE_WORKERS") {
                Ok(value) => Self::parse(&value),
                Err(std::env::VarError::NotPresent) => Self::Inline,
                Err(_) => Self::Invalid,
            }
        }

        fn parse(value: &str) -> Self {
            match value.parse::<usize>() {
                Ok(0) => Self::Inline,
                Ok(count) if count <= MAX_FILE_WORKERS => Self::Parallel(count),
                _ => Self::Invalid,
            }
        }
    }

    struct FileJob {
        source: Arc<ReadSource>,
        offset: u64,
        input: usize,
        output: usize,
        zlib: bool,
        scratch: Vec<u8>,
    }

    #[derive(Default)]
    struct IoStats {
        read_bytes: u64,
        decoded_bytes: u64,
        input_growths: u64,
        read_time: Duration,
        decode_time: Duration,
    }

    impl IoStats {
        fn add(&mut self, other: Self) {
            self.read_bytes += other.read_bytes;
            self.decoded_bytes += other.decoded_bytes;
            self.input_growths += other.input_growths;
            self.read_time += other.read_time;
            self.decode_time += other.decode_time;
        }
    }

    enum FileData {
        Plain,
        Decoded(Vec<u8>),
    }

    struct FileResult {
        scratch: Vec<u8>,
        data: Result<FileData, ()>,
        io: IoStats,
    }

    impl FileJob {
        fn run(mut self) -> FileResult {
            let mut io = IoStats::default();
            let data = (|| {
                let previous_capacity = self.scratch.capacity();
                reserve_input(&mut self.scratch, self.input)?;
                io.input_growths = u64::from(self.scratch.capacity() > previous_capacity);
                let start = Instant::now();
                let result = self
                    .source
                    .read_at(self.offset, &mut self.scratch)
                    .map_err(|_| ());
                io.read_time = start.elapsed();
                result?;
                io.read_bytes = self.input as u64;
                if !self.zlib {
                    return Ok(FileData::Plain);
                }
                let start = Instant::now();
                let result =
                    crate::zlib::decompress_zlib_exact(&self.scratch, self.output, MAX_COPY)
                        .map_err(|_| ());
                io.decode_time = start.elapsed();
                if let Ok(data) = &result {
                    io.decoded_bytes = data.len() as u64;
                }
                result.map(FileData::Decoded)
            })();
            FileResult {
                scratch: self.scratch,
                data,
                io,
            }
        }
    }

    struct FileWorker {
        jobs: Option<SyncSender<FileJob>>,
        results: Receiver<FileResult>,
        thread: Option<JoinHandle<()>>,
    }

    impl FileWorker {
        fn start(index: usize) -> std::io::Result<Self> {
            // The caller submits at most one job per worker before receiving
            // that worker's result. The channels can hold one item each.
            let (send_jobs, jobs) = mpsc::sync_channel::<FileJob>(1);
            let (send_results, results) = mpsc::sync_channel(1);
            let thread = thread::Builder::new()
                .name(format!("xenora-storage-{index}"))
                .spawn(move || {
                    while let Ok(job) = jobs.recv() {
                        if send_results.send(job.run()).is_err() {
                            break;
                        }
                    }
                })?;
            Ok(Self {
                jobs: Some(send_jobs),
                results,
                thread: Some(thread),
            })
        }

        fn submit(&self, transfer: &Transfer, scratch: Vec<u8>) -> Result<(), ()> {
            let Source::File(source, offset) = &transfer.source else {
                return Err(());
            };
            self.jobs
                .as_ref()
                .ok_or(())?
                .send(FileJob {
                    source: Arc::clone(source),
                    offset: *offset,
                    input: transfer.input,
                    output: transfer.output,
                    zlib: transfer.zlib,
                    scratch,
                })
                .map_err(|_| ())
        }
    }

    impl Drop for FileWorker {
        fn drop(&mut self) {
            drop(self.jobs.take());
            if let Some(thread) = self.thread.take() {
                let _ = thread.join();
            }
        }
    }

    struct FileWorkers(Vec<FileWorker>);

    impl FileWorkers {
        fn new(count: usize) -> std::io::Result<Self> {
            (0..count)
                .map(FileWorker::start)
                .collect::<Result<Vec<_>, _>>()
                .map(Self)
        }

        fn read_batch(
            &self,
            transfers: &[Transfer],
            inputs: &mut [Vec<u8>; MAX_FILE_WORKERS],
        ) -> [Result<FileResult, ()>; MAX_FILE_WORKERS] {
            debug_assert!(transfers.len() <= self.0.len());
            // Start the whole group before waiting for any individual result.
            // Receives are ordered by request, independent of host scheduling.
            let mut admitted = [false; MAX_FILE_WORKERS];
            for (index, (worker, transfer)) in self.0.iter().zip(transfers).enumerate() {
                let input = std::mem::take(&mut inputs[index]);
                admitted[index] = worker.submit(transfer, input).is_ok();
            }
            std::array::from_fn(|index| {
                if !admitted[index] {
                    return Err(());
                }
                self.0[index].results.recv().map_err(|_| ())
            })
        }
    }

    fn reserve_input(input: &mut Vec<u8>, size: usize) -> Result<(), ()> {
        input
            .try_reserve_exact(size.saturating_sub(input.len()))
            .map_err(|_| ())?;
        input.resize(size, 0);
        Ok(())
    }

    struct Status {
        refs: u32,
        identity: [u8; 16],
        values: Vec<u64>,
    }

    // PHOENIX_STREAM_BATCH_V1: a request owns its file backing until it is
    // completed/cancelled. The destination is validated again at submission.
    enum Source {
        Memory(u64),
        File(Arc<ReadSource>, u64),
    }
    struct Transfer {
        source: Source,
        destination: u64,
        input: usize,
        output: usize,
        zlib: bool,
        tag: u64,
    }
    impl Transfer {
        fn cost(&self) -> usize {
            PENDING_REQUEST_BYTES
        }
        fn execute(&self, m: &mut GuestMemory, input: &mut Vec<u8>) -> Result<(), ()> {
            m.validate_access(self.destination, self.output, "write")
                .map_err(|_| ())?;
            reserve_input(input, self.input)?;
            match &self.source {
                Source::Memory(ptr) => m.read_bytes(*ptr, input).map_err(|_| ())?,
                Source::File(file, offset) => file.read_at(*offset, input).map_err(|_| ())?,
            }
            let decoded;
            let bytes = if self.zlib {
                decoded = crate::zlib::decompress_zlib_exact(input, self.output, MAX_COPY)
                    .map_err(|_| ())?;
                decoded.as_slice()
            } else {
                input.as_slice()
            };
            self.write_output(m, bytes)
        }

        fn write_output(&self, memory: &mut GuestMemory, bytes: &[u8]) -> Result<(), ()> {
            if bytes.len() != self.output {
                return Err(());
            }
            memory
                .validate_access(self.destination, bytes.len(), "write")
                .map_err(|_| ())?;
            memory.write_bytes(self.destination, bytes).map_err(|_| ())
        }
    }
    enum Command {
        Copy(Transfer),
        Marker(u64, usize),
        SetEvent(Arc<Mutex<Waitable>>),
    }

    fn retain_event(
        service: &ServicesState,
        handle: u64,
    ) -> Result<Arc<Mutex<Waitable>>, ExitReason> {
        let objects = service.objects.lock().expect("guest object state");
        let Some(GuestObject::Waitable { state, access }) = objects.handles.get(&handle) else {
            return Err(LIMIT);
        };
        if access & EVENT_MODIFY_STATE == 0
            || !matches!(
                &*state.lock().expect("guest waitable state"),
                Waitable::Event { .. }
            )
        {
            return Err(LIMIT);
        }
        Ok(Arc::clone(state))
    }
    pub(super) struct Lane {
        refs: u32,
        identity: [u8; 16],
        capacity: usize,
        memory_source: bool,
        priority: i8,
        name: u64,
        options: u64,
        closed: bool,
        commands: VecDeque<Command>,
        bytes: usize,
        first_failure: u64,
    }
    impl Lane {
        fn auto_threshold(&self) -> Option<usize> {
            (self.options == 0).then(|| self.capacity.div_ceil(2))
        }
    }

    #[derive(Default)]
    pub(super) struct State {
        statuses: BTreeMap<u64, Status>,
        pub(super) queues: BTreeMap<u64, Lane>,
        file_workers: FileWorkerConfig,
        workers: Option<FileWorkers>,
    }

    impl State {
        pub(super) fn new(file_workers: FileWorkerConfig) -> Self {
            Self {
                file_workers,
                ..Self::default()
            }
        }

        fn prepare_file_workers(&mut self) -> Result<(), u64> {
            match self.file_workers {
                FileWorkerConfig::Inline => Ok(()),
                FileWorkerConfig::Invalid => {
                    eprintln!(
                        "[DS-CONFIG] XENORA_DS_FILE_WORKERS must be between 0 and {MAX_FILE_WORKERS}"
                    );
                    Err(CIV_INVALIDARG)
                }
                FileWorkerConfig::Parallel(count) => {
                    if self.workers.is_none() {
                        self.workers = Some(FileWorkers::new(count).map_err(|error| {
                            eprintln!(
                                "[DS-WORKER] could not start a file worker: {}",
                                error.kind()
                            );
                            E_OUTOFMEMORY
                        })?);
                    }
                    Ok(())
                }
            }
        }
    }

    fn overlaps(a: u64, n: u64, b: u64, k: u64) -> bool {
        match (a.checked_add(n), b.checked_add(k)) {
            (Some(ae), Some(be)) => a < be && b < ae,
            _ => true,
        }
    }
    pub(super) fn range_free(f: &Factory, base: u64, size: u64) -> bool {
        base.checked_add(size).is_some()
            && (f.address == 0 || !overlaps(base, size, f.address, f.span))
            && !f
                .files
                .keys()
                .any(|&p| overlaps(base, size, p, CVII_FILE_SPAN as u64))
            && !f
                .storage_batch
                .statuses
                .keys()
                .any(|&p| overlaps(base, size, p, STATUS_SPAN as u64))
            && !f
                .storage_batch
                .queues
                .keys()
                .any(|&p| overlaps(base, size, p, QUEUE_SPAN as u64))
    }
    fn configured_id(var: &str) -> Option<[u8; 16]> {
        let s = std::env::var(var).ok()?;
        if s.len() != 32 || !s.is_ascii() {
            return None;
        }
        let mut b = [0u8; 16];
        for (i, x) in b.iter_mut().enumerate() {
            *x = u8::from_str_radix(&s[i * 2..i * 2 + 2], 16).ok()?;
        }
        Some(b)
    }
    fn admitted(id: [u8; 16], var: &str) -> bool {
        id == UNKNOWN || configured_id(var) == Some(id)
    }
    fn read(m: &GuestMemory, p: u64, b: &mut [u8]) -> Result<(), ExitReason> {
        m.read_bytes(p, b).map_err(ExitReason::MemoryFault)
    }
    fn q(b: &[u8], p: usize) -> u64 {
        u64::from_le_bytes(b[p..p + 8].try_into().unwrap())
    }
    fn w(b: &[u8], p: usize) -> u32 {
        u32::from_le_bytes(b[p..p + 4].try_into().unwrap())
    }
    fn publish(m: &mut GuestMemory, out: u64, entries: &[u64]) -> Result<Option<u64>, ExitReason> {
        let span = 8 + 8 * entries.len();
        let p = match m.map_heap_allocation(PROCESS_HEAP, span) {
            Ok(p) => p,
            Err(_) => return Ok(None),
        };
        let mut b = vec![0u8; span];
        b[..8].copy_from_slice(&(p + 8).to_le_bytes());
        for (dst, v) in b[8..].chunks_exact_mut(8).zip(entries) {
            dst.copy_from_slice(&v.to_le_bytes());
        }
        let result = m.write_bytes(p, &b).and_then(|_| m.write_u64(out, p));
        if let Err(e) = result {
            m.release_heap_allocation(PROCESS_HEAP, p);
            return Err(ExitReason::MemoryFault(e));
        }
        Ok(Some(p))
    }
    pub(super) fn create_status(
        shared: &Arc<Mutex<Factory>>,
        a: &Win64Args,
        m: &mut GuestMemory,
        entries: &[u64; 5],
    ) -> Result<u64, ExitReason> {
        let mut f = shared.lock().expect("storage factory");
        live(&f, a.rcx)?;
        let out = a.get(4, m).map_err(ExitReason::MemoryFault)?;
        if out == 0 {
            return Ok(E_POINTER);
        }
        let requested = if a.r9 == 0 { None } else { Some(iid(m, a.r9)?) };
        output(m, out, &f)?;
        m.write_u64(out, 0).map_err(ExitReason::MemoryFault)?;
        let Some(identity) = requested else {
            return Ok(E_POINTER);
        };
        if !admitted(identity, "XENORA_DS_STATUS_IID_BYTES") {
            eprintln!("[DS-BATCH] unverified status IID={identity:02x?}");
            return Ok(E_NOINTERFACE);
        }
        if !(1..=MAX_STATUS as u64).contains(&a.rdx) {
            return Ok(CIV_INVALIDARG);
        }
        if f.storage_batch.statuses.len() >= MAX_LIVE_STATUS_ARRAYS {
            eprintln!(
                "[DS-LIMIT] status arrays={} limit={MAX_LIVE_STATUS_ARRAYS}",
                f.storage_batch.statuses.len()
            );
            return Ok(E_OUTOFMEMORY);
        }
        let Some(p) = publish(m, out, entries)? else {
            return Ok(E_OUTOFMEMORY);
        };
        f.storage_batch.statuses.insert(
            p,
            Status {
                refs: 1,
                identity,
                values: vec![0; a.rdx as usize],
            },
        );
        eprintln!("[DS-BATCH] status array={p:#x} capacity={}", a.rdx);
        Ok(0)
    }
    pub(super) fn create_queue(
        shared: &Arc<Mutex<Factory>>,
        a: &Win64Args,
        m: &mut GuestMemory,
        entries: &[u64; 14],
        extended: bool,
    ) -> Result<u64, ExitReason> {
        let mut f = shared.lock().expect("storage factory");
        live(&f, a.rcx)?;
        if a.r9 == 0 {
            return Ok(E_POINTER);
        }
        let requested = if a.r8 == 0 { None } else { Some(iid(m, a.r8)?) };
        let mut b = [0u8; 32];
        if a.rdx != 0 {
            read(m, a.rdx, &mut b[..if extended { 32 } else { 24 }])?;
        }
        output(m, a.r9, &f)?;
        m.write_u64(a.r9, 0).map_err(ExitReason::MemoryFault)?;
        let Some(identity) = requested else {
            return Ok(E_POINTER);
        };
        if a.rdx == 0 {
            return Ok(E_POINTER);
        }
        if !admitted(identity, "XENORA_DS_QUEUE_IID_BYTES") {
            eprintln!("[DS-BATCH] unverified queue IID={identity:02x?}");
            return Ok(E_NOINTERFACE);
        }
        let cap = u16::from_le_bytes(b[8..10].try_into().unwrap()) as usize;
        let priority = b[10] as i8;
        let options = q(&b, 24);
        eprintln!(
            "[DS-QUEUE-DESC] source={} capacity={cap} priority={priority} options={options:#x} extended={extended}",
            q(&b, 0)
        );

        if q(&b, 0) > 1 {
            eprintln!("[DS-QUEUE-REJECT] source type");
            return Ok(CIV_INVALIDARG);
        }

        if !(1..=MAX_QUEUE).contains(&cap) {
            eprintln!("[DS-QUEUE-REJECT] capacity={cap} limit={MAX_QUEUE}");
            return Ok(CIV_INVALIDARG);
        }

        if !(-1..=2).contains(&priority) {
            eprintln!("[DS-QUEUE-REJECT] priority={priority}");
            return Ok(CIV_INVALIDARG);
        }

        if options & !1 != 0 {
            eprintln!("[DS-QUEUE-REJECT] options={options:#x}");
            return Ok(CIV_INVALIDARG);
        }
        if f.storage_batch.queues.len() >= MAX_LIVE_QUEUES {
            eprintln!(
                "[DS-LIMIT] live queues={} limit={MAX_LIVE_QUEUES}",
                f.storage_batch.queues.len()
            );
            return Ok(E_OUTOFMEMORY);
        }
        if q(&b, 0) == 0 {
            if let Err(hr) = f.storage_batch.prepare_file_workers() {
                return Ok(hr);
            }
        }
        let Some(p) = publish(m, a.r9, entries)? else {
            eprintln!("[DS-LIMIT] queue guest heap allocation failed");
            return Ok(E_OUTOFMEMORY);
        };
        f.storage_batch.queues.insert(
            p,
            Lane {
                refs: 1,
                identity,
                capacity: cap,
                memory_source: q(&b, 0) == 1,
                priority,
                name: q(&b, 16),
                options,
                closed: false,
                commands: VecDeque::new(),
                bytes: 0,
                first_failure: 0,
            },
        );
        eprintln!(
            "[DS-BATCH] queue={p:#x} source={} cap={cap} priority={priority} options={options:#x}",
            q(&b, 0)
        );
        Ok(0)
    }
    fn drop_status(f: &mut Factory, m: &mut GuestMemory, p: u64) -> Result<u64, ExitReason> {
        let st = f.storage_batch.statuses.get_mut(&p).ok_or(LIMIT)?;
        st.refs = st.refs.checked_sub(1).ok_or(LIMIT)?;
        let n = st.refs;
        if n == 0 {
            f.storage_batch.statuses.remove(&p);
            if !m.release_heap_allocation(PROCESS_HEAP, p) {
                return Err(LIMIT);
            }
        }
        Ok(n as u64)
    }
    fn marker(
        f: &mut Factory,
        m: &mut GuestMemory,
        p: u64,
        index: usize,
        hr: u64,
    ) -> Result<(), ExitReason> {
        *f.storage_batch
            .statuses
            .get_mut(&p)
            .ok_or(LIMIT)?
            .values
            .get_mut(index)
            .ok_or(LIMIT)? = hr;
        drop_status(f, m, p)?;
        Ok(())
    }
    #[derive(Default)]
    struct DrainStats {
        completed: usize,
        failed: usize,
        cancelled: usize,
        output_bytes: u64,
        worker_jobs: usize,
        widest_batch: usize,
        io: IoStats,
    }

    impl DrainStats {
        fn completion(
            &mut self,
            queue: u64,
            transfer: &Transfer,
            result: Result<(), ()>,
            hr: &mut u64,
        ) {
            if result.is_ok() {
                self.completed += 1;
                self.output_bytes += transfer.output as u64;
                return;
            }
            self.failed += 1;
            if *hr == 0 {
                *hr = FAIL;
            }
            if self.failed <= 4 {
                eprintln!(
                    "[DS-TRANSFER-FAIL] queue={queue:#x} output={} input={} zlib={} tag={:#x}",
                    transfer.output, transfer.input, transfer.zlib, transfer.tag
                );
            }
        }
    }

    fn drain(
        f: &mut Factory,
        m: &mut GuestMemory,
        p: u64,
        abort: bool,
        service: &ServicesState,
    ) -> Result<(), ExitReason> {
        let lane = f.storage_batch.queues.get_mut(&p).ok_or(LIMIT)?;
        let file_lane = !lane.memory_source;
        let mut cmds = std::mem::take(&mut lane.commands);
        lane.bytes = 0;
        let mut hr = std::mem::take(&mut lane.first_failure);
        let mut input = Vec::new();
        let mut stats = DrainStats::default();
        let start = Instant::now();
        let mut batch = Vec::new();
        // Keep one reusable input per worker slot, only until this drain ends.
        let mut worker_inputs = std::array::from_fn(|_| Vec::new());
        while let Some(cmd) = cmds.pop_front() {
            match cmd {
                Command::Copy(_) if abort => stats.cancelled += 1,
                Command::Copy(transfer) => {
                    let workers = f.storage_batch.workers.as_ref().filter(|_| file_lane);
                    if let Some(workers) = workers {
                        batch.push(transfer);
                        while batch.len() < workers.0.len() {
                            if !matches!(cmds.front(), Some(Command::Copy(_))) {
                                break;
                            }
                            let Some(Command::Copy(transfer)) = cmds.pop_front() else {
                                unreachable!("the next entry is a copy");
                            };
                            batch.push(transfer);
                        }
                        stats.widest_batch = stats.widest_batch.max(batch.len());
                        let results = workers.read_batch(&batch, &mut worker_inputs);
                        for (index, (transfer, result)) in batch.drain(..).zip(results).enumerate()
                        {
                            let result = result.and_then(|prepared| {
                                stats.worker_jobs += 1;
                                stats.io.add(prepared.io);
                                // Retain the buffer even when the read, decode or guest write fails.
                                let scratch = &mut worker_inputs[index];
                                *scratch = prepared.scratch;
                                let data = prepared.data?;
                                if !range_free(f, transfer.destination, transfer.output as u64) {
                                    return Err(());
                                }
                                let bytes = match &data {
                                    FileData::Plain => scratch.as_slice(),
                                    FileData::Decoded(bytes) => bytes.as_slice(),
                                };
                                transfer.write_output(m, bytes)
                            });
                            stats.completion(p, &transfer, result, &mut hr);
                        }
                    } else {
                        let result = if range_free(f, transfer.destination, transfer.output as u64)
                        {
                            transfer.execute(m, &mut input)
                        } else {
                            Err(())
                        };
                        stats.completion(p, &transfer, result, &mut hr);
                    }
                }
                Command::Marker(a, i) => {
                    marker(f, m, a, i, if abort { ABORT } else { hr })?;
                    hr = 0;
                }
                Command::SetEvent(event) if !abort => {
                    let mut event = event.lock().expect("guest waitable state");
                    let Waitable::Event { signaled, .. } = &mut *event else {
                        unreachable!("only validated events can be enqueued");
                    };
                    *signaled = true;
                    drop(event);
                    service.hooks.signal();
                }
                Command::SetEvent(_) => {}
            }
        }
        if std::env::var_os("XENORA_DS_REQUEST_TRACE").is_some()
            && stats.completed + stats.failed + stats.cancelled != 0
        {
            eprintln!(
                "[DS-DRAIN] queue={p:#x} completed={} failed={} cancelled={} output_bytes={} \
                 worker_jobs={} worker_batch={} worker_read_bytes={} worker_decoded_bytes={} \
                 worker_input_growths={} worker_read_ns={} worker_decode_ns={} drain_ns={} pending_hr={hr:#x}",
                stats.completed,
                stats.failed,
                stats.cancelled,
                stats.output_bytes,
                stats.worker_jobs,
                stats.widest_batch,
                stats.io.read_bytes,
                stats.io.decoded_bytes,
                stats.io.input_growths,
                stats.io.read_time.as_nanos(),
                stats.io.decode_time.as_nanos(),
                start.elapsed().as_nanos()
            );
        }
        // Preserve failures across submits until a status marker consumes them.
        if !abort {
            f.storage_batch
                .queues
                .get_mut(&p)
                .ok_or(LIMIT)?
                .first_failure = hr;
        }
        Ok(())
    }
    fn query(
        f: &Factory,
        lane: &Lane,
        memory: &mut GuestMemory,
        output: u64,
        extended: bool,
    ) -> Result<u64, ExitReason> {
        let mut info = [0u8; 40];
        info[0] = u8::from(lane.memory_source);
        info[8..10].copy_from_slice(&(lane.capacity as u16).to_le_bytes());
        info[10] = lane.priority as u8;
        info[16..24].copy_from_slice(&lane.name.to_le_bytes());
        let counts = if extended {
            info[24..32].copy_from_slice(&lane.options.to_le_bytes());
            32
        } else {
            24
        };
        let depth = lane.commands.len();
        let empty = (lane.capacity - 1).saturating_sub(depth) as u16;
        let until_auto = lane.auto_threshold().unwrap_or(0).saturating_sub(depth) as u16;
        info[counts..counts + 2].copy_from_slice(&empty.to_le_bytes());
        info[counts + 2..counts + 4].copy_from_slice(&until_auto.to_le_bytes());
        let info = &info[..counts + 8];
        if !range_free(f, output, info.len() as u64) {
            return Err(LIMIT);
        }
        memory
            .validate_access(output, info.len(), "write")
            .map_err(ExitReason::MemoryFault)?;
        memory
            .write_bytes(output, info)
            .map_err(ExitReason::MemoryFault)?;
        Ok(0)
    }

    fn auto(
        f: &mut Factory,
        m: &mut GuestMemory,
        p: u64,
        service: &ServicesState,
    ) -> Result<(), ExitReason> {
        let lane = f.storage_batch.queues.get(&p).ok_or(LIMIT)?;
        if lane
            .auto_threshold()
            .is_some_and(|threshold| lane.commands.len() >= threshold)
        {
            drain(f, m, p, false, service)?;
        }
        Ok(())
    }
    fn query_identity(
        f: &mut Factory,
        a: &Win64Args,
        m: &mut GuestMemory,
        identity: [u8; 16],
        status: bool,
    ) -> Result<u64, ExitReason> {
        if a.r8 == 0 {
            return Ok(E_POINTER);
        }
        let requested = if a.rdx == 0 {
            None
        } else {
            Some(iid(m, a.rdx)?)
        };
        output(m, a.r8, f)?;
        m.write_u64(a.r8, 0).map_err(ExitReason::MemoryFault)?;
        let Some(id) = requested else {
            return Ok(E_POINTER);
        };
        if id != UNKNOWN && id != identity {
            return Ok(E_NOINTERFACE);
        }
        let refs = if status {
            &mut f.storage_batch.statuses.get_mut(&a.rcx).ok_or(LIMIT)?.refs
        } else {
            &mut f.storage_batch.queues.get_mut(&a.rcx).ok_or(LIMIT)?.refs
        };
        *refs = refs.checked_add(1).ok_or(LIMIT)?;
        m.write_u64(a.r8, a.rcx).map_err(ExitReason::MemoryFault)?;
        Ok(0)
    }
    pub(super) fn register(
        reg: &mut ImportRegistry,
        shared: &Arc<Mutex<Factory>>,
        state: &Arc<super::super::ServicesState>,
    ) -> ([u64; 5], [u64; 14]) {
        let sn = [
            "StatusQI",
            "StatusAddRef",
            "StatusRelease",
            "StatusIsComplete",
            "StatusGetHResult",
        ];
        for (slot, name) in sn.into_iter().enumerate() {
            let shared = Arc::clone(shared);
            reg.register_with_status(PRIVATE, name, ServiceStatus::Partial, move |a, _, m| {
                let mut f = shared.lock().expect("storage factory");
                let st = f.storage_batch.statuses.get_mut(&a.rcx).ok_or(LIMIT)?;
                match slot {
                    0 => {
                        let id = st.identity;
                        query_identity(&mut f, a, m, id, true)
                    }
                    1 => {
                        st.refs = st.refs.checked_add(1).ok_or(LIMIT)?;
                        Ok(st.refs as u64)
                    }
                    2 => drop_status(&mut f, m, a.rcx),
                    3 | 4 => {
                        let hr = *st.values.get(a.rdx as usize).ok_or(LIMIT)?;
                        Ok(if slot == 3 {
                            u64::from(hr != PENDING)
                        } else {
                            hr
                        })
                    }
                    _ => Err(LIMIT),
                }
            });
        }
        let qn = [
            "QueueQI",
            "QueueAddRef",
            "QueueRelease",
            "QueueEnqueueRequest",
            "QueueEnqueueStatus",
            "QueueSignal",
            "QueueSubmit",
            "QueueCancel",
            "QueueClose",
            "QueueErrorEvent",
            "QueueErrorRecord",
            "QueueQuery",
            "QueueSetEvent",
            "QueueQuery1",
        ];
        for (slot, name) in qn.into_iter().enumerate() {
            let shared = Arc::clone(shared);
            let service = Arc::clone(state);
            reg.register_with_status(PRIVATE,name,ServiceStatus::Partial,move|a,_,m|{
                let mut f=shared.lock().expect("storage factory");
                if matches!(slot, 11 | 13) {
                    let lane = f.storage_batch.queues.get(&a.rcx).ok_or(LIMIT)?;
                    if lane.closed {
                        return Err(LIMIT);
                    }
                    return query(&f, lane, m, a.rdx, slot == 13);
                }
                let lane=f.storage_batch.queues.get_mut(&a.rcx).ok_or(LIMIT)?;
                let p=a.rcx;
                match slot {
                    0=>{let id=lane.identity;return query_identity(&mut f,a,m,id,false)},
                    1=>{lane.refs=lane.refs.checked_add(1).ok_or(LIMIT)?;return Ok(lane.refs as u64)},
                    2=>{lane.refs=lane.refs.checked_sub(1).ok_or(LIMIT)?;let n=lane.refs;if n==0{drain(&mut f,m,p,true,&service)?;f.storage_batch.queues.remove(&p);if !m.release_heap_allocation(PROCESS_HEAP,p){return Err(LIMIT)}}return Ok(n as u64)},
                    8=>{lane.closed=true;drain(&mut f,m,p,true,&service)?;return Ok(0)},
                    _=>{}
                }
                if lane.closed{return Err(LIMIT)}
                match slot {
                    3=>{
                        // Only virtual-address destinations and reference-observed
                        // file/memory source bits; unknown transformations fail closed.
                        let mut b = [0u8; 72];
                        read(m, a.rdx, &mut b)?;
                        let options = q(&b, 0);
                        let destination = q(&b, 8);
                        let output = w(&b, 24) as usize;
                        let source_ptr = q(&b, 32);
                        let offset = q(&b, 40);
                        let input = w(&b, 48) as usize;
                        let tag = q(&b, 56);
                        let mem = options & (1 << 22) != 0;
                        let zlib = options & 1 != 0;
                        let cost = PENDING_REQUEST_BYTES;
                        if options & !((1u64 << 22) | 1) != 0
                            || mem != lane.memory_source || q(&b, 16) != 0
                            || w(&b, 52) != 0 || input == 0 || output == 0
                            || input > MAX_COPY || output > MAX_COPY
                            || (!zlib && input != output)
                            || (mem && offset != 0)
                            || lane.commands.len() >= lane.capacity
                            || lane.bytes.checked_add(cost).is_none_or(|n| n > MAX_BYTES)
                        {
                            eprintln!("[DS-REQUEST-REJECT] options={options:#x} memory={mem} queue_memory={} input={input} output={output} offset={offset:#x} page_offset={:#x} intermediate={} depth={} budget={}", lane.memory_source, q(&b,16), w(&b,52), lane.commands.len(), lane.bytes);
                            return Err(LIMIT);
                        }
                        let source = if mem {
                            m.validate_access(source_ptr, input, "read").map_err(ExitReason::MemoryFault)?;
                            Source::Memory(source_ptr)
                        } else {
                            let Some(file) = f.files.get_mut(&source_ptr) else {
                                eprintln!("[DS-REQUEST-REJECT] not an open file object");
                                return Err(LIMIT);
                            };
                            let Some(handle) = file.handle else { return Err(LIMIT); };
                            let pinned = if let Some(source) = &file.pinned {
                                Arc::clone(source)
                            } else {
                                let source = match super::super::files::phoenix_pin_read_source(&service, handle) {
                                    Ok(source) => Arc::new(source),
                                    Err(error) => { eprintln!("[DS-REQUEST-REJECT] pin: {error}"); return Err(LIMIT); }
                                };
                                file.pinned = Some(Arc::clone(&source));
                                source
                            };
                            if offset.checked_add(input as u64).is_none() { return Err(LIMIT); }
                            Source::File(pinned, offset)
                        };
                        m.validate_access(destination, output, "write").map_err(ExitReason::MemoryFault)?;
                        if !range_free(&f, destination, output as u64) { return Err(LIMIT); }
                        let request = Transfer { source, destination, input, output, zlib, tag };
                        let lane = f.storage_batch.queues.get_mut(&p).ok_or(LIMIT)?;
                        lane.bytes += request.cost();
                        lane.commands.push_back(Command::Copy(request));
                        if std::env::var_os("XENORA_DS_REQUEST_TRACE").is_some() {
                            eprintln!("[DS-REQUEST] memory={mem} zlib={zlib} offset={offset:#x} input={input} output={output}");
                        }
                        auto(&mut f, m, p, &service)?;
                        Ok(0)
                    }
                    4=>{
                        if lane.commands.len()>=lane.capacity{return Err(LIMIT)}
                        let i=a.r8 as usize;let st=f.storage_batch.statuses.get_mut(&a.rdx).ok_or(LIMIT)?;
                        let entry=st.values.get_mut(i).ok_or(LIMIT)?;if *entry==PENDING{return Err(LIMIT)}
                        st.refs=st.refs.checked_add(1).ok_or(LIMIT)?;*entry=PENDING;
                        f.storage_batch.queues.get_mut(&p).ok_or(LIMIT)?.commands.push_back(Command::Marker(a.rdx,i));auto(&mut f,m,p,&service)?;Ok(0)
                    }
                    6=>{drain(&mut f,m,p,false,&service)?;Ok(0)},
                    7=>{let mut removed=0;lane.commands.retain(|cmd|match cmd{Command::Copy(r) if r.tag&a.rdx==a.r8=>{removed+=r.cost();false},_=>true});lane.bytes-=removed;Ok(0)},
                    12 => {
                        if lane.commands.len() >= lane.capacity {
                            return Err(LIMIT);
                        }
                        let event = retain_event(&service, a.rdx)?;
                        lane.commands.push_back(Command::SetEvent(event));
                        auto(&mut f, m, p, &service)?;
                        Ok(0)
                    }
                    _=>{eprintln!("[DS-BATCH] unsupported queue slot={slot}");Err(LIMIT)}
                }
            });
        }
        let expose = |name: &str| {
            reg.dynamic_trampolines()
                .expose(reg.service_index(PRIVATE, name).expect("storage method"))
        };
        (sn.map(expose), qn.map(expose))
    }
}

#[cfg(test)]
mod phoenix_storage_batch_tests {
    use super::*;
    use crate::{cpu::CpuState, imports::Win64Args};
    #[test]
    fn phoenix_storage_batch_many_queues() {
        let mut reg = ImportRegistry::new();
        register_impl(
            &mut reg,
            true,
            Arc::new(super::super::ServicesState::new(Arc::new(
                super::super::MockClock::new(0),
            ))),
        );

        let mut m = GuestMemory::new();
        let p = m.map_heap_allocation(PROCESS_HEAP, 4096).unwrap();

        let invoke =
            |m: &mut GuestMemory, dll: &str, name: &str, rcx: u64, rdx: u64, r8: u64, r9: u64| {
                let b = reg.binding(dll, name).unwrap();
                (b.handler)(
                    &Win64Args {
                        rcx,
                        rdx,
                        r8,
                        r9,
                        rsp: p + 0x300,
                    },
                    &mut CpuState::new(0, 0),
                    m,
                )
            };

        m.write_bytes(p, &UNKNOWN).unwrap();

        assert_eq!(
            invoke(&mut m, DLL, "DStorageGetFactory", p, p + 64, 0, 0),
            Ok(0)
        );

        let f = m.read_u64(p + 64).unwrap();

        let mut desc = [0u8; 32];
        desc[0..8].copy_from_slice(&1u64.to_le_bytes());
        desc[8..10].copy_from_slice(&8192u16.to_le_bytes());
        desc[24..32].copy_from_slice(&1u64.to_le_bytes());

        m.write_bytes(p + 128, &desc).unwrap();

        let mut queues = Vec::new();

        for _ in 0..64 {
            assert_eq!(
                invoke(&mut m, PRIVATE, "FactorySlot10", f, p + 128, p, p + 80),
                Ok(0)
            );
            let handle = m.read_u64(p + 80).unwrap();
            assert_ne!(handle, 0);
            assert!(!queues.contains(&handle));
            queues.push(handle);
        }

        assert_eq!(
            invoke(&mut m, PRIVATE, "FactorySlot10", f, p + 128, p, p + 80),
            Ok(E_OUTOFMEMORY)
        );

        for handle in queues {
            assert_eq!(
                invoke(&mut m, PRIVATE, "QueueRelease", handle, 0, 0, 0),
                Ok(0)
            );
        }

        assert_eq!(
            invoke(&mut m, PRIVATE, "FactorySlot10", f, p + 128, p, p + 80),
            Ok(0)
        );

        let handle = m.read_u64(p + 80).unwrap();

        assert_eq!(
            invoke(&mut m, PRIVATE, "QueueRelease", handle, 0, 0, 0),
            Ok(0)
        );
    }

    #[test]
    fn guest_queue_query_checks_the_whole_output_and_legacy_file_descriptor() {
        use crate::memory::MemoryPermissions;

        let mut registry = ImportRegistry::new();
        let state = Arc::new(super::super::ServicesState::new(Arc::new(
            super::super::MockClock::new(0),
        )));
        register_impl(&mut registry, true, state);
        let mut memory = GuestMemory::new();
        let base = memory.map_heap_allocation(PROCESS_HEAP, 4096).unwrap();
        let invoke =
            |memory: &mut GuestMemory, module: &str, method: &str, [rcx, rdx, r8, r9]: [u64; 4]| {
                let handler = &registry.binding(module, method).unwrap().handler;
                handler(
                    &Win64Args {
                        rcx,
                        rdx,
                        r8,
                        r9,
                        rsp: base + 0x300,
                    },
                    &mut CpuState::new(0, 0),
                    memory,
                )
            };

        memory.write_bytes(base, &UNKNOWN).unwrap();
        assert_eq!(
            invoke(
                &mut memory,
                DLL,
                "DStorageGetFactory",
                [base, base + 32, 0, 0]
            ),
            Ok(0)
        );
        let factory = memory.read_u64(base + 32).unwrap();
        let descriptor = base + 64;
        memory.write_u16(descriptor + 8, 8).unwrap();
        memory.write_bytes(descriptor + 10, &[1]).unwrap();
        // This would disable auto-submit in a DESC1, but legacy creation does not read it.
        memory.write_u64(descriptor + 24, 1).unwrap();
        assert_eq!(
            invoke(
                &mut memory,
                PRIVATE,
                "FactorySlot3",
                [factory, descriptor, base, base + 40]
            ),
            Ok(0)
        );
        let queue = memory.read_u64(base + 40).unwrap();
        let vtable = memory.read_u64(queue).unwrap();
        assert_eq!(
            invoke(&mut memory, PRIVATE, "QueueQuery1", [queue, queue, 0, 0]),
            Err(LIMIT)
        );
        assert_eq!(memory.read_u64(queue).unwrap(), vtable);

        let guarded = 0x20000;
        memory
            .map_region_with_data(guarded, 16, MemoryPermissions::READ_WRITE, &[0x5a; 16])
            .unwrap();
        memory
            .map_region(guarded + 16, 24, MemoryPermissions::READ_ONLY)
            .unwrap();
        assert!(matches!(
            invoke(&mut memory, PRIVATE, "QueueQuery1", [queue, guarded, 0, 0]),
            Err(ExitReason::MemoryFault(_))
        ));
        let mut prefix = [0; 16];
        memory.read_bytes(guarded, &mut prefix).unwrap();
        assert_eq!(prefix, [0x5a; 16]);

        let output = base + 128;
        assert_eq!(
            invoke(&mut memory, PRIVATE, "QueueQuery1", [queue, output, 0, 0]),
            Ok(0)
        );
        assert_eq!(memory.read_u64(output).unwrap(), 0);
        assert_eq!(memory.read_u16(output + 8).unwrap(), 8);
        assert_eq!(memory.read_u64(output + 24).unwrap(), 0);
        assert_eq!(memory.read_u16(output + 32).unwrap(), 7);
        assert_eq!(memory.read_u16(output + 34).unwrap(), 4);
        assert_eq!(
            invoke(&mut memory, PRIVATE, "QueueRelease", [queue, 0, 0, 0]),
            Ok(0)
        );
    }

    #[test]
    fn phoenix_v2_large_queue_metadata() {
        let state = Arc::new(super::super::ServicesState::new(Arc::new(
            super::super::MockClock::new(0),
        )));
        let mut reg = ImportRegistry::new();
        register_impl(&mut reg, true, state);
        let mut m = GuestMemory::new();
        let p = m.map_heap_allocation(PROCESS_HEAP, 256 * 1024).unwrap();
        let run = |m: &mut GuestMemory, dll: &str, name: &str, args: [u64; 4]| {
            let b = reg.binding(dll, name).unwrap();
            (b.handler)(
                &Win64Args {
                    rcx: args[0],
                    rdx: args[1],
                    r8: args[2],
                    r9: args[3],
                    rsp: p + 0x500,
                },
                &mut CpuState::new(0, 0),
                m,
            )
        };
        m.write_bytes(p, &UNKNOWN).unwrap();
        assert_eq!(
            run(&mut m, DLL, "DStorageGetFactory", [p, p + 64, 0, 0]),
            Ok(0)
        );
        let f = m.read_u64(p + 64).unwrap();
        let mut desc = [0u8; 32];
        desc[..8].copy_from_slice(&1u64.to_le_bytes());
        desc[8..10].copy_from_slice(&4159u16.to_le_bytes());
        desc[24] = 1; // explicit submit: never auto-drain to conceal accounting errors
        m.write_bytes(p + 128, &desc).unwrap();
        assert_eq!(
            run(&mut m, PRIVATE, "FactorySlot10", [f, p + 128, p, p + 80]),
            Ok(0)
        );
        let queue = m.read_u64(p + 80).unwrap();
        let mut req = [0u8; 72];
        for (at, v) in [
            (0, 1u64 << 22),
            (8, p + 0x20000),
            (32, p + 0x10000),
            (56, 7),
        ] {
            req[at..at + 8].copy_from_slice(&v.to_le_bytes());
        }
        req[24..28].copy_from_slice(&65536u32.to_le_bytes());
        req[48..52].copy_from_slice(&65536u32.to_le_bytes());
        m.write_bytes(p + 0x180, &req).unwrap();
        m.write_u32(p + 0x10000, 0x12345678).unwrap();
        for _ in 0..4159 {
            assert_eq!(
                run(
                    &mut m,
                    PRIVATE,
                    "QueueEnqueueRequest",
                    [queue, p + 0x180, 0, 0]
                ),
                Ok(0)
            );
        }
        assert_eq!(m.read_u32(p + 0x20000).unwrap(), 0);
        assert_eq!(
            run(
                &mut m,
                PRIVATE,
                "QueueEnqueueRequest",
                [queue, p + 0x180, 0, 0]
            ),
            Err(LIMIT)
        );
        assert_eq!(
            run(&mut m, PRIVATE, "QueueCancel", [queue, u64::MAX, 7, 0]),
            Ok(0)
        );
        assert_eq!(
            run(
                &mut m,
                PRIVATE,
                "QueueEnqueueRequest",
                [queue, p + 0x180, 0, 0]
            ),
            Ok(0)
        );
        assert_eq!(run(&mut m, PRIVATE, "QueueSubmit", [queue, 0, 0, 0]), Ok(0));
        assert_eq!(m.read_u32(p + 0x20000).unwrap(), 0x12345678);
        assert_eq!(
            run(&mut m, PRIVATE, "QueueRelease", [queue, 0, 0, 0]),
            Ok(0)
        );
    }

    #[cfg(unix)]
    #[test]
    fn phoenix_stream_batch_file_and_zlib() {
        check_file_batch(phoenix_storage_batch::FileWorkerConfig::Inline);
    }

    #[cfg(unix)]
    #[test]
    fn phoenix_stream_parallel_file_and_zlib() {
        check_file_batch(phoenix_storage_batch::FileWorkerConfig::Parallel(2));
    }

    #[cfg(unix)]
    fn check_file_batch(config: phoenix_storage_batch::FileWorkerConfig) {
        let state = Arc::new(super::super::ServicesState::new(Arc::new(
            super::super::MockClock::new(0),
        )));
        let mut reg = ImportRegistry::new();
        register_configured(&mut reg, true, Arc::clone(&state), config);
        let mut m = GuestMemory::new();
        let scratch = m.map_heap_allocation(PROCESS_HEAP, 4096).unwrap();
        let run = |m: &mut GuestMemory, dll: &str, name: &str, args: [u64; 4]| {
            let b = reg.binding(dll, name).unwrap();
            (b.handler)(
                &Win64Args {
                    rcx: args[0],
                    rdx: args[1],
                    r8: args[2],
                    r9: args[3],
                    rsp: scratch + 0x500,
                },
                &mut CpuState::new(0, 0),
                m,
            )
        };
        let plain = b"asset-stream";
        let alternate = b"final-stream";
        let packed = crate::zlib::compress_zlib_stored(plain);
        let name = format!(
            "phoenix-stream-{}-{:?}.rpf",
            std::process::id(),
            std::thread::current().id()
        )
        .replace(['(', ')'], "");
        let path = std::env::temp_dir().join(name);
        let mut bytes = plain.to_vec();
        bytes.extend_from_slice(&packed);
        let alternate_offset = bytes.len() as u64;
        bytes.extend_from_slice(alternate);
        let live_length = bytes.len() as u64;
        // The pinned range remains valid against the file's admitted length.
        // Truncate the backing before submitting to exercise an actual short read.
        bytes.resize(bytes.len() + 32, 0);
        let mut host = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
            .unwrap();
        std::io::Write::write_all(&mut host, &bytes).unwrap();
        let file = std::fs::File::open(&path).unwrap();
        let _ = std::fs::remove_file(&path);
        state.provision_asset_stream("fixture.bin", file).unwrap();
        m.write_bytes(scratch, &UNKNOWN).unwrap();
        assert_eq!(
            run(
                &mut m,
                DLL,
                "DStorageGetFactory",
                [scratch, scratch + 0x40, 0, 0]
            ),
            Ok(0)
        );
        let factory = m.read_u64(scratch + 0x40).unwrap();
        let path: Vec<u8> = "fixture.bin"
            .encode_utf16()
            .chain(std::iter::once(0))
            .flat_map(u16::to_le_bytes)
            .collect();
        m.write_bytes(scratch + 0x80, &path).unwrap();
        assert_eq!(
            run(
                &mut m,
                PRIVATE,
                "FactorySlot4",
                [factory, scratch + 0x80, scratch, scratch + 0x48]
            ),
            Ok(0)
        );
        let file = m.read_u64(scratch + 0x48).unwrap();
        let mut desc = [0u8; 32];
        desc[8..10].copy_from_slice(&8u16.to_le_bytes());
        desc[24] = 1;
        m.write_bytes(scratch + 0x100, &desc).unwrap();
        assert_eq!(
            run(
                &mut m,
                PRIVATE,
                "FactorySlot10",
                [factory, scratch + 0x100, scratch, scratch + 0x50]
            ),
            Ok(0)
        );
        let queue = m.read_u64(scratch + 0x50).unwrap();
        let revoked = m.map_heap_allocation(PROCESS_HEAP, 4096).unwrap();
        let target = |index: u64| scratch + 0x300 + index * 32;
        let requests = [
            (1, plain.len() as u64, packed.len(), target(0)),
            (0, live_length - 2, plain.len(), target(1)),
            (0, 0, plain.len(), target(2)),
            (1, 0, plain.len(), target(3)),
            (1, plain.len() as u64, packed.len(), target(4)),
            (0, alternate_offset, alternate.len(), target(4)),
            (0, 0, plain.len(), revoked),
        ];
        for (options, offset, input_len, destination) in requests {
            m.write_bytes(destination, b"unchanged!!!").unwrap();
            let mut request = [0u8; 72];
            for (at, value) in [(0, options), (8, destination), (32, file), (40, offset)] {
                request[at..at + 8].copy_from_slice(&value.to_le_bytes());
            }
            request[24..28].copy_from_slice(&(plain.len() as u32).to_le_bytes());
            request[48..52].copy_from_slice(&(input_len as u32).to_le_bytes());
            m.write_bytes(scratch + 0x180, &request).unwrap();
            assert_eq!(
                run(
                    &mut m,
                    PRIVATE,
                    "QueueEnqueueRequest",
                    [queue, scratch + 0x180, 0, 0]
                ),
                Ok(0)
            );
        }
        assert!(m.release_heap_allocation(PROCESS_HEAP, revoked));
        host.set_len(live_length).unwrap();
        assert_eq!(m.write_fault, None);
        // Each transfer retains the file even when the guest releases its handle.
        assert_eq!(run(&mut m, PRIVATE, "FileRelease", [file, 0, 0, 0]), Ok(0));
        assert_eq!(run(&mut m, PRIVATE, "QueueSubmit", [queue, 0, 0, 0]), Ok(0));
        let outputs = [plain, b"unchanged!!!", plain, b"unchanged!!!", alternate];
        for (index, expected) in outputs.iter().enumerate() {
            let mut actual = [0; 12];
            m.read_bytes(target(index as u64), &mut actual).unwrap();
            assert_eq!(&actual, *expected);
        }
        assert_eq!(m.write_fault, None);

        // A failed command in an earlier submit is reported to one marker only.
        m.write_u64(scratch + 0x500 + 40, scratch + 0x58).unwrap();
        assert_eq!(
            run(&mut m, PRIVATE, "FactorySlot5", [factory, 2, 0, scratch]),
            Ok(0)
        );
        let status = m.read_u64(scratch + 0x58).unwrap();
        let event = Arc::new(Mutex::new(super::super::events::Waitable::Event {
            manual_reset: true,
            signaled: false,
        }));
        state.objects.lock().unwrap().handles.insert(
            0xfffc,
            super::super::GuestObject::Waitable {
                state: Arc::clone(&event),
                access: super::super::events::EVENT_MODIFY_STATE,
            },
        );
        assert_eq!(
            run(&mut m, PRIVATE, "QueueSetEvent", [queue, 0xfffc, 0, 0]),
            Ok(0)
        );
        for index in 0..2 {
            assert_eq!(
                run(
                    &mut m,
                    PRIVATE,
                    "QueueEnqueueStatus",
                    [queue, status, index, 0]
                ),
                Ok(0)
            );
            assert_eq!(
                run(&mut m, PRIVATE, "StatusIsComplete", [status, index, 0, 0]),
                Ok(0)
            );
        }
        assert_eq!(run(&mut m, PRIVATE, "QueueSubmit", [queue, 0, 0, 0]), Ok(0));
        assert!(matches!(
            &*event.lock().unwrap(),
            super::super::events::Waitable::Event { signaled: true, .. }
        ));
        for (index, expected) in [(0, 0x80004005), (1, 0)] {
            assert_eq!(
                run(&mut m, PRIVATE, "StatusIsComplete", [status, index, 0, 0]),
                Ok(1)
            );
            assert_eq!(
                run(&mut m, PRIVATE, "StatusGetHResult", [status, index, 0, 0]),
                Ok(expected)
            );
        }
        assert_eq!(
            run(&mut m, PRIVATE, "StatusRelease", [status, 0, 0, 0]),
            Ok(0)
        );
        assert_eq!(
            run(&mut m, PRIVATE, "QueueRelease", [queue, 0, 0, 0]),
            Ok(0)
        );
    }

    #[test]
    fn phoenix_storage_batch_set_event_retains_object_and_obeys_queue_lifetime() {
        use super::super::events::{EVENT_MODIFY_STATE, Waitable};
        use super::super::{GuestObject, MockClock, ServicesState};

        let service = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
        let mut registry = ImportRegistry::new();
        register_impl(&mut registry, true, Arc::clone(&service));
        let mut memory = GuestMemory::new();
        let base = memory.map_heap_allocation(PROCESS_HEAP, 4096).unwrap();
        let invoke = |m: &mut GuestMemory, dll: &str, name: &str, [rcx, rdx, r8, r9]: [u64; 4]| {
            let handler = &registry.binding(dll, name).unwrap().handler;
            handler(
                &Win64Args {
                    rcx,
                    rdx,
                    r8,
                    r9,
                    rsp: base + 0x300,
                },
                &mut CpuState::new(0, 0),
                m,
            )
        };
        let queue_method = |m: &mut GuestMemory, name: &str, queue, arg| {
            invoke(m, PRIVATE, name, [queue, arg, 0, 0])
        };
        memory.write_bytes(base, &UNKNOWN).unwrap();
        assert_eq!(
            invoke(
                &mut memory,
                DLL,
                "DStorageGetFactory",
                [base, base + 0x40, 0, 0]
            ),
            Ok(0)
        );
        let factory = memory.read_u64(base + 0x40).unwrap();
        let make_queue = |m: &mut GuestMemory, capacity: u16, options: u64| {
            let mut desc = [0; 32];
            desc[..8].copy_from_slice(&1u64.to_le_bytes());
            desc[8..10].copy_from_slice(&capacity.to_le_bytes());
            desc[24..].copy_from_slice(&options.to_le_bytes());
            m.write_bytes(base + 0x80, &desc).unwrap();
            assert_eq!(
                invoke(
                    m,
                    PRIVATE,
                    "FactorySlot10",
                    [factory, base + 0x80, base, base + 0x50]
                ),
                Ok(0)
            );
            m.read_u64(base + 0x50).unwrap()
        };
        let insert = |handle, state, access| {
            service
                .objects
                .lock()
                .unwrap()
                .handles
                .insert(handle, GuestObject::Waitable { state, access });
        };
        let new_event = || {
            Arc::new(Mutex::new(Waitable::Event {
                manual_reset: false,
                signaled: false,
            }))
        };
        let signaled = |state: &Mutex<Waitable>| {
            matches!(
                &*state.lock().unwrap(),
                Waitable::Event { signaled: true, .. }
            )
        };

        let queue = make_queue(&mut memory, 1, 1);
        let original = new_event();
        let replacement = new_event();
        let rightless = new_event();
        insert(40, Arc::clone(&original), EVENT_MODIFY_STATE);
        insert(44, Arc::clone(&rightless), 0);
        insert(
            48,
            Arc::new(Mutex::new(Waitable::Thread {
                id: 7,
                exit_code: None,
                start_address: 0,
            })),
            EVENT_MODIFY_STATE,
        );
        for invalid in [0, 44, 48, 52] {
            assert_eq!(
                queue_method(&mut memory, "QueueSetEvent", queue, invalid),
                Err(LIMIT)
            );
        }
        assert_eq!(queue_method(&mut memory, "QueueSetEvent", queue, 40), Ok(0));
        assert_eq!(
            queue_method(&mut memory, "QueueSetEvent", queue, 40),
            Err(LIMIT)
        );
        assert!(!signaled(&original));
        service.objects.lock().unwrap().handles.remove(&40);
        insert(40, Arc::clone(&replacement), EVENT_MODIFY_STATE);
        assert_eq!(queue_method(&mut memory, "QueueCancel", queue, 0), Ok(0));
        assert_eq!(queue_method(&mut memory, "QueueSubmit", queue, 0), Ok(0));
        assert!(signaled(&original));
        assert!(!signaled(&replacement));
        assert!(!signaled(&rightless));
        assert_eq!(queue_method(&mut memory, "QueueSetEvent", queue, 40), Ok(0));
        assert_eq!(queue_method(&mut memory, "QueueClose", queue, 0), Ok(0));
        assert_eq!(
            queue_method(&mut memory, "QueueSetEvent", queue, 40),
            Err(LIMIT)
        );
        assert_eq!(queue_method(&mut memory, "QueueRelease", queue, 0), Ok(0));
        assert!(!signaled(&replacement));

        let queue = make_queue(&mut memory, 1, 1);
        assert_eq!(queue_method(&mut memory, "QueueSetEvent", queue, 40), Ok(0));
        assert_eq!(queue_method(&mut memory, "QueueRelease", queue, 0), Ok(0));
        assert!(!signaled(&replacement));

        let queue = make_queue(&mut memory, 2, 0);
        assert_eq!(queue_method(&mut memory, "QueueSetEvent", queue, 40), Ok(0));
        assert!(signaled(&replacement));
        assert_eq!(queue_method(&mut memory, "QueueRelease", queue, 0), Ok(0));
    }

    #[test]
    fn phoenix_storage_batch_copy_and_status() {
        let mut reg = ImportRegistry::new();
        register_impl(
            &mut reg,
            true,
            Arc::new(super::super::ServicesState::new(Arc::new(
                super::super::MockClock::new(0),
            ))),
        );
        let mut m = GuestMemory::new();
        let p = m.map_heap_allocation(PROCESS_HEAP, 4096).unwrap();
        let invoke =
            |m: &mut GuestMemory, dll: &str, name: &str, rcx: u64, rdx: u64, r8: u64, r9: u64| {
                let b = reg.binding(dll, name).unwrap();
                (b.handler)(
                    &Win64Args {
                        rcx,
                        rdx,
                        r8,
                        r9,
                        rsp: p + 0x300,
                    },
                    &mut CpuState::new(0, 0),
                    m,
                )
            };
        m.write_bytes(p, &UNKNOWN).unwrap();
        assert_eq!(
            invoke(&mut m, DLL, "DStorageGetFactory", p, p + 0x40, 0, 0),
            Ok(0)
        );
        let f = m.read_u64(p + 0x40).unwrap();
        m.write_u64(p + 0x300 + 40, p + 0x48).unwrap();
        assert_eq!(invoke(&mut m, PRIVATE, "FactorySlot5", f, 1, 0, p), Ok(0));
        let a = m.read_u64(p + 0x48).unwrap();
        let mut desc = [0u8; 32];
        desc[..8].copy_from_slice(&1u64.to_le_bytes());
        desc[8..10].copy_from_slice(&4u16.to_le_bytes());
        desc[24..].copy_from_slice(&1u64.to_le_bytes());
        m.write_bytes(p + 0x80, &desc).unwrap();
        assert_eq!(
            invoke(&mut m, PRIVATE, "FactorySlot10", f, p + 0x80, p, p + 0x50),
            Ok(0)
        );
        let q = m.read_u64(p + 0x50).unwrap();
        m.write_bytes(p + 0x200, b"test").unwrap();
        let mut req = [0u8; 72];
        for (at, v) in [(0, 1u64 << 22), (8, p + 0x210), (32, p + 0x200)] {
            req[at..at + 8].copy_from_slice(&v.to_le_bytes());
        }
        req[24..28].copy_from_slice(&4u32.to_le_bytes());
        req[48..52].copy_from_slice(&4u32.to_le_bytes());
        m.write_bytes(p + 0x100, &req).unwrap();
        assert_eq!(
            invoke(&mut m, PRIVATE, "QueueEnqueueRequest", q, p + 0x100, 0, 0),
            Ok(0)
        );
        assert_eq!(
            invoke(&mut m, PRIVATE, "QueueEnqueueStatus", q, a, 0, 0),
            Ok(0)
        );
        assert_eq!(
            invoke(&mut m, PRIVATE, "StatusIsComplete", a, 0, 0, 0),
            Ok(0)
        );
        assert_eq!(
            invoke(&mut m, PRIVATE, "StatusGetHResult", a, 0, 0, 0),
            Ok(0x8000000a)
        );
        assert_eq!(m.read_u32(p + 0x210).unwrap(), 0);
        assert_eq!(invoke(&mut m, PRIVATE, "QueueSubmit", q, 0, 0, 0), Ok(0));
        assert_eq!(m.read_u32(p + 0x210).unwrap(), u32::from_le_bytes(*b"test"));
        assert_eq!(
            invoke(&mut m, PRIVATE, "StatusIsComplete", a, 0, 0, 0),
            Ok(1)
        );
        assert_eq!(
            invoke(&mut m, PRIVATE, "StatusGetHResult", a, 0, 0, 0),
            Ok(0)
        );
        // A canceled copy must not write bytes or poison the next marker.
        m.write_u64(p + 0x100 + 56, 9).unwrap();
        m.write_u32(p + 0x210, 0).unwrap();
        assert_eq!(
            invoke(&mut m, PRIVATE, "QueueEnqueueRequest", q, p + 0x100, 0, 0),
            Ok(0)
        );
        assert_eq!(
            invoke(&mut m, PRIVATE, "QueueCancel", q, u64::MAX, 9, 0),
            Ok(0)
        );
        assert_eq!(
            invoke(&mut m, PRIVATE, "QueueEnqueueStatus", q, a, 0, 0),
            Ok(0)
        );
        assert_eq!(invoke(&mut m, PRIVATE, "QueueSubmit", q, 0, 0, 0), Ok(0));
        assert_eq!(m.read_u32(p + 0x210).unwrap(), 0);
        assert_eq!(
            invoke(&mut m, PRIVATE, "StatusGetHResult", a, 0, 0, 0),
            Ok(0)
        );
        // Closing with a pending marker publishes cancellation, not success.
        assert_eq!(
            invoke(&mut m, PRIVATE, "QueueEnqueueStatus", q, a, 0, 0),
            Ok(0)
        );
        assert_eq!(invoke(&mut m, PRIVATE, "QueueClose", q, 0, 0, 0), Ok(0));
        assert_eq!(
            invoke(&mut m, PRIVATE, "StatusGetHResult", a, 0, 0, 0),
            Ok(0x80004004)
        );
        assert_eq!(invoke(&mut m, PRIVATE, "QueueRelease", q, 0, 0, 0), Ok(0));
        assert_eq!(invoke(&mut m, PRIVATE, "StatusRelease", a, 0, 0, 0), Ok(0));
    }
}
