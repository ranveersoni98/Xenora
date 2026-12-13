// SPDX-License-Identifier: GPL-3.0-or-later

//! Partial Win32 thread-pool work, timer and wait objects.
//!
//! The documented surface is the work/timer/wait create, submit/set, wait and
//! close functions. Queued work callbacks must run even when nobody calls
//! the wait function: the scheduler calls [`pump_legacy`] every turn, and
//! the pump spawns guest worker threads for ready queued items (work
//! submissions, due timers, ready waits and legacy jobs), bounded per
//! turn, mirroring the GDK task-queue pool workers. A spawned worker
//! carries its `PTP_CALLBACK_INSTANCE`
//! token, context and work handle in RCX/RDX/R8, is tracked until its
//! thread object reports an exit code, and only then releases its
//! running/association counts. When no scheduler pump runs (direct
//! service calls in tests), the wait functions keep the older synthetic
//! behaviour: the waiting guest thread runs the queued callbacks inline
//! itself, in FIFO order for each object. While a waiter drains a work
//! object inline the pump does not spawn workers for that same object,
//! and while pool workers run it a waiter blocks instead of draining
//! inline, so `WaitForThreadpoolWorkCallbacks` still returns only when
//! queued and running counts reach zero for the object. No host worker
//! thread is created and `PTP_CALLBACK_ENVIRON` is ignored.
//!
//! Timers use the guest clock. Absolute FILETIME due values are converted
//! relative to `Clock::now_filetime()`; relative negative due values and periods
//! use 100-nanosecond/ millisecond ticks. `msWindowLength` is ignored. Wait
//! objects are marked ready when `WaitForThreadpoolWaitCallbacks` observes the
//! wait handle signaled or the timeout expired; they are not asynchronously
//! registered with the object manager. This is enough for bounded import
//! resolution and callback sequencing, but it is not a Windows thread-pool.
//!
//! Registration from inside a callback is the canonical re-arm shape for
//! waits (re-register before the next signal) and timers, so finishing a
//! callback preserves a registration the callback itself made: a wait (or
//! timer) re-set while its callback ran stays pending with its new
//! handle/due, and a periodic timer is only auto-rescheduled when the
//! callback did not re-set it. Callback instances form a per-thread stack,
//! so an inline wait nested inside a pool (or outer inline) callback does
//! not evict the outer instance token that `CallbackMayRunLong` and
//! `DisassociateCurrentThreadFromCallback` key on.

use super::events::{TICKS_PER_MILLI, WAIT_TIMEOUT, Waitable};
use super::threads::ThreadRequest;
use super::{
    ERROR_INVALID_PARAMETER, ERROR_NOT_ENOUGH_MEMORY, ERROR_NOT_SUPPORTED, KERNEL32, ServicesState,
};
use crate::cpu::ExitReason;
use crate::imports::{
    CallbackStart, CallbackStep, CallbackTask, ImportRegistry, ServiceStatus, Win64Args,
};
use crate::memory::GuestMemory;
use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex};

const THREADPOOL_API: &str = "api-ms-win-core-threadpool-l1-1-0.dll";
const THREADPOOL_API_2: &str = "api-ms-win-core-threadpool-l1-2-0.dll";
const THREADPOOL_API_DOWNLEVEL: &str = "api-ms-win-downlevel-kernel32-l1-1-0.dll";
const THREADPOOL_LEGACY_API: &str = "api-ms-win-core-threadpool-legacy-l1-1-0.dll";

#[derive(Clone, Copy)]
struct LegacyJob {
    callback: u64,
    context: u64,
    timer: Option<u64>,
}

struct LegacyWorker {
    timer: Option<u64>,
    id: u32,
    object: Arc<Mutex<Waitable>>,
}

struct LegacyTimer {
    callback: u64,
    context: u64,
    due: Option<u64>,
    period: u32,
    running: u32,
    deleted: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CallbackObject {
    Work(u64),
    Timer(u64),
    Wait(u64),
}

#[derive(Clone, Copy)]
struct CallbackInstance {
    token: u64,
    object: CallbackObject,
    associated: bool,
    long: bool,
}

#[derive(Clone, Copy, Debug)]
struct WorkObject {
    callback: u64,
    context: u64,
    pending: u32,
    running: u32,
    associated: u32,
    /// Waiters draining this object inline on their own guest thread. The
    /// scheduler pump must not spawn workers for the object while this is
    /// nonzero, or a waiter and a worker would run its callbacks at once
    /// and the waiter could return before the worker finished.
    inline_drainers: u32,
    closed: bool,
}

/// A guest worker thread spawned by the pump for one queued callback
/// (work, timer or wait). Tracked until its thread object reports an
/// exit code, mirroring `LegacyWorker`; `token` guards the callback
/// instance against a TEB address reused by a later thread before the
/// exit was observed.
struct PoolWorker {
    kind: CallbackObject,
    token: u64,
    teb: u64,
    thread_object: Arc<Mutex<Waitable>>,
}

#[derive(Clone, Copy, Debug)]
struct TimerObject {
    callback: u64,
    context: u64,
    due: Option<u64>,
    period_ms: u32,
    pending: u32,
    running: u32,
    associated: u32,
    inline_drainers: u32,
    closed: bool,
}

#[derive(Clone, Copy, Debug)]
struct WaitObject {
    callback: u64,
    context: u64,
    wait_handle: Option<u64>,
    timeout_ms: Option<u32>,
    /// Performance-counter time the wait was armed, for timeout expiry.
    armed_at: Option<u64>,
    pending: u32,
    running: u32,
    associated: u32,
    inline_drainers: u32,
    closed: bool,
}

#[derive(Default)]
pub(crate) struct ThreadpoolState {
    next_id: u64,
    works: BTreeMap<u64, WorkObject>,
    queue: VecDeque<u64>,
    timers: BTreeMap<u64, TimerObject>,
    timer_queue: VecDeque<u64>,
    waits: BTreeMap<u64, WaitObject>,
    wait_queue: VecDeque<u64>,
    pool_workers: Vec<PoolWorker>,
    legacy_jobs: VecDeque<LegacyJob>,
    legacy_timers: BTreeMap<u64, LegacyTimer>,
    legacy_workers: Vec<LegacyWorker>,
    sync_deletes: BTreeMap<u64, u64>,
    /// Per-TEB stack of live callback instances, innermost last. A pool
    /// or inline callback that itself waits inline on another object
    /// pushes a second instance on the same thread; the outer token must
    /// survive until its own callback returns.
    callback_instances: BTreeMap<u64, Vec<CallbackInstance>>,
}

impl ThreadpoolState {
    fn begin_instance(&mut self, teb: u64, object: CallbackObject) -> Option<u64> {
        let token = self.next_id.checked_add(1)?;
        self.next_id = token;
        self.callback_instances
            .entry(teb)
            .or_default()
            .push(CallbackInstance {
                token,
                object,
                associated: true,
                long: false,
            });
        Some(token)
    }

    /// Pop this thread's innermost callback instance and finish its
    /// object. Inline-drain resumes are LIFO, so the instance being ended
    /// is the stack top; any outer instance stays live beneath it.
    fn end_instance(&mut self, teb: u64, now: u64) {
        let instance = {
            let Some(stack) = self.callback_instances.get_mut(&teb) else {
                return;
            };
            let instance = stack.pop();
            if stack.is_empty() {
                self.callback_instances.remove(&teb);
            }
            instance
        };
        let Some(instance) = instance else {
            return;
        };
        self.finish_instance(instance, now);
    }

    /// End the specific instance a finished pool worker owns, wherever
    /// it sits in its thread's stack. The token+object match keeps a
    /// TEB slot reused before this refresh from ending a newer thread's
    /// instance (or double-releasing this worker's counts).
    fn end_instance_for_token(
        &mut self,
        teb: u64,
        token: u64,
        object: CallbackObject,
        now: u64,
    ) -> bool {
        let instance = {
            let Some(stack) = self.callback_instances.get_mut(&teb) else {
                return false;
            };
            let Some(position) = stack
                .iter()
                .rposition(|instance| instance.token == token && instance.object == object)
            else {
                return false;
            };
            let instance = stack.remove(position);
            if stack.is_empty() {
                self.callback_instances.remove(&teb);
            }
            instance
        };
        self.finish_instance(instance, now);
        true
    }

    fn finish_instance(&mut self, instance: CallbackInstance, now: u64) {
        if instance.associated {
            self.release_association(instance.object);
        }
        match instance.object {
            CallbackObject::Work(id) => self.finish_work(id),
            CallbackObject::Timer(id) => self.finish_timer(id, now),
            CallbackObject::Wait(id) => self.finish_wait(id),
        }
    }

    /// The live instance carrying `token` on this thread, innermost
    /// first, so a nested inline callback can still address its outer
    /// instance (and vice versa) by token.
    fn instance_mut_for_token(&mut self, teb: u64, token: u64) -> Option<&mut CallbackInstance> {
        self.callback_instances
            .get_mut(&teb)?
            .iter_mut()
            .rev()
            .find(|instance| instance.token == token)
    }

    fn release_association(&mut self, object: CallbackObject) {
        match object {
            CallbackObject::Work(id) => {
                if let Some(work) = self.works.get_mut(&id) {
                    work.associated = work.associated.saturating_sub(1);
                }
            }
            CallbackObject::Timer(id) => {
                if let Some(timer) = self.timers.get_mut(&id) {
                    timer.associated = timer.associated.saturating_sub(1);
                }
            }
            CallbackObject::Wait(id) => {
                if let Some(wait) = self.waits.get_mut(&id) {
                    wait.associated = wait.associated.saturating_sub(1);
                }
            }
        }
    }
    fn refresh_legacy_workers(&mut self) {
        let mut finished = Vec::new();
        self.legacy_workers.retain(|worker| {
            let ended = matches!(
                *worker.object.lock().expect("guest thread object"),
                Waitable::Thread {
                    exit_code: Some(_),
                    ..
                }
            );
            if ended {
                finished.push(worker.timer);
            }
            !ended
        });
        for timer in finished.into_iter().flatten() {
            if let Some(entry) = self.legacy_timers.get_mut(&timer) {
                entry.running = entry.running.saturating_sub(1);
            }
            self.remove_legacy_timer_if_finished(timer);
        }
    }

    /// Release the running/association counts of spawned pool workers
    /// whose guest thread object now reports an exit code. The instance
    /// is ended only when its token and object still match the worker's,
    /// so a TEB slot reused before this refresh cannot end a newer
    /// thread's instance (or double-release this worker's counts).
    fn refresh_pool_workers(&mut self, now: u64) {
        let mut finished = Vec::new();
        self.pool_workers.retain(|worker| {
            let ended = matches!(
                *worker.thread_object.lock().expect("guest thread object"),
                Waitable::Thread {
                    exit_code: Some(_),
                    ..
                }
            );
            if ended {
                finished.push((worker.teb, worker.token, worker.kind));
            }
            !ended
        });
        for (teb, token, kind) in finished {
            self.end_instance_for_token(teb, token, kind, now);
        }
    }

