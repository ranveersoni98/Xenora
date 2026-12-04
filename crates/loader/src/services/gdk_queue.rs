// SPDX-License-Identifier: GPL-3.0-or-later

//! Handle ownership for the documented Manual and ThreadPool GDK task queue subset.

use super::ServicesState;
use super::events::{INFINITE, TICKS_PER_MILLI, Waitable};
use super::threads::{Pending, ThreadRequest};
use super::{ERROR_INVALID_HANDLE, ERROR_INVALID_PARAMETER, ERROR_NOT_SUPPORTED};
use crate::cpu::{ExitReason, Register};
use crate::imports::{
    CallbackStart, CallbackStep, CallbackTask, GuestCallback, ImportRegistry, ServiceStatus,
    Win64Args,
};
use crate::memory::GuestMemory;
use crate::runtime::HResult;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const MODULE: &str = "xgameruntime.dll";
const MAX_HANDLES: usize = 64;
const MAX_CALLBACKS_PER_PORT: usize = 32;
const ERROR_OUTOFMEMORY: u32 = 14;
const MANUAL: u32 = 0;
const THREAD_POOL: u32 = 1;
const SERIALIZED_THREAD_POOL: u32 = 2;
const IMMEDIATE: u32 = 3;
const E_ABORT: u64 = 0x8000_4004;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum CallbackKind {
    Standard,
    XAsyncProvider,
    XAsyncCompletion,
    XAsyncRunWork { block: u64 },
    Waiter { owner: u64, token: u64 },
}

#[derive(Clone, Copy)]
struct MonitorRegistration {
    token: u64,
    handle: u64,
    context: u64,
    entry: u64,
}

struct WaiterRegistration {
    token: u64,
    owner: u64,
    port: u32,
    waitable: Arc<Mutex<Waitable>>,
    context: u64,
    entry: u64,
    in_flight: bool,
}

#[derive(Default)]
pub(super) struct QueueHandles {
    last_id: u64,
    last_token: u64,
    /// The process-wide queue XTaskQueueSetCurrentProcessTaskQueue names,
    /// zero until set: the queue an XAsyncBlock with no queue of its own
    /// schedules on, exactly as the documentation describes the fallback.
    process_queue: u64,
    process_queue_configured: bool,
    queues: BTreeMap<u64, Queue>,
    terminated: BTreeSet<u64>,
    terminations: BTreeMap<u64, QueueTermination>,
    pending: BTreeMap<u64, VecDeque<ScheduledCallback>>,
    pool_workers: Vec<PoolWorker>,
    completed_run_results: Vec<(u64, u32)>,
    serialized_dispatches: BTreeSet<(u64, u32)>,
    monitors: BTreeMap<u64, Vec<MonitorRegistration>>,
    waiters: BTreeMap<u64, Vec<WaiterRegistration>>,
    time_sensitive: BTreeSet<u64>,
}

#[derive(Clone, Copy)]
struct Queue {
    id: u64,
    ports: [u64; 2],
    modes: [u32; 2],
}

#[derive(Default)]
struct QueueTermination {
    callback: Option<GuestCallback>,
    work_remaining: usize,
    completion_remaining: usize,
    callback_queued: bool,
    complete: bool,
}

struct ScheduledCallback {
    owner: u64,
    termination: bool,
    kind: CallbackKind,
    ready_at: Instant,
    ready_ticks: Option<u64>,
    /// Invoke the callback with these exact arguments instead of the
    /// standard context-and-cancelled pair: the XAsync provider protocol
    /// invokes its callbacks with an operation code and a data pointer,
    /// which the standard pair cannot express.
    invoke_args: Option<[u64; 4]>,
    callback: GuestCallback,
}

#[derive(Clone, Copy)]
struct ReadyCallback {
    owner: u64,
    port: u32,
    termination: bool,
    kind: CallbackKind,
    callback: GuestCallback,
    invoke_args: Option<[u64; 4]>,
}

struct PoolWorker {
    id: u32,
    owner: u64,
    port: u32,
    kind: CallbackKind,
    object: Arc<Mutex<Waitable>>,
    finished: bool,
}

fn pool_worker_exit_code(worker: &PoolWorker) -> Option<u32> {
    match *worker.object.lock().expect("guest thread object") {
        Waitable::Thread { exit_code, .. } => exit_code,
        _ => None,
    }
}

fn pool_worker_finished(worker: &PoolWorker) -> bool {
    pool_worker_exit_code(worker).is_some()
}

impl QueueHandles {
    pub(super) fn active_runtime_resources(&self) -> usize {
        let internal =
            usize::from(self.process_queue != 0 && self.queues.contains_key(&self.process_queue));

        let guest_handles = self.queues.len().saturating_sub(internal);

        let pending_callbacks: usize = self.pending.values().map(|queue| queue.len()).sum();

        let running_workers = self
            .pool_workers
            .iter()
            .filter(|worker| !worker.finished && !pool_worker_finished(worker))
            .count();

        guest_handles
            .saturating_add(pending_callbacks)
            .saturating_add(running_workers)
            .saturating_add(self.serialized_dispatches.len())
    }

    /// Task-queue handles the guest has open.
    pub(super) fn open_count(&self) -> usize {
        self.queues.len()
    }

    /// Process exit: every handle is closed and nothing stays scheduled.
    pub(super) fn close_all(&mut self) {
        self.process_queue = 0;
        self.process_queue_configured = true;
        self.queues.clear();
        self.terminated.clear();
        self.terminations.clear();
        self.pending.clear();
        self.pool_workers.clear();
        self.completed_run_results.clear();
        self.serialized_dispatches.clear();
        self.monitors.clear();
        self.waiters.clear();
        self.time_sensitive.clear();
    }

    fn open(
        &mut self,
        duplicate: Option<Queue>,
        composite: Option<[u64; 2]>,
        modes: [u32; 2],
        output: u64,
        memory: &mut GuestMemory,
    ) -> Result<(), u32> {
        if output == 0 {
            return Err(ERROR_INVALID_PARAMETER);
        }
        if self.queues.len() == MAX_HANDLES {
            return Err(ERROR_OUTOFMEMORY);
        }
        let next = self
            .last_id
            .checked_add(1)
            .filter(|id| *id < (1 << 48))
            .ok_or(ERROR_OUTOFMEMORY)?;
        let handle = 0x5144_0000_0000_0000 | next;
        memory
            .write_u64(output, handle)
            .map_err(|_| ERROR_INVALID_PARAMETER)?;
        self.last_id = next;
        self.queues.insert(
            handle,
            duplicate.unwrap_or(Queue {
                id: handle,
                ports: composite
                    .unwrap_or([0x5157_0000_0000_0000 | next, 0x5143_0000_0000_0000 | next]),
                modes,
            }),
        );
        Ok(())
    }

    fn close(&mut self, handle: u64) {
        if let Some(queue) = self.queues.remove(&handle) {
            if !self.queues.values().any(|live| live.id == queue.id) {
                self.terminated.remove(&queue.id);
                self.terminations.remove(&queue.id);
                self.monitors.remove(&queue.id);
                self.waiters.remove(&queue.id);
            }
            for port in queue.ports {
                if !self.queues.values().any(|live| live.ports.contains(&port)) {
                    self.pending.remove(&port);
                }
            }
        }
    }

    fn port_mode(&self, port: u64) -> Option<u32> {
        self.queues.values().find_map(|live| {
            live.ports
                .iter()
                .position(|&candidate| candidate == port)
                .map(|index| live.modes[index])
        })
    }

    fn allocate_token(&mut self) -> Result<u64, u32> {
        let next = self.last_token.checked_add(1).ok_or(ERROR_OUTOFMEMORY)?;
        self.last_token = next;
        Ok(next)
    }

    fn register_monitor(
        &mut self,
        handle: u64,
        context: u64,
        entry: u64,
        token_out: u64,
        memory: &mut GuestMemory,
    ) -> Result<(), u32> {
        let Some(&queue) = self.queues.get(&handle) else {
            return Err(ERROR_INVALID_HANDLE);
        };
        if entry == 0 || memory.fetch_instruction_byte(entry).is_err() {
            return Err(ERROR_INVALID_PARAMETER);
        }
        if token_out == 0 || memory.check_write(token_out, 8).is_err() {
            return Err(ERROR_INVALID_PARAMETER);
        }
        let token = self.allocate_token()?;
        memory
            .write_u64(token_out, token)
            .map_err(|_| ERROR_INVALID_PARAMETER)?;
        self.monitors
            .entry(queue.id)
            .or_default()
            .push(MonitorRegistration {
                token,
                handle,
                context,
                entry,
            });
        Ok(())
    }

    fn unregister_monitor(&mut self, handle: u64, token: u64) {
        let Some(&queue) = self.queues.get(&handle) else {
            return;
        };
        if let Some(list) = self.monitors.get_mut(&queue.id) {
            list.retain(|entry| entry.token != token);
        }
    }

    fn monitors_for(&self, handle: u64, port: u32) -> Vec<(u64, [u64; 4])> {
        let Some(&queue) = self.queues.get(&handle) else {
            return Vec::new();
        };
        let Some(&port_handle) = queue.ports.get(port as usize) else {
            return Vec::new();
        };
        let mut seen = BTreeSet::new();
        let mut out = Vec::new();
        for live in self.queues.values() {
            if live.id != queue.id && live.ports.get(port as usize) != Some(&port_handle) {
                continue;
            }
            if let Some(list) = self.monitors.get(&live.id) {
                for reg in list {
                    if seen.insert((live.id, reg.token)) {
                        out.push((reg.entry, [reg.context, reg.handle, u64::from(port), 0]));
                    }
                }
            }
        }
        out
    }

    fn register_waiter(
        &mut self,
        handle: u64,
        port: u32,
        waitable: Arc<Mutex<Waitable>>,
        context: u64,
        entry: u64,
        token_out: u64,
        memory: &mut GuestMemory,
    ) -> Result<(), u64> {
        let Some(&queue) = self.queues.get(&handle) else {
            return Err(HResult::from_win32(ERROR_INVALID_HANDLE).guest_return());
        };
        if port > 1 || entry == 0 || memory.fetch_instruction_byte(entry).is_err() {
            return Err(HResult::from_win32(ERROR_INVALID_PARAMETER).guest_return());
        }
        if token_out == 0 || memory.check_write(token_out, 8).is_err() {
            return Err(HResult::from_win32(ERROR_INVALID_PARAMETER).guest_return());
        }
        if self.terminated.contains(&queue.id) {
            return Err(E_ABORT);
        }
        let token = self
            .allocate_token()
            .map_err(|err| HResult::from_win32(err).guest_return())?;
        memory
            .write_u64(token_out, token)
            .map_err(|_| HResult::from_win32(ERROR_INVALID_PARAMETER).guest_return())?;
        self.waiters
            .entry(queue.id)
            .or_default()
            .push(WaiterRegistration {
                token,
                owner: queue.id,
                port,
                waitable,
                context,
                entry,
                in_flight: false,
            });
        Ok(())
    }

