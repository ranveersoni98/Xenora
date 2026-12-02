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

#[derive(Default)]
struct Factory {
    address: u64,
    refs: u32,
}
fn iid(memory: &GuestMemory, p: u64) -> Result<[u8; 16], ExitReason> {
    let mut value = [0; 16];
    memory
        .read_bytes(p, &mut value)
        .map_err(ExitReason::MemoryFault)?;
    Ok(value)
}
fn output(memory: &GuestMemory, address: u64, object: u64) -> Result<(), ExitReason> {
    if object != 0 && address < object.saturating_add(32) && address.saturating_add(8) > object {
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
pub(super) fn register(registry: &mut ImportRegistry) {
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
            output(m, a.r8, f.address)?;
            m.write_u64(a.r8, 0).map_err(ExitReason::MemoryFault)?;
            if requested.is_none() {
                return Ok(E_POINTER);
            }
            if requested != Some(UNKNOWN) {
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
            output(m, a.rdx, f.address)?;
            m.write_u64(a.rdx, 0).map_err(ExitReason::MemoryFault)?;
            if requested.is_none() {
                return Ok(E_POINTER);
            }
            if requested != Some(UNKNOWN) {
                return Ok(E_NOINTERFACE);
            }
            if f.address == 0 {
                let address = match m.map_heap_allocation(PROCESS_HEAP, 32) {
                    Ok(p) => p,
                    Err(_) => return Ok(E_OUTOFMEMORY),
                };
                let mut bytes = [0; 32];
                bytes[..8].copy_from_slice(&(address + 8).to_le_bytes());
                for (slot, entry) in bytes[8..].as_chunks_mut::<8>().0.iter_mut().zip(entries) {
                    slot.copy_from_slice(&entry.to_le_bytes());
                }
                if let Err(e) = m.write_bytes(address, &bytes) {
                    m.release_heap_allocation(PROCESS_HEAP, address);
                    return Err(ExitReason::MemoryFault(e));
                }
                f.address = address;
            }
            addref(&mut f)?;
            m.write_u64(a.rdx, f.address)
                .map_err(ExitReason::MemoryFault)?;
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
