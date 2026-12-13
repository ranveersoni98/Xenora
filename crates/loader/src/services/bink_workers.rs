// SPDX-License-Identifier: GPL-3.0-or-later
//! Bink worker lifecycle, independent of compressed-packet playback.
//! Native-name experimental subset; no decoder or custom affinity contract.
//!
//! Plane-write freshness: these host threads are parked lifecycle
//! threads and write no texture planes. The guest Bink decode runs as
//! guest code in-process, so its plane writes land as ordinary
//! `GuestMemory` stores — there is no Xenora detour at the write site
//! (the reference emulator's `texevents` `video_written` fires after
//! the decode wait via a `tex_bink_writeback_frame_planes` detour).
//! The closest equivalent observable in this file is wait completion:
//! `Pool::wait` advancing `plane_write_epoch` (and logging it) marks
//! "a decode wait finished" in the same happens-after position. The
//! per-resource epoch itself lives on `GraphicsResource`
//! (`guest_write_epoch`, bumped by `GraphicsContext::note_guest_write`
//! when Xenora's own write paths land bytes in a backed span); wiring
//! that hook into DirectStorage landings, copy commands, CPU map
//! writeback, and a guest-memory write bridge is the remaining work
//! documented there. Until then this counter is a diagnostic only and
//! must not be used as a freshness key for guest-CPU-written planes.
//! Successful `start`/`request` calls log `[bink]` lines on the same
//! cadence as the wait/clear lines below, so a run log can distinguish
//! "the guest never called the async-thread lifecycle" from "called
//! but never waited" -- previously only wait/clear were observable.
//! Return values are unchanged (pinned by the wave35/wave36 tests).
use crate::imports::{ImportRegistry, ServiceStatus};
use crate::tasks::{QOS_CLASS_BACKGROUND, apply_host_qos};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard, mpsc};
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
    /// Diagnostic freshness marker: advanced once per successful
    /// `wait` (thread joined), never reset (`clear` keeps it monotonic
    /// across `BinkFreeGlobals` cycles). Saturates at `u64::MAX`.
    plane_write_epoch: u64,
    /// Diagnostic counter: workers torn down by `clear` (the
    /// `BinkFreeGlobals`/drop path) without a prior successful explicit
    /// `wait`, i.e. lifecycle entries leaked across a movie/global
    /// boundary. `clear` still joins their threads explicitly, so this
    /// counts abnormal teardown, not threads left running. Saturates.
    leaked_on_close_total: u64,
    /// Diagnostic counter: worker threads whose `join` failed
    /// (panicked thread) in `wait`/`clear`; the handle is consumed, so
    /// the join cannot be retried. Saturates.
    join_failures_total: u64,
}
impl Pool {
    fn start(&mut self, id: u32, _param: u64) -> bool {
        // `param` is an opaque `void const *` in the public Bink header
        // (`S32 BinkStartAsyncThread(S32 thread_num, void const * param)`);
        // no must-be-null contract is evidenced (larp leaves async threads
        // to the real DLL), and this parked lifecycle thread ignores it,
        // so a non-null param no longer rejects the start.
        if id > i32::MAX as u32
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
        eprintln!(
            "[bink] BinkStartAsyncThread worker={id} workers={} (parked lifecycle thread; guest decode runs in-process)",
            self.workers.len()
        );
        true
    }
    fn request(&mut self, id: u32) -> bool {
        let Some(w) = self.workers.get_mut(&id) else {
            return false;
        };
        w.request_stop();
        eprintln!("[bink] BinkRequestStopAsyncThread worker={id}");
        true
    }
    fn wait(&mut self, id: u32) -> bool {
        if self.workers.get(&id).is_none_or(|w| w.stop.is_some()) {
            return false;
        }
        let joined = self.workers.remove(&id).is_some_and(|mut w| w.join());
        if !joined {
            // `wait` only reaches here for a present, stop-requested
            // worker, so a false join means the thread panicked.
            self.join_failures_total = self.join_failures_total.saturating_add(1);
        }
        if joined {
            self.plane_write_epoch = self.plane_write_epoch.saturating_add(1);
            eprintln!(
                "[bink] BinkWaitStopAsyncThread worker={id} plane_write_epoch={} (wait-completion freshness marker; guest plane bytes land via in-process GuestMemory writes, not this parked lifecycle thread)",
                self.plane_write_epoch
            );
        }
        joined
    }
    fn clear(&mut self) {
        if self.workers.is_empty() {
            return;
        }
        // Signal every worker first (parallel stop), then drain and
        // join explicitly. Previously the joins happened only as a
        // side effect of `BTreeMap::clear` dropping each `Worker`
        // (`Worker::drop` joins), so discarded-without-wait workers
        // and failed joins were silent. Count both: every worker
        // still present here never completed an explicit `wait`.
        for w in self.workers.values_mut() {
            w.request_stop();
        }
        let drained = std::mem::take(&mut self.workers);
        let discarded = drained.len() as u64;
        let mut join_failures = 0u64;
        for (_, mut w) in drained {
            if !w.join() {
                join_failures = join_failures.saturating_add(1);
            }
        }
        self.leaked_on_close_total = self.leaked_on_close_total.saturating_add(discarded);
        self.join_failures_total = self.join_failures_total.saturating_add(join_failures);
        eprintln!(
            "[bink] clear (BinkFreeGlobals/teardown) discarded_workers={discarded} leaked_on_close_total={} join_failures_total={}",
            self.leaked_on_close_total, self.join_failures_total
        );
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

/// Lock the pool, recovering a poisoned mutex instead of panicking:
/// a panic while holding the pool lock previously bricked every later
/// Bink worker call via `.expect` (the lock was released by unwinding
/// but the pool stayed poisoned forever). Recovery keeps the lock
/// usable; the guard still drops (RAII release) on every return path.
fn lock_pool(pool: &Mutex<Pool>) -> MutexGuard<'_, Pool> {
    pool.lock().unwrap_or_else(|poisoned| {
        eprintln!("[bink] workers lock poisoned; recovering pool lock instead of failing teardown");
        poisoned.into_inner()
    })
}

pub(super) fn register(registry: &mut ImportRegistry) {
    // Fallback-only under `Bink2Scarlett.dll`, like the playback fixture:
    // when a registry selects a real image as this module's provider the
    // fixture registers nothing (neither worker names nor, through the
    // allocator sub-registration, memory names), so it cannot claim the
    // selected image's exports or panic against the provider check.
    if registry.is_image_provider(DLL) {
        return;
    }
    let allocator = super::bink_allocator::register(registry);
    let pool = Arc::new(Mutex::new(Pool::default()));
    let p = Arc::clone(&pool);
    registry.register_with_status(
        DLL,
        "BinkStartAsyncThread",
        ServiceStatus::Partial,
        move |a, _, _| Ok(u64::from(lock_pool(&p).start(a.rcx as u32, a.rdx))),
    );
    let p = Arc::clone(&pool);
    registry.register_with_status(
        DLL,
        "BinkRequestStopAsyncThread",
        ServiceStatus::Partial,
        move |a, _, _| Ok(u64::from(lock_pool(&p).request(a.rcx as u32))),
    );
    let p = Arc::clone(&pool);
    registry.register_with_status(
        DLL,
        "BinkWaitStopAsyncThread",
        ServiceStatus::Partial,
        move |a, _, _| Ok(u64::from(lock_pool(&p).wait(a.rcx as u32))),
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
            Ok(u64::from(lock_pool(&p).batch(&ids, wait)))
        });
    }
    registry.register_with_status(
        DLL,
        "BinkFreeGlobals",
        ServiceStatus::Partial,
        move |_, _, _| {
            // Clear workers unconditionally first: previously
            // `allocator.reset()?` ran first, so a reset failure
            // (busy / live allocations) skipped the pool teardown
            // entirely and retained every worker across the global
            // teardown. The allocator error still propagates after
            // the workers are released, and a retry is a no-op here.
            lock_pool(&pool).clear();
            allocator.reset()?;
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
        // Opaque non-null param is accepted (and ignored by the parked
        // lifecycle thread); clean it up so the loop below starts fresh.
        assert!(p.start(1, 1));
        assert!(p.request(1));
        assert!(p.wait(1));
        for id in 0..MAX_WORKERS as u32 {
            assert!(p.start(id, 0));
        }
        assert!(!p.start(MAX_WORKERS as u32, 0));
        p.clear();
        assert!(p.workers.is_empty());
    }
    #[test]
    fn wait_completion_advances_plane_write_epoch() {
        let mut p = Pool::default();
        assert_eq!(p.plane_write_epoch, 0);
        assert!(p.start(1, 0));
        // A wait that has not been requested fails and does not advance.
        assert!(!p.wait(1));
        assert_eq!(p.plane_write_epoch, 0);
        assert!(p.request(1));
        assert!(p.wait(1));
        assert_eq!(p.plane_write_epoch, 1);
        // A repeated wait on the consumed worker does not advance.
        assert!(!p.wait(1));
        assert_eq!(p.plane_write_epoch, 1);
        assert!(p.start(2, 0));
        assert!(p.request(2));
        assert!(p.wait(2));
        assert_eq!(p.plane_write_epoch, 2);
        // `clear` (the `BinkFreeGlobals` path) keeps the marker monotonic.
        p.clear();
        assert_eq!(p.plane_write_epoch, 2);
    }
    #[test]
    fn clear_counts_workers_discarded_without_wait_as_leaked_on_close() {
        let mut p = Pool::default();
        assert!(p.start(1, 0));
        assert!(p.start(2, 0));
        // Worker 1 is stop-requested but never waited; worker 2 is
        // neither. Both are torn down by clear (BinkFreeGlobals).
        assert!(p.request(1));
        p.clear();
        assert!(p.workers.is_empty());
        assert_eq!(p.leaked_on_close_total, 2);
        assert_eq!(p.join_failures_total, 0);
        // Idempotent: clearing an empty pool counts nothing more.
        p.clear();
        assert_eq!(p.leaked_on_close_total, 2);
        // A worker completed via explicit wait is not a leak, and the
        // pool stays usable after clear.
        assert!(p.start(3, 0));
        assert!(p.request(3));
        assert!(p.wait(3));
        assert_eq!(p.leaked_on_close_total, 2);
        assert_eq!(p.join_failures_total, 0);
    }
    #[test]
    fn image_provider_selection_skips_worker_and_allocator_registrations() {
        let mut registry = ImportRegistry::with_image_providers(&[DLL]).unwrap();
        register(&mut registry);
        for name in [
            "BinkStartAsyncThread",
            "BinkRequestStopAsyncThread",
            "BinkWaitStopAsyncThread",
            "BinkRequestStopAsyncThreadsMulti",
            "BinkWaitStopAsyncThreadsMulti",
            "BinkFreeGlobals",
            "BinkSetMemory",
            "BinkUtilMalloc",
            "BinkUtilFree",
        ] {
            assert!(
                !registry.has_binding(DLL, name),
                "{name} must not be claimed by the fixture under an image provider"
            );
        }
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