    fn unregister_waiter(&mut self, handle: u64, token: u64) {
        let Some(&queue) = self.queues.get(&handle) else {
            return;
        };
        if let Some(list) = self.waiters.get_mut(&queue.id) {
            list.retain(|entry| entry.token != token);
        }
        for port in queue.ports {
            if let Some(pending) = self.pending.get_mut(&port) {
                pending.retain(|item| {
                    item.kind
                        != CallbackKind::Waiter {
                            owner: queue.id,
                            token,
                        }
                });
            }
        }
    }

    fn clear_waiter_in_flight(&mut self, kind: CallbackKind) {
        if let CallbackKind::Waiter { owner, token } = kind
            && let Some(list) = self.waiters.get_mut(&owner)
        {
            for waiter in list {
                if waiter.token == token {
                    waiter.in_flight = false;
                }
            }
        }
    }

    fn poll_waiters(
        &mut self,
        filter: Option<(u64, u32)>,
        teb: u64,
        now: Instant,
        now_ticks: Option<u64>,
    ) -> bool {
        let mut to_push: Vec<(u64, ScheduledCallback)> = Vec::new();
        for (&owner, list) in &mut self.waiters {
            if self.terminated.contains(&owner) {
                continue;
            }
            let Some(queue) = self.queues.values().find(|q| q.id == owner).copied() else {
                continue;
            };
            for waiter in list {
                if waiter.in_flight {
                    continue;
                }
                if let Some((filter_owner, filter_port)) = filter
                    && (waiter.owner != filter_owner || waiter.port != filter_port)
                {
                    continue;
                }
                let Some(&port_handle) = queue.ports.get(waiter.port as usize) else {
                    continue;
                };
                let pending_len = self.pending.get(&port_handle).map_or(0, VecDeque::len);
                if pending_len >= MAX_CALLBACKS_PER_PORT {
                    continue;
                }
                let ready = {
                    let mut guard = waiter.waitable.lock().expect("waitable object");
                    if guard.is_ready(teb) {
                        guard.consume(teb);
                        true
                    } else {
                        false
                    }
                };
                if ready {
                    waiter.in_flight = true;
                    to_push.push((
                        port_handle,
                        ScheduledCallback {
                            owner: waiter.owner,
                            termination: false,
                            kind: CallbackKind::Waiter {
                                owner: waiter.owner,
                                token: waiter.token,
                            },
                            ready_at: now,
                            ready_ticks: now_ticks,
                            invoke_args: None,
                            callback: GuestCallback {
                                entry: waiter.entry,
                                context: waiter.context,
                                cancelled: false,
                            },
                        },
                    ));
                }
            }
        }
        let changed = !to_push.is_empty();
        for (port_handle, callback) in to_push {
            let queue = self.pending.entry(port_handle).or_default();
            if queue.len() < MAX_CALLBACKS_PER_PORT {
                let index =
                    queue.partition_point(|item| match (item.ready_ticks, callback.ready_ticks) {
                        (Some(item), Some(callback)) => item <= callback,
                        _ => item.ready_at <= callback.ready_at,
                    });
                queue.insert(index, callback);
            }
        }
        changed
    }

    #[cfg(test)]
    pub(super) fn process_queue(&self) -> u64 {
        self.process_queue
    }

    pub(super) fn contains(&self, handle: u64) -> bool {
        self.queues.contains_key(&handle)
    }

    /// Whether the given port of a live queue has no queued callbacks.
    /// `None` for a handle this process never opened or a port index outside
    /// the documented pair. A terminated queue's remaining callbacks still
    /// count as pending work, exactly as dispatch would find them.
    pub(super) fn port_is_empty(&self, handle: u64, port: u32) -> Option<bool> {
        let queue = self.queues.get(&handle)?;
        let port_handle = *queue.ports.get(port as usize)?;
        Some(
            self.pending
                .get(&port_handle)
                .is_none_or(|pending| pending.is_empty()),
        )
    }

    pub(super) fn ensure_process_queue(&mut self) -> u64 {
        if self.process_queue_configured {
            return self.process_queue;
        }

        if self.queues.len() >= MAX_HANDLES {
            return 0;
        }

        let Some(next) = self.last_id.checked_add(1).filter(|id| *id < (1 << 48)) else {
            return 0;
        };

        let handle = 0x5144_0000_0000_0000 | next;

        self.last_id = next;

        self.queues.insert(
            handle,
            Queue {
                id: handle,
                ports: [0x5157_0000_0000_0000 | next, 0x5143_0000_0000_0000 | next],
                modes: [THREAD_POOL, THREAD_POOL],
            },
        );

        self.process_queue = handle;
        self.process_queue_configured = true;

        handle
    }

    pub(super) fn set_process_queue(&mut self, handle: u64) {
        if handle == 0 {
            self.process_queue_configured = true;
            let previous = std::mem::take(&mut self.process_queue);
            self.close(previous);
            return;
        }

        let Some(&queue) = self.queues.get(&handle) else {
            return;
        };

        if self.queues.len() >= MAX_HANDLES {
            return;
        }

        let Some(next) = self.last_id.checked_add(1).filter(|id| *id < (1 << 48)) else {
            return;
        };

        let owned = 0x5144_0000_0000_0000 | next;
        self.last_id = next;
        self.queues.insert(owned, queue);

        self.process_queue_configured = true;
        let previous = std::mem::replace(&mut self.process_queue, owned);

        self.close(previous);
    }

    fn get_process_queue(&mut self, output: u64, memory: &mut GuestMemory) -> bool {
        if output == 0 || memory.check_write(output, 8).is_err() {
            return false;
        }

        let process = self.ensure_process_queue();
        let Some(&queue) = self.queues.get(&process) else {
            let _ = memory.write_u64(output, 0);
            return false;
        };

        self.open(Some(queue), None, queue.modes, output, memory)
            .is_ok()
    }

    /// XAsync queues the completion callback on the completion port with
    /// the async block as its argument, as XAsyncCompletionRoutine takes it.
    pub(super) fn schedule_completion(
        &mut self,
        block: u64,
        handle: u64,
        entry: u64,
    ) -> Result<(), u32> {
        let Some(queue) = self.queues.get(&handle) else {
            return Err(ERROR_INVALID_HANDLE);
        };
        if queue.modes[1] != MANUAL {
            return Err(ERROR_NOT_SUPPORTED);
        }
        let callback = ScheduledCallback {
            owner: 0,
            termination: false,
            kind: CallbackKind::XAsyncCompletion,
            ready_at: Instant::now(),
            ready_ticks: None,
            invoke_args: Some([block, 0, 0, 0]),
            callback: GuestCallback {
                entry,
                context: 0,
                cancelled: false,
            },
        };
        self.submit(handle, 1, callback)
    }

    fn submit(
        &mut self,
        handle: u64,
        selector: u32,
        mut callback: ScheduledCallback,
    ) -> Result<(), u32> {
        let queue = self.queues.get(&handle).ok_or(ERROR_INVALID_HANDLE)?;
        callback.owner = queue.id;
        let port = queue
            .ports
            .get(selector as usize)
            .ok_or(ERROR_INVALID_PARAMETER)?;
        let queue = self.pending.entry(*port).or_default();
        if queue.len() >= MAX_CALLBACKS_PER_PORT {
            return Err(ERROR_OUTOFMEMORY);
        }
        let index = queue.partition_point(|item| match (item.ready_ticks, callback.ready_ticks) {
            (Some(item), Some(callback)) => item <= callback,
            _ => item.ready_at <= callback.ready_at,
        });
        queue.insert(index, callback);
        Ok(())
    }

    /// Collect ThreadPool workers that reached their thread return. Their
    /// thread is the callback itself, so thread exit is the exact point at
    /// which that callback returned.
    fn refresh_pool_workers(&mut self, now: Instant, now_ticks: Option<u64>) -> bool {
        let mut finished = Vec::new();
        let mut completed_runs = Vec::new();
        for worker in &mut self.pool_workers {
            if !worker.finished
                && let Some(exit_code) = pool_worker_exit_code(worker)
            {
                worker.finished = true;
                finished.push((worker.owner, worker.port, worker.kind));
                if let CallbackKind::XAsyncRunWork { block } = worker.kind {
                    completed_runs.push((block, exit_code));
                }
            }
        }
        let mut owners = BTreeSet::new();
        for (owner, port, kind) in finished {
            self.clear_waiter_in_flight(kind);
            if let Some(termination) = self.terminations.get_mut(&owner) {
                match port {
                    0 => {
                        termination.work_remaining = termination.work_remaining.saturating_sub(1);
                    }
                    1 => {
                        termination.completion_remaining =
                            termination.completion_remaining.saturating_sub(1);
                    }
                    _ => {}
                }
                owners.insert(owner);
            }
        }
        let mut changed = false;
        for owner in owners {
            changed |= self.maybe_queue_termination_callback(owner, now, now_ticks);
        }
        // Keep results even when refresh is called from termination or manual dispatch.
        self.completed_run_results.extend(completed_runs);
        changed
    }

