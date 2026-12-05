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
const CIV_FACTORY: [u8; 16] = [0x11, 0x9d, 0x95, 0x62, 0x5f, 0xd4, 0x84, 0x48,
    0xa0, 0xa3, 0xf7, 0x86, 0x2e, 0xa2, 0x43, 0xae];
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
    if ![0, 16*CIV_MIB, 20*CIV_MIB, 24*CIV_MIB, 28*CIV_MIB, CIV_DEFAULT].contains(&size) {
        return CIV_INVALIDARG;
    }
    if f.staging.len() == size { return 0; }
    let mut next = Vec::new();
    if next.try_reserve_exact(size).is_err() { return E_OUTOFMEMORY; }
    next.resize(size, 0u8);
    f.staging = next;
    0
}

// PHOENIX CVII: synthetic file adapter. No access to host paths.
const CVII_FILE: [u8;16] = [0x9f,0x4f,0x70,0x43,0xc6,0x27,0x9f,0x4a,0x88,0x15,0xd1,0x65,0x27,0x89,0x4d,0xf4];
const CVII_HANDLE: u64 = u64::MAX;
const CVII_FILE_SPAN: usize = 48;
struct CviiFile {
    refs: u32,
    handle: Option<u64>,
    path: Vec<u8>,
}
fn cvii_path(m: &GuestMemory, p: u64) -> Result<Option<Vec<u8>>, ExitReason> {
    if p == 0 { return Ok(None); }
    let mut units = Vec::new();
    for i in 0..260u64 {
        let address = p.checked_add(i*2).ok_or(LIMIT)?;
        let u = m.read_u16(address).map_err(ExitReason::MemoryFault)?;
        if u == 0 {
            let Ok(s) = String::from_utf16(&units) else { return Ok(None); };
            // This first slice serves existing ordinary root snapshots only.
            // No devices, arbitrary host paths, parent traversal or creation.
            let lower = s.replace('/', "\\").to_ascii_lowercase();
            let key = lower.strip_prefix("c:\\").or_else(|| lower.strip_prefix("g:\\")).unwrap_or(&lower);
            if key.is_empty() || key.starts_with('.') || !key.ends_with(".rpf") ||
                !key.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b)) { return Ok(None); }
            return Ok(Some(format!("c:\\{key}").encode_utf16().chain(std::iter::once(0)).flat_map(u16::to_le_bytes).collect()));
        }
        units.push(u);
    }
    Ok(None)
}
fn cvii_open(state: &super::ServicesState, teb:u64, m:&mut GuestMemory, path:&[u8]) -> Result<u64,ExitReason> {
    let scratch = m.map_heap_allocation(PROCESS_HEAP,path.len()).map_err(|_| LIMIT)?;
    let result = (|| {
        m.write_bytes(scratch,path).map_err(ExitReason::MemoryFault)?;
        super::files::create_file_typed(state,teb,m,scratch,0x80000000,1,0,3,0x80,0,false)
    })();
    m.release_heap_allocation(PROCESS_HEAP,scratch);
    result
}
fn cvii_close(state:&super::ServicesState, handle:u64) {
    let mut objects=state.objects.lock().expect("guest object state");
    if let Some(super::GuestObject::File(file))=objects.handles.remove(&handle) {
        if let Some(ranges)=objects.locks.get_mut(&file.path) {
            ranges.retain(|&(owner,..)|owner!=handle);
            if ranges.is_empty() { objects.locks.remove(&file.path); }
        }
    }
}
fn cvii_output(m:&GuestMemory,f:&Factory,out:u64)->Result<(),ExitReason>{
    output(m,out,f)?;
    if f.files.keys().any(|&p|out<p.saturating_add(CVII_FILE_SPAN as u64) && out.saturating_add(8)>p) {return Err(LIMIT);}
    Ok(())
}
fn cvii_register(registry:&mut ImportRegistry, factory:&Arc<Mutex<Factory>>, state:&Arc<super::ServicesState>) -> [u64;5] {
    let shared=Arc::clone(factory);
    registry.register_with_status(PRIVATE,"FileQueryInterface",ServiceStatus::Partial,move |a,_,m|{
        let mut f=shared.lock().expect("storage factory");
        if !f.files.contains_key(&a.rcx) {return Err(LIMIT);}
        if a.r8==0 {return Ok(E_POINTER);}
        let requested=if a.rdx==0 {None} else {Some(iid(m,a.rdx)?)};
        cvii_output(m,&f,a.r8)?;
        m.write_u64(a.r8,0).map_err(ExitReason::MemoryFault)?;
        if requested.is_none(){return Ok(E_POINTER);}
        if requested!=Some(UNKNOWN) && requested!=Some(CVII_FILE){return Ok(E_NOINTERFACE);}
        let file=f.files.get_mut(&a.rcx).ok_or(LIMIT)?;
        file.refs=file.refs.checked_add(1).ok_or(LIMIT)?;
        m.write_u64(a.r8,a.rcx).map_err(ExitReason::MemoryFault)?;
        Ok(0)
    });
    let shared=Arc::clone(factory);
    registry.register_with_status(PRIVATE,"FileAddRef",ServiceStatus::Partial,move |a,_,_|{
        let mut f=shared.lock().expect("storage factory");
        let file=f.files.get_mut(&a.rcx).ok_or(LIMIT)?;
        file.refs=file.refs.checked_add(1).ok_or(LIMIT)?;
        Ok(u64::from(file.refs))
    });
    let shared=Arc::clone(factory); let service=Arc::clone(state);
    registry.register_with_status(PRIVATE,"FileRelease",ServiceStatus::Partial,move |a,_,m|{
        let mut f=shared.lock().expect("storage factory");
        let file=f.files.get_mut(&a.rcx).ok_or(LIMIT)?;
        file.refs=file.refs.checked_sub(1).ok_or(LIMIT)?;
        let refs=file.refs;
        if refs==0 {
            let file=f.files.remove(&a.rcx).ok_or(LIMIT)?;
            if let Some(h)=file.handle {cvii_close(&service,h);}
            m.release_heap_allocation(PROCESS_HEAP,a.rcx);
        }
        Ok(u64::from(refs))
    });
    let shared=Arc::clone(factory); let service=Arc::clone(state);
    registry.register_with_status(PRIVATE,"FileClose",ServiceStatus::Partial,move |a,_,_|{
        let mut f=shared.lock().expect("storage factory");
        let file=f.files.get_mut(&a.rcx).ok_or(LIMIT)?;
        if let Some(h)=file.handle.take(){cvii_close(&service,h);}
        eprintln!("[phoenix-cvii] FileClose object={:#x}",a.rcx);
        Ok(0)
    });
    let shared=Arc::clone(factory); let service=Arc::clone(state);
    registry.register_with_status(PRIVATE,"FileGetHandle",ServiceStatus::Partial,move |a,cpu,m|{
        let f=shared.lock().expect("storage factory");
        let file=f.files.get(&a.rcx).ok_or(LIMIT)?;
        if file.handle.is_none(){return Ok(CVII_HANDLE);}
        let handle=cvii_open(&service,cpu.gs_base,m,&file.path)?;
        eprintln!("[phoenix-cvii] FileGetHandle object={:#x} handle={:#x}",a.rcx,handle);
        Ok(handle)
    });
    ["FileQueryInterface","FileAddRef","FileRelease","FileClose","FileGetHandle"].map(|name|registry.dynamic_trampolines().expose(registry.service_index(PRIVATE,name).expect("file method")))
}

