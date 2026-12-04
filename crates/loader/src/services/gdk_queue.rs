// SPDX-License-Identifier: GPL-3.0-or-later

//! Handle ownership for the documented Manual and ThreadPool GDK task queue subset.

use super::ServicesState;
use super::events::{INFINITE, TICKS_PER_MILLI, Waitable};
use super::threads::{Pending, ThreadRequest};
use super::{ERROR_INVALID_HANDLE, ERROR_INVALID_PARAMETER, ERROR_NOT_SUPPORTED, GuestObject};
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

#[derive(Default)]
pub(super) struct QueueHandles {
    last_id: u64,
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
    serialized_dispatches: BTreeSet<(u64, u32)>,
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
    callback: GuestCallback,
    invoke_args: Option<[u64; 4]>,
}

struct PoolWorker {
    id: u32,
    owner: u64,
    port: u32,
    object: Arc<Mutex<Waitable>>,
    finished: bool,
}

fn pool_worker_finished(worker: &PoolWorker) -> bool {
    matches!(
        *worker.object.lock().expect("guest thread object"),
        Waitable::Thread {
            exit_code: Some(_),
            ..
        }
    )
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
        self.serialized_dispatches.clear();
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
            }
            for port in queue.ports {
                if !self.queues.values().any(|live| live.ports.contains(&port)) {
                    self.pending.remove(&port);
                }
            }
        }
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

    /// XAsync schedules a provider invocation: the callback is the provider
    /// entry invoked with the operation code and the data pointer, which
    /// the standard context-and-cancelled pair cannot express - the
    /// arguments travel with the callback itself. Manual ports only: a
    /// thread-pool worker starts at the entry with the context alone, so
    /// the provider's contract cannot be honored there yet.
    pub(super) fn schedule_provider(
        &mut self,
        block: u64,
        handle: u64,
        entry: u64,
        data: u64,
        op: u64,
        delay_ms: u32,
    ) -> Result<(), u32> {
        let _ = block;
        let Some(queue) = self.queues.get(&handle) else {
            return Err(ERROR_INVALID_HANDLE);
        };
        if queue.modes[0] != MANUAL {
            return Err(ERROR_NOT_SUPPORTED);
        }
        let callback = ScheduledCallback {
            owner: 0,
            termination: false,
            ready_at: Instant::now() + Duration::from_millis(u64::from(delay_ms)),
            ready_ticks: None,
            invoke_args: Some([op, data, 0, 0]),
            callback: GuestCallback {
                entry,
                context: 0,
                cancelled: false,
            },
        };
        self.submit(handle, 0, callback)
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
        for worker in &mut self.pool_workers {
            if !worker.finished && pool_worker_finished(worker) {
                worker.finished = true;
                finished.push((worker.owner, worker.port));
            }
        }
        let mut owners = BTreeSet::new();
        for (owner, port) in finished {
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
        self.refresh_pool_workers(now, now_ticks);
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
    memory: &GuestMemory,
    clock_ticks: Option<u64>,
) -> Result<DispatchPoll, ExitReason> {
    let Some(&queue) = queues.queues.get(&handle) else {
        return Ok(DispatchPoll::Done);
    };
    let Some(&port) = queue.ports.get(selector as usize) else {
        return Ok(DispatchPoll::Done);
    };
    queues.refresh_pool_workers(Instant::now(), clock_ticks);
    let terminated = queues.terminated.contains(&queue.id);
    let work_remaining = queues
        .terminations
        .get(&queue.id)
        .map_or(0, |termination| termination.work_remaining);
    let now = Instant::now();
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
        let poll = poll_dispatch(&mut queues, args.rcx, args.rdx as u32, memory, None)?;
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
}

impl CallbackTask for DispatchTask {
    fn resume(&mut self, _: u64, _: u64, _: &mut GuestMemory) -> Result<CallbackStep, ExitReason> {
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

/// XTaskQueueCreate: open a queue whose port modes are dispatchable. The
/// immediate mode is not supported honestly; a mode beyond the documented
/// range is invalid; automatic pool modes need
/// the host thread attachment.
pub fn xtask_queue_create(
    context: &mut ServiceContext<'_>,
    work_mode: u32,
    completion_mode: u32,
    output: u64,
) -> Result<u32, ExitReason> {
    let modes = [work_mode, completion_mode];
    if modes.contains(&IMMEDIATE) {
        return Ok(guest_hresult(Err(ERROR_NOT_SUPPORTED)) as u32);
    }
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
/// both of which must belong to live queues.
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
    if ports
        .iter()
        .any(|port| !queues.queues.values().any(|live| live.ports.contains(port)))
    {
        return Ok(guest_hresult(Err(ERROR_INVALID_HANDLE)) as u32);
    }
    Ok(
        guest_hresult(queues.open(None, Some(ports), [MANUAL, MANUAL], output, context.memory))
            as u32,
    )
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
) -> Result<Result<(), u32>, ExitReason> {
    if port > 1 || entry == 0 || memory.fetch_instruction_byte(entry).is_err() {
        return Ok(Err(ERROR_INVALID_PARAMETER));
    }

    let owner = {
        let mut queues = state.gdk_queues.lock().expect("GDK queue handle table");

        let Some(&queue) = queues.queues.get(&handle) else {
            return Ok(Err(ERROR_INVALID_HANDLE));
        };

        if queues.terminated.contains(&queue.id) {
            return Ok(Err(995));
        }

        match queue.modes[port as usize] {
            MANUAL => {
                let result = if port == 0 {
                    queues.schedule_provider(0, handle, entry, args[1], args[0], delay_ms)
                } else {
                    queues.schedule_completion(args[0], handle, entry)
                };

                if result.is_ok() {
                    state.gdk_queue_changed.notify_all();
                }

                return Ok(result);
            }
            THREAD_POOL => queue.id,
            SERIALIZED_THREAD_POOL => {
                let callback = ScheduledCallback {
                    owner: 0,
                    termination: false,
                    ready_at: Instant::now() + Duration::from_millis(u64::from(delay_ms)),
                    ready_ticks: state.hooks.is_attached().then(|| {
                        state
                            .clock
                            .performance_count()
                            .saturating_add(u64::from(delay_ms).saturating_mul(TICKS_PER_MILLI))
                    }),
                    invoke_args: Some(args),
                    callback: GuestCallback {
                        entry,
                        context: 0,
                        cancelled: false,
                    },
                };
                let result = queues.submit(handle, port, callback);
                if result.is_ok() {
                    state.gdk_queue_changed.notify_all();
                    state.hooks.signal();
                }
                return Ok(result);
            }
            _ => return Ok(Err(ERROR_NOT_SUPPORTED)),
        }
    };

    // Delayed ordinary pool work enters the same scheduler-backed pending
    // queue as serialized work. The scheduler starts it only at its deadline.
    if !state.hooks.is_attached() {
        return Ok(Err(ERROR_NOT_SUPPORTED));
    }
    if delay_ms != 0 {
        let callback = ScheduledCallback {
            owner: 0,
            termination: false,
            ready_at: Instant::now() + Duration::from_millis(u64::from(delay_ms)),
            ready_ticks: Some(
                state
                    .clock
                    .performance_count()
                    .saturating_add(u64::from(delay_ms).saturating_mul(TICKS_PER_MILLI)),
            ),
            invoke_args: Some(args),
            callback: GuestCallback {
                entry,
                context: 0,
                cancelled: false,
            },
        };
        let result = state
            .gdk_queues
            .lock()
            .expect("GDK queue handle table")
            .submit(handle, port, callback);
        if result.is_ok() {
            state.gdk_queue_changed.notify_all();
            state.hooks.signal();
        }
        return Ok(result);
    }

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

    // create_thread initializes RCX. Populate the remaining ABI arguments
    // before the cooperative scheduler can execute the new worker.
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
            object,
            finished: false,
        });

    state.hooks.signal();

    Ok(Ok(()))
}

/// Start at most one queued callback for a serialized port on each scheduler
/// turn. The next worker starts only after the prior worker's guest thread
/// has returned, so callback entry and thread affinity remain guest-visible.
pub(crate) fn pump_serialized_callback(
    state: &ServicesState,
    parent_teb: u64,
    memory: &mut GuestMemory,
) -> Result<(), ExitReason> {
    let item = {
        let mut queues = state.gdk_queues.lock().expect("GDK queue handle table");
        queues.refresh_pool_workers(Instant::now(), Some(state.clock.performance_count()));
        let now = state.clock.performance_count();
        let candidates: Vec<_> = queues
            .queues
            .values()
            .copied()
            .flat_map(|queue| (0..2).map(move |port| (queue, port)))
            .filter(|(queue, port)| {
                matches!(queue.modes[*port], SERIALIZED_THREAD_POOL | THREAD_POOL)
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
                item.owner == queue.id && item.ready_ticks.is_none_or(|deadline| deadline <= now)
            }) else {
                continue;
            };
            let callback = pending.remove(index).expect("selected callback");
            selected = Some((queue.id, port as u32, callback));
            break;
        }
        selected
    };
    let Some((owner, port, callback)) = item else {
        return Ok(());
    };
    let args = callback.invoke_args.unwrap_or([
        callback.callback.context,
        u64::from(callback.callback.cancelled),
        0,
        0,
    ]);
    let request = ThreadRequest {
        stack: 0,
        start: callback.callback.entry,
        parameter: args[0],
        suspended: false,
        reservation: false,
        id_output: 0,
    };
    let handle = state.create_thread(parent_teb, memory, &request)?;
    if handle == 0 {
        return Err(ExitReason::ServiceAbiViolation);
    }
    let (object, _) = state
        .thread_handle(parent_teb, handle)
        .map_err(|_| ExitReason::ServiceAbiViolation)?;
    let worker_id = match *object.lock().expect("guest thread object") {
        Waitable::Thread { id, .. } => id,
        _ => return Err(ExitReason::ServiceAbiViolation),
    };
    {
        let mut threads = state.threads.lock().expect("guest thread table");
        let cpu = threads
            .threads
            .get_mut(&worker_id)
            .and_then(|thread| thread.cpu.as_mut())
            .ok_or(ExitReason::ServiceAbiViolation)?;
        for (register, value) in [Register::Rcx, Register::Rdx, Register::R8, Register::R9]
            .into_iter()
            .zip(args)
        {
            cpu.set(register, value);
        }
    }
    if !state.close_thread_waitable(handle) {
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
            object,
            finished: false,
        });
    state.hooks.signal();
    Ok(())
}