    /// Queue the termination callback once both ports have returned every
    /// callback that was pending when termination started. Returns true when
    /// waiters have to be woken.
    fn maybe_queue_termination_callback(
        &mut self,
        owner: u64,
        now: Instant,
        now_ticks: Option<u64>,
    ) -> bool {
        let ready = self.terminations.get(&owner).is_some_and(|termination| {
            termination.work_remaining == 0
                && termination.completion_remaining == 0
                && !termination.complete
                && !termination.callback_queued
        });
        if !ready {
            return false;
        }
        let Some(queue) = self
            .queues
            .values()
            .find(|queue| queue.id == owner)
            .copied()
        else {
            if let Some(termination) = self.terminations.get_mut(&owner) {
                termination.complete = true;
            }
            return true;
        };
        let callback = self
            .terminations
            .get(&owner)
            .and_then(|termination| termination.callback);
        if let Some(callback) = callback {
            let item = ScheduledCallback {
                owner,
                termination: true,
                kind: CallbackKind::Standard,
                ready_at: now,
                ready_ticks: now_ticks,
                invoke_args: None,
                callback,
            };
            let port = queue.ports[1];
            let ready_at = item.ready_at;
            let ready_ticks = item.ready_ticks;
            let pending = self.pending.entry(port).or_default();
            // Append after callbacks already ready at this instant; later delayed
            // callbacks of other queues keep their own deadline order.
            let index =
                pending.partition_point(|existing| match (existing.ready_ticks, ready_ticks) {
                    (Some(existing), Some(new)) => existing <= new,
                    _ => existing.ready_at <= ready_at,
                });
            pending.insert(index, item);
            if let Some(termination) = self.terminations.get_mut(&owner) {
                termination.callback_queued = true;
            }
        } else if let Some(termination) = self.terminations.get_mut(&owner) {
            termination.complete = true;
        }
        true
    }

    /// Begin termination. Subsequent calls are idempotent so a synchronous
    /// waiter can retry its blocked service call without queueing another
    /// termination sequence.
    fn terminate(
        &mut self,
        handle: u64,
        context: u64,
        entry: u64,
        now: Instant,
        now_ticks: Option<u64>,
    ) -> Result<(bool, Vec<u32>), u32> {
        let queue = *self.queues.get(&handle).ok_or(ERROR_INVALID_HANDLE)?;
        if self.terminated.contains(&queue.id) {
            return Ok((false, Vec::new()));
        }
        let mut work_remaining = 0;
        let mut completion_remaining = 0;
        for (port_index, port) in queue.ports.into_iter().enumerate() {
            if let Some(pending) = self.pending.get_mut(&port) {
                for item in pending.iter_mut().filter(|item| item.owner == queue.id) {
                    if port_index == 0 {
                        work_remaining += 1;
                    } else {
                        completion_remaining += 1;
                    }
                    item.ready_at = item.ready_at.min(now);
                    if let (Some(ready), Some(now)) = (item.ready_ticks, now_ticks) {
                        item.ready_ticks = Some(ready.min(now));
                    }
                    item.callback.cancelled = true;
                }
                pending.make_contiguous().sort_by_key(|item| item.ready_at);
            }
        }
        // A ThreadPool worker is the callback thread itself. A worker that
        // has not exited is part of the termination drain even when the
        // cooperative scheduler has not given it its first turn yet.
        let mut pool_worker_ids = Vec::new();
        for worker in &self.pool_workers {
            if worker.owner != queue.id || worker.finished || pool_worker_finished(worker) {
                continue;
            }
            match worker.port {
                0 => work_remaining += 1,
                1 => completion_remaining += 1,
                _ => {}
            }
            pool_worker_ids.push(worker.id);
        }
        for &(owner, port) in &self.serialized_dispatches {
            if owner == queue.id {
                match port {
                    0 => work_remaining += 1,
                    1 => completion_remaining += 1,
                    _ => {}
                }
            }
        }
        self.terminated.insert(queue.id);
        self.waiters.remove(&queue.id);
        self.terminations.insert(
            queue.id,
            QueueTermination {
                callback: (entry != 0).then_some(GuestCallback {
                    entry,
                    context,
                    cancelled: false,
                }),
                work_remaining,
                completion_remaining,
                callback_queued: false,
                complete: false,
            },
        );
        self.maybe_queue_termination_callback(queue.id, now, now_ticks);
        Ok((true, pool_worker_ids))
    }

    /// A dispatched callback returned to the queue dispatcher. Counts advance
    /// here, not when the callback is popped, so a synchronous termination
    /// waiter cannot pass a still-running callback.
    fn callback_returned(
        &mut self,
        ready: ReadyCallback,
        now: Instant,
        now_ticks: Option<u64>,
    ) -> bool {
        self.serialized_dispatches
            .remove(&(ready.owner, ready.port));
        self.clear_waiter_in_flight(ready.kind);
        if !self.terminated.contains(&ready.owner) {
            return false;
        }
        if ready.termination {
            if let Some(termination) = self.terminations.get_mut(&ready.owner) {
                termination.complete = true;
            }
            return true;
        }
        if let Some(termination) = self.terminations.get_mut(&ready.owner) {
            match ready.port {
                0 => termination.work_remaining = termination.work_remaining.saturating_sub(1),
                1 => {
                    termination.completion_remaining =
                        termination.completion_remaining.saturating_sub(1);
                }
                _ => {}
            }
        }
        self.maybe_queue_termination_callback(ready.owner, now, now_ticks)
    }

    fn termination_complete(&mut self, handle: u64, now: Instant, now_ticks: Option<u64>) -> bool {
        let _ = self.refresh_pool_workers(now, now_ticks);
        self.queues.get(&handle).is_none_or(|queue| {
            self.terminations
                .get(&queue.id)
                .is_some_and(|termination| termination.complete)
        })
    }
}

enum DispatchPoll {
    Ready(ReadyCallback),
    Wait {
        wake_at: Option<Instant>,
        wake_ticks: Option<u64>,
    },
    Done,
}

/// Poll one manual queue port. Termination does not skip the queue's own
/// cancelled callbacks; those are delivered before the dispatch reports false.
fn poll_dispatch(
    queues: &mut QueueHandles,
    handle: u64,
    selector: u32,
    teb: u64,
    memory: &GuestMemory,
    clock_ticks: Option<u64>,
) -> Result<DispatchPoll, ExitReason> {
    let Some(&queue) = queues.queues.get(&handle) else {
        return Ok(DispatchPoll::Done);
    };
    let Some(&port) = queue.ports.get(selector as usize) else {
        return Ok(DispatchPoll::Done);
    };
    let now = Instant::now();
    let _ = queues.refresh_pool_workers(now, clock_ticks);
    queues.poll_waiters(Some((queue.id, selector)), teb, now, clock_ticks);
    let terminated = queues.terminated.contains(&queue.id);
    let work_remaining = queues
        .terminations
        .get(&queue.id)
        .map_or(0, |termination| termination.work_remaining);
    if queue.modes[selector as usize] == SERIALIZED_THREAD_POOL
        && (queues.serialized_dispatches.contains(&(queue.id, selector))
            || queues.pool_workers.iter().any(|worker| {
                worker.owner == queue.id && worker.port == selector && !worker.finished
            }))
    {
        return Ok(DispatchPoll::Wait {
            wake_at: None,
            wake_ticks: None,
        });
    }
    let mut wake_at = None;
    let mut wake_ticks = None;
    if let Some(pending) = queues.pending.get_mut(&port)
        && let Some((index, item)) = pending.iter().enumerate().find(|(_, item)| {
            if !(terminated && item.owner == queue.id) {
                return true;
            }
            item.termination || selector == 0 || work_remaining == 0
        })
    {
        let ready = match (clock_ticks, item.ready_ticks) {
            (Some(now), Some(ready)) => ready <= now,
            _ => item.ready_at <= now,
        };
        if ready {
            memory
                .fetch_instruction_byte(item.callback.entry)
                .map_err(ExitReason::MemoryFault)?;
            let item = pending.remove(index).expect("polled callback");
            if queue.modes[selector as usize] == SERIALIZED_THREAD_POOL {
                queues.serialized_dispatches.insert((queue.id, selector));
            }
            return Ok(DispatchPoll::Ready(ReadyCallback {
                owner: item.owner,
                port: selector,
                termination: item.termination,
                kind: item.kind,
                callback: item.callback,
                invoke_args: item.invoke_args,
            }));
        }
        wake_at = Some(item.ready_at);
        wake_ticks = item.ready_ticks;
    }
    if terminated {
        let complete = queues
            .terminations
            .get(&queue.id)
            .is_some_and(|termination| termination.complete);
        if complete || selector == 0 {
            Ok(DispatchPoll::Done)
        } else {
            // A completion dispatcher cannot report completion while terminated
            // callbacks are still returning or the termination callback has yet
            // to be queued.
            Ok(DispatchPoll::Wait {
                wake_at,
                wake_ticks,
            })
        }
    } else {
        Ok(DispatchPoll::Wait {
            wake_at,
            wake_ticks,
        })
    }
}

fn clear_task_wait(state: &ServicesState, teb: u64) {
    let mut table = state.threads.lock().expect("guest thread table");
    if matches!(table.waits.get(&teb), Some(Pending::TaskQueue { .. })) {
        table.waits.remove(&teb);
    }
}

fn existing_task_wait(state: &ServicesState, teb: u64) -> Option<Option<u64>> {
    let table = state.threads.lock().expect("guest thread table");
    match table.waits.get(&teb) {
        Some(Pending::TaskQueue {
            timeout_deadline, ..
        }) => Some(*timeout_deadline),
        _ => None,
    }
}

fn initial_timeout_deadline(state: &ServicesState, timeout: u32) -> Option<u64> {
    (timeout != INFINITE).then(|| {
        state
            .clock
            .performance_count()
            .saturating_add(u64::from(timeout).saturating_mul(TICKS_PER_MILLI))
    })
}

fn update_task_wait(
    state: &ServicesState,
    teb: u64,
    timeout_deadline: Option<u64>,
    callback_deadline: Option<u64>,
) {
    let deadline = match (timeout_deadline, callback_deadline) {
        (Some(timeout), Some(callback)) => Some(timeout.min(callback)),
        (timeout, None) => timeout,
        (None, callback) => callback,
    };
    state
        .threads
        .lock()
        .expect("guest thread table")
        .waits
        .insert(
            teb,
            Pending::TaskQueue {
                timeout_deadline,
                deadline,
            },
        );
}