    fn remove_legacy_timer_if_finished(&mut self, id: u64) {
        if self
            .legacy_timers
            .get(&id)
            .is_some_and(|timer| timer.deleted && timer.running == 0)
            && !self.sync_deletes.values().any(|waiting| *waiting == id)
        {
            self.legacy_timers.remove(&id);
        }
    }

    fn queue_due_legacy_timers(&mut self, now: u64) {
        for (&id, timer) in &mut self.legacy_timers {
            if timer.deleted || !timer.due.is_some_and(|due| due <= now) {
                continue;
            }
            self.legacy_jobs.push_back(LegacyJob {
                callback: timer.callback,
                context: timer.context,
                timer: Some(id),
            });
            timer.running = timer.running.saturating_add(1);
            timer.due = if timer.period == 0 {
                None
            } else {
                Some(now.saturating_add(u64::from(timer.period).saturating_mul(TICKS_PER_MILLI)))
            };
        }
    }

    fn legacy_deadline(&self) -> Option<u64> {
        self.legacy_timers
            .values()
            .filter(|timer| !timer.deleted)
            .filter_map(|timer| timer.due)
            .min()
    }

    fn create_work(&mut self, callback: u64, context: u64) -> Option<u64> {
        let id = self.next_id.checked_add(1)?;
        self.next_id = id;
        self.works.insert(
            id,
            WorkObject {
                callback,
                context,
                pending: 0,
                running: 0,
                associated: 0,
                inline_drainers: 0,
                closed: false,
            },
        );
        Some(id)
    }

    fn submit_work(&mut self, id: u64) -> bool {
        let Some(work) = self.works.get_mut(&id) else {
            return false;
        };
        let Some(pending) = work.pending.checked_add(1) else {
            return false;
        };
        work.pending = pending;
        self.queue.push_back(id);
        true
    }

    fn cancel_work_pending(&mut self, id: u64) {
        let Some(work) = self.works.get_mut(&id) else {
            return;
        };
        work.pending = 0;
        self.queue.retain(|queued| *queued != id);
        self.maybe_remove_work(id);
    }

    fn close_work(&mut self, id: u64) {
        let Some(work) = self.works.get_mut(&id) else {
            return;
        };
        work.closed = true;
        self.maybe_remove_work(id);
    }

    fn maybe_remove_work(&mut self, id: u64) {
        let remove = self
            .works
            .get(&id)
            .is_some_and(|work| work.closed && work.pending == 0 && work.running == 0);
        if remove {
            self.works.remove(&id);
        }
    }

    fn pop_work(&mut self, target: u64) -> Option<(u64, u64, u64)> {
        let index = self.queue.iter().position(|id| *id == target)?;
        let id = self.queue.remove(index)?;
        let work = self.works.get_mut(&id)?;
        work.pending = work.pending.saturating_sub(1);
        work.running = work.running.saturating_add(1);
        work.associated = work.associated.saturating_add(1);
        Some((id, work.callback, work.context))
    }

    /// Pop the oldest queued work item the pump may spawn a worker for:
    /// any object no waiter is draining inline. Different objects have no
    /// ordering requirement, so an inline-draining object at the front of
    /// the queue does not block later objects.
    fn pop_work_for_pool(&mut self) -> Option<(u64, u64, u64)> {
        let index = self.queue.iter().position(|id| {
            self.works
                .get(id)
                .is_some_and(|work| work.inline_drainers == 0)
        })?;
        let id = self.queue.remove(index)?;
        let work = self.works.get_mut(&id)?;
        work.pending = work.pending.saturating_sub(1);
        work.running = work.running.saturating_add(1);
        work.associated = work.associated.saturating_add(1);
        Some((id, work.callback, work.context))
    }

    /// Undo [`Self::pop_work_for_pool`] when no guest thread could be
    /// created for the item, so it stays queued (at the front) for a later
    /// pump turn or for a waiter's inline drain.
    fn requeue_work(&mut self, id: u64) {
        if let Some(work) = self.works.get_mut(&id) {
            work.running = work.running.saturating_sub(1);
            work.associated = work.associated.saturating_sub(1);
            work.pending = work.pending.saturating_add(1);
        }
        self.queue.push_front(id);
    }

    fn end_inline_drainer(&mut self, object: CallbackObject) {
        match object {
            CallbackObject::Work(id) => {
                if let Some(work) = self.works.get_mut(&id) {
                    work.inline_drainers = work.inline_drainers.saturating_sub(1);
                }
            }
            CallbackObject::Timer(id) => {
                if let Some(timer) = self.timers.get_mut(&id) {
                    timer.inline_drainers = timer.inline_drainers.saturating_sub(1);
                }
            }
            CallbackObject::Wait(id) => {
                if let Some(wait) = self.waits.get_mut(&id) {
                    wait.inline_drainers = wait.inline_drainers.saturating_sub(1);
                }
            }
        }
    }

    fn finish_work(&mut self, id: u64) {
        let Some(work) = self.works.get_mut(&id) else {
            return;
        };
        work.running = work.running.saturating_sub(1);
        self.maybe_remove_work(id);
    }

    fn create_timer(&mut self, callback: u64, context: u64) -> Option<u64> {
        let id = self.next_id.checked_add(1)?;
        self.next_id = id;
        self.timers.insert(
            id,
            TimerObject {
                callback,
                context,
                due: None,
                period_ms: 0,
                pending: 0,
                running: 0,
                associated: 0,
                inline_drainers: 0,
                closed: false,
            },
        );
        Some(id)
    }

    fn set_timer(&mut self, id: u64, due: Option<u64>, period_ms: u32) -> bool {
        let Some(timer) = self.timers.get_mut(&id) else {
            return false;
        };
        timer.due = due;
        timer.period_ms = period_ms;
        timer.pending = 0;
        self.timer_queue.retain(|queued| *queued != id);
        if due.is_some() {
            timer.pending = 1;
            self.timer_queue.push_back(id);
        }
        self.maybe_remove_timer(id);
        true
    }

    fn cancel_timer_pending(&mut self, id: u64) {
        let Some(timer) = self.timers.get_mut(&id) else {
            return;
        };
        timer.pending = 0;
        timer.due = None;
        self.timer_queue.retain(|queued| *queued != id);
        self.maybe_remove_timer(id);
    }

    fn close_timer(&mut self, id: u64) {
        let Some(timer) = self.timers.get_mut(&id) else {
            return;
        };
        timer.closed = true;
        timer.due = None;
        timer.pending = 0;
        self.timer_queue.retain(|queued| *queued != id);
        self.maybe_remove_timer(id);
    }

    fn maybe_remove_timer(&mut self, id: u64) {
        let remove = self
            .timers
            .get(&id)
            .is_some_and(|timer| timer.closed && timer.pending == 0 && timer.running == 0);
        if remove {
            self.timers.remove(&id);
        }
    }

    fn any_timer_due(&self, target: u64, now: u64) -> Option<u64> {
        let timer = self.timers.get(&target)?;
        if timer.pending == 0 {
            return None;
        }
        Some(timer.due.unwrap_or(now).max(now))
    }

    fn pop_timer(&mut self, target: u64, now: u64) -> Option<(u64, u64, u64)> {
        let index = self.timer_queue.iter().position(|id| {
            *id == target
                && self.timers.get(id).is_some_and(|timer| {
                    timer.pending > 0 && timer.due.is_some_and(|due| due <= now)
                })
        })?;
        let id = self.timer_queue.remove(index)?;
        let timer = self.timers.get_mut(&id)?;
        timer.pending = 0;
        timer.running = timer.running.saturating_add(1);
        timer.associated = timer.associated.saturating_add(1);
        Some((id, timer.callback, timer.context))
    }

    /// Oldest due timer no waiter is draining inline.
    fn pop_timer_for_pool(&mut self, now: u64) -> Option<(u64, u64, u64)> {
        let index = self.timer_queue.iter().position(|id| {
            self.timers.get(id).is_some_and(|timer| {
                timer.inline_drainers == 0
                    && timer.pending > 0
                    && timer.due.is_some_and(|due| due <= now)
            })
        })?;
        let id = self.timer_queue.remove(index)?;
        let timer = self.timers.get_mut(&id)?;
        timer.pending = 0;
        timer.running = timer.running.saturating_add(1);
        timer.associated = timer.associated.saturating_add(1);
        Some((id, timer.callback, timer.context))
    }

    fn requeue_timer(&mut self, id: u64) {
        if let Some(timer) = self.timers.get_mut(&id) {
            timer.running = timer.running.saturating_sub(1);
            timer.associated = timer.associated.saturating_sub(1);
            timer.pending = 1;
        }
        self.timer_queue.push_front(id);
    }

    fn finish_timer(&mut self, id: u64, now: u64) {
        let Some(timer) = self.timers.get_mut(&id) else {
            return;
        };
        timer.running = timer.running.saturating_sub(1);
        if timer.pending > 0 {
            // The callback re-set this timer (`SetThreadpoolTimer` from
            // callback context): `set_timer` already recorded the new
            // due/period and queued the entry. Auto-rescheduling here
            // would overwrite that due and queue a duplicate.
            return;
        }
        if !timer.closed && timer.period_ms > 0 && timer.due.is_some() {
            let period_ticks = u64::from(timer.period_ms).saturating_mul(TICKS_PER_MILLI);
            let next_due = now.saturating_add(period_ticks.max(1));
            timer.due = Some(next_due);
            timer.pending = 1;
            self.timer_queue.push_back(id);
        } else if timer.pending == 0 {
            timer.due = None;
            self.maybe_remove_timer(id);
        }
    }

    fn create_wait(&mut self, callback: u64, context: u64) -> Option<u64> {
        let id = self.next_id.checked_add(1)?;
        self.next_id = id;
        self.waits.insert(
            id,
            WaitObject {
                callback,
                context,
                wait_handle: None,
                timeout_ms: None,
                armed_at: None,
                pending: 0,
                running: 0,
                associated: 0,
                inline_drainers: 0,
                closed: false,
            },
        );
        Some(id)
    }

    fn set_wait(&mut self, id: u64, handle: u64, timeout_ms: Option<u32>, now: u64) -> bool {
        let Some(wait) = self.waits.get_mut(&id) else {
            return false;
        };
        wait.wait_handle = if handle == 0 { None } else { Some(handle) };
        wait.timeout_ms = timeout_ms;
        wait.armed_at = if handle == 0 { None } else { Some(now) };
        wait.pending = 0;
        self.wait_queue.retain(|queued| *queued != id);
        if handle != 0 {
            wait.pending = 1;
            self.wait_queue.push_back(id);
        }
        self.maybe_remove_wait(id);
        true
    }

    fn cancel_wait_pending(&mut self, id: u64) {
        let Some(wait) = self.waits.get_mut(&id) else {
            return;
        };
        wait.pending = 0;
        wait.wait_handle = None;
        wait.armed_at = None;
        self.wait_queue.retain(|queued| *queued != id);
        self.maybe_remove_wait(id);
    }

    fn close_wait(&mut self, id: u64) {
        let Some(wait) = self.waits.get_mut(&id) else {
            return;
        };
        wait.closed = true;
        wait.pending = 0;
        wait.wait_handle = None;
        wait.armed_at = None;
        self.wait_queue.retain(|queued| *queued != id);
        self.maybe_remove_wait(id);
    }