pub(crate) fn serialized_deadline(state: &ServicesState) -> Option<u64> {
    let queues = state.gdk_queues.lock().expect("GDK queue handle table");
    queues
        .queues
        .values()
        .flat_map(|queue| {
            queue.ports.iter().enumerate().filter_map(|(port, handle)| {
                if !matches!(queue.modes[port], SERIALIZED_THREAD_POOL | THREAD_POOL)
                    || (queue.modes[port] == SERIALIZED_THREAD_POOL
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
        registry.register_with_status(
            MODULE,
            symbol,
            ServiceStatus::Partial,
            move |args, cpu, memory| {
                let (delay, context, entry) = if delayed {
                    let Ok(entry) = args.get(4, memory) else {
                        return Ok(guest_hresult(Err(ERROR_INVALID_PARAMETER)));
                    };
                    (args.r8 as u32, args.r9, entry)
                } else {
                    (0, args.r8, args.r9)
                };
                if entry == 0 || memory.fetch_instruction_byte(entry).is_err() {
                    return Ok(guest_hresult(Err(ERROR_INVALID_PARAMETER)));
                }
                let selector = args.rdx as u32;
                let (mode, owner) = {
                    let queues = submit.gdk_queues.lock().expect("GDK queue handle table");
                    let Some(queue) = queues.queues.get(&args.rcx) else {
                        return Ok(guest_hresult(Err(ERROR_INVALID_HANDLE)));
                    };
                    if queues.terminated.contains(&queue.id) {
                        return Ok(E_ABORT);
                    }
                    let Some(mode) = queue.modes.get(selector as usize) else {
                        return Ok(guest_hresult(Err(ERROR_INVALID_PARAMETER)));
                    };
                    (*mode, queue.id)
                };
                if mode == THREAD_POOL && !delayed {
                    let request = ThreadRequest {
                        stack: 0,
                        start: entry,
                        parameter: context,
                        suspended: false,
                        reservation: false,
                        id_output: 0,
                    };
                    let handle = match submit.create_thread(cpu.gs_base, memory, &request) {
                        Ok(0) => return Ok(guest_hresult(Err(ERROR_OUTOFMEMORY))),
                        Ok(handle) => handle,
                        Err(reason) => return Err(reason),
                    };
                    // ThreadPool workers are implementation-owned. Closing the
                    // object handle cannot stop the thread; it only keeps one
                    // invisible handle per callback out of the guest namespace.
                    // The object itself remains referenced here so termination
                    // can observe the exact worker exit.
                    let (worker_id, worker_object) = {
                        let mut objects = submit.objects.lock().expect("guest object state");
                        let Some(GuestObject::Waitable { state: object, .. }) =
                            objects.handles.get(&handle)
                        else {
                            return Err(ExitReason::ServiceAbiViolation);
                        };
                        let id = match *object.lock().expect("guest thread object") {
                            Waitable::Thread { id, .. } => id,
                            _ => return Err(ExitReason::ServiceAbiViolation),
                        };
                        let object = Arc::clone(object);
                        objects.handles.remove(&handle);
                        (id, object)
                    };
                    submit
                        .gdk_queues
                        .lock()
                        .expect("GDK queue handle table")
                        .pool_workers
                        .push(PoolWorker {
                            id: worker_id,
                            owner,
                            port: selector,
                            object: worker_object,
                            finished: false,
                        });
                    return Ok(HResult::OK.guest_return());
                }
                if mode == THREAD_POOL && !submit.hooks.is_attached() {
                    return Ok(guest_hresult(Err(ERROR_NOT_SUPPORTED)));
                }
                let ready_ticks = submit.hooks.is_attached().then(|| {
                    submit
                        .clock
                        .performance_count()
                        .saturating_add(u64::from(delay).saturating_mul(TICKS_PER_MILLI))
                });
                let callback = ScheduledCallback {
                    owner: 0,
                    termination: false,
                    ready_at: Instant::now() + Duration::from_millis(u64::from(delay)),
                    ready_ticks,
                    invoke_args: None,
                    callback: GuestCallback {
                        entry,
                        context,
                        cancelled: false,
                    },
                };
                let mut queues = submit.gdk_queues.lock().expect("GDK queue handle table");
                let result = queues.submit(args.rcx, selector, callback);
                if result.is_ok() {
                    submit.gdk_queue_changed.notify_all();
                    submit.hooks.signal();
                }
                Ok(guest_hresult(result))
            },
        );
    }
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