/// Scheduler-backed dispatch: the service call stays blocked on its trampoline,
/// so other guest threads continue to run and can submit work or terminate the
/// queue. The queue is polled again on every scheduler retry.
fn dispatch_scheduled(
    state: &ServicesState,
    args: &Win64Args,
    teb: u64,
    timeout: u32,
    memory: &GuestMemory,
) -> Result<Option<ReadyCallback>, ExitReason> {
    // A retry whose deadline has passed is over before the queue is polled:
    // work submitted after that deadline stays queued, matching the scheduler's
    // timed-wait ordering rule.
    let prior_wait = existing_task_wait(state, teb);
    if prior_wait.is_some_and(|deadline| {
        deadline.is_some_and(|deadline| state.clock.performance_count() >= deadline)
    }) {
        clear_task_wait(state, teb);
        return Ok(None);
    }
    let poll = {
        let mut queues = state.gdk_queues.lock().expect("GDK queue handle table");
        poll_dispatch(
            &mut queues,
            args.rcx,
            args.rdx as u32,
            teb,
            memory,
            Some(state.clock.performance_count()),
        )?
    };
    match poll {
        DispatchPoll::Ready(callback) => {
            clear_task_wait(state, teb);
            Ok(Some(callback))
        }
        DispatchPoll::Done => {
            clear_task_wait(state, teb);
            Ok(None)
        }
        DispatchPoll::Wait { .. } if timeout == 0 => Ok(None),
        DispatchPoll::Wait { wake_ticks, .. } => {
            let timeout_deadline =
                prior_wait.unwrap_or_else(|| initial_timeout_deadline(state, timeout));
            update_task_wait(state, teb, timeout_deadline, wake_ticks);
            Err(ExitReason::GuestBlocked)
        }
    }
}

/// Direct service call without a scheduler. This is the only place a host wait
/// is appropriate: there are no other guest threads that a host sleep could
/// starve. INFINITE waits for a queue change, with timed-out delayed callbacks
/// as the only finite self-wake.
fn dispatch_host(
    state: &ServicesState,
    args: &Win64Args,
    timeout: u32,
    memory: &GuestMemory,
) -> Result<Option<ReadyCallback>, ExitReason> {
    let deadline = if timeout == INFINITE {
        None
    } else {
        Instant::now().checked_add(Duration::from_millis(u64::from(timeout)))
    };
    let mut queues = state.gdk_queues.lock().expect("GDK queue handle table");
    loop {
        let poll = poll_dispatch(&mut queues, args.rcx, args.rdx as u32, 0, memory, None)?;
        match poll {
            DispatchPoll::Ready(callback) => return Ok(Some(callback)),
            DispatchPoll::Done => return Ok(None),
            DispatchPoll::Wait { wake_at, .. } => {
                if timeout == 0 {
                    return Ok(None);
                }
                let now = Instant::now();
                if deadline.is_some_and(|deadline| now >= deadline) {
                    return Ok(None);
                }
                let wake_at = match (deadline, wake_at) {
                    (Some(deadline), Some(callback)) => Some(deadline.min(callback)),
                    (Some(deadline), None) => Some(deadline),
                    (None, callback) => callback,
                };
                if let Some(wake_at) = wake_at {
                    let remaining = wake_at.saturating_duration_since(now);
                    if remaining.is_zero() {
                        continue;
                    }
                    (queues, _) = state
                        .gdk_queue_changed
                        .wait_timeout(queues, remaining)
                        .expect("GDK queue handle table");
                } else {
                    queues = state
                        .gdk_queue_changed
                        .wait(queues)
                        .expect("GDK queue handle table");
                }
            }
        }
    }
}

struct DispatchTask {
    state: Arc<ServicesState>,
    owner: u64,
    port: u32,
    termination: bool,
    kind: CallbackKind,
    follow_up: VecDeque<(u64, [u64; 4])>,
    in_follow_up: bool,
}

impl CallbackTask for DispatchTask {
    fn resume(
        &mut self,
        result: u64,
        teb: u64,
        memory: &mut GuestMemory,
    ) -> Result<CallbackStep, ExitReason> {
        if self.in_follow_up {
            if let Some((entry, args)) = self.follow_up.pop_front() {
                return Ok(CallbackStep::Call { entry, args });
            }
            return Ok(CallbackStep::Return(1));
        }
        let now = Instant::now();
        let now_ticks = self
            .state
            .hooks
            .is_attached()
            .then(|| self.state.clock.performance_count());
        let changed = {
            let mut queues = self
                .state
                .gdk_queues
                .lock()
                .expect("GDK queue handle table");
            queues.callback_returned(
                ReadyCallback {
                    owner: self.owner,
                    port: self.port,
                    termination: self.termination,
                    kind: self.kind,
                    callback: GuestCallback {
                        entry: 0,
                        context: 0,
                        cancelled: false,
                    },
                    invoke_args: None,
                },
                now,
                now_ticks,
            )
        };
        if changed {
            self.state.gdk_queue_changed.notify_all();
            self.state.hooks.signal();
        }
        if let CallbackKind::XAsyncRunWork { block } = self.kind {
            let hr = result & 0xffff_ffff;
            if hr != 0x8000_000A {
                if let Some(outcome) =
                    super::xasync::complete_from_run(&self.state, teb, memory, block, hr)?
                {
                    for monitor in outcome.monitors {
                        self.follow_up.push_back(monitor);
                    }
                    if let Some((entry, args, _)) = outcome.immediate {
                        self.follow_up.push_back((entry, args));
                    }
                }
            }
        }
        if let Some((entry, args)) = self.follow_up.pop_front() {
            self.in_follow_up = true;
            return Ok(CallbackStep::Call { entry, args });
        }
        Ok(CallbackStep::Return(1))
    }
}

fn dispatch_start(
    state: &Arc<ServicesState>,
    args: &Win64Args,
    teb: u64,
    memory: &mut GuestMemory,
) -> Result<CallbackStart, ExitReason> {
    let timeout = args.r8 as u32;
    let scheduled = state
        .threads
        .lock()
        .expect("guest thread table")
        .id_of(teb)
        .is_some();
    let ready = if scheduled {
        dispatch_scheduled(state, args, teb, timeout, memory)?
    } else {
        dispatch_host(state, args, timeout, memory)?
    };
    let Some(ready) = ready else {
        return Ok(CallbackStart::Return(0));
    };
    if let CallbackKind::XAsyncRunWork { block } = ready.kind
        && ready.callback.cancelled
    {
        let now = Instant::now();
        let now_ticks = state
            .hooks
            .is_attached()
            .then(|| state.clock.performance_count());
        let changed = {
            let mut queues = state.gdk_queues.lock().expect("GDK queue handle table");
            queues.callback_returned(ready, now, now_ticks)
        };
        if changed {
            state.gdk_queue_changed.notify_all();
            state.hooks.signal();
        }
        let outcome = super::xasync::complete_from_run(state, teb, memory, block, E_ABORT)?;
        return if let Some(outcome) = outcome {
            finish_submission(state, outcome, None, 1)
        } else {
            Ok(CallbackStart::Return(1))
        };
    }
    let args = ready.invoke_args.unwrap_or([
        ready.callback.context,
        u64::from(ready.callback.cancelled),
        0,
        0,
    ]);
    Ok(CallbackStart::Call {
        task: Box::new(DispatchTask {
            state: Arc::clone(state),
            owner: ready.owner,
            port: ready.port,
            termination: ready.termination,
            kind: ready.kind,
            follow_up: VecDeque::new(),
            in_follow_up: false,
        }),
        entry: ready.callback.entry,
        args,
    })
}

fn guest_hresult(result: Result<(), u32>) -> u64 {
    match result {
        Ok(()) => HResult::OK.guest_return(),
        Err(error) => HResult::from_win32(error).guest_return(),
    }
}

use crate::runtime::ServiceContext;

// Catalog handlers for the task-queue handle lifecycle. The submission,
// termination and dispatch services stay handwritten below: they reach the
// thread machinery, host time and the task-wait contracts the catalog does
// not model.

/// XTaskQueueCreate: open a queue whose port modes are dispatchable. A mode
/// beyond the documented range is invalid; automatic pool modes need the host
/// thread attachment.
pub fn xtask_queue_create(
    context: &mut ServiceContext<'_>,
    work_mode: u32,
    completion_mode: u32,
    output: u64,
) -> Result<u32, ExitReason> {
    let modes = [work_mode, completion_mode];
    if modes.iter().any(|mode| *mode > IMMEDIATE) {
        return Ok(guest_hresult(Err(ERROR_INVALID_PARAMETER)) as u32);
    }
    if modes
        .iter()
        .any(|mode| matches!(*mode, THREAD_POOL | SERIALIZED_THREAD_POOL))
        && !context.state.hooks.is_attached()
    {
        return Ok(guest_hresult(Err(ERROR_NOT_SUPPORTED)) as u32);
    }
    let mut queues = context
        .state
        .gdk_queues
        .lock()
        .expect("GDK queue handle table");
    Ok(guest_hresult(queues.open(None, None, modes, output, context.memory)) as u32)
}

/// XTaskQueueDuplicateHandle: a second handle on the same queue object,
/// with the object's own modes.
pub fn xtask_queue_duplicate_handle(
    context: &mut ServiceContext<'_>,
    handle: u64,
    output: u64,
) -> Result<u32, ExitReason> {
    let mut queues = context
        .state
        .gdk_queues
        .lock()
        .expect("GDK queue handle table");
    let Some(&object) = queues.queues.get(&handle) else {
        return Ok(guest_hresult(Err(ERROR_INVALID_HANDLE)) as u32);
    };
    Ok(guest_hresult(queues.open(Some(object), None, object.modes, output, context.memory)) as u32)
}

/// XTaskQueueCloseHandle: release one handle; waiters observe the change.
pub fn xtask_queue_close_handle(
    context: &mut ServiceContext<'_>,
    handle: u64,
) -> Result<(), ExitReason> {
    context
        .state
        .gdk_queues
        .lock()
        .expect("GDK queue handle table")
        .close(handle);
    context.state.gdk_queue_changed.notify_all();
    Ok(())
}

/// XTaskQueueGetPort: read one port value of a live queue.
pub fn xtask_queue_get_port(
    context: &mut ServiceContext<'_>,
    handle: u64,
    port_index: u32,
    output: u64,
) -> Result<u32, ExitReason> {
    let result = (|| {
        let queues = context
            .state
            .gdk_queues
            .lock()
            .expect("GDK queue handle table");
        let ports = queues.queues.get(&handle).ok_or(ERROR_INVALID_HANDLE)?;
        let port = ports
            .ports
            .get(port_index as usize)
            .ok_or(ERROR_INVALID_PARAMETER)?;
        if output == 0 {
            return Err(ERROR_INVALID_PARAMETER);
        }
        context
            .memory
            .write_u64(output, *port)
            .map_err(|_| ERROR_INVALID_PARAMETER)
    })();
    Ok(guest_hresult(result) as u32)
}

