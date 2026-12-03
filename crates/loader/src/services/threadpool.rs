// SPDX-License-Identifier: GPL-3.0-or-later

//! Partial Win32 thread-pool work, timer and wait objects.
//!
//! The documented surface is the work/timer/wait create, submit/set, wait and
//! close functions. Xenora models this as a synthetic single-guest-thread queue:
//! callbacks run on the scheduler's guest thread when the caller waits, in FIFO
//! order for each object. No host worker thread is created, callbacks do not run
//! in parallel, and `PTP_CALLBACK_ENVIRON` is ignored.
//!
//! Timers use the guest clock. Absolute FILETIME due values are converted
//! relative to `Clock::now_filetime()`; relative negative due values and periods
//! use 100-nanosecond/ millisecond ticks. `msWindowLength` is ignored. Wait
//! objects are marked ready when `WaitForThreadpoolWaitCallbacks` observes the
//! wait handle signaled or the timeout expired; they are not asynchronously
//! registered with the object manager. This is enough for bounded import
//! resolution and callback sequencing, but it is not a Windows thread-pool.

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

#[derive(Clone, Copy)]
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
    closed: bool,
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
    closed: bool,
}

#[derive(Clone, Copy, Debug)]
struct WaitObject {
    callback: u64,
    context: u64,
    wait_handle: Option<u64>,
    timeout_ms: Option<u32>,
    pending: u32,
    running: u32,
    associated: u32,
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
    legacy_jobs: VecDeque<LegacyJob>,
    legacy_timers: BTreeMap<u64, LegacyTimer>,
    legacy_workers: Vec<LegacyWorker>,
    sync_deletes: BTreeMap<u64, u64>,
    callback_instances: BTreeMap<u64, CallbackInstance>,
}

impl ThreadpoolState {
    fn begin_instance(&mut self, teb: u64, object: CallbackObject) -> Option<u64> {
        let token = self.next_id.checked_add(1)?;
        self.next_id = token;
        self.callback_instances.insert(
            teb,
            CallbackInstance {
                token,
                object,
                associated: true,
                long: false,
            },
        );
        Some(token)
    }