#[derive(Default)]
struct Factory {
    address: u64,
    refs: u32,
    span: u64,
    staging: Vec<u8>,
    files: std::collections::BTreeMap<u64,CviiFile>,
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
    if object != 0 && address < object.saturating_add(f.span) && address.saturating_add(8) > object {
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
    let enabled = std::env::var_os("XENORA_DSTORAGE_FACTORY_X").as_deref() == Some(std::ffi::OsStr::new("1"));
    register_impl(registry, enabled, Arc::clone(state));
}

fn register_impl(registry: &mut ImportRegistry, enabled: bool, state: Arc<super::ServicesState>) {
    let factory = Arc::new(Mutex::new(Factory::default()));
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
        // Slots 3, 5--7 are deliberately not claimed. Refuse rather than invent
        // queue/file ABI contracts. Slot 8 is the observed size setter.
        for (slot, name) in ["FactorySlot3", "FactorySlot4", "FactorySlot5",
            "FactorySlot6", "FactorySlot7"].into_iter().enumerate() {
            if slot == 1 {
                let shared=Arc::clone(&factory); let service=Arc::clone(&state);
                registry.register_with_status(PRIVATE,name,ServiceStatus::Partial,move |a,cpu,m|{
                    let mut f=shared.lock().expect("storage factory");
                    live(&f,a.rcx)?;
                    if a.r9==0 {return Ok(E_POINTER);}
                    let requested=if a.r8==0 {None} else {Some(iid(m,a.r8)?)};
                    let path=cvii_path(m,a.rdx)?;
                    cvii_output(m,&f,a.r9)?;
                    m.write_u64(a.r9,0).map_err(ExitReason::MemoryFault)?;
                    if requested.is_none() || a.rdx==0 {return Ok(E_POINTER);}
                    if requested!=Some(CVII_FILE) && requested!=Some(UNKNOWN){return Ok(E_NOINTERFACE);}
                    let Some(path)=path else {return Ok(CIV_INVALIDARG);};
                    if f.files.len()>=64{return Ok(E_OUTOFMEMORY);}
                    let h=cvii_open(&service,cpu.gs_base,m,&path)?;
                    if h==CVII_HANDLE {
                        let code=service.last_error(cpu.gs_base);
                        return Ok(0x80070000 | u64::from(if code==0 {2} else {code & 0xffff}));
                    }
                    let address=match m.map_heap_allocation(PROCESS_HEAP,CVII_FILE_SPAN){Ok(p)=>p,Err(_)=>{cvii_close(&service,h);return Ok(E_OUTOFMEMORY);}};
                    let mut bytes=[0u8;CVII_FILE_SPAN];
                    bytes[..8].copy_from_slice(&(address+8).to_le_bytes());
                    for (chunk,entry) in bytes[8..].chunks_exact_mut(8).zip(file_entries){chunk.copy_from_slice(&entry.to_le_bytes());}
                    if let Err(e)=m.write_bytes(address,&bytes){cvii_close(&service,h);m.release_heap_allocation(PROCESS_HEAP,address);return Err(ExitReason::MemoryFault(e));}
                    if let Err(e)=m.write_u64(a.r9,address){cvii_close(&service,h);m.release_heap_allocation(PROCESS_HEAP,address);return Err(ExitReason::MemoryFault(e));}
                    f.files.insert(address,CviiFile{refs:1,handle:Some(h),path});
                    eprintln!("[phoenix-cvii] OpenFile object={:#x} handle={:#x} refs=1",address,h);
                    Ok(0)
                });
                entries.push(registry.dynamic_trampolines().expose(registry.service_index(PRIVATE,name).expect("OpenFile slot")));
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
            entries.push(registry.dynamic_trampolines().expose(
                registry.service_index(PRIVATE, name).expect("factory slot")));
        }
        let shared = Arc::clone(&factory);
        registry.register_with_status(PRIVATE, "SetStagingBufferSize", ServiceStatus::Partial,
            move |a, _, _| {
                let mut f = shared.lock().expect("storage factory");
                live(&f, a.rcx)?;
                let answer = if f.files.is_empty() { civ_staging(&mut f, a.rdx as u32) } else { CIV_INVALIDARG };
                eprintln!("[civ-dstorage] staging requested={:#x} current={:#x} hr={:#x}", a.rdx as u32, f.staging.len(), answer);
                Ok(answer)
            });
        entries.push(registry.dynamic_trampolines().expose(
            registry.service_index(PRIVATE, "SetStagingBufferSize").expect("factory staging slot")));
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
                for (slot, entry) in bytes[8..].as_chunks_mut::<8>().0.iter_mut().zip(entries.iter().copied()) {
                    slot.copy_from_slice(&entry.to_le_bytes());
                }
                if let Err(e) = m.write_bytes(address, &bytes) {
                    m.release_heap_allocation(PROCESS_HEAP, address);
                    return Err(ExitReason::MemoryFault(e));
                }
                if enabled {
                    let hr = civ_staging(&mut f, CIV_DEFAULT as u32);
                    if hr != 0 { m.release_heap_allocation(PROCESS_HEAP, address); return Ok(hr); }
                }
                f.span = span as u64;
                f.address = address;
            }
            addref(&mut f)?;
            m.write_u64(a.rdx, f.address)
                .map_err(ExitReason::MemoryFault)?;
            if enabled { eprintln!("[civ-dstorage] factory={:#x} refs={} staging={:#x} slots={}", f.address, f.refs, f.staging.len(), entries.len()); }
            Ok(0)
        },
    );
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
    fn call(reg: &ImportRegistry, m: &mut GuestMemory, dll: &str, symbol: &str,
        rcx: u64, rdx: u64, r8: u64) -> Result<u64, ExitReason> {
        let binding = reg.binding(dll, symbol).expect("registered");
        (binding.handler)(&Win64Args {rcx,rdx,r8,r9:0,rsp:0}, &mut CpuState::new(0,0), m)
    }
    #[test]
    fn cvii_open_file_lifetime() {
        let state=Arc::new(super::super::ServicesState::new(Arc::new(super::super::MockClock::new(0))));
        state.provision_asset_snapshot("sample.rpf",b"authored test bytes").unwrap();
        let mut reg=ImportRegistry::new();
        register_impl(&mut reg,true,Arc::clone(&state));
        let mut m=GuestMemory::new();
        let scratch=m.map_heap_allocation(PROCESS_HEAP,256).unwrap();
        let out=scratch+32;
        m.write_bytes(scratch,&CIV_FACTORY).unwrap();
        assert_eq!(call(&reg,&mut m,DLL,"DStorageGetFactory",scratch,out,0),Ok(0));
        let factory=m.read_u64(out).unwrap();
        m.write_bytes(scratch,&CVII_FILE).unwrap();
        let path:Vec<u8>="G:/sample.rpf\0".encode_utf16().flat_map(u16::to_le_bytes).collect();
        m.write_bytes(scratch+64,&path).unwrap();
        let open=reg.binding(PRIVATE,"FactorySlot4").unwrap();
        let args=Win64Args{rcx:factory,rdx:scratch+64,r8:scratch,r9:out,rsp:0};
        assert_eq!((open.handler)(&args,&mut CpuState::new(0,0),&mut m),Ok(0));
        let file=m.read_u64(out).unwrap();
        assert_ne!(file,0);
        let h=call(&reg,&mut m,PRIVATE,"FileGetHandle",file,0,0).unwrap();
        assert_ne!(h,CVII_HANDLE);
        assert!(state.objects.lock().unwrap().handles.contains_key(&h));
        cvii_close(&state,h);
        assert_eq!(call(&reg,&mut m,PRIVATE,"FileAddRef",file,0,0),Ok(2));
        assert_eq!(call(&reg,&mut m,PRIVATE,"SetStagingBufferSize",factory,0,0),Ok(CIV_INVALIDARG));
        assert_eq!(call(&reg,&mut m,PRIVATE,"FileClose",file,0,0),Ok(0));
        assert_eq!(call(&reg,&mut m,PRIVATE,"FileGetHandle",file,0,0),Ok(CVII_HANDLE));
        assert_eq!(call(&reg,&mut m,PRIVATE,"FileRelease",file,0,0),Ok(1));
        assert_eq!(call(&reg,&mut m,PRIVATE,"FileRelease",file,0,0),Ok(0));
        assert_eq!(call(&reg,&mut m,PRIVATE,"FileAddRef",file,0,0),Err(LIMIT));
        m.write_bytes(scratch,&[0xff;16]).unwrap();
        assert_eq!((open.handler)(&args,&mut CpuState::new(0,0),&mut m),Ok(E_NOINTERFACE));
        assert_eq!(m.read_u64(out).unwrap(),0);
    }
    #[test]
    fn civ_staging_sizes_and_rejections() {
        let mut f = Factory::default();
        assert_eq!(civ_staging(&mut f, CIV_DEFAULT as u32),0);
        assert_eq!(f.staging.len(),CIV_DEFAULT);
        assert_eq!(civ_staging(&mut f, 1), CIV_INVALIDARG);
        assert_eq!(f.staging.len(),CIV_DEFAULT);
        assert_eq!(civ_staging(&mut f, (16*CIV_MIB) as u32),0);
        assert_eq!(f.staging.len(),16*CIV_MIB);
        assert_eq!(civ_staging(&mut f,0),0);
        assert!(f.staging.is_empty());
    }
    #[test]
    fn civ_factory_identity_and_vtable() {
        for enabled in [false,true] {
            let mut reg = ImportRegistry::new();
            register_impl(&mut reg,enabled,Arc::new(super::super::ServicesState::new(Arc::new(super::super::MockClock::new(0)))));
            let mut m = GuestMemory::new();
            let scratch = m.map_heap_allocation(PROCESS_HEAP,64).unwrap();
            m.write_bytes(scratch,&CIV_FACTORY).unwrap();
            let out=scratch+32;
            let hr=call(&reg,&mut m,DLL,"DStorageGetFactory",scratch,out,0).unwrap();
            if !enabled { assert_eq!(hr,E_NOINTERFACE); assert_eq!(m.read_u64(out).unwrap(),0); continue; }
            assert_eq!(hr,0);
            let object=m.read_u64(out).unwrap();
            let table=m.read_u64(object).unwrap();
            for slot in 0..9 { assert_ne!(m.read_u64(table+slot*8).unwrap(),0); }
            assert_eq!(call(&reg,&mut m,PRIVATE,"SetStagingBufferSize",object,CIV_DEFAULT as u64,0),Ok(0));
            assert_eq!(call(&reg,&mut m,PRIVATE,"FactorySlot3",object,0,0),Err(LIMIT));
            assert_eq!(call(&reg,&mut m,PRIVATE,"StorageQueryInterface",object,scratch,out),Ok(0));
            assert_eq!(m.read_u64(out).unwrap(),object);
            m.write_bytes(scratch,&[0xff;16]).unwrap();
            assert_eq!(call(&reg,&mut m,DLL,"DStorageGetFactory",scratch,out,0),Ok(E_NOINTERFACE));
            assert_eq!(m.read_u64(out).unwrap(),0);
            assert_eq!(call(&reg,&mut m,PRIVATE,"StorageRelease",object,0,0),Ok(1));
            assert_eq!(call(&reg,&mut m,PRIVATE,"StorageRelease",object,0,0),Ok(0));
            assert_eq!(call(&reg,&mut m,PRIVATE,"SetStagingBufferSize",object,0,0),Err(LIMIT));
        }
    }
}
