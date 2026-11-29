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

use super::events::{TICKS_PER_MILLI, WAIT_TIMEOUT};
use super::{ERROR_INVALID_PARAMETER, ERROR_NOT_ENOUGH_MEMORY, KERNEL32, ServicesState};
use crate::cpu::ExitReason;
use crate::imports::{
    CallbackStart, CallbackStep, CallbackTask, ImportRegistry, ServiceStatus, Win64Args,
};
use crate::memory::GuestMemory;
use std::collections::{BTreeMap, VecDeque};
use std::sync::Arc;

const THREADPOOL_API: &str = "api-ms-win-core-threadpool-l1-1-0.dll";
const THREADPOOL_API_2: &str = "api-ms-win-core-threadpool-l1-2-0.dll";
const THREADPOOL_API_DOWNLEVEL: &str = "api-ms-win-downlevel-kernel32-l1-1-0.dll";

#[derive(Clone, Copy, Debug)]
struct WorkObject {
    callback: u64,
    context: u64,
    pending: u32,
    running: u32,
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
}

impl ThreadpoolState {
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
        let Some(handle) = wait.wait_handle else {
            return None;
        };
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
        return Ok(CallbackStart::Return(0));
    };
    drop(tp);
    Ok(CallbackStart::Call {
        task: Box::new(WorkWait {
            state: Arc::clone(state),
            work: id,
        }),
        entry: callback,
        args: [0, context, work, 0],
    })
}

impl CallbackTask for WorkWait {
    fn resume(
        &mut self,
        _result: u64,
        _teb: u64,
        _memory: &mut GuestMemory,
    ) -> Result<CallbackStep, ExitReason> {
        let mut tp = self.state.threadpool().lock().expect("threadpool state");
        tp.finish_work(self.work);
        let Some((id, callback, context)) = tp.pop_work(self.work) else {
            return Ok(CallbackStep::Return(0));
        };
        drop(tp);
        self.work = id;
        Ok(CallbackStep::Call {
            entry: callback,
            args: [0, context, self.work, 0],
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
            args: [0, context, timer, 0],
        });
    }
    let deadline = tp.any_timer_due(timer, now);
    drop(tp);
    if let Some(deadline) = deadline {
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
        _teb: u64,
        _memory: &mut GuestMemory,
    ) -> Result<CallbackStep, ExitReason> {
        let now = self.state.clock.performance_count();
        let mut tp = self.state.threadpool().lock().expect("threadpool state");
        tp.finish_timer(self.timer, now);
        let Some((id, callback, context)) = tp.pop_timer(self.timer, now) else {
            return Ok(CallbackStep::Return(0));
        };
        drop(tp);
        self.timer = id;
        Ok(CallbackStep::Call {
            entry: callback,
            args: [0, context, self.timer, 0],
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
            args: [0, context, wait, wait_result as u64],
        });
    }
    let now = state.clock.performance_count();
    let deadline = tp.wait_deadline(wait, now);
    let has_pending = tp.waits.get(&wait).is_some_and(|w| w.pending > 0);
    drop(tp);
    if has_pending {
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
        tp.finish_wait(self.wait);
        let Some((id, callback, context, wait_result)) =
            tp.pop_wait_ready(self.wait, &self.state, teb)
        else {
            return Ok(CallbackStep::Return(0));
        };
        drop(tp);
        self.wait = id;
        Ok(CallbackStep::Call {
            entry: callback,
            args: [0, context, self.wait, wait_result as u64],
        })
    }
}

pub(super) fn register(registry: &mut ImportRegistry, state: &Arc<ServicesState>) {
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
        move |args, _teb, _cpu, _memory| start_work_wait(&s, args),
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