/// XTaskQueueCreateComposite: one queue forwarding onto two existing ports,
/// both of which must belong to live queues. Preserves the dispatch mode of
/// each source port.
pub fn xtask_queue_create_composite(
    context: &mut ServiceContext<'_>,
    work_port: u64,
    completion_port: u64,
    output: u64,
) -> Result<u32, ExitReason> {
    let mut queues = context
        .state
        .gdk_queues
        .lock()
        .expect("GDK queue handle table");
    let ports = [work_port, completion_port];
    let (Some(work_mode), Some(completion_mode)) = (
        queues.port_mode(work_port),
        queues.port_mode(completion_port),
    ) else {
        return Ok(guest_hresult(Err(ERROR_INVALID_HANDLE)) as u32);
    };
    Ok(guest_hresult(queues.open(
        None,
        Some(ports),
        [work_mode, completion_mode],
        output,
        context.memory,
    )) as u32)
}

/// XTaskQueueGetCurrentProcessTaskQueue: the machine-wide slot the blockless
/// XAsync operations fall back to, zero when nothing was set.
pub fn xtask_queue_get_current_process(
    context: &mut ServiceContext<'_>,
    output: u64,
) -> Result<bool, ExitReason> {
    let mut queues = context
        .state
        .gdk_queues
        .lock()
        .expect("GDK queue handle table");
    Ok(queues.get_process_queue(output, context.memory))
}

/// XTaskQueueSetCurrentProcessTaskQueue: store the handle as given; a dead
/// one simply fails the operations that later resolve through it, as the
/// void documentation validates nothing.
pub fn xtask_queue_set_current_process(
    context: &mut ServiceContext<'_>,
    handle: u64,
) -> Result<(), ExitReason> {
    context
        .state
        .gdk_queues
        .lock()
        .expect("GDK queue handle table")
        .set_process_queue(handle);
    Ok(())
}

pub(super) struct SubmissionOutcome {
    pub(super) monitors: Vec<(u64, [u64; 4])>,
    pub(super) immediate: Option<(u64, [u64; 4], CallbackKind)>,
}

fn spawn_pool_worker(
    state: &ServicesState,
    teb: u64,
    memory: &mut GuestMemory,
    owner: u64,
    port: u32,
    entry: u64,
    args: [u64; 4],
    kind: CallbackKind,
) -> Result<Result<(), u32>, ExitReason> {
    let request = ThreadRequest {
        stack: 0,
        start: entry,
        parameter: args[0],
        suspended: false,
        reservation: false,
        id_output: 0,
    };
    let worker_handle = state.create_thread(teb, memory, &request)?;
    if worker_handle == 0 {
        return Ok(Err(ERROR_OUTOFMEMORY));
    }
    let (object, _) = state
        .thread_handle(teb, worker_handle)
        .map_err(|_| ExitReason::ServiceAbiViolation)?;
    let worker_id = {
        let guard = object.lock().expect("guest thread object");
        match *guard {
            Waitable::Thread { id, .. } => id,
            _ => return Err(ExitReason::ServiceAbiViolation),
        }
    };
    {
        let mut table = state.threads.lock().expect("guest thread table");
        let cpu = table
            .threads
            .get_mut(&worker_id)
            .and_then(|thread| thread.cpu.as_mut())
            .ok_or(ExitReason::ServiceAbiViolation)?;
        cpu.set(Register::Rcx, args[0]);
        cpu.set(Register::Rdx, args[1]);
        cpu.set(Register::R8, args[2]);
        cpu.set(Register::R9, args[3]);
    }
    if !state.close_thread_waitable(worker_handle) {
        return Err(ExitReason::ServiceAbiViolation);
    }
    state
        .gdk_queues
        .lock()
        .expect("GDK queue handle table")
        .pool_workers
        .push(PoolWorker {
            id: worker_id,
            owner,
            port,
            kind,
            object,
            finished: false,
        });
    state.hooks.signal();
    Ok(Ok(()))
}

#[allow(clippy::too_many_arguments)] // mirrors the ABI-shaped callback parameters
pub(super) fn schedule_callback_plan(
    state: &ServicesState,
    teb: u64,
    memory: &mut GuestMemory,
    handle: u64,
    port: u32,
    entry: u64,
    args: [u64; 4],
    invoke_args: Option<[u64; 4]>,
    delay_ms: u32,
    kind: CallbackKind,
    terminated_hresult: u64,
) -> Result<Result<SubmissionOutcome, u64>, ExitReason> {
    if port > 1 || entry == 0 || memory.fetch_instruction_byte(entry).is_err() {
        return Ok(Err(guest_hresult(Err(ERROR_INVALID_PARAMETER))));
    }

    let (mode, owner, monitors) = {
        let mut queues = state.gdk_queues.lock().expect("GDK queue handle table");

        let Some(&queue) = queues.queues.get(&handle) else {
            return Ok(Err(guest_hresult(Err(ERROR_INVALID_HANDLE))));
        };

        if queues.terminated.contains(&queue.id) {
            return Ok(Err(terminated_hresult));
        }

        let mode = queue.modes[port as usize];
        let monitors = queues.monitors_for(handle, port);

        if mode == IMMEDIATE && delay_ms == 0 {
            return Ok(Ok(SubmissionOutcome {
                monitors,
                immediate: Some((entry, args, kind)),
            }));
        }

        if mode == THREAD_POOL && delay_ms == 0 {
            if !state.hooks.is_attached() {
                return Ok(Err(guest_hresult(Err(ERROR_NOT_SUPPORTED))));
            }
            (mode, queue.id, monitors)
        } else {
            if matches!(mode, THREAD_POOL | IMMEDIATE) && !state.hooks.is_attached() {
                return Ok(Err(guest_hresult(Err(ERROR_NOT_SUPPORTED))));
            }
            let ready_ticks = state.hooks.is_attached().then(|| {
                state
                    .clock
                    .performance_count()
                    .saturating_add(u64::from(delay_ms).saturating_mul(TICKS_PER_MILLI))
            });
            let callback = ScheduledCallback {
                owner: 0,
                termination: false,
                kind,
                ready_at: Instant::now() + Duration::from_millis(u64::from(delay_ms)),
                ready_ticks,
                invoke_args,
                callback: GuestCallback {
                    entry,
                    context: if invoke_args.is_none() { args[0] } else { 0 },
                    cancelled: false,
                },
            };
            if let Err(err) = queues.submit(handle, port, callback) {
                return Ok(Err(guest_hresult(Err(err))));
            }
            state.gdk_queue_changed.notify_all();
            state.hooks.signal();
            return Ok(Ok(SubmissionOutcome {
                monitors,
                immediate: None,
            }));
        }
    };
    let _ = mode;
    if let Err(err) = spawn_pool_worker(state, teb, memory, owner, port, entry, args, kind)? {
        return Ok(Err(guest_hresult(Err(err))));
    }
    Ok(Ok(SubmissionOutcome {
        monitors,
        immediate: None,
    }))
}

#[allow(clippy::too_many_arguments)] // mirrors the ABI-shaped callback parameters
pub(super) fn schedule_async_callback(
    state: &ServicesState,
    teb: u64,
    memory: &mut GuestMemory,
    handle: u64,
    port: u32,
    entry: u64,
    args: [u64; 4],
    delay_ms: u32,
) -> Result<Result<SubmissionOutcome, u32>, ExitReason> {
    let kind = if port == 0 {
        CallbackKind::XAsyncProvider
    } else {
        CallbackKind::XAsyncCompletion
    };
    let terminated_err = 995;
    match schedule_callback_plan(
        state,
        teb,
        memory,
        handle,
        port,
        entry,
        args,
        Some(args),
        delay_ms,
        kind,
        guest_hresult(Err(terminated_err)),
    )? {
        Ok(outcome) => Ok(Ok(outcome)),
        Err(hr) => {
            let code = (hr & 0xffff) as u32;
            Ok(Err(if code == 0 { ERROR_NOT_SUPPORTED } else { code }))
        }
    }
}

struct ChainTask {
    state: Arc<ServicesState>,
    remaining: VecDeque<(u64, [u64; 4], Option<CallbackKind>)>,
    current_kind: Option<CallbackKind>,
    post_task: Option<Box<dyn CallbackTask>>,
    return_value: u64,
    in_post_task: bool,
}

impl CallbackTask for ChainTask {
    fn resume(
        &mut self,
        result: u64,
        teb: u64,
        memory: &mut GuestMemory,
    ) -> Result<CallbackStep, ExitReason> {
        if self.in_post_task {
            return self
                .post_task
                .as_mut()
                .expect("post task")
                .resume(result, teb, memory);
        }
        if let Some(CallbackKind::XAsyncRunWork { block }) = self.current_kind.take() {
            let hr = result & 0xffff_ffff;
            if hr != 0x8000_000A
                && let Some(outcome) =
                    super::xasync::complete_from_run(&self.state, teb, memory, block, hr)?
            {
                for (entry, args) in outcome.monitors {
                    self.remaining.push_back((entry, args, None));
                }
                if let Some((entry, args, kind)) = outcome.immediate {
                    self.remaining.push_back((entry, args, Some(kind)));
                }
            }
        }
        if let Some((entry, args, kind)) = self.remaining.pop_front() {
            self.current_kind = kind;
            return Ok(CallbackStep::Call { entry, args });
        }
        if let Some(post) = self.post_task.as_mut() {
            self.in_post_task = true;
            return post.resume(result, teb, memory);
        }
        Ok(CallbackStep::Return(self.return_value))
    }
}

pub(super) fn finish_submission(
    state: &Arc<ServicesState>,
    outcome: SubmissionOutcome,
    post_task: Option<Box<dyn CallbackTask>>,
    return_value: u64,
) -> Result<CallbackStart, ExitReason> {
    let mut remaining: VecDeque<(u64, [u64; 4], Option<CallbackKind>)> = outcome
        .monitors
        .into_iter()
        .map(|(entry, args)| (entry, args, None))
        .collect();
    if let Some((entry, args, kind)) = outcome.immediate {
        remaining.push_back((entry, args, Some(kind)));
    }
    if let Some((entry, args, kind)) = remaining.pop_front() {
        return Ok(CallbackStart::Call {
            task: Box::new(ChainTask {
                state: Arc::clone(state),
                remaining,
                current_kind: kind,
                post_task,
                return_value,
                in_post_task: false,
            }),
            entry,
            args,
        });
    }
    if post_task.is_some() {
        return Err(ExitReason::ServiceAbiViolation);
    }
    Ok(CallbackStart::Return(return_value))
}