    fn end_instance(&mut self, teb: u64, now: u64) {
        let Some(instance) = self.callback_instances.remove(&teb) else {
            return;
        };
        if instance.associated {
            self.release_association(instance.object);
        }
        match instance.object {
            CallbackObject::Work(id) => self.finish_work(id),
            CallbackObject::Timer(id) => self.finish_timer(id, now),
            CallbackObject::Wait(id) => self.finish_wait(id),
        }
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

    fn finish_timer(&mut self, id: u64, now: u64) {
        let Some(timer) = self.timers.get_mut(&id) else {
            return;
        };
        timer.running = timer.running.saturating_sub(1);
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
                pending: 0,
                running: 0,
                associated: 0,
                closed: false,
            },
        );
        Some(id)
    }

    fn set_wait(&mut self, id: u64, handle: u64, timeout_ms: Option<u32>) -> bool {
        let Some(wait) = self.waits.get_mut(&id) else {
            return false;
        };
        wait.wait_handle = if handle == 0 { None } else { Some(handle) };
        wait.timeout_ms = timeout_ms;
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

    fn pop_wait_ready(
        &mut self,
        target: u64,
        state: &ServicesState,
        teb: u64,
    ) -> Option<(u64, u64, u64, u32)> {
        let index = self.wait_queue.iter().position(|id| *id == target)?;
        let id = *self.wait_queue.get(index)?;
        let wait = *self.waits.get(&id)?;
        if wait.pending == 0 {
            return None;
        }
        let handle = wait.wait_handle?;
        let timeout_ms = wait.timeout_ms.unwrap_or(super::events::INFINITE);
        let result = super::events::wait_for_objects(state, teb, &[handle], false, 0).ok()?;
        let wait_result = if result == 0 {
            0
        } else if result == WAIT_TIMEOUT {
            if timeout_ms == 0 {
                WAIT_TIMEOUT
            } else {
                // Leave queued; caller will block/retry with deadline.
                return None;
            }
        } else {
            return None;
        };
        self.wait_queue.remove(index);
        let wait_mut = self.waits.get_mut(&id)?;
        wait_mut.pending = 0;
        wait_mut.running = wait_mut.running.saturating_add(1);
        wait_mut.associated = wait_mut.associated.saturating_add(1);
        Some((id, wait_mut.callback, wait_mut.context, wait_result as u32))
    }

    fn wait_deadline(&self, target: u64, now: u64) -> Option<u64> {
        let wait = self.waits.get(&target)?;
        if wait.pending == 0 || wait.wait_handle.is_none() {
            return None;
        }
        match wait.timeout_ms.unwrap_or(super::events::INFINITE) {
            super::events::INFINITE => None,
            0 => Some(now),
            ms => Some(now.saturating_add(u64::from(ms).saturating_mul(TICKS_PER_MILLI))),
        }
    }

    fn finish_wait(&mut self, id: u64) {
        let Some(wait) = self.waits.get_mut(&id) else {
            return;
        };
        wait.running = wait.running.saturating_sub(1);
        wait.wait_handle = None;
        wait.timeout_ms = None;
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
    let mut tp = state.threadpool().lock().expect("threadpool state");
    if !tp.works.contains_key(&work) {
        return Ok(CallbackStart::Return(0));
    }
    if cancel {
        tp.cancel_work_pending(work);
    }
    let Some((id, callback, context)) = tp.pop_work(work) else {
        let associated = tp.works.get(&work).is_some_and(|work| work.associated != 0);
        drop(tp);
        if associated {
            state
                .threads
                .lock()
                .expect("guest thread table")
                .waits
                .insert(
                    teb,
                    super::threads::Pending::Threadpool {
                        deadline: Some(
                            state
                                .clock
                                .performance_count()
                                .saturating_add(TICKS_PER_MILLI),
                        ),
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
        return Ok(CallbackStart::Return(0));
    };
    state
        .threads
        .lock()
        .expect("guest thread table")
        .waits
        .remove(&teb);
    let token = tp
        .begin_instance(teb, CallbackObject::Work(id))
        .ok_or(ExitReason::ServiceAbiViolation)?;
    drop(tp);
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
            return Ok(CallbackStep::Return(0));
        };
        let token = tp
            .begin_instance(teb, CallbackObject::Work(id))
            .ok_or(ExitReason::ServiceAbiViolation)?;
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
    if let Some((id, callback, context)) = tp.pop_timer(timer, now) {
        let token = tp
            .begin_instance(teb, CallbackObject::Timer(id))
            .ok_or(ExitReason::ServiceAbiViolation)?;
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
            return Ok(CallbackStep::Return(0));
        };
        let token = tp
            .begin_instance(teb, CallbackObject::Timer(id))
            .ok_or(ExitReason::ServiceAbiViolation)?;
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
    if let Some((id, callback, context, wait_result)) = tp.pop_wait_ready(wait, state, teb) {
        let token = tp
            .begin_instance(teb, CallbackObject::Wait(id))
            .ok_or(ExitReason::ServiceAbiViolation)?;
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
            return Ok(CallbackStep::Return(0));
        };
        let token = tp
            .begin_instance(teb, CallbackObject::Wait(id))
            .ok_or(ExitReason::ServiceAbiViolation)?;
        drop(tp);
        self.wait = id;
        Ok(CallbackStep::Call {
            entry: callback,
            args: [token, context, self.wait, wait_result as u64],
        })
    }
}

pub(crate) fn legacy_deadline(state: &ServicesState) -> Option<u64> {
    state
        .threadpool()
        .lock()
        .expect("threadpool state")
        .legacy_deadline()
}

pub(crate) fn pump_legacy(
    state: &ServicesState,
    parent_teb: u64,
    memory: &mut GuestMemory,
) -> Result<(), ExitReason> {
    let job = {
        let mut tp = state.threadpool().lock().expect("threadpool state");
        tp.refresh_legacy_workers();
        tp.queue_due_legacy_timers(state.clock.performance_count());
        tp.legacy_jobs.pop_front()
    };
    let Some(job) = job else {
        return Ok(());
    };
    let handle = state.create_thread(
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
    )?;
    if handle == 0 {
        return Err(ExitReason::ServiceAbiViolation);
    }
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
    Ok(())
}

pub(super) fn register(registry: &mut ImportRegistry, state: &Arc<ServicesState>) {
    let s = Arc::clone(state);
    registry.register_with_status(
        KERNEL32,
        "CallbackMayRunLong",
        ServiceStatus::Partial,
        move |args, cpu, _memory| {
            let mut tp = s.threadpool().lock().expect("threadpool state");
            let Some(instance) = tp
                .callback_instances
                .get_mut(&cpu.gs_base)
                .filter(|instance| instance.token == args.rcx)
            else {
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
                .callback_instances
                .get_mut(&cpu.gs_base)
                .filter(|instance| instance.token == args.rcx && instance.associated)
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
            Ok(cpu.get(crate::cpu::Register::Rax))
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
            Ok(cpu.get(crate::cpu::Register::Rax))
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
            tp.set_wait(wait, handle, timeout_ms);
            Ok(cpu.get(crate::cpu::Register::Rax))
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