    fn maybe_remove_wait(&mut self, id: u64) {
        let remove = self
            .waits
            .get(&id)
            .is_some_and(|wait| wait.closed && wait.pending == 0 && wait.running == 0);
        if remove {
            self.waits.remove(&id);
        }
    }

    /// Poll one armed wait: `Some(0)` when its handle is signaled,
    /// `Some(WAIT_TIMEOUT)` when its timeout has expired (a zero timeout
    /// expires at once), `None` while still waiting.
    fn wait_ready_result(&self, id: u64, state: &ServicesState, teb: u64) -> Option<u32> {
        let wait = self.waits.get(&id)?;
        if wait.pending == 0 {
            return None;
        }
        let handle = wait.wait_handle?;
        let result = super::events::wait_for_objects(state, teb, &[handle], false, 0).ok()?;
        if result == 0 {
            return Some(0);
        }
        if result != WAIT_TIMEOUT {
            return None;
        }
        match wait.timeout_ms.unwrap_or(super::events::INFINITE) {
            0 => Some(WAIT_TIMEOUT as u32),
            super::events::INFINITE => None,
            ms => {
                let now = state.clock.performance_count();
                let deadline = wait
                    .armed_at
                    .unwrap_or(now)
                    .saturating_add(u64::from(ms).saturating_mul(TICKS_PER_MILLI));
                (now >= deadline).then_some(WAIT_TIMEOUT as u32)
            }
        }
    }

    fn pop_wait_ready(
        &mut self,
        target: u64,
        state: &ServicesState,
        teb: u64,
    ) -> Option<(u64, u64, u64, u32)> {
        let wait_result = self.wait_ready_result(target, state, teb)?;
        let index = self.wait_queue.iter().position(|id| *id == target)?;
        self.wait_queue.remove(index);
        let wait_mut = self.waits.get_mut(&target)?;
        wait_mut.pending = 0;
        wait_mut.running = wait_mut.running.saturating_add(1);
        wait_mut.associated = wait_mut.associated.saturating_add(1);
        Some((target, wait_mut.callback, wait_mut.context, wait_result))
    }

    /// Oldest ready wait no waiter is draining inline.
    fn pop_wait_for_pool(
        &mut self,
        state: &ServicesState,
        teb: u64,
    ) -> Option<(u64, u64, u64, u32)> {
        let candidates = self.wait_queue.clone();
        for id in candidates {
            if self
                .waits
                .get(&id)
                .is_some_and(|wait| wait.inline_drainers != 0)
            {
                continue;
            }
            if let Some(wait_result) = self.wait_ready_result(id, state, teb) {
                let index = self.wait_queue.iter().position(|queued| *queued == id)?;
                self.wait_queue.remove(index);
                let wait_mut = self.waits.get_mut(&id)?;
                wait_mut.pending = 0;
                wait_mut.running = wait_mut.running.saturating_add(1);
                wait_mut.associated = wait_mut.associated.saturating_add(1);
                return Some((id, wait_mut.callback, wait_mut.context, wait_result));
            }
        }
        None
    }

    fn requeue_wait(&mut self, id: u64) {
        if let Some(wait) = self.waits.get_mut(&id) {
            wait.running = wait.running.saturating_sub(1);
            wait.associated = wait.associated.saturating_sub(1);
            wait.pending = 1;
        }
        self.wait_queue.push_front(id);
    }

    fn wait_deadline(&self, target: u64, now: u64) -> Option<u64> {
        let wait = self.waits.get(&target)?;
        if wait.pending == 0 || wait.wait_handle.is_none() {
            return None;
        }
        match wait.timeout_ms.unwrap_or(super::events::INFINITE) {
            super::events::INFINITE => None,
            0 => Some(now),
            ms => Some(
                wait.armed_at
                    .unwrap_or(now)
                    .saturating_add(u64::from(ms).saturating_mul(TICKS_PER_MILLI)),
            ),
        }
    }