/// Start at most one queued callback for a serialized port on each scheduler
/// turn. The next worker starts only after the prior worker's guest thread
/// has returned, so callback entry and thread affinity remain guest-visible.
pub(crate) fn pump_serialized_callback(
    state: &ServicesState,
    parent_teb: u64,
    memory: &mut GuestMemory,
) -> Result<(), ExitReason> {
    let (completed_runs, item) = {
        let mut queues = state.gdk_queues.lock().expect("GDK queue handle table");
        let now = Instant::now();
        let now_ticks = state.clock.performance_count();
        let worker_changed = queues.refresh_pool_workers(now, Some(now_ticks));
        let completed_runs = std::mem::take(&mut queues.completed_run_results);
        let waiter_changed = queues.poll_waiters(None, parent_teb, now, Some(now_ticks));
        if worker_changed || waiter_changed {
            state.gdk_queue_changed.notify_all();
            state.hooks.signal();
        }
        let candidates: Vec<_> = queues
            .queues
            .values()
            .copied()
            .flat_map(|queue| (0..2).map(move |port| (queue, port)))
            .filter(|(queue, port)| {
                matches!(
                    queue.modes[*port],
                    SERIALIZED_THREAD_POOL | THREAD_POOL | IMMEDIATE
                )
            })
            .collect();
        let mut selected = None;
        for (queue, port) in candidates {
            if queue.modes[port] == SERIALIZED_THREAD_POOL
                && (queues
                    .serialized_dispatches
                    .contains(&(queue.id, port as u32))
                    || queues.pool_workers.iter().any(|worker| {
                        worker.owner == queue.id && worker.port == port as u32 && !worker.finished
                    }))
            {
                continue;
            }
            let Some(pending) = queues.pending.get_mut(&queue.ports[port]) else {
                continue;
            };
            let Some(index) = pending.iter().position(|item| {
                item.owner == queue.id
                    && item
                        .ready_ticks
                        .is_none_or(|deadline| deadline <= now_ticks)
            }) else {
                continue;
            };
            let callback = pending.remove(index).expect("selected callback");
            selected = Some((queue.id, port as u32, callback));
            break;
        }
        (completed_runs, selected)
    };
    for (block, exit_code) in completed_runs {
        let hr = u64::from(exit_code);
        if hr != 0x8000_000A
            && let Some(outcome) =
                super::xasync::complete_from_run(state, parent_teb, memory, block, hr)?
            && let Some((entry, args, kind)) = outcome.immediate
        {
            let _ = spawn_pool_worker(state, parent_teb, memory, 0, 1, entry, args, kind)?;
        }
    }
    let Some((owner, port, callback)) = item else {
        return Ok(());
    };
    if let CallbackKind::XAsyncRunWork { block } = callback.kind
        && callback.callback.cancelled
    {
        let now = Instant::now();
        let now_ticks = state.clock.performance_count();
        {
            let mut queues = state.gdk_queues.lock().expect("GDK queue handle table");
            queues.callback_returned(
                ReadyCallback {
                    owner,
                    port,
                    termination: callback.termination,
                    kind: callback.kind,
                    callback: callback.callback,
                    invoke_args: callback.invoke_args,
                },
                now,
                Some(now_ticks),
            );
        }
        if let Some(outcome) =
            super::xasync::complete_from_run(state, parent_teb, memory, block, E_ABORT)?
            && let Some((entry, args, kind)) = outcome.immediate
        {
            let _ = spawn_pool_worker(state, parent_teb, memory, 0, 1, entry, args, kind)?;
        }
        state.gdk_queue_changed.notify_all();
        state.hooks.signal();
        return Ok(());
    }
    let args = callback.invoke_args.unwrap_or([
        callback.callback.context,
        u64::from(callback.callback.cancelled),
        0,
        0,
    ]);
    spawn_pool_worker(
        state,
        parent_teb,
        memory,
        owner,
        port,
        callback.callback.entry,
        args,
        callback.kind,
    )?
    .map_err(|_| ExitReason::ServiceAbiViolation)?;
    Ok(())
}

pub(crate) fn serialized_deadline(state: &ServicesState) -> Option<u64> {
    let queues = state.gdk_queues.lock().expect("GDK queue handle table");
    queues
        .queues
        .values()
        .flat_map(|queue| {
            queue.ports.iter().enumerate().filter_map(|(port, handle)| {
                if !matches!(
                    queue.modes[port],
                    SERIALIZED_THREAD_POOL | THREAD_POOL | IMMEDIATE
                ) || (queue.modes[port] == SERIALIZED_THREAD_POOL
                    && (queues
                        .serialized_dispatches
                        .contains(&(queue.id, port as u32))
                        || queues.pool_workers.iter().any(|worker| {
                            worker.owner == queue.id
                                && worker.port == port as u32
                                && !worker.finished
                        })))
                {
                    return None;
                }
                queues.pending.get(handle).and_then(|pending| {
                    pending
                        .iter()
                        .filter(|item| item.owner == queue.id)
                        .filter_map(|item| item.ready_ticks)
                        .min()
                })
            })
        })
        .min()
}

pub(super) fn register(registry: &mut ImportRegistry, state: &Arc<ServicesState>) {
    for (symbol, delayed) in [
        ("XTaskQueueSubmitCallback", false),
        ("XTaskQueueSubmitDelayedCallback", true),
    ] {
        let submit = Arc::clone(state);
        registry.register_callback_task(
            MODULE,
            symbol,
            ServiceStatus::Partial,
            move |args, teb, memory, _| {
                let (delay, context, entry) = if delayed {
                    let Ok(entry) = args.get(4, memory) else {
                        return Ok(CallbackStart::Return(guest_hresult(Err(
                            ERROR_INVALID_PARAMETER,
                        ))));
                    };
                    (args.r8 as u32, args.r9, entry)
                } else {
                    (0, args.r8, args.r9)
                };
                match schedule_callback_plan(
                    &submit,
                    teb,
                    memory,
                    args.rcx,
                    args.rdx as u32,
                    entry,
                    [context, 0, 0, 0],
                    None,
                    delay,
                    CallbackKind::Standard,
                    E_ABORT,
                )? {
                    Ok(outcome) => {
                        finish_submission(&submit, outcome, None, HResult::OK.guest_return())
                    }
                    Err(hr) => Ok(CallbackStart::Return(hr)),
                }
            },
        );
    }

    let register_monitor = Arc::clone(state);
    registry.register_with_status(
        MODULE,
        "XTaskQueueRegisterMonitor",
        ServiceStatus::Partial,
        move |args, _, memory| {
            let mut queues = register_monitor
                .gdk_queues
                .lock()
                .expect("GDK queue handle table");
            Ok(guest_hresult(queues.register_monitor(
                args.rcx, args.rdx, args.r8, args.r9, memory,
            )))
        },
    );

    let unregister_monitor = Arc::clone(state);
    registry.register_with_status(
        MODULE,
        "XTaskQueueUnregisterMonitor",
        ServiceStatus::Partial,
        move |args, _, _| {
            unregister_monitor
                .gdk_queues
                .lock()
                .expect("GDK queue handle table")
                .unregister_monitor(args.rcx, args.rdx);
            Ok(0)
        },
    );

    let register_waiter = Arc::clone(state);
    registry.register_with_status(
        MODULE,
        "XTaskQueueRegisterWaiter",
        ServiceStatus::Partial,
        move |args, _, memory| {
            let queue = args.rcx;
            let port = args.rdx as u32;
            let wait_handle = args.r8;
            let context = args.r9;
            let Ok(entry) = args.get(4, memory) else {
                return Ok(guest_hresult(Err(ERROR_INVALID_PARAMETER)));
            };
            let Ok(token_out) = args.get(5, memory) else {
                return Ok(guest_hresult(Err(ERROR_INVALID_PARAMETER)));
            };
            let waitable = {
                let objects = register_waiter.objects.lock().expect("guest object state");
                match super::events::waitable_for_handle(
                    objects.handles.get(&wait_handle),
                    wait_handle,
                ) {
                    Ok(waitable) => Arc::clone(waitable),
                    Err(err) => return Ok(guest_hresult(Err(err))),
                }
            };
            let result = {
                let mut queues = register_waiter
                    .gdk_queues
                    .lock()
                    .expect("GDK queue handle table");
                queues.register_waiter(queue, port, waitable, context, entry, token_out, memory)
            };
            match result {
                Ok(()) => {
                    register_waiter.gdk_queue_changed.notify_all();
                    register_waiter.hooks.signal();
                    Ok(HResult::OK.guest_return())
                }
                Err(hr) => Ok(hr),
            }
        },
    );

    let unregister_waiter = Arc::clone(state);
    registry.register_with_status(
        MODULE,
        "XTaskQueueUnregisterWaiter",
        ServiceStatus::Partial,
        move |args, _, _| {
            unregister_waiter
                .gdk_queues
                .lock()
                .expect("GDK queue handle table")
                .unregister_waiter(args.rcx, args.rdx);
            Ok(0)
        },
    );

    let is_empty = Arc::clone(state);
    registry.register_with_status(
        MODULE,
        "XTaskQueueIsEmpty",
        ServiceStatus::Partial,
        move |args, _, _| {
            let empty = is_empty
                .gdk_queues
                .lock()
                .expect("GDK queue handle table")
                .port_is_empty(args.rcx, args.rdx as u32);
            Ok(u64::from(empty == Some(true)))
        },
    );

    let set_time_sensitive = Arc::clone(state);
    registry.register_with_status(
        MODULE,
        "XThreadSetTimeSensitive",
        ServiceStatus::Partial,
        move |args, cpu, _| {
            let mut queues = set_time_sensitive
                .gdk_queues
                .lock()
                .expect("GDK queue handle table");
            if args.rcx & 0xff != 0 {
                queues.time_sensitive.insert(cpu.gs_base);
            } else {
                queues.time_sensitive.remove(&cpu.gs_base);
            }
            Ok(HResult::OK.guest_return())
        },
    );

    let is_time_sensitive = Arc::clone(state);
    registry.register_with_status(
        MODULE,
        "XThreadIsTimeSensitive",
        ServiceStatus::Partial,
        move |_, cpu, _| {
            let queues = is_time_sensitive
                .gdk_queues
                .lock()
                .expect("GDK queue handle table");
            Ok(u64::from(queues.time_sensitive.contains(&cpu.gs_base)))
        },
    );

    registry.register_with_status(
        MODULE,
        "XThreadAssertNotTimeSensitive",
        ServiceStatus::Partial,
        move |_, _, _| Ok(0),
    );
    // The process queue pair: one machine-wide slot the blockless XAsync
    // operations fall back to, exactly as the documentation describes the
    // arrangement. Set validates the handle is a live queue; Get answers
    // zero when nothing was set, as a null pointer answers there.
    let terminate = Arc::clone(state);
    registry.register_with_status(
        MODULE,
        "XTaskQueueTerminate",
        ServiceStatus::Partial,
        move |args, cpu, memory| {
            let wait = args.rdx as u8 != 0;
            let (context, entry) = (args.r8, args.r9);
            if entry != 0 && memory.fetch_instruction_byte(entry).is_err() {
                return Ok(guest_hresult(Err(ERROR_INVALID_PARAMETER)));
            }
            let now = Instant::now();
            let now_ticks = terminate
                .hooks
                .is_attached()
                .then(|| terminate.clock.performance_count());
            let started = {
                let mut queues = terminate.gdk_queues.lock().expect("GDK queue handle table");
                queues.terminate(args.rcx, context, entry, now, now_ticks)
            };
            let (started, pool_worker_ids) = match started {
                Ok(started) => started,
                Err(error) => return Ok(guest_hresult(Err(error))),
            };
            if started {
                if !pool_worker_ids.is_empty() {
                    let mut table = terminate.threads.lock().expect("guest thread table");
                    for id in pool_worker_ids {
                        if let Some(thread) = table.threads.get_mut(&id)
                            && let Some(cpu) = &mut thread.cpu
                        {
                            cpu.set(Register::Rdx, 1);
                        }
                    }
                }
                terminate.gdk_queue_changed.notify_all();
                terminate.hooks.signal();
            }
            if !wait {
                return Ok(0);
            }
            if terminate.hooks.is_attached() {
                let complete = {
                    let now = Instant::now();
                    let now_ticks = terminate
                        .hooks
                        .is_attached()
                        .then(|| terminate.clock.performance_count());
                    terminate
                        .gdk_queues
                        .lock()
                        .expect("GDK queue handle table")
                        .termination_complete(args.rcx, now, now_ticks)
                };
                if complete {
                    clear_task_wait(&terminate, cpu.gs_base);
                    return Ok(0);
                }
                update_task_wait(&terminate, cpu.gs_base, None, None);
                return Err(ExitReason::GuestBlocked);
            }
            let mut queues = terminate.gdk_queues.lock().expect("GDK queue handle table");
            loop {
                let now = Instant::now();
                if queues.termination_complete(args.rcx, now, None) {
                    break;
                }
                queues = terminate
                    .gdk_queue_changed
                    .wait(queues)
                    .expect("GDK queue handle table");
            }
            Ok(0)
        },
    );
    let dispatch = Arc::clone(state);
    registry.register_callback_task(
        MODULE,
        "XTaskQueueDispatch",
        ServiceStatus::Partial,
        move |args, teb, memory, _| dispatch_start(&dispatch, args, teb, memory),
    );
}

