// SPDX-License-Identifier: GPL-3.0-or-later
//! Bink worker lifecycle, independent of compressed-packet playback.
//! Native-name experimental subset; no decoder or custom affinity contract.
use crate::imports::{ImportRegistry, ServiceStatus};
use crate::tasks::{QOS_CLASS_BACKGROUND, apply_host_qos};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, mpsc};
use std::thread::{self, JoinHandle};

const DLL: &str = "Bink2Scarlett.dll";
const MAX_WORKERS: usize = 16;
struct Worker {
    stop: Option<mpsc::Sender<()>>,
    thread: Option<JoinHandle<()>>,
}
impl Worker {
    fn request_stop(&mut self) {
        if let Some(tx) = self.stop.take() {
            let _ = tx.send(());
        }
    }
    fn join(&mut self) -> bool {
        self.request_stop();
        self.thread.take().is_none_or(|t| t.join().is_ok())
    }
}
impl Drop for Worker {
    fn drop(&mut self) {
        self.join();
    }
}
#[derive(Default)]
struct Pool {
    workers: BTreeMap<u32, Worker>,
}
impl Pool {
    fn start(&mut self, id: u32, param: u64) -> bool {
        if param != 0
            || id > i32::MAX as u32
            || self.workers.len() >= MAX_WORKERS
            || self.workers.contains_key(&id)
        {
            return false;
        }
        let (tx, rx) = mpsc::channel();
        let Ok(thread) = thread::Builder::new()
            .name(format!("xenora-bink-{id}"))
            .spawn(move || {
                // Parked lifecycle thread: it only waits for a stop request,
                // so BACKGROUND keeps idle workers off performance cores.
                apply_host_qos(QOS_CLASS_BACKGROUND);
                let _ = rx.recv();
            })
        else {
            return false;
        };
        self.workers.insert(
            id,
            Worker {
                stop: Some(tx),
                thread: Some(thread),
            },
        );
        true
    }
    fn request(&mut self, id: u32) -> bool {
        let Some(w) = self.workers.get_mut(&id) else {
            return false;
        };
        w.request_stop();
        true
    }
    fn wait(&mut self, id: u32) -> bool {
        if self.workers.get(&id).is_none_or(|w| w.stop.is_some()) {
            return false;
        }
        self.workers.remove(&id).is_some_and(|mut w| w.join())
    }
    fn clear(&mut self) {
        for w in self.workers.values_mut() {
            w.request_stop();
        }
        self.workers.clear();
    }
}
impl Drop for Pool {
    fn drop(&mut self) {
        self.clear();
    }
}

fn worker_ids(m: &crate::memory::GuestMemory, p: u64, n: u64) -> Option<Vec<u32>> {
    let n = usize::try_from(n).ok()?;
    if p == 0 || n == 0 || n > MAX_WORKERS {
        return None;
    }
    p.checked_add((n * 4) as u64)?;
    // One validated bulk read of the whole id array (at most
    // MAX_WORKERS entries) instead of a resolver walk per element.
    // A span that is only partly mapped fails whole here, exactly as
    // the per-element reads failed when reaching the unmapped part.
    let mut b = [0u8; MAX_WORKERS * 4];
    m.read_bytes(p, &mut b[..n * 4]).ok()?;
    let mut ids = Vec::with_capacity(n);
    for chunk in b[..n * 4].as_chunks::<4>().0 {
        let id = u32::from_le_bytes(*chunk);
        if ids.contains(&id) {
            return None;
        }
        ids.push(id);
    }
    Some(ids)
}
impl Pool {
    fn batch(&mut self, ids: &[u32], wait: bool) -> bool {
        if ids.is_empty()
            || ids.len() > MAX_WORKERS
            || ids.iter().enumerate().any(|(i, id)| {
                ids[..i].contains(id)
                    || self
                        .workers
                        .get(id)
                        .is_none_or(|w| wait && w.stop.is_some())
            })
        {
            return false;
        }
        let mut ok = true;
        for &id in ids {
            ok &= if wait {
                self.wait(id)
            } else {
                self.request(id)
            };
        }
        ok
    }
}

pub(super) fn register(registry: &mut ImportRegistry) {
    let allocator = super::bink_allocator::register(registry);
    let pool = Arc::new(Mutex::new(Pool::default()));
    let p = Arc::clone(&pool);
    registry.register_with_status(
        DLL,
        "BinkStartAsyncThread",
        ServiceStatus::Partial,
        move |a, _, _| {
            Ok(u64::from(
                p.lock().expect("Bink workers").start(a.rcx as u32, a.rdx),
            ))
        },
    );
    let p = Arc::clone(&pool);
    registry.register_with_status(
        DLL,
        "BinkRequestStopAsyncThread",
        ServiceStatus::Partial,
        move |a, _, _| {
            Ok(u64::from(
                p.lock().expect("Bink workers").request(a.rcx as u32),
            ))
        },
    );
    let p = Arc::clone(&pool);
    registry.register_with_status(
        DLL,
        "BinkWaitStopAsyncThread",
        ServiceStatus::Partial,
        move |a, _, _| {
            Ok(u64::from(
                p.lock().expect("Bink workers").wait(a.rcx as u32),
            ))
        },
    );

    for (name, wait) in [
        ("BinkRequestStopAsyncThreadsMulti", false),
        ("BinkWaitStopAsyncThreadsMulti", true),
    ] {
        let p = Arc::clone(&pool);
        registry.register_with_status(DLL, name, ServiceStatus::Partial, move |a, _, m| {
            let Some(ids) = worker_ids(m, a.rcx, a.rdx) else {
                return Ok(0);
            };
            Ok(u64::from(p.lock().expect("Bink workers").batch(&ids, wait)))
        });
    }
    registry.register_with_status(
        DLL,
        "BinkFreeGlobals",
        ServiceStatus::Partial,
        move |_, _, _| {
            allocator.reset()?;
            pool.lock().expect("Bink workers").clear();
            Ok(0)
        },
    );
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn wave35_worker_lifecycle() {
        let mut p = Pool::default();
        assert!(p.start(1, 0));
        assert!(!p.start(1, 0));
        assert!(!p.wait(1));
        assert!(p.request(1));
        assert!(p.wait(1));
        assert!(!p.wait(1));
        assert!(p.start(1, 0));
    }
    #[test]
    fn wave35_bounds() {
        let mut p = Pool::default();
        assert!(!p.start(u32::MAX, 0));
        assert!(!p.start(1, 1));
        for id in 0..MAX_WORKERS as u32 {
            assert!(p.start(id, 0));
        }
        assert!(!p.start(MAX_WORKERS as u32, 0));
        p.clear();
        assert!(p.workers.is_empty());
    }
    #[test]
    fn wave35_reset() {
        let mut p = Pool::default();
        assert!(p.start(0, 0));
        assert!(p.start(2, 0));
        p.clear();
        p.clear();
        assert!(!p.request(2));
        assert!(p.start(2, 0));
    }
}