    fn finish_wait(&mut self, id: u64) {
        let Some(wait) = self.waits.get_mut(&id) else {
            return;
        };
        wait.running = wait.running.saturating_sub(1);
        if wait.pending > 0 {
            // The callback re-registered this wait (`SetThreadpoolWait`
            // from callback context, the canonical re-arm before the
            // next signal): `set_wait` already recorded the new
            // handle/timeout, armed it, and queued the entry. Clearing
            // the registration here would strand that entry pending
            // with no handle, so it could never fire again.
            return;
        }
        wait.wait_handle = None;
        wait.timeout_ms = None;
        wait.armed_at = None;
        self.maybe_remove_wait(id);
    }
}

fn read_filetime_due(
    state: &ServicesState,
    memory: &GuestMemory,
    pft: u64,
) -> Result<Option<u64>, ExitReason> {
    if pft == 0 {
        return Ok(None);
    }
    let raw = memory.read_u64(pft).map_err(ExitReason::MemoryFault)? as i64;
    let now_perf = state.clock.performance_count();
    if raw > 0 {
        let now_ft = state.clock.now_filetime() as i64;
        let delta = (raw - now_ft).max(0) as u64;
        Ok(Some(now_perf.saturating_add(delta)))
    } else if raw == 0 {
        Ok(Some(now_perf))
    } else {
        let delta = (-raw) as u64;
        Ok(Some(now_perf.saturating_add(delta)))
    }
}

struct WorkWait {
    state: Arc<ServicesState>,
    work: u64,
}

fn start_work_wait(
    state: &Arc<ServicesState>,
    args: &Win64Args,
    teb: u64,
) -> Result<CallbackStart, ExitReason> {
    let work = args.rcx;
    let cancel = args.rdx != 0;
    if work == 0 {
        return Ok(CallbackStart::Return(0));
    }
    let now = state.clock.performance_count();
    let mut tp = state.threadpool().lock().expect("threadpool state");
    tp.refresh_pool_workers(now);
    if !tp.works.contains_key(&work) {
        return Ok(CallbackStart::Return(0));
    }
    if cancel {
        tp.cancel_work_pending(work);
    }
    let (pending, running) = tp
        .works
        .get(&work)
        .map_or((0, 0), |work| (work.pending, work.running));
    if running > 0 {
        // Pool workers spawned by the pump (or another waiter draining
        // inline) own this object's callbacks now. Block and retry on a
        // short deadline instead of draining inline beside them, so this
        // wait returns only once queued and running counts reach zero.
        // With `cancel`, the retry re-runs the (idempotent) cancellation
        // above and then observes the drained object.
        drop(tp);
        state
            .threads
            .lock()
            .expect("guest thread table")
            .waits
            .insert(
                teb,
                super::threads::Pending::Threadpool {
                    deadline: Some(now.saturating_add(TICKS_PER_MILLI)),
                },
            );
        return Err(ExitReason::GuestBlocked);
    }
    if pending == 0 {
        drop(tp);
        state
            .threads
            .lock()
            .expect("guest thread table")
            .waits
            .remove(&teb);
        return Ok(CallbackStart::Return(0));
    }
    let Some((id, callback, context)) = tp.pop_work(work) else {
        drop(tp);
        state
            .threads
            .lock()
            .expect("guest thread table")
            .waits
            .remove(&teb);
        return Ok(CallbackStart::Return(0));
    };
    if let Some(work) = tp.works.get_mut(&id) {
        work.inline_drainers = work.inline_drainers.saturating_add(1);
    }
    let token = match tp.begin_instance(teb, CallbackObject::Work(id)) {
        Some(token) => token,
        None => {
            tp.end_inline_drainer(CallbackObject::Work(id));
            return Err(ExitReason::ServiceAbiViolation);
        }
    };
    drop(tp);
    state
        .threads
        .lock()
        .expect("guest thread table")
        .waits
        .remove(&teb);
    Ok(CallbackStart::Call {
        task: Box::new(WorkWait {
            state: Arc::clone(state),
            work: id,
        }),
        entry: callback,
        args: [token, context, work, 0],
    })
}

impl CallbackTask for WorkWait {
    fn resume(
        &mut self,
        _result: u64,
        teb: u64,
        _memory: &mut GuestMemory,
    ) -> Result<CallbackStep, ExitReason> {
        let mut tp = self.state.threadpool().lock().expect("threadpool state");
        tp.end_instance(teb, self.state.clock.performance_count());
        let Some((id, callback, context)) = tp.pop_work(self.work) else {
            // The inline drain is over. The pump spawned no workers for
            // this object while `inline_drainers` was nonzero and entry
            // required `running == 0`, so no callback can still be
            // running here; release the pump exclusion and return.
            tp.end_inline_drainer(CallbackObject::Work(self.work));
            return Ok(CallbackStep::Return(0));
        };
        let token = match tp.begin_instance(teb, CallbackObject::Work(id)) {
            Some(token) => token,
            None => {
                tp.end_inline_drainer(CallbackObject::Work(self.work));
                return Err(ExitReason::ServiceAbiViolation);
            }
        };
        drop(tp);
        self.work = id;
        Ok(CallbackStep::Call {
            entry: callback,
            args: [token, context, self.work, 0],
        })
    }
}

struct TimerWait {
    state: Arc<ServicesState>,
    timer: u64,
}

fn start_timer_wait(
    state: &Arc<ServicesState>,
    args: &Win64Args,
    teb: u64,
) -> Result<CallbackStart, ExitReason> {
    let timer = args.rcx;
    let cancel = args.rdx != 0;
    if timer == 0 {
        return Ok(CallbackStart::Return(0));
    }
    let now = state.clock.performance_count();
    let mut tp = state.threadpool().lock().expect("threadpool state");
    tp.refresh_pool_workers(now);
    if !tp.timers.contains_key(&timer) {
        state
            .threads
            .lock()
            .expect("guest thread table")
            .waits
            .remove(&teb);
        return Ok(CallbackStart::Return(0));
    }
    if cancel {
        tp.cancel_timer_pending(timer);
        state
            .threads
            .lock()
            .expect("guest thread table")
            .waits
            .remove(&teb);
        return Ok(CallbackStart::Return(0));
    }
    if tp.timers.get(&timer).is_some_and(|timer| timer.running > 0) {
        // A pool worker (or another waiter) owns the callbacks; block
        // and retry instead of draining inline beside them.
        let deadline = tp
            .any_timer_due(timer, now)
            .unwrap_or_else(|| now.saturating_add(TICKS_PER_MILLI));
        drop(tp);
        state
            .threads
            .lock()
            .expect("guest thread table")
            .waits
            .insert(
                teb,
                super::threads::Pending::Threadpool {
                    deadline: Some(deadline),
                },
            );
        return Err(ExitReason::GuestBlocked);
    }
    if let Some((id, callback, context)) = tp.pop_timer(timer, now) {
        if let Some(timer) = tp.timers.get_mut(&id) {
            timer.inline_drainers = timer.inline_drainers.saturating_add(1);
        }
        let token = match tp.begin_instance(teb, CallbackObject::Timer(id)) {
            Some(token) => token,
            None => {
                tp.end_inline_drainer(CallbackObject::Timer(id));
                return Err(ExitReason::ServiceAbiViolation);
            }
        };
        drop(tp);
        state
            .threads
            .lock()
            .expect("guest thread table")
            .waits
            .remove(&teb);
        return Ok(CallbackStart::Call {
            task: Box::new(TimerWait {
                state: Arc::clone(state),
                timer: id,
            }),
            entry: callback,
            args: [token, context, timer, 0],
        });
    }
    let deadline = tp.any_timer_due(timer, now);
    let associated = tp
        .timers
        .get(&timer)
        .is_some_and(|timer| timer.associated != 0);
    drop(tp);
    if deadline.is_some() || associated {
        let deadline = deadline.unwrap_or_else(|| now.saturating_add(TICKS_PER_MILLI));
        state
            .threads
            .lock()
            .expect("guest thread table")
            .waits
            .insert(
                teb,
                super::threads::Pending::Threadpool {
                    deadline: Some(deadline),
                },
            );
        return Err(ExitReason::GuestBlocked);
    }
    state
        .threads
        .lock()
        .expect("guest thread table")
        .waits
        .remove(&teb);
    Ok(CallbackStart::Return(0))
}

impl CallbackTask for TimerWait {
    fn resume(
        &mut self,
        _result: u64,
        teb: u64,
        _memory: &mut GuestMemory,
    ) -> Result<CallbackStep, ExitReason> {
        let now = self.state.clock.performance_count();
        let mut tp = self.state.threadpool().lock().expect("threadpool state");
        tp.end_instance(teb, now);
        let Some((id, callback, context)) = tp.pop_timer(self.timer, now) else {
            tp.end_inline_drainer(CallbackObject::Timer(self.timer));
            return Ok(CallbackStep::Return(0));
        };
        let token = match tp.begin_instance(teb, CallbackObject::Timer(id)) {
            Some(token) => token,
            None => {
                tp.end_inline_drainer(CallbackObject::Timer(self.timer));
                return Err(ExitReason::ServiceAbiViolation);
            }
        };
        drop(tp);
        self.timer = id;
        Ok(CallbackStep::Call {
            entry: callback,
            args: [token, context, self.timer, 0],
        })
    }
}

struct WaitWait {
    state: Arc<ServicesState>,
    wait: u64,
}

fn start_wait_wait(
    state: &Arc<ServicesState>,
    args: &Win64Args,
    teb: u64,
) -> Result<CallbackStart, ExitReason> {
    let wait = args.rcx;
    let cancel = args.rdx != 0;
    if wait == 0 {
        return Ok(CallbackStart::Return(0));
    }
    let mut tp = state.threadpool().lock().expect("threadpool state");
    tp.refresh_pool_workers(state.clock.performance_count());
    if !tp.waits.contains_key(&wait) {
        state
            .threads
            .lock()
            .expect("guest thread table")
            .waits
            .remove(&teb);
        return Ok(CallbackStart::Return(0));
    }
    if cancel {
        tp.cancel_wait_pending(wait);
        state
            .threads
            .lock()
            .expect("guest thread table")
            .waits
            .remove(&teb);
        return Ok(CallbackStart::Return(0));
    }
    if tp.waits.get(&wait).is_some_and(|wait| wait.running > 0) {
        let now = state.clock.performance_count();
        let poll_deadline = tp
            .wait_deadline(wait, now)
            .unwrap_or_else(|| now.saturating_add(TICKS_PER_MILLI));
        drop(tp);
        state
            .threads
            .lock()
            .expect("guest thread table")
            .waits
            .insert(
                teb,
                super::threads::Pending::Threadpool {
                    deadline: Some(poll_deadline),
                },
            );
        return Err(ExitReason::GuestBlocked);
    }
    if let Some((id, callback, context, wait_result)) = tp.pop_wait_ready(wait, state, teb) {
        if let Some(wait) = tp.waits.get_mut(&id) {
            wait.inline_drainers = wait.inline_drainers.saturating_add(1);
        }
        let token = match tp.begin_instance(teb, CallbackObject::Wait(id)) {
            Some(token) => token,
            None => {
                tp.end_inline_drainer(CallbackObject::Wait(id));
                return Err(ExitReason::ServiceAbiViolation);
            }
        };
        drop(tp);
        state
            .threads
            .lock()
            .expect("guest thread table")
            .waits
            .remove(&teb);
        return Ok(CallbackStart::Call {
            task: Box::new(WaitWait {
                state: Arc::clone(state),
                wait: id,
            }),
            entry: callback,
            args: [token, context, wait, wait_result as u64],
        });
    }
    let now = state.clock.performance_count();
    let deadline = tp.wait_deadline(wait, now);
    let has_pending = tp.waits.get(&wait).is_some_and(|w| w.pending > 0);
    let associated = tp.waits.get(&wait).is_some_and(|w| w.associated != 0);
    drop(tp);
    if has_pending || associated {
        let poll_deadline = deadline.or_else(|| Some(now.saturating_add(TICKS_PER_MILLI)));
        state
            .threads
            .lock()
            .expect("guest thread table")
            .waits
            .insert(
                teb,
                super::threads::Pending::Threadpool {
                    deadline: poll_deadline,
                },
            );
        return Err(ExitReason::GuestBlocked);
    }
    state
        .threads
        .lock()
        .expect("guest thread table")
        .waits
        .remove(&teb);
    Ok(CallbackStart::Return(0))
}

impl CallbackTask for WaitWait {
    fn resume(
        &mut self,
        _result: u64,
        teb: u64,
        _memory: &mut GuestMemory,
    ) -> Result<CallbackStep, ExitReason> {
        let mut tp = self.state.threadpool().lock().expect("threadpool state");
        tp.end_instance(teb, self.state.clock.performance_count());
        let Some((id, callback, context, wait_result)) =
            tp.pop_wait_ready(self.wait, &self.state, teb)
        else {
            tp.end_inline_drainer(CallbackObject::Wait(self.wait));
            return Ok(CallbackStep::Return(0));
        };
        let token = match tp.begin_instance(teb, CallbackObject::Wait(id)) {
            Some(token) => token,
            None => {
                tp.end_inline_drainer(CallbackObject::Wait(self.wait));
                return Err(ExitReason::ServiceAbiViolation);
            }
        };
        drop(tp);
        self.wait = id;
        Ok(CallbackStep::Call {
            entry: callback,
            args: [token, context, self.wait, wait_result as u64],
        })
    }
}

/// Next time pooled threadpool state can make progress on its own:
/// legacy timer queues, modern timer due times, and armed wait timeouts.
/// The scheduler's idle path sleeps until this deadline so due timers
/// and expired wait timeouts are delivered by the pump even when every
/// guest thread is blocked.
pub(crate) fn legacy_deadline(state: &ServicesState) -> Option<u64> {
    let now = state.clock.performance_count();
    let tp = state.threadpool().lock().expect("threadpool state");
    let timer_due = tp
        .timers
        .values()
        .filter(|timer| !timer.closed && timer.pending > 0)
        .filter_map(|timer| timer.due)
        .min();
    let wait_due = tp
        .waits
        .values()
        .filter_map(|wait| {
            if wait.pending == 0 || wait.wait_handle.is_none() {
                return None;
            }
            match wait.timeout_ms.unwrap_or(super::events::INFINITE) {
                super::events::INFINITE => None,
                0 => Some(now),
                ms => Some(
                    wait.armed_at
                        .unwrap_or(now)
                        .saturating_add(u64::from(ms).saturating_mul(TICKS_PER_MILLI)),
                ),
            }
        })
        .min();
    tp.legacy_deadline()
        .into_iter()
        .chain(timer_due)
        .chain(wait_due)
        .min()
}

/// Maximum guest workers one pump turn may spawn across all threadpool
/// queues. Ready items beyond the bound wait for the next turn.
const MAX_PUMP_SPAWNS: usize = 8;

/// Scheduler pump, called once per turn. Spawns guest workers for ready
/// queued items — legacy jobs, work submissions, due timers and ready
/// waits — up to [`MAX_PUMP_SPAWNS`] per turn, so queued threadpool work
/// eventually runs on its own guest thread even when every other guest
/// thread is blocked and no thread ever calls a threadpool wait.
pub(crate) fn pump_legacy(
    state: &ServicesState,
    parent_teb: u64,
    memory: &mut GuestMemory,
) -> Result<(), ExitReason> {
    {
        let mut tp = state.threadpool().lock().expect("threadpool state");
        let now = state.clock.performance_count();
        tp.refresh_legacy_workers();
        tp.refresh_pool_workers(now);
        tp.queue_due_legacy_timers(now);
    }
    let mut spawned = 0;
    while spawned < MAX_PUMP_SPAWNS {
        let mut progress = false;
        if spawn_legacy_job(state, parent_teb, memory)? {
            progress = true;
            spawned += 1;
        }
        if spawned < MAX_PUMP_SPAWNS && spawn_one_pool_work(state, parent_teb, memory)? {
            progress = true;
            spawned += 1;
        }
        if spawned < MAX_PUMP_SPAWNS && spawn_one_pool_timer(state, parent_teb, memory)? {
            progress = true;
            spawned += 1;
        }
        if spawned < MAX_PUMP_SPAWNS && spawn_one_pool_wait(state, parent_teb, memory)? {
            progress = true;
            spawned += 1;
        }
        if !progress {
            break;
        }
    }
    Ok(())
}

/// Spawn a worker for the oldest legacy job. The job is only peeked
/// until its thread exists, so a failed `create_thread` (thread table
/// full, out of memory) leaves it queued for a later turn and returns
/// `Ok(false)` instead of faulting the run or losing the job. Failures
/// after the thread was created keep faulting, as the worker is already
/// queued to run.
fn spawn_legacy_job(
    state: &ServicesState,
    parent_teb: u64,
    memory: &mut GuestMemory,
) -> Result<bool, ExitReason> {
    let Some(job) = state
        .threadpool()
        .lock()
        .expect("threadpool state")
        .legacy_jobs
        .front()
        .copied()
    else {
        return Ok(false);
    };
    let handle = match state.create_thread(
        parent_teb,
        memory,
        &ThreadRequest {
            stack: 0,
            start: job.callback,
            parameter: job.context,
            suspended: false,
            reservation: false,
            id_output: 0,
        },
    ) {
        Ok(handle) => handle,
        Err(_) => return Ok(false),
    };
    if handle == 0 {
        return Ok(false);
    }
    state
        .threadpool()
        .lock()
        .expect("threadpool state")
        .legacy_jobs
        .pop_front();
    let (object, _) = state
        .thread_handle(parent_teb, handle)
        .map_err(|_| ExitReason::ServiceAbiViolation)?;
    let id = match *object.lock().expect("guest thread object") {
        Waitable::Thread { id, .. } => id,
        _ => return Err(ExitReason::ServiceAbiViolation),
    };
    if job.timer.is_some() {
        let mut threads = state.threads.lock().expect("guest thread table");
        let cpu = threads
            .threads
            .get_mut(&id)
            .and_then(|thread| thread.cpu.as_mut())
            .ok_or(ExitReason::ServiceAbiViolation)?;
        cpu.set(crate::cpu::Register::Rdx, 1);
    }
    if !state.close_thread_waitable(handle) {
        return Err(ExitReason::ServiceAbiViolation);
    }
    state
        .threadpool()
        .lock()
        .expect("threadpool state")
        .legacy_workers
        .push(LegacyWorker {
            timer: job.timer,
            id,
            object,
        });
    state.hooks.signal();
    state.hooks.bump_wake_generation();
    Ok(true)
}

/// Create the guest worker for one popped pool callback, mirroring
/// `spawn_pool_worker` for GDK task queues: the worker starts at the
/// callback with the instance token, context and `arg2`/`arg3` for the
/// object handle and object-specific fourth argument in RCX/RDX/R8/R9.
/// A failed `create_thread` returns `Ok(false)` and the caller requeues
/// its item for a later turn; failures after the thread was created keep
/// faulting the run, because the worker is already queued to run.
fn spawn_pool_callback(
    state: &ServicesState,
    parent_teb: u64,
    memory: &mut GuestMemory,
    kind: CallbackObject,
    entry: u64,
    context: u64,
    arg2: u64,
    arg3: u64,
) -> Result<bool, ExitReason> {
    let request = ThreadRequest {
        stack: 0,
        start: entry,
        parameter: context,
        suspended: false,
        reservation: false,
        id_output: 0,
    };
    let handle = match state.create_thread(parent_teb, memory, &request) {
        Ok(handle) => handle,
        Err(_) => return Ok(false),
    };
    if handle == 0 {
        return Ok(false);
    }
    let (object, _) = state
        .thread_handle(parent_teb, handle)
        .map_err(|_| ExitReason::ServiceAbiViolation)?;
    let worker_id = match *object.lock().expect("guest thread object") {
        Waitable::Thread { id, .. } => id,
        _ => return Err(ExitReason::ServiceAbiViolation),
    };
    // No guest thread runs while the pump executes, so the worker cannot
    // observe its registers before they are rewritten here.
    let worker_teb = {
        let table = state.threads.lock().expect("guest thread table");
        table
            .threads
            .get(&worker_id)
            .and_then(|thread| thread.cpu.as_ref())
            .map_or(0, |cpu| cpu.gs_base)
    };
    if worker_teb == 0 {
        return Err(ExitReason::ServiceAbiViolation);
    }
    let token = {
        let mut tp = state.threadpool().lock().expect("threadpool state");
        tp.begin_instance(worker_teb, kind)
            .ok_or(ExitReason::ServiceAbiViolation)?
    };
    {
        let mut table = state.threads.lock().expect("guest thread table");
        let cpu = table
            .threads
            .get_mut(&worker_id)
            .and_then(|thread| thread.cpu.as_mut())
            .ok_or(ExitReason::ServiceAbiViolation)?;
        cpu.set(crate::cpu::Register::Rcx, token);
        cpu.set(crate::cpu::Register::Rdx, context);
        cpu.set(crate::cpu::Register::R8, arg2);
        cpu.set(crate::cpu::Register::R9, arg3);
    }
    if !state.close_thread_waitable(handle) {
        return Err(ExitReason::ServiceAbiViolation);
    }
    state
        .threadpool()
        .lock()
        .expect("threadpool state")
        .pool_workers
        .push(PoolWorker {
            kind,
            token,
            teb: worker_teb,
            thread_object: object,
        });
    state.hooks.signal();
    state.hooks.bump_wake_generation();
    Ok(true)
}

fn spawn_one_pool_work(
    state: &ServicesState,
    parent_teb: u64,
    memory: &mut GuestMemory,
) -> Result<bool, ExitReason> {
    let queued = {
        let mut tp = state.threadpool().lock().expect("threadpool state");
        tp.refresh_pool_workers(state.clock.performance_count());
        tp.pop_work_for_pool()
    };
    let Some((work, callback, context)) = queued else {
        return Ok(false);
    };
    let spawned = spawn_pool_callback(
        state,
        parent_teb,
        memory,
        CallbackObject::Work(work),
        callback,
        context,
        work,
        0,
    )?;
    if !spawned {
        state
            .threadpool()
            .lock()
            .expect("threadpool state")
            .requeue_work(work);
    }
    Ok(spawned)
}

fn spawn_one_pool_timer(
    state: &ServicesState,
    parent_teb: u64,
    memory: &mut GuestMemory,
) -> Result<bool, ExitReason> {
    let queued = {
        let mut tp = state.threadpool().lock().expect("threadpool state");
        let now = state.clock.performance_count();
        tp.refresh_pool_workers(now);
        tp.pop_timer_for_pool(now)
    };
    let Some((timer, callback, context)) = queued else {
        return Ok(false);
    };
    let spawned = spawn_pool_callback(
        state,
        parent_teb,
        memory,
        CallbackObject::Timer(timer),
        callback,
        context,
        timer,
        0,
    )?;
    if !spawned {
        state
            .threadpool()
            .lock()
            .expect("threadpool state")
            .requeue_timer(timer);
    }
    Ok(spawned)
}

fn spawn_one_pool_wait(
    state: &ServicesState,
    parent_teb: u64,
    memory: &mut GuestMemory,
) -> Result<bool, ExitReason> {
    let queued = {
        let mut tp = state.threadpool().lock().expect("threadpool state");
        tp.refresh_pool_workers(state.clock.performance_count());
        tp.pop_wait_for_pool(state, parent_teb)
    };
    let Some((wait, callback, context, wait_result)) = queued else {
        return Ok(false);
    };
    let spawned = spawn_pool_callback(
        state,
        parent_teb,
        memory,
        CallbackObject::Wait(wait),
        callback,
        context,
        wait,
        u64::from(wait_result),
    )?;
    if !spawned {
        state
            .threadpool()
            .lock()
            .expect("threadpool state")
            .requeue_wait(wait);
    }
    Ok(spawned)
}

pub(super) fn register(registry: &mut ImportRegistry, state: &Arc<ServicesState>) {
    let s = Arc::clone(state);
    registry.register_with_status(
        KERNEL32,
        "CallbackMayRunLong",
        ServiceStatus::Partial,
        move |args, cpu, _memory| {
            let mut tp = s.threadpool().lock().expect("threadpool state");
            let Some(instance) = tp.instance_mut_for_token(cpu.gs_base, args.rcx) else {
                return s.fail(cpu.gs_base, ERROR_INVALID_PARAMETER, 0);
            };
            if instance.long {
                return s.fail(cpu.gs_base, ERROR_INVALID_PARAMETER, 0);
            }
            instance.long = true;
            // The existing object callback path is cooperative and does not
            // guarantee another worker. FALSE is the documented capacity result.
            Ok(0)
        },
    );
    registry.alias(THREADPOOL_API_2, KERNEL32, "CallbackMayRunLong");

    let s = Arc::clone(state);
    registry.register_with_status(
        KERNEL32,
        "DisassociateCurrentThreadFromCallback",
        ServiceStatus::Partial,
        move |args, cpu, _memory| {
            let mut tp = s.threadpool().lock().expect("threadpool state");
            let Some(instance) = tp
                .instance_mut_for_token(cpu.gs_base, args.rcx)
                .filter(|instance| instance.associated)
            else {
                return s.fail(cpu.gs_base, ERROR_INVALID_PARAMETER, 0);
            };
            instance.associated = false;
            let object = instance.object;
            tp.release_association(object);
            s.hooks.signal();
            Ok(0)
        },
    );
    registry.alias(
        THREADPOOL_API_2,
        KERNEL32,
        "DisassociateCurrentThreadFromCallback",
    );

    let s = Arc::clone(state);
    registry.register_with_status(
        KERNEL32,
        "QueueUserWorkItem",
        ServiceStatus::Partial,
        move |args, cpu, memory| {
            if args.rcx == 0 || args.r8 & !0x10 != 0 || !s.hooks.is_attached() {
                return s.fail(
                    cpu.gs_base,
                    if args.r8 & !0x10 != 0 || args.rcx == 0 {
                        ERROR_INVALID_PARAMETER
                    } else {
                        ERROR_NOT_SUPPORTED
                    },
                    0,
                );
            }
            memory
                .fetch_instruction_byte(args.rcx)
                .map_err(ExitReason::MemoryFault)?;
            s.threadpool()
                .lock()
                .expect("threadpool state")
                .legacy_jobs
                .push_back(LegacyJob {
                    callback: args.rcx,
                    context: args.rdx,
                    timer: None,
                });
            s.hooks.signal();
            s.hooks.bump_wake_generation();
            Ok(1)
        },
    );
    registry.alias(THREADPOOL_LEGACY_API, KERNEL32, "QueueUserWorkItem");

    let s = Arc::clone(state);
    registry.register_with_status(
        KERNEL32,
        "CreateTimerQueueTimer",
        ServiceStatus::Partial,
        move |args, cpu, memory| {
            let due = args.get(4, memory).map_err(ExitReason::MemoryFault)? as u32;
            let period = args.get(5, memory).map_err(ExitReason::MemoryFault)? as u32;
            let flags = args.get(6, memory).map_err(ExitReason::MemoryFault)? as u32;
            if args.rcx == 0
                || args.rdx != 0
                || args.r8 == 0
                || flags & !(0x08 | 0x10) != 0
                || flags & 0x08 != 0 && period != 0
            {
                return s.fail(cpu.gs_base, ERROR_INVALID_PARAMETER, 0);
            }
            if !s.hooks.is_attached() {
                return s.fail(cpu.gs_base, ERROR_NOT_SUPPORTED, 0);
            }
            memory
                .fetch_instruction_byte(args.r8)
                .map_err(ExitReason::MemoryFault)?;
            memory
                .write_u64(args.rcx, 0)
                .map_err(ExitReason::MemoryFault)?;
            let now = s.clock.performance_count();
            let mut tp = s.threadpool().lock().expect("threadpool state");
            let Some(id) = tp.next_id.checked_add(1) else {
                return s.fail(cpu.gs_base, ERROR_NOT_ENOUGH_MEMORY, 0);
            };
            tp.next_id = id;
            tp.legacy_timers.insert(
                id,
                LegacyTimer {
                    callback: args.r8,
                    context: args.r9,
                    due: Some(now.saturating_add(u64::from(due).saturating_mul(TICKS_PER_MILLI))),
                    period,
                    running: 0,
                    deleted: false,
                },
            );
            memory
                .write_u64(args.rcx, id)
                .map_err(ExitReason::MemoryFault)?;
            s.hooks.signal();
            s.hooks.bump_wake_generation();
            Ok(1)
        },
    );
    registry.alias(THREADPOOL_LEGACY_API, KERNEL32, "CreateTimerQueueTimer");

    let s = Arc::clone(state);
    registry.register_with_status(
        KERNEL32,
        "DeleteTimerQueueTimer",
        ServiceStatus::Partial,
        move |args, cpu, _memory| {
            if args.rcx != 0 || args.rdx == 0 {
                return s.fail(cpu.gs_base, ERROR_INVALID_PARAMETER, 0);
            }
            if args.r8 != 0 && args.r8 != u64::MAX {
                return s.fail(cpu.gs_base, ERROR_NOT_SUPPORTED, 0);
            }
            let teb = cpu.gs_base;
            let mut tp = s.threadpool().lock().expect("threadpool state");
            tp.refresh_legacy_workers();
            let retry = tp.sync_deletes.get(&teb).copied() == Some(args.rdx);
            let Some(timer) = tp.legacy_timers.get_mut(&args.rdx) else {
                return s.fail(teb, ERROR_INVALID_PARAMETER, 0);
            };
            if timer.deleted && !retry {
                return s.fail(teb, ERROR_INVALID_PARAMETER, 0);
            }
            timer.deleted = true;
            timer.due = None;
            let mut running = timer.running;
            let queued = tp
                .legacy_jobs
                .iter()
                .filter(|job| job.timer == Some(args.rdx))
                .count() as u32;
            tp.legacy_jobs.retain(|job| job.timer != Some(args.rdx));
            running = running.saturating_sub(queued);
            if let Some(timer) = tp.legacy_timers.get_mut(&args.rdx) {
                timer.running = running;
            }
            if args.r8 == u64::MAX && running != 0 {
                if tp.legacy_workers.iter().any(|worker| {
                    worker.timer == Some(args.rdx)
                        && s.threads.lock().expect("guest thread table").id_of(teb)
                            == Some(worker.id)
                }) {
                    return s.fail(teb, ERROR_INVALID_PARAMETER, 0);
                }
                tp.sync_deletes.insert(teb, args.rdx);
                s.threads.lock().expect("guest thread table").waits.insert(
                    teb,
                    super::threads::Pending::Threadpool {
                        deadline: Some(s.clock.performance_count().saturating_add(TICKS_PER_MILLI)),
                    },
                );
                return Err(ExitReason::GuestBlocked);
            }
            tp.sync_deletes.remove(&teb);
            tp.legacy_timers.remove(&args.rdx);
            s.threads
                .lock()
                .expect("guest thread table")
                .waits
                .remove(&teb);
            if running != 0 {
                return s.fail(teb, 997, 0);
            }
            Ok(1)
        },
    );
    registry.alias(THREADPOOL_LEGACY_API, KERNEL32, "DeleteTimerQueueTimer");

    let s = Arc::clone(state);
    registry.register_with_status(
        KERNEL32,
        "CreateThreadpoolWork",
        ServiceStatus::Partial,
        move |args, cpu, _memory| {
            let callback = args.rcx;
            let context = args.rdx;
            if callback == 0 {
                return s.fail(cpu.gs_base, ERROR_INVALID_PARAMETER, 0);
            }
            let mut tp = s.threadpool().lock().expect("threadpool state");
            let Some(id) = tp.create_work(callback, context) else {
                return s.fail(cpu.gs_base, ERROR_NOT_ENOUGH_MEMORY, 0);
            };
            Ok(id)
        },
    );

    let s = Arc::clone(state);
    registry.register_with_status(
        KERNEL32,
        "SubmitThreadpoolWork",
        ServiceStatus::Partial,
        move |args, cpu, _memory| {
            let work = args.rcx;
            if work == 0 {
                return s.fail(cpu.gs_base, ERROR_INVALID_PARAMETER, 0);
            }
            let mut tp = s.threadpool().lock().expect("threadpool state");
            if !tp.submit_work(work) {
                return s.fail(cpu.gs_base, ERROR_INVALID_PARAMETER, 0);
            }
            let result = cpu.get(crate::cpu::Register::Rax);
            drop(tp);
            // Ask the scheduler for a turn boundary so the pump can spawn
            // a worker for this submission without waiting for a caller
            // to block or wait on the work object.
            s.hooks.signal();
            s.hooks.bump_wake_generation();
            Ok(result)
        },
    );

    let s = Arc::clone(state);
    registry.register_callback_task(
        KERNEL32,
        "WaitForThreadpoolWorkCallbacks",
        ServiceStatus::Partial,
        move |args, teb, _cpu, _memory| start_work_wait(&s, args, teb),
    );

    let s = Arc::clone(state);
    registry.register_with_status(
        KERNEL32,
        "CloseThreadpoolWork",
        ServiceStatus::Partial,
        move |args, cpu, _memory| {
            let work = args.rcx;
            if work == 0 {
                return s.fail(cpu.gs_base, ERROR_INVALID_PARAMETER, 0);
            }
            let mut tp = s.threadpool().lock().expect("threadpool state");
            if !tp.works.contains_key(&work) {
                return s.fail(cpu.gs_base, ERROR_INVALID_PARAMETER, 0);
            }
            tp.close_work(work);
            Ok(cpu.get(crate::cpu::Register::Rax))
        },
    );

    // Timers
    let s = Arc::clone(state);
    registry.register_with_status(
        KERNEL32,
        "CreateThreadpoolTimer",
        ServiceStatus::Partial,
        move |args, cpu, _memory| {
            let callback = args.rcx;
            let context = args.rdx;
            if callback == 0 {
                return s.fail(cpu.gs_base, ERROR_INVALID_PARAMETER, 0);
            }
            let mut tp = s.threadpool().lock().expect("threadpool state");
            let Some(id) = tp.create_timer(callback, context) else {
                return s.fail(cpu.gs_base, ERROR_NOT_ENOUGH_MEMORY, 0);
            };
            Ok(id)
        },
    );

    let s = Arc::clone(state);
    registry.register_with_status(
        KERNEL32,
        "SetThreadpoolTimer",
        ServiceStatus::Partial,
        move |args, cpu, memory| {
            let timer = args.rcx;
            let pft = args.rdx;
            let period_ms = args.r8 as u32;
            let _window_ms = args.r9 as u32;
            if timer == 0 {
                return s.fail(cpu.gs_base, ERROR_INVALID_PARAMETER, 0);
            }
            let due = read_filetime_due(&s, memory, pft)?;
            let mut tp = s.threadpool().lock().expect("threadpool state");
            if !tp.timers.contains_key(&timer) {
                return s.fail(cpu.gs_base, ERROR_INVALID_PARAMETER, 0);
            }
            tp.set_timer(timer, due, period_ms);
            let result = cpu.get(crate::cpu::Register::Rax);
            drop(tp);
            s.hooks.signal();
            s.hooks.bump_wake_generation();
            Ok(result)
        },
    );

    let s = Arc::clone(state);
    registry.register_callback_task(
        KERNEL32,
        "WaitForThreadpoolTimerCallbacks",
        ServiceStatus::Partial,
        move |args, teb, _cpu, _memory| start_timer_wait(&s, args, teb),
    );

    let s = Arc::clone(state);
    registry.register_with_status(
        KERNEL32,
        "CloseThreadpoolTimer",
        ServiceStatus::Partial,
        move |args, cpu, _memory| {
            let timer = args.rcx;
            if timer == 0 {
                return s.fail(cpu.gs_base, ERROR_INVALID_PARAMETER, 0);
            }
            let mut tp = s.threadpool().lock().expect("threadpool state");
            if !tp.timers.contains_key(&timer) {
                return s.fail(cpu.gs_base, ERROR_INVALID_PARAMETER, 0);
            }
            tp.close_timer(timer);
            Ok(cpu.get(crate::cpu::Register::Rax))
        },
    );

    // Waits
    let s = Arc::clone(state);
    registry.register_with_status(
        KERNEL32,
        "CreateThreadpoolWait",
        ServiceStatus::Partial,
        move |args, cpu, _memory| {
            let callback = args.rcx;
            let context = args.rdx;
            if callback == 0 {
                return s.fail(cpu.gs_base, ERROR_INVALID_PARAMETER, 0);
            }
            let mut tp = s.threadpool().lock().expect("threadpool state");
            let Some(id) = tp.create_wait(callback, context) else {
                return s.fail(cpu.gs_base, ERROR_NOT_ENOUGH_MEMORY, 0);
            };
            Ok(id)
        },
    );

    let s = Arc::clone(state);
    registry.register_with_status(
        KERNEL32,
        "SetThreadpoolWait",
        ServiceStatus::Partial,
        move |args, cpu, memory| {
            let wait = args.rcx;
            let handle = args.rdx;
            let pft = args.r8;
            if wait == 0 {
                return s.fail(cpu.gs_base, ERROR_INVALID_PARAMETER, 0);
            }
            let timeout_ms = if pft == 0 {
                None
            } else {
                let raw = memory.read_u64(pft).map_err(ExitReason::MemoryFault)? as i64;
                if raw == 0 {
                    Some(0)
                } else if raw < 0 {
                    Some(((-raw) as u64 / TICKS_PER_MILLI) as u32)
                } else {
                    let now_ft = s.clock.now_filetime() as i64;
                    let delta = (raw - now_ft).max(0) as u64;
                    Some((delta / TICKS_PER_MILLI) as u32)
                }
            };
            let mut tp = s.threadpool().lock().expect("threadpool state");
            if !tp.waits.contains_key(&wait) {
                return s.fail(cpu.gs_base, ERROR_INVALID_PARAMETER, 0);
            }
            tp.set_wait(wait, handle, timeout_ms, s.clock.performance_count());
            let result = cpu.get(crate::cpu::Register::Rax);
            drop(tp);
            s.hooks.signal();
            s.hooks.bump_wake_generation();
            Ok(result)
        },
    );

    let s = Arc::clone(state);
    registry.register_callback_task(
        KERNEL32,
        "WaitForThreadpoolWaitCallbacks",
        ServiceStatus::Partial,
        move |args, teb, _cpu, _memory| start_wait_wait(&s, args, teb),
    );

    let s = Arc::clone(state);
    registry.register_with_status(
        KERNEL32,
        "CloseThreadpoolWait",
        ServiceStatus::Partial,
        move |args, cpu, _memory| {
            let wait = args.rcx;
            if wait == 0 {
                return s.fail(cpu.gs_base, ERROR_INVALID_PARAMETER, 0);
            }
            let mut tp = s.threadpool().lock().expect("threadpool state");
            if !tp.waits.contains_key(&wait) {
                return s.fail(cpu.gs_base, ERROR_INVALID_PARAMETER, 0);
            }
            tp.close_wait(wait);
            Ok(cpu.get(crate::cpu::Register::Rax))
        },
    );

    for symbol in [
        "CreateThreadpoolWork",
        "SubmitThreadpoolWork",
        "WaitForThreadpoolWorkCallbacks",
        "CloseThreadpoolWork",
        "CreateThreadpoolTimer",
        "SetThreadpoolTimer",
        "WaitForThreadpoolTimerCallbacks",
        "CloseThreadpoolTimer",
        "CreateThreadpoolWait",
        "SetThreadpoolWait",
        "WaitForThreadpoolWaitCallbacks",
        "CloseThreadpoolWait",
    ] {
        for api in [THREADPOOL_API, THREADPOOL_API_2, THREADPOOL_API_DOWNLEVEL] {
            registry.alias(api, KERNEL32, symbol);
        }
        registry.set_status(KERNEL32, symbol, ServiceStatus::Partial);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cpu::{CpuState, Register};
    use crate::services::MockClock;
    use crate::services::threads::RunState;

    const MAIN_TEB: u64 = 0x3000;
    const CALLBACK: u64 = 0x1_0000;
    const CONTEXT: u64 = 0xCAFE_1234;

    fn attached_state() -> (Arc<ServicesState>, GuestMemory, u32) {
        let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
        let memory = GuestMemory::new();
        let mut main = CpuState::new(0x1000, 0x2000);
        main.gs_base = MAIN_TEB;
        let main_id = state.attach_scheduler(&main, &memory).unwrap();
        (state, memory, main_id)
    }

    fn create_and_submit(state: &Arc<ServicesState>, submissions: u32) -> u64 {
        let mut tp = state.threadpool().lock().unwrap();
        let work = tp.create_work(CALLBACK, CONTEXT).unwrap();
        for _ in 0..submissions {
            assert!(tp.submit_work(work));
        }
        work
    }

    fn work_args(work: u64, cancel: bool) -> Win64Args {
        Win64Args {
            rcx: work,
            rdx: u64::from(cancel),
            r8: 0,
            r9: 0,
            rsp: 0,
        }
    }

    /// The live bug this fixes: submission alone (no waiter anywhere)
    /// must leave a runnable guest worker behind. The scheduler pump
    /// spawns one worker per turn with the callback's instance arguments.
    #[test]
    fn submitted_work_spawns_guest_worker_without_any_waiter() {
        let (state, mut memory, main_id) = attached_state();
        let work = create_and_submit(&state, 2);

        pump_legacy(&state, MAIN_TEB, &mut memory).unwrap();
        let (token, worker_teb, worker_id) = {
            let tp = state.threadpool().lock().unwrap();
            let object = tp.works.get(&work).unwrap();
            // The pump spawns multiple ready items per turn (bounded).
            assert_eq!((object.pending, object.running), (0, 2));
            assert_eq!(tp.pool_workers.len(), 2);
            let worker = &tp.pool_workers[0];
            assert_eq!(worker.kind, CallbackObject::Work(work));
            assert_ne!(worker.token, 0);
            assert_ne!(worker.teb, MAIN_TEB);
            let instance = tp
                .callback_instances
                .get(&worker.teb)
                .and_then(|stack| stack.first())
                .unwrap();
            assert_eq!(instance.token, worker.token);
            assert_eq!(instance.object, CallbackObject::Work(work));
            let worker_id = match *worker.thread_object.lock().unwrap() {
                Waitable::Thread { id, .. } => id,
                _ => panic!("pool worker object is not a thread"),
            };
            (worker.token, worker.teb, worker_id)
        };
        {
            let table = state.threads.lock().unwrap();
            assert_eq!(table.threads.len(), 3);
            let worker = table.threads.get(&worker_id).unwrap();
            assert_ne!(worker_id, main_id);
            assert!(matches!(worker.run, RunState::Ready));
            let cpu = worker.cpu.as_ref().unwrap();
            assert_eq!(cpu.rip, CALLBACK);
            assert_eq!(cpu.gs_base, worker_teb);
            assert_eq!(cpu.get(Register::Rcx), token);
            assert_eq!(cpu.get(Register::Rdx), CONTEXT);
            assert_eq!(cpu.get(Register::R8), work);
            assert_eq!(cpu.get(Register::R9), 0);
        }

        // A further pump turn has nothing left to spawn.
        pump_legacy(&state, MAIN_TEB, &mut memory).unwrap();
        let tp = state.threadpool().lock().unwrap();
        let object = tp.works.get(&work).unwrap();
        assert_eq!((object.pending, object.running), (0, 2));
        assert_eq!(tp.pool_workers.len(), 2);
        let worker_ids: Vec<u32> = tp
            .pool_workers
            .iter()
            .map(|worker| match *worker.thread_object.lock().unwrap() {
                Waitable::Thread { id, .. } => id,
                _ => panic!("pool worker object is not a thread"),
            })
            .collect();
        assert_ne!(worker_ids[0], worker_ids[1]);
        drop(tp);
        assert_eq!(state.threads.lock().unwrap().threads.len(), 3);
        state.detach_scheduler(&mut memory, None);
    }

    #[test]
    fn wait_blocks_while_pumped_worker_runs_and_returns_after_it_finishes() {
        let (state, mut memory, _main_id) = attached_state();
        let work = create_and_submit(&state, 1);
        pump_legacy(&state, MAIN_TEB, &mut memory).unwrap();

        // While the spawned worker owns the callback, a waiter must not
        // drain inline beside it: it blocks for a later retry.
        assert!(matches!(
            start_work_wait(&state, &work_args(work, false), MAIN_TEB),
            Err(ExitReason::GuestBlocked)
        ));
        assert!(state.threads.lock().unwrap().waits.contains_key(&MAIN_TEB));

        // The worker exits; the next pump observes the exit code and
        // releases the running/association counts.
        let (object, worker_id, worker_teb) = {
            let tp = state.threadpool().lock().unwrap();
            let worker = &tp.pool_workers[0];
            let worker_id = match *worker.thread_object.lock().unwrap() {
                Waitable::Thread { id, .. } => id,
                _ => panic!("pool worker object is not a thread"),
            };
            (Arc::clone(&worker.thread_object), worker_id, worker.teb)
        };
        *object.lock().unwrap() = Waitable::Thread {
            id: worker_id,
            exit_code: Some(0),
        };
        pump_legacy(&state, MAIN_TEB, &mut memory).unwrap();
        {
            let tp = state.threadpool().lock().unwrap();
            let object = tp.works.get(&work).unwrap();
            assert_eq!(
                (object.pending, object.running, object.associated),
                (0, 0, 0)
            );
            assert!(tp.pool_workers.is_empty());
            assert!(!tp.callback_instances.contains_key(&worker_teb));
        }

        // The wait now returns at once and clears its pending entry.
        assert!(matches!(
            start_work_wait(&state, &work_args(work, false), MAIN_TEB),
            Ok(CallbackStart::Return(0))
        ));
        assert!(!state.threads.lock().unwrap().waits.contains_key(&MAIN_TEB));
        state.detach_scheduler(&mut memory, None);
    }

    #[test]
    fn pump_does_not_spawn_work_a_waiter_is_draining_inline() {
        let (state, mut memory, _main_id) = attached_state();
        let work = create_and_submit(&state, 2);

        let CallbackStart::Call {
            mut task,
            entry,
            args,
        } = start_work_wait(&state, &work_args(work, false), MAIN_TEB).unwrap()
        else {
            panic!("waiter should begin the first callback inline");
        };
        assert_eq!(entry, CALLBACK);
        assert_eq!(args[1], CONTEXT);
        assert_eq!(args[2], work);
        {
            let tp = state.threadpool().lock().unwrap();
            let object = tp.works.get(&work).unwrap();
            assert_eq!(
                (object.pending, object.running, object.inline_drainers),
                (1, 1, 1)
            );
        }

        pump_legacy(&state, MAIN_TEB, &mut memory).unwrap();
        {
            let tp = state.threadpool().lock().unwrap();
            assert!(tp.pool_workers.is_empty());
            let object = tp.works.get(&work).unwrap();
            assert_eq!((object.pending, object.running), (1, 1));
        }
        assert_eq!(state.threads.lock().unwrap().threads.len(), 1);

        // The waiter drains the second submission inline and returns
        // only after both have run.
        match task.resume(0, MAIN_TEB, &mut memory).unwrap() {
            CallbackStep::Call { entry, args } => {
                assert_eq!(entry, CALLBACK);
                assert_eq!((args[1], args[2]), (CONTEXT, work));
            }
            CallbackStep::Return(_) => panic!("second callback should run inline"),
        }
        assert!(matches!(
            task.resume(0, MAIN_TEB, &mut memory).unwrap(),
            CallbackStep::Return(0)
        ));
        let tp = state.threadpool().lock().unwrap();
        let object = tp.works.get(&work).unwrap();
        assert_eq!(
            (object.pending, object.running, object.inline_drainers),
            (0, 0, 0)
        );
        drop(tp);
        state.detach_scheduler(&mut memory, None);
    }

    #[test]
    fn cancel_pending_still_skips_queued_callbacks_and_object_stays_usable() {
        let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
        let mut memory = GuestMemory::new();
        let work = create_and_submit(&state, 2);

        assert!(matches!(
            start_work_wait(&state, &work_args(work, true), MAIN_TEB).unwrap(),
            CallbackStart::Return(0)
        ));
        {
            let tp = state.threadpool().lock().unwrap();
            let object = tp.works.get(&work).unwrap();
            assert_eq!((object.pending, object.running), (0, 0));
            assert!(tp.queue.is_empty());
        }

        // A later submission still runs through the inline wait path when
        // no scheduler pump is driving.
        {
            let mut tp = state.threadpool().lock().unwrap();
            assert!(tp.submit_work(work));
        }
        let CallbackStart::Call {
            mut task, entry, ..
        } = start_work_wait(&state, &work_args(work, false), MAIN_TEB).unwrap()
        else {
            panic!("resubmitted callback should run inline");
        };
        assert_eq!(entry, CALLBACK);
        assert!(matches!(
            task.resume(0, MAIN_TEB, &mut memory).unwrap(),
            CallbackStep::Return(0)
        ));
    }

    fn finish_pool_worker(state: &Arc<ServicesState>, memory: &mut GuestMemory, index: usize) {
        let (object, worker_id) = {
            let tp = state.threadpool().lock().unwrap();
            let worker = &tp.pool_workers[index];
            let worker_id = match *worker.thread_object.lock().unwrap() {
                Waitable::Thread { id, .. } => id,
                _ => panic!("pool worker object is not a thread"),
            };
            (Arc::clone(&worker.thread_object), worker_id)
        };
        *object.lock().unwrap() = Waitable::Thread {
            id: worker_id,
            exit_code: Some(0),
        };
        pump_legacy(state, MAIN_TEB, memory).unwrap();
    }

    #[test]
    fn due_timer_spawns_worker_without_any_waiter() {
        let (state, mut memory, _main_id) = attached_state();
        let timer = {
            let mut tp = state.threadpool().lock().unwrap();
            let timer = tp.create_timer(CALLBACK, CONTEXT).unwrap();
            assert!(tp.set_timer(timer, Some(0), 0));
            timer
        };

        pump_legacy(&state, MAIN_TEB, &mut memory).unwrap();
        {
            let tp = state.threadpool().lock().unwrap();
            let object = tp.timers.get(&timer).unwrap();
            assert_eq!((object.pending, object.running), (0, 1));
            assert_eq!(tp.pool_workers.len(), 1);
            assert_eq!(tp.pool_workers[0].kind, CallbackObject::Timer(timer));
        }

        finish_pool_worker(&state, &mut memory, 0);
        let tp = state.threadpool().lock().unwrap();
        let object = tp.timers.get(&timer).unwrap();
        assert_eq!((object.pending, object.running), (0, 0));
        assert!(tp.pool_workers.is_empty());
        drop(tp);
        state.detach_scheduler(&mut memory, None);
    }

    #[test]
    fn ready_wait_spawns_worker_without_any_waiter() {
        let (state, mut memory, _main_id) = attached_state();
        let event = super::super::events::create_event_typed(&state, MAIN_TEB, 0, 1, 1, 0).unwrap();
        assert_ne!(event, 0);
        let wait = {
            let mut tp = state.threadpool().lock().unwrap();
            let wait = tp.create_wait(CALLBACK, CONTEXT).unwrap();
            assert!(tp.set_wait(wait, event, None, 0));
            wait
        };

        pump_legacy(&state, MAIN_TEB, &mut memory).unwrap();
        {
            let tp = state.threadpool().lock().unwrap();
            let object = tp.waits.get(&wait).unwrap();
            assert_eq!((object.pending, object.running), (0, 1));
            assert_eq!(tp.pool_workers.len(), 1);
            assert_eq!(tp.pool_workers[0].kind, CallbackObject::Wait(wait));
        }

        finish_pool_worker(&state, &mut memory, 0);
        let tp = state.threadpool().lock().unwrap();
        let object = tp.waits.get(&wait).unwrap();
        assert_eq!((object.pending, object.running), (0, 0));
        assert!(tp.pool_workers.is_empty());
        drop(tp);
        state.detach_scheduler(&mut memory, None);
    }

    #[test]
    fn pump_spawns_at_most_eight_workers_per_turn() {
        let (state, mut memory, _main_id) = attached_state();
        let work = create_and_submit(&state, 10);

        pump_legacy(&state, MAIN_TEB, &mut memory).unwrap();
        {
            let tp = state.threadpool().lock().unwrap();
            let object = tp.works.get(&work).unwrap();
            assert_eq!((object.pending, object.running), (2, 8));
            assert_eq!(tp.pool_workers.len(), 8);
        }

        pump_legacy(&state, MAIN_TEB, &mut memory).unwrap();
        let tp = state.threadpool().lock().unwrap();
        let object = tp.works.get(&work).unwrap();
        assert_eq!((object.pending, object.running), (0, 10));
        drop(tp);
        state.detach_scheduler(&mut memory, None);
    }

    /// Re-registering a wait from inside its own callback (the canonical
    /// one-shot re-arm before the next signal) must survive the callback
    /// finishing: the inline drain fires the callback a second time, and
    /// a later disarm still clears the registration.
    #[test]
    fn wait_reregistered_from_its_callback_fires_again_inline() {
        let (state, mut memory, _main_id) = attached_state();
        let event = super::super::events::create_event_typed(&state, MAIN_TEB, 0, 1, 1, 0).unwrap();
        let wait = {
            let mut tp = state.threadpool().lock().unwrap();
            let wait = tp.create_wait(CALLBACK, CONTEXT).unwrap();
            assert!(tp.set_wait(wait, event, None, 0));
            wait
        };

        let CallbackStart::Call {
            mut task, entry, ..
        } = start_wait_wait(&state, &work_args(wait, false), MAIN_TEB).unwrap()
        else {
            panic!("signaled wait should begin its callback inline");
        };
        assert_eq!(entry, CALLBACK);

        // The callback re-registers the wait before returning.
        {
            let mut tp = state.threadpool().lock().unwrap();
            assert!(tp.set_wait(wait, event, None, 0));
        }
        match task.resume(0, MAIN_TEB, &mut memory).unwrap() {
            CallbackStep::Call { entry, args } => {
                assert_eq!(entry, CALLBACK);
                assert_eq!((args[1], args[2]), (CONTEXT, wait));
            }
            CallbackStep::Return(_) => {
                panic!("re-registered wait should fire again inline")
            }
        }
        assert!(matches!(
            task.resume(0, MAIN_TEB, &mut memory).unwrap(),
            CallbackStep::Return(0)
        ));
        {
            let tp = state.threadpool().lock().unwrap();
            let object = tp.waits.get(&wait).unwrap();
            assert_eq!((object.pending, object.running), (0, 0));
            assert_eq!(object.wait_handle, None);
        }

        // Disarming from the callback (`SetThreadpoolWait(wait, NULL, NULL)`)
        // still wins over the finishing clear. Re-arm first: the previous
        // fire consumed the earlier registration.
        {
            let mut tp = state.threadpool().lock().unwrap();
            assert!(tp.set_wait(wait, event, None, 0));
        }
        let CallbackStart::Call { mut task, .. } =
            start_wait_wait(&state, &work_args(wait, false), MAIN_TEB).unwrap()
        else {
            panic!("re-armed wait should begin inline");
        };
        {
            let mut tp = state.threadpool().lock().unwrap();
            assert!(tp.set_wait(wait, 0, None, 0));
        }
        assert!(matches!(
            task.resume(0, MAIN_TEB, &mut memory).unwrap(),
            CallbackStep::Return(0)
        ));
        let tp = state.threadpool().lock().unwrap();
        let object = tp.waits.get(&wait).unwrap();
        assert_eq!((object.pending, object.running), (0, 0));
        assert_eq!(object.wait_handle, None);
        drop(tp);
        state.detach_scheduler(&mut memory, None);
    }

    /// The same re-arm through the pump path: a pool worker whose
    /// callback re-registers its wait must leave that registration
    /// pending when the worker exits, so the next pump turn spawns a
    /// fresh worker for the still-signaled handle.
    #[test]
    fn pool_wait_reregistered_during_callback_survives_worker_exit() {
        let (state, mut memory, _main_id) = attached_state();
        let event = super::super::events::create_event_typed(&state, MAIN_TEB, 0, 1, 1, 0).unwrap();
        let wait = {
            let mut tp = state.threadpool().lock().unwrap();
            let wait = tp.create_wait(CALLBACK, CONTEXT).unwrap();
            assert!(tp.set_wait(wait, event, None, 0));
            wait
        };
        pump_legacy(&state, MAIN_TEB, &mut memory).unwrap();
        let first_token = {
            let tp = state.threadpool().lock().unwrap();
            assert_eq!(tp.pool_workers.len(), 1);
            tp.pool_workers[0].token
        };

        // The callback re-registers before its worker thread exits.
        {
            let mut tp = state.threadpool().lock().unwrap();
            assert!(tp.set_wait(wait, event, None, 0));
        }
        // Worker exit + pump: the finished instance must not clear the
        // re-registration, and the same pump turn spawns the next worker.
        finish_pool_worker(&state, &mut memory, 0);
        {
            let tp = state.threadpool().lock().unwrap();
            let object = tp.waits.get(&wait).unwrap();
            assert_eq!((object.pending, object.running), (0, 1));
            assert_eq!(object.wait_handle, Some(event));
            assert_eq!(tp.pool_workers.len(), 1);
            assert_eq!(tp.pool_workers[0].kind, CallbackObject::Wait(wait));
            assert_ne!(tp.pool_workers[0].token, first_token);
        }
        state.detach_scheduler(&mut memory, None);
    }

    /// A timer re-set from its own callback keeps the callback's due and
    /// period; the periodic auto-reschedule in `finish_timer` must not
    /// overwrite them (or queue a duplicate entry).
    #[test]
    fn timer_reregistered_from_callback_keeps_new_due() {
        let (state, mut memory, _main_id) = attached_state();
        let timer = {
            let mut tp = state.threadpool().lock().unwrap();
            let timer = tp.create_timer(CALLBACK, CONTEXT).unwrap();
            assert!(tp.set_timer(timer, Some(0), 100));
            timer
        };
        let CallbackStart::Call {
            mut task, entry, ..
        } = start_timer_wait(&state, &work_args(timer, false), MAIN_TEB).unwrap()
        else {
            panic!("due timer should begin its callback inline");
        };
        assert_eq!(entry, CALLBACK);

        const REARM_DUE: u64 = 10_000 * TICKS_PER_MILLI;
        {
            let mut tp = state.threadpool().lock().unwrap();
            assert!(tp.set_timer(timer, Some(REARM_DUE), 500));
        }
        assert!(matches!(
            task.resume(0, MAIN_TEB, &mut memory).unwrap(),
            CallbackStep::Return(0)
        ));
        {
            let tp = state.threadpool().lock().unwrap();
            let object = tp.timers.get(&timer).unwrap();
            assert_eq!(object.due, Some(REARM_DUE));
            assert_eq!(object.period_ms, 500);
            assert_eq!((object.pending, object.running), (1, 0));
            assert_eq!(tp.timer_queue.iter().filter(|id| **id == timer).count(), 1);
        }
        // Not due yet at the mock clock: the pump must not spawn it.
        pump_legacy(&state, MAIN_TEB, &mut memory).unwrap();
        assert!(state.threadpool().lock().unwrap().pool_workers.is_empty());
        state.detach_scheduler(&mut memory, None);
    }

    /// An inline wait nested inside another callback pushes a second
    /// instance on the same thread instead of evicting the outer one:
    /// both tokens stay addressable, and each resume finishes only its
    /// own object.
    #[test]
    fn nested_inline_wait_preserves_outer_callback_instance() {
        let (state, mut memory, _main_id) = attached_state();
        let (outer_work, inner_work) = {
            let mut tp = state.threadpool().lock().unwrap();
            let outer = tp.create_work(CALLBACK, CONTEXT).unwrap();
            assert!(tp.submit_work(outer));
            let inner = tp.create_work(CALLBACK, CONTEXT).unwrap();
            assert!(tp.submit_work(inner));
            (outer, inner)
        };

        let CallbackStart::Call {
            task: mut outer_task,
            args: outer_args,
            ..
        } = start_work_wait(&state, &work_args(outer_work, false), MAIN_TEB).unwrap()
        else {
            panic!("outer work should begin inline");
        };
        let outer_token = outer_args[0];
        // The outer callback waits inline on the inner work object.
        let CallbackStart::Call {
            task: mut inner_task,
            args: inner_args,
            ..
        } = start_work_wait(&state, &work_args(inner_work, false), MAIN_TEB).unwrap()
        else {
            panic!("inner work should begin inline");
        };
        let inner_token = inner_args[0];
        assert_ne!(outer_token, inner_token);
        {
            let mut tp = state.threadpool().lock().unwrap();
            let stack = tp.callback_instances.get(&MAIN_TEB).unwrap();
            assert_eq!(stack.len(), 2);
            assert_eq!(stack[0].token, outer_token);
            assert_eq!(stack[0].object, CallbackObject::Work(outer_work));
            assert_eq!(stack[1].token, inner_token);
            assert_eq!(stack[1].object, CallbackObject::Work(inner_work));
            // Token lookup finds the outer instance beneath the inner.
            assert!(tp.instance_mut_for_token(MAIN_TEB, outer_token).is_some());
        }

        assert!(matches!(
            inner_task.resume(0, MAIN_TEB, &mut memory).unwrap(),
            CallbackStep::Return(0)
        ));
        {
            let tp = state.threadpool().lock().unwrap();
            let stack = tp.callback_instances.get(&MAIN_TEB).unwrap();
            assert_eq!(stack.len(), 1);
            assert_eq!(stack[0].token, outer_token);
            let inner = tp.works.get(&inner_work).unwrap();
            assert_eq!((inner.running, inner.associated), (0, 0));
            let outer = tp.works.get(&outer_work).unwrap();
            assert_eq!((outer.running, outer.associated), (1, 1));
        }

        assert!(matches!(
            outer_task.resume(0, MAIN_TEB, &mut memory).unwrap(),
            CallbackStep::Return(0)
        ));
        let tp = state.threadpool().lock().unwrap();
        assert!(!tp.callback_instances.contains_key(&MAIN_TEB));
        let outer = tp.works.get(&outer_work).unwrap();
        assert_eq!((outer.running, outer.associated), (0, 0));
        drop(tp);
        state.detach_scheduler(&mut memory, None);
    }
}