#[cfg(test)]
mod wave73_tests {
    use super::*;
    use crate::memory::MemoryPermissions;

    #[test]
    fn wave73_process_queue_owns_independent_handles() {
        let mut queues = QueueHandles::default();
        let mut memory = GuestMemory::new();

        memory
            .map_region(0x1000, 0x1000, MemoryPermissions::READ_WRITE)
            .unwrap();

        queues.set_process_queue(0);
        assert!(!queues.get_process_queue(0x1000, &mut memory));
        assert_eq!(memory.read_u64(0x1000).unwrap(), 0);

        queues
            .open(None, None, [MANUAL, MANUAL], 0x1000, &mut memory)
            .unwrap();

        let original = memory.read_u64(0x1000).unwrap();
        let object = queues.queues[&original].id;

        queues.set_process_queue(original);

        let owned = queues.process_queue();

        assert_ne!(original, owned);
        assert_eq!(queues.queues[&owned].id, object);

        queues.close(original);

        assert!(queues.contains(owned));

        assert!(queues.get_process_queue(0x1008, &mut memory));

        let returned = memory.read_u64(0x1008).unwrap();

        assert_ne!(returned, owned);
        assert_eq!(queues.queues[&returned].id, object);

        queues.close(returned);

        assert!(queues.contains(owned));

        queues.set_process_queue(0);

        assert_eq!(queues.open_count(), 0);
        assert_eq!(queues.process_queue(), 0);

        assert!(!queues.get_process_queue(0x1008, &mut memory));
        assert_eq!(memory.read_u64(0x1008).unwrap(), 0);
    }
}

#[cfg(test)]
mod wave74_tests {
    use super::*;

    #[test]
    fn wave74_default_queue_initializes_once() {
        let mut queues = QueueHandles::default();
        let handle = queues.ensure_process_queue();

        assert_ne!(handle, 0);
        assert_eq!(queues.queues[&handle].modes, [THREAD_POOL, THREAD_POOL]);

        assert_eq!(queues.ensure_process_queue(), handle);
        assert_eq!(queues.open_count(), 1);

        queues.set_process_queue(0);
        assert_eq!(queues.ensure_process_queue(), 0);
        assert_eq!(queues.open_count(), 0);
    }

    #[test]
    fn wave74_explicit_null_prevents_default_creation() {
        let mut queues = QueueHandles::default();

        queues.set_process_queue(0);

        assert_eq!(queues.ensure_process_queue(), 0);
        assert_eq!(queues.open_count(), 0);
    }
}

#[cfg(test)]
mod wave80_lifecycle_tests {
    use super::*;
    use crate::memory::MemoryPermissions;

    #[test]
    fn wave80_internal_process_queue_is_not_guest_leak() {
        let mut queues = QueueHandles::default();

        let internal = queues.ensure_process_queue();
        assert_ne!(internal, 0);

        assert_eq!(queues.active_runtime_resources(), 0);

        let mut memory = GuestMemory::new();

        memory
            .map_region(0x1000, 0x1000, MemoryPermissions::READ_WRITE)
            .unwrap();

        assert!(queues.get_process_queue(0x1000, &mut memory));

        let duplicate = memory.read_u64(0x1000).unwrap();

        assert_ne!(duplicate, 0);
        assert_ne!(duplicate, internal);
        assert_eq!(queues.active_runtime_resources(), 1);

        queues.close(duplicate);

        assert_eq!(queues.active_runtime_resources(), 0);

        queues.close_all();

        assert_eq!(queues.active_runtime_resources(), 0);
    }
}

#[cfg(test)]
mod phoenix_queue_completion_tests {
    use super::*;

    #[test]
    fn pending_worker_completion_results_survive_until_drain() {
        let mut queues = QueueHandles::default();
        queues.completed_run_results.push((0x1000, 0));
        queues.completed_run_results.push((0x2000, 0x8000_4004));
        let results = std::mem::take(&mut queues.completed_run_results);
        assert_eq!(results, vec![(0x1000, 0), (0x2000, 0x8000_4004)]);
        assert!(queues.completed_run_results.is_empty());
    }

    use crate::cpu::CpuState;
    use crate::import_table::ImportName;
    use crate::memory::MemoryPermissions;
    use crate::services::{MockClock, register_standard_services};

    #[test]
    fn composite_queue_preserves_source_port_modes() {
        let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
        let mut registry = ImportRegistry::new();
        register_standard_services(&mut registry, Arc::clone(&state));
        let mut memory = GuestMemory::new();
        memory
            .map_region(0x1000, 0x1000, MemoryPermissions::READ_WRITE)
            .unwrap();
        let mut cpu = CpuState::new(0x1000, 0x1800);
        let create = registry
            .binding(MODULE, "XTaskQueueCreate")
            .unwrap()
            .handler
            .clone();
        let get_port = registry
            .binding(MODULE, "XTaskQueueGetPort")
            .unwrap()
            .handler
            .clone();
        let composite = registry
            .binding(MODULE, "XTaskQueueCreateComposite")
            .unwrap()
            .handler
            .clone();
        let close = registry
            .binding(MODULE, "XTaskQueueCloseHandle")
            .unwrap()
            .handler
            .clone();

        // Queue 1: (IMMEDIATE, MANUAL), Queue 2: (MANUAL, IMMEDIATE)
        assert_eq!(
            create(
                &Win64Args {
                    rcx: u64::from(IMMEDIATE),
                    rdx: u64::from(MANUAL),
                    r8: 0x1000,
                    r9: 0,
                    rsp: 0x1800,
                },
                &mut cpu,
                &mut memory,
            )
            .unwrap(),
            0
        );
        let q1 = memory.read_u64(0x1000).unwrap();
        assert_eq!(
            create(
                &Win64Args {
                    rcx: u64::from(MANUAL),
                    rdx: u64::from(IMMEDIATE),
                    r8: 0x1008,
                    r9: 0,
                    rsp: 0x1800,
                },
                &mut cpu,
                &mut memory,
            )
            .unwrap(),
            0
        );
        let q2 = memory.read_u64(0x1008).unwrap();

        assert_eq!(
            get_port(
                &Win64Args {
                    rcx: q1,
                    rdx: 0,
                    r8: 0x1010,
                    r9: 0,
                    rsp: 0x1800,
                },
                &mut cpu,
                &mut memory,
            )
            .unwrap(),
            0
        );
        let p_imm = memory.read_u64(0x1010).unwrap();
        assert_eq!(
            get_port(
                &Win64Args {
                    rcx: q2,
                    rdx: 0,
                    r8: 0x1018,
                    r9: 0,
                    rsp: 0x1800,
                },
                &mut cpu,
                &mut memory,
            )
            .unwrap(),
            0
        );
        let p_man = memory.read_u64(0x1018).unwrap();

        assert_eq!(
            composite(
                &Win64Args {
                    rcx: p_imm,
                    rdx: p_man,
                    r8: 0x1020,
                    r9: 0,
                    rsp: 0x1800,
                },
                &mut cpu,
                &mut memory,
            )
            .unwrap(),
            0
        );
        let comp = memory.read_u64(0x1020).unwrap();
        assert_eq!(
            state.gdk_queues.lock().unwrap().queues[&comp].modes,
            [IMMEDIATE, MANUAL]
        );
        let _ = close(
            &Win64Args {
                rcx: q1,
                rdx: 0,
                r8: 0,
                r9: 0,
                rsp: 0x1800,
            },
            &mut cpu,
            &mut memory,
        );
        let _ = close(
            &Win64Args {
                rcx: q2,
                rdx: 0,
                r8: 0,
                r9: 0,
                rsp: 0x1800,
            },
            &mut cpu,
            &mut memory,
        );
        assert!(state.gdk_queues.lock().unwrap().contains(comp));
    }

