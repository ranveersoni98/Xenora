// SPDX-License-Identifier: GPL-3.0-or-later

//! Partial Win32 thread-pool work objects.
//!
//! The documented surface is `CreateThreadpoolWork`,
//! `SubmitThreadpoolWork`, `WaitForThreadpoolWorkCallbacks` and
//! `CloseThreadpoolWork`. Xenora models this as a synthetic single-guest-thread
//! queue: submitted callbacks run on the scheduler's guest thread when the
//! caller waits, in FIFO order. No host worker thread is created, callbacks do
//! not run in parallel, and `PTP_CALLBACK_ENVIRON` is ignored. This is enough
//! for import resolution and bounded guest callback sequencing, but it is not a
//! Windows thread-pool implementation.

use super::{ERROR_INVALID_PARAMETER, ERROR_NOT_ENOUGH_MEMORY, KERNEL32, ServicesState};
use crate::cpu::ExitReason;
use crate::imports::{CallbackStart, CallbackStep, ImportRegistry, ServiceStatus, Win64Args};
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

#[derive(Default)]
pub(crate) struct ThreadpoolState {
    next_id: u64,
    works: BTreeMap<u64, WorkObject>,
    queue: VecDeque<u64>,
}

impl ThreadpoolState {
    fn create(&mut self, callback: u64, context: u64) -> Option<u64> {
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

    fn submit(&mut self, id: u64) -> bool {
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

    fn cancel_pending(&mut self, id: u64) {
        let Some(work) = self.works.get_mut(&id) else {
            return;
        };
        work.pending = 0;
        self.queue.retain(|queued| *queued != id);
        self.maybe_remove(id);
    }

    fn close(&mut self, id: u64) {
        let Some(work) = self.works.get_mut(&id) else {
            return;
        };
        work.closed = true;
        self.maybe_remove(id);
    }

    fn maybe_remove(&mut self, id: u64) {
        let remove = self
            .works
            .get(&id)
            .is_some_and(|work| work.closed && work.pending == 0 && work.running == 0);
        if remove {
            self.works.remove(&id);
        }
    }

    fn pop_runnable(&mut self, target: u64) -> Option<(u64, u64, u64)> {
        let index = self.queue.iter().position(|id| *id == target)?;
        let id = self.queue.remove(index)?;
        let work = self.works.get_mut(&id)?;
        work.pending = work.pending.saturating_sub(1);
        work.running = work.running.saturating_add(1);
        Some((id, work.callback, work.context))
    }

    fn finish_running(&mut self, id: u64) {
        let Some(work) = self.works.get_mut(&id) else {
            return;
        };
        work.running = work.running.saturating_sub(1);
        self.maybe_remove(id);
    }
}

struct WorkWait {
    state: Arc<ServicesState>,
    work: u64,
}

fn start_wait(state: &Arc<ServicesState>, args: &Win64Args) -> Result<CallbackStart, ExitReason> {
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
        tp.cancel_pending(work);
    }
    let Some((id, callback, context)) = tp.pop_runnable(work) else {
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

impl crate::imports::CallbackTask for WorkWait {
    fn resume(
        &mut self,
        _result: u64,
        _teb: u64,
        _memory: &mut GuestMemory,
    ) -> Result<CallbackStep, ExitReason> {
        let mut tp = self.state.threadpool().lock().expect("threadpool state");
        tp.finish_running(self.work);
        let Some((id, callback, context)) = tp.pop_runnable(self.work) else {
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

pub(super) fn register(registry: &mut ImportRegistry, state: &Arc<ServicesState>) {
    let s = Arc::clone(state);
    registry.register_with_status(
        KERNEL32,
        "CreateThreadpoolWork",
        ServiceStatus::Partial,
        move |args, cpu, _memory| {
            let callback = args.rcx;
            let context = args.rdx;
            // pcbe (args.r8) is ignored in this synthetic model.
            if callback == 0 {
                return s.fail(cpu.gs_base, ERROR_INVALID_PARAMETER, 0);
            }
            let mut tp = s.threadpool().lock().expect("threadpool state");
            let Some(id) = tp.create(callback, context) else {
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
            if !tp.submit(work) {
                return s.fail(cpu.gs_base, ERROR_INVALID_PARAMETER, 0);
            }
            // void return
            Ok(cpu.get(crate::cpu::Register::Rax))
        },
    );

    let s = Arc::clone(state);
    registry.register_callback_task(
        KERNEL32,
        "WaitForThreadpoolWorkCallbacks",
        ServiceStatus::Partial,
        move |args, _teb, _cpu, _memory| start_wait(&s, args),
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
            tp.close(work);
            Ok(cpu.get(crate::cpu::Register::Rax))
        },
    );

    for symbol in [
        "CreateThreadpoolWork",
        "SubmitThreadpoolWork",
        "WaitForThreadpoolWorkCallbacks",
        "CloseThreadpoolWork",
    ] {
        for api in [THREADPOOL_API, THREADPOOL_API_2, THREADPOOL_API_DOWNLEVEL] {
            registry.alias(api, KERNEL32, symbol);
        }
        registry.set_status(KERNEL32, symbol, ServiceStatus::Partial);
    }
}