    #[test]
    fn immediate_mode_and_monitors_and_waiters_and_time_sensitivity() {
        let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
        let mut registry = ImportRegistry::new();
        register_standard_services(&mut registry, Arc::clone(&state));
        let mut memory = GuestMemory::new();
        memory
            .map_region(0x1000, 0x1000, MemoryPermissions::READ_WRITE)
            .unwrap();
        memory
            .map_region_with_data(0x3000, 0x1000, MemoryPermissions::READ_EXECUTE, &[0xc3])
            .unwrap();
        let mut cpu = CpuState::new(0x1000, 0x1800);

        // Thread time sensitivity
        let set_ts = registry
            .binding(MODULE, "XThreadSetTimeSensitive")
            .unwrap()
            .handler
            .clone();
        let is_ts = registry
            .binding(MODULE, "XThreadIsTimeSensitive")
            .unwrap()
            .handler
            .clone();
        let assert_not_ts = registry
            .binding(MODULE, "XThreadAssertNotTimeSensitive")
            .unwrap()
            .handler
            .clone();
        let base_args = Win64Args {
            rcx: 0,
            rdx: 0,
            r8: 0,
            r9: 0,
            rsp: 0x1800,
        };
        assert_eq!(is_ts(&base_args, &mut cpu, &mut memory).unwrap(), 0);
        assert_eq!(
            set_ts(
                &Win64Args {
                    rcx: 1,
                    ..base_args
                },
                &mut cpu,
                &mut memory,
            )
            .unwrap(),
            0
        );
        assert_eq!(is_ts(&base_args, &mut cpu, &mut memory).unwrap(), 1);
        assert_eq!(
            set_ts(
                &Win64Args {
                    rcx: 0,
                    ..base_args
                },
                &mut cpu,
                &mut memory,
            )
            .unwrap(),
            0
        );
        assert_eq!(is_ts(&base_args, &mut cpu, &mut memory).unwrap(), 0);
        assert_eq!(assert_not_ts(&base_args, &mut cpu, &mut memory).unwrap(), 0);

        // Immediate mode + monitor registration
        let create = registry
            .binding(MODULE, "XTaskQueueCreate")
            .unwrap()
            .handler
            .clone();
        assert_eq!(
            create(
                &Win64Args {
                    rcx: u64::from(IMMEDIATE),
                    rdx: u64::from(MANUAL),
                    r8: 0x1000,
                    r9: 0,
                    rsp: 0x1800,
                },
                &mut cpu,
                &mut memory,
            )
            .unwrap(),
            0
        );
        let q = memory.read_u64(0x1000).unwrap();

        let reg_mon = registry
            .binding(MODULE, "XTaskQueueRegisterMonitor")
            .unwrap()
            .handler
            .clone();
        let unreg_mon = registry
            .binding(MODULE, "XTaskQueueUnregisterMonitor")
            .unwrap()
            .handler
            .clone();
        assert_eq!(
            reg_mon(
                &Win64Args {
                    rcx: q,
                    rdx: 0x55,
                    r8: 0x3000,
                    r9: 0x1008,
                    rsp: 0x1800,
                },
                &mut cpu,
                &mut memory,
            )
            .unwrap(),
            0
        );
        let mon_token = memory.read_u64(0x1008).unwrap();
        assert_ne!(mon_token, 0);

        // Submit to IMMEDIATE port 0: monitor fires first, then immediate callback
        let start = registry
            .start_callback_task(
                MODULE,
                &ImportName::Name("XTaskQueueSubmitCallback".into()),
                &Win64Args {
                    rcx: q,
                    rdx: 0,
                    r8: 0x77,
                    r9: 0x3000,
                    rsp: 0x1800,
                },
                0,
                &mut memory,
                0,
            )
            .unwrap();
        let CallbackStart::Call {
            mut task,
            entry,
            args,
        } = start
        else {
            panic!("expected monitor + immediate call chain");
        };
        assert_eq!(entry, 0x3000);
        assert_eq!(args, [0x55, q, 0, 0]);
        let CallbackStep::Call { entry, args } = task.resume(0, 0, &mut memory).unwrap() else {
            panic!("expected immediate callback after monitor");
        };
        assert_eq!(entry, 0x3000);
        assert_eq!(args, [0x77, 0, 0, 0]);
        assert!(matches!(
            task.resume(0, 0, &mut memory).unwrap(),
            CallbackStep::Return(0)
        ));

        // Unregister monitor and verify only immediate callback runs
        assert_eq!(
            unreg_mon(
                &Win64Args {
                    rcx: q,
                    rdx: mon_token,
                    ..base_args
                },
                &mut cpu,
                &mut memory,
            )
            .unwrap(),
            0
        );
        let start = registry
            .start_callback_task(
                MODULE,
                &ImportName::Name("XTaskQueueSubmitCallback".into()),
                &Win64Args {
                    rcx: q,
                    rdx: 0,
                    r8: 0x88,
                    r9: 0x3000,
                    rsp: 0x1800,
                },
                0,
                &mut memory,
                0,
            )
            .unwrap();
        let CallbackStart::Call {
            mut task,
            entry,
            args,
        } = start
        else {
            panic!("expected immediate callback");
        };
        assert_eq!(entry, 0x3000);
        assert_eq!(args, [0x88, 0, 0, 0]);
        assert!(matches!(
            task.resume(0, 0, &mut memory).unwrap(),
            CallbackStep::Return(0)
        ));

        // Waiter registration on MANUAL port 1 with auto-reset event
        let create_event = registry
            .binding("kernel32.dll", "CreateEventW")
            .unwrap()
            .handler
            .clone();
        let set_event = registry
            .binding("kernel32.dll", "SetEvent")
            .unwrap()
            .handler
            .clone();
        let ev = create_event(
            &Win64Args {
                rcx: 0,
                rdx: 0,
                r8: 0,
                r9: 0,
                rsp: 0x1800,
            },
            &mut cpu,
            &mut memory,
        )
        .unwrap();
        assert_ne!(ev, 0);

        let reg_waiter = registry
            .binding(MODULE, "XTaskQueueRegisterWaiter")
            .unwrap()
            .handler
            .clone();
        let unreg_waiter = registry
            .binding(MODULE, "XTaskQueueUnregisterWaiter")
            .unwrap()
            .handler
            .clone();
        memory.write_u64(0x1828, 0x3000).unwrap();
        memory.write_u64(0x1830, 0x1028).unwrap();
        assert_eq!(
            reg_waiter(
                &Win64Args {
                    rcx: q,
                    rdx: 1,
                    r8: ev,
                    r9: 0x99,
                    rsp: 0x1800,
                },
                &mut cpu,
                &mut memory,
            )
            .unwrap(),
            0
        );
        let waiter_token = memory.read_u64(0x1028).unwrap();
        assert_ne!(waiter_token, 0);

        // Unsignaled event -> dispatch returns 0
        assert!(matches!(
            registry
                .start_callback_task(
                    MODULE,
                    &ImportName::Name("XTaskQueueDispatch".into()),
                    &Win64Args {
                        rcx: q,
                        rdx: 1,
                        r8: 0,
                        r9: 0,
                        rsp: 0x1800,
                    },
                    0,
                    &mut memory,
                    0,
                )
                .unwrap(),
            CallbackStart::Return(0)
        ));

        // Signal event -> dispatch fires waiter once
        assert_eq!(
            set_event(
                &Win64Args {
                    rcx: ev,
                    ..base_args
                },
                &mut cpu,
                &mut memory,
            )
            .unwrap(),
            1
        );
        let CallbackStart::Call {
            mut task,
            entry,
            args,
        } = registry
            .start_callback_task(
                MODULE,
                &ImportName::Name("XTaskQueueDispatch".into()),
                &Win64Args {
                    rcx: q,
                    rdx: 1,
                    r8: 0,
                    r9: 0,
                    rsp: 0x1800,
                },
                0,
                &mut memory,
                0,
            )
            .unwrap()
        else {
            panic!("expected waiter callback on dispatch");
        };
        assert_eq!(entry, 0x3000);
        assert_eq!(args, [0x99, 0, 0, 0]);
        assert!(matches!(
            task.resume(0, 0, &mut memory).unwrap(),
            CallbackStep::Return(1)
        ));

        // Auto-reset consumed signal -> second dispatch returns 0
        assert!(matches!(
            registry
                .start_callback_task(
                    MODULE,
                    &ImportName::Name("XTaskQueueDispatch".into()),
                    &Win64Args {
                        rcx: q,
                        rdx: 1,
                        r8: 0,
                        r9: 0,
                        rsp: 0x1800,
                    },
                    0,
                    &mut memory,
                    0,
                )
                .unwrap(),
            CallbackStart::Return(0)
        ));

        // Unregister waiter, signal again -> dispatch returns 0
        assert_eq!(
            unreg_waiter(
                &Win64Args {
                    rcx: q,
                    rdx: waiter_token,
                    ..base_args
                },
                &mut cpu,
                &mut memory,
            )
            .unwrap(),
            0
        );
        assert_eq!(
            set_event(
                &Win64Args {
                    rcx: ev,
                    ..base_args
                },
                &mut cpu,
                &mut memory,
            )
            .unwrap(),
            1
        );
        assert!(matches!(
            registry
                .start_callback_task(
                    MODULE,
                    &ImportName::Name("XTaskQueueDispatch".into()),
                    &Win64Args {
                        rcx: q,
                        rdx: 1,
                        r8: 0,
                        r9: 0,
                        rsp: 0x1800,
                    },
                    0,
                    &mut memory,
                    0,
                )
                .unwrap(),
            CallbackStart::Return(0)
        ));
    }
}
