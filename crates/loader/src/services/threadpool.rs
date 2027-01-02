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
//! and while associated callbacks run it a waiter blocks instead of
//! draining inline, so `WaitForThreadpoolWorkCallbacks` still returns
//! only when the queued and associated counts reach zero for the
//! object. No host worker thread is created and
//! `PTP_CALLBACK_ENVIRON` is ignored.
//!
//! That exclusion has one escape hatch, for the inline-drain self-wait:
//! a callback drained inline (`A`) submits `B` to the same object and
//! then blocks on synchronization `B` will signal (or spins on a flag
//! `B` will set). On Windows — and in the reference model's pool, which
//! starts a worker per submission or grows one whenever queued work
//! exceeds idle workers — `B` runs concurrently and releases `A`; here
//! the pump never spawning `B` would deadlock the drain. So each pump
//! turn records, per draining object, whether every inline drainer
//! thread is parked (`RunState::Blocked`) and how many consecutive pump
//! turns passed with same-object work pending and no drainer callback
//! completing. When either signal fires, the pump may temporarily spawn
//! same-object workers in parallel with the drainer, bounded to
//! [`MAX_DRAIN_ESCAPE_SPAWNS`] live escape workers per object (the
//! per-turn [`MAX_PUMP_SPAWNS`] bound still applies across queues).
//! The waiter then waits for those workers before returning: when the
//! drained callback finishes and the queue is empty but escape workers
//! still run, the drain task parks (`GuestBlocked`, frame restored by
//! the import dispatcher) and retries instead of returning early. The
//! hatch does not rescue a chain needing more concurrent escape
//! workers than the bound. A callback that waits on its own object's
//! callbacks is handled separately: the wait-entry checks exclude the
//! calling thread's own live instances of that object from the
//! associated count (`associated_excluding_self`), so the latch shape
//! whose producer runs at the end of the waiting callback cannot park
//! on its own association forever. (On Windows this wait from inside
//! a callback deadlocks unless the callback first disassociates; the
//! exclusion matches the reference behaviour the title's job latch
//! relies on.) A
//! callback that first calls `DisassociateCurrentThreadFromCallback`
//! is the documented exception: the pool considers it complete for
//! `WaitForThreadpool*Callbacks` purposes while it still runs, so
//! those waits key on each object's associated count rather than its
//! physical running count. The running count still guards object
//! removal, so a closed object outlives a disassociated callback.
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
use super::threads::{RunState, SchedulerHooks, ThreadRequest};
use super::{
    ERROR_INVALID_PARAMETER, ERROR_NOT_ENOUGH_MEMORY, ERROR_NOT_SUPPORTED, KERNEL32, ServicesState,
};
use crate::cpu::ExitReason;
use crate::imports::{
    CallbackStart, CallbackStep, CallbackTask, ImportRegistry, ServiceStatus, Win64Args,
};
use crate::memory::GuestMemory;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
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
    /// This instance is a pool worker the pump spawned in parallel with
    /// an inline drainer under the escape hatch; finishing it releases
    /// one of the object's bounded escape slots.
    escape_parallel: bool,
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
    /// Consecutive pump turns with same-object work pending behind an
    /// inline drain and no drainer callback completing. Reset by drainer
    /// progress ([`ThreadpoolState::note_drain_progress`]).
    stall_turns: u32,
    /// Every inline drainer thread was parked at the last pump turn.
    drain_blocked: bool,
    /// Live pool workers spawned in parallel with an inline drainer under
    /// the escape hatch (plus any in flight between pop and spawn).
    escape_spawns: u32,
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
    stall_turns: u32,
    drain_blocked: bool,
    escape_spawns: u32,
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
    retry_wait_result: Option<u32>,
    pending: u32,
    running: u32,
    associated: u32,
    inline_drainers: u32,
    stall_turns: u32,
    drain_blocked: bool,
    escape_spawns: u32,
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
    /// Conservative earliest-armed deadline across legacy timers, modern
    /// timers and armed wait timeouts (performance-count ticks), the
    /// scheduler's per-turn due probe. When `deadline_hint_valid`, the
    /// hint is never later than the true minimum deadline: every site
    /// that arms a due lowers it ([`ThreadpoolState::note_deadline`]),
    /// sites that cancel or reschedule leave it stale-low, and the pump
    /// (or a probe that finds it invalid) recomputes the exact minimum
    /// and stores it here. A stale-low hint only costs one early pump;
    /// a hint later than the true minimum would let `idle` oversleep a
    /// due timer, so arm sites must never raise it. Every due-arming
    /// site is enumerated in `note_deadline`'s callers: `set_timer`,
    /// `set_wait`, the `CreateTimerQueueTimer` insert, and periodic
    /// reschedules in `finish_timer` (legacy periodic reschedules in
    /// `queue_due_legacy_timers` are covered by the pump's exact
    /// recompute immediately after queueing).
    deadline_hint: Option<u64>,
    /// `deadline_hint` holds an exact-or-conservative value (vs. the
    /// initial unknown state, where the probe must scan once).
    deadline_hint_valid: bool,
    /// Completion event, advanced by every finished callback instance
    /// (`finish_work`/`finish_timer`/`finish_wait`) and every reaped pool
    /// or legacy worker (`refresh_pool_workers`/`refresh_legacy_workers`).
    /// A parked threadpool wait used to re-arm a 1 ms poll deadline; it now
    /// parks without one and is released when a completion advances the
    /// scheduler wake generation, which also signals the condvar-backed
    /// host park. A batch of completions forwards one wake.
    completions: u64,
    /// Highest `completions` value already forwarded as a wake.
    completions_forwarded: u64,
    /// Test hook: how many threadpool waits parked, and how many of those
    /// parked with a timed poll deadline (the old 1 ms shape).
    #[cfg(test)]
    parks: u64,
    #[cfg(test)]
    poll_parks: u64,
}

impl ThreadpoolState {
    fn begin_instance(&mut self, teb: u64, object: CallbackObject) -> Option<u64> {
        self.begin_instance_inner(teb, object, false)
    }

    fn begin_instance_inner(
        &mut self,
        teb: u64,
        object: CallbackObject,
        escape_parallel: bool,
    ) -> Option<u64> {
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
                escape_parallel,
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
        if instance.escape_parallel {
            match instance.object {
                CallbackObject::Work(id) => {
                    if let Some(work) = self.works.get_mut(&id) {
                        work.escape_spawns = work.escape_spawns.saturating_sub(1);
                    }
                }
                CallbackObject::Timer(id) => {
                    if let Some(timer) = self.timers.get_mut(&id) {
                        timer.escape_spawns = timer.escape_spawns.saturating_sub(1);
                    }
                }
                CallbackObject::Wait(id) => {
                    if let Some(wait) = self.waits.get_mut(&id) {
                        wait.escape_spawns = wait.escape_spawns.saturating_sub(1);
                    }
                }
            }
        }
        match instance.object {
            CallbackObject::Work(id) => self.finish_work(id),
            CallbackObject::Timer(id) => self.finish_timer(id, now),
            CallbackObject::Wait(id) => self.finish_wait(id),
        }
        self.note_completion();
    }

    /// Record one completed callback or reaped worker in the completion
    /// event. The wake itself is forwarded in one batch by
    /// [`Self::notify_completions`].
    fn note_completion(&mut self) {
        self.completions = self.completions.wrapping_add(1);
    }

    /// Drain the completion event: true when something completed since the
    /// last drain. Callers forward exactly one wake per batch.
    fn drain_completions(&mut self) -> bool {
        if self.completions == self.completions_forwarded {
            return false;
        }
        self.completions_forwarded = self.completions;
        true
    }

    /// Forward a completion batch to the scheduler wake generation (the
    /// event the condvar-backed host park and the cooperative retry both
    /// wait on). One bump covers every completion drained together.
    fn notify_completions(&mut self, hooks: &SchedulerHooks) {
        if self.drain_completions() {
            hooks.bump_wake_generation();
        }
    }

    /// Test hook for the park shape: counts a parked wait and whether it
    /// still armed a timed poll deadline.
    fn note_park(&mut self, deadline: Option<u64>) {
        #[cfg(test)]
        {
            self.parks = self.parks.saturating_add(1);
            if deadline.is_some() {
                self.poll_parks = self.poll_parks.saturating_add(1);
            }
        }
        #[cfg(not(test))]
        let _ = deadline;
    }

    /// Associated count for `object` excluding the calling thread's own
    /// live associated instances of it. A callback that waits on its own
    /// object's callbacks would otherwise park on its own association
    /// forever, stranding every completion behind it — the guest job
    /// latch shape (its producer runs at the end of the waiting
    /// callback). Nested same-object instances on this thread each
    /// contribute one association, so all of them are excluded.
    fn associated_excluding_self(&self, teb: u64, object: CallbackObject, total: u32) -> u32 {
        let own = self.callback_instances.get(&teb).map_or(0, |stack| {
            stack
                .iter()
                .filter(|instance| instance.object == object && instance.associated)
                .count()
        });
        total.saturating_sub(own as u32)
    }

    /// Whether any object has an inline drainer with same-object work
    /// still pending — the only state in which the pump needs the
    /// blocked-thread snapshot for `note_pump_turn`.
    fn has_drain_candidate(&self) -> bool {
        self.works
            .values()
            .any(|work| work.inline_drainers > 0 && work.pending > 0)
            || self
                .timers
                .values()
                .any(|timer| timer.inline_drainers > 0 && timer.pending > 0)
            || self
                .waits
                .values()
                .any(|wait| wait.inline_drainers > 0 && wait.pending > 0)
    }

    /// One pump turn of inline-drain stall accounting. For every object
    /// an inline waiter is draining with same-object work still pending,
    /// record whether all its drainer threads are parked right now
    /// (`blocked_tebs`, snapshotted from the thread table before this
    /// lock was taken) and count the turn as stalled unless a drainer
    /// completed a callback since the last turn (`note_drain_progress`
    /// resets the count). Objects nobody drains are cleared so a later
    /// drain episode starts unstalled.
    fn note_pump_turn(&mut self, blocked_tebs: &BTreeSet<u64>) {
        // Only stall candidates pay the drainer scan; an object that is
        // not a candidate and already carries cleared stall state would
        // be rewritten with the values it already holds, so it is skipped
        // entirely. (The cleared values are also reset by
        // `note_drain_progress` and `end_inline_drainer`.) The per-object
        // updates are applied in place: the previous form queued them in a
        // fresh `Vec` on every pump turn.
        let Self {
            works,
            timers,
            waits,
            callback_instances,
            pool_workers,
            ..
        } = self;
        for (id, work) in works.iter_mut() {
            let candidate = work.inline_drainers > 0 && work.pending > 0;
            if candidate || work.stall_turns != 0 || work.drain_blocked {
                let all_blocked = candidate
                    && drainers_all_blocked(
                        CallbackObject::Work(*id),
                        blocked_tebs,
                        callback_instances,
                        pool_workers,
                    );
                apply_stall(
                    &mut work.stall_turns,
                    &mut work.drain_blocked,
                    candidate,
                    all_blocked,
                );
            }
        }
        for (id, timer) in timers.iter_mut() {
            let candidate = timer.inline_drainers > 0 && timer.pending > 0;
            if candidate || timer.stall_turns != 0 || timer.drain_blocked {
                let all_blocked = candidate
                    && drainers_all_blocked(
                        CallbackObject::Timer(*id),
                        blocked_tebs,
                        callback_instances,
                        pool_workers,
                    );
                apply_stall(
                    &mut timer.stall_turns,
                    &mut timer.drain_blocked,
                    candidate,
                    all_blocked,
                );
            }
        }
        for (id, wait) in waits.iter_mut() {
            let candidate = wait.inline_drainers > 0 && wait.pending > 0;
            if candidate || wait.stall_turns != 0 || wait.drain_blocked {
                let all_blocked = candidate
                    && drainers_all_blocked(
                        CallbackObject::Wait(*id),
                        blocked_tebs,
                        callback_instances,
                        pool_workers,
                    );
                apply_stall(
                    &mut wait.stall_turns,
                    &mut wait.drain_blocked,
                    candidate,
                    all_blocked,
                );
            }
        }
    }

    /// An inline drainer just completed a callback: the drain is making
    /// progress, so the stall escape must not fire for work submitted
    /// next until it stalls again.
    fn note_drain_progress(&mut self, object: CallbackObject) {
        match object {
            CallbackObject::Work(id) => {
                if let Some(work) = self.works.get_mut(&id) {
                    work.stall_turns = 0;
                    work.drain_blocked = false;
                }
            }
            CallbackObject::Timer(id) => {
                if let Some(timer) = self.timers.get_mut(&id) {
                    timer.stall_turns = 0;
                    timer.drain_blocked = false;
                }
            }
            CallbackObject::Wait(id) => {
                if let Some(wait) = self.waits.get_mut(&id) {
                    wait.stall_turns = 0;
                    wait.drain_blocked = false;
                }
            }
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
        let reaped = finished.len();
        for timer in finished.into_iter().flatten() {
            if let Some(entry) = self.legacy_timers.get_mut(&timer) {
                entry.running = entry.running.saturating_sub(1);
            }
            self.remove_legacy_timer_if_finished(timer);
        }
        for _ in 0..reaped {
            self.note_completion();
        }
    }

    /// Release the running/association counts of spawned pool workers
    /// whose guest thread object now reports an exit code. The instance
    /// is ended only when its token and object still match the worker's,
    /// so a TEB slot reused before this refresh cannot end a newer
    /// thread's instance (or double-release this worker's counts). Every
    /// reaped worker is a completion, forwarded as one batched wake.
    fn refresh_pool_workers(&mut self, now: u64, hooks: &SchedulerHooks) {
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
        self.notify_completions(hooks);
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

    /// Lower the cached deadline hint to `due` (never raise it; see the
    /// field doc on `deadline_hint`). Callers: every site that arms a
    /// new due — `set_timer`, `set_wait`, `finish_timer`'s periodic
    /// reschedule, and the `CreateTimerQueueTimer` insert.
    fn note_deadline(&mut self, due: u64) {
        self.deadline_hint = Some(self.deadline_hint.map_or(due, |hint| hint.min(due)));
        self.deadline_hint_valid = true;
    }

    /// Exact next deadline across legacy timers, modern timers and
    /// armed wait timeouts, mirroring the scan the public
    /// `legacy_deadline` probe used to run on every scheduler turn.
    /// The pump stores the result in `deadline_hint` after queueing due
    /// legacy timers, so the scan is paid once per pump at most, and
    /// only when the hint is unknown or already due.
    fn exact_min_deadline(&self, now: u64) -> Option<u64> {
        let timer_due = self
            .timers
            .values()
            .filter(|timer| !timer.closed && timer.pending > 0)
            .filter_map(|timer| timer.due)
            .min();
        let wait_due = self
            .waits
            .values()
            .filter_map(|wait| {
                if wait.pending == 0 || wait.wait_handle.is_none() {
                    return None;
                }
                if wait.retry_wait_result.is_some() {
                    return Some(now);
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
        self.legacy_deadline()
            .into_iter()
            .chain(timer_due)
            .chain(wait_due)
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
                stall_turns: 0,
                drain_blocked: false,
                escape_spawns: 0,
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
    /// any object no waiter is draining inline, plus — under the escape
    /// hatch — an inline-draining object whose drainer is parked or has
    /// stalled (see `drain_escape_permitted`). Different objects have no
    /// ordering requirement, so an inline-draining object at the front of
    /// the queue does not block later objects. The returned flag marks
    /// an escape-parallel pop so its instance releases the escape slot
    /// on completion and a failed spawn can hand the slot back.
    fn pop_work_for_pool(&mut self) -> Option<(u64, u64, u64, bool)> {
        let index = self.queue.iter().position(|id| {
            self.works.get(id).is_some_and(|work| {
                drain_escape_permitted(
                    work.inline_drainers,
                    work.drain_blocked,
                    work.stall_turns,
                    work.escape_spawns,
                )
            })
        })?;
        let id = self.queue.remove(index)?;
        let work = self.works.get_mut(&id)?;
        let escape_parallel = work.inline_drainers > 0;
        if escape_parallel {
            work.escape_spawns = work.escape_spawns.saturating_add(1);
        }
        work.pending = work.pending.saturating_sub(1);
        work.running = work.running.saturating_add(1);
        work.associated = work.associated.saturating_add(1);
        Some((id, work.callback, work.context, escape_parallel))
    }

    /// Undo [`Self::pop_work_for_pool`] when no guest thread could be
    /// created for the item, so it stays queued (at the front) for a later
    /// pump turn or for a waiter's inline drain.
    fn requeue_work(&mut self, id: u64) {
        if let Some(work) = self.works.get_mut(&id) {
            if work.inline_drainers > 0 {
                work.escape_spawns = work.escape_spawns.saturating_sub(1);
            }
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
                    if work.inline_drainers == 0 {
                        work.stall_turns = 0;
                        work.drain_blocked = false;
                        work.escape_spawns = 0;
                    }
                }
            }
            CallbackObject::Timer(id) => {
                if let Some(timer) = self.timers.get_mut(&id) {
                    timer.inline_drainers = timer.inline_drainers.saturating_sub(1);
                    if timer.inline_drainers == 0 {
                        timer.stall_turns = 0;
                        timer.drain_blocked = false;
                        timer.escape_spawns = 0;
                    }
                }
            }
            CallbackObject::Wait(id) => {
                if let Some(wait) = self.waits.get_mut(&id) {
                    wait.inline_drainers = wait.inline_drainers.saturating_sub(1);
                    if wait.inline_drainers == 0 {
                        wait.stall_turns = 0;
                        wait.drain_blocked = false;
                        wait.escape_spawns = 0;
                    }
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
                stall_turns: 0,
                drain_blocked: false,
                escape_spawns: 0,
                closed: false,
            },
        );
        Some(id)
    }

    fn set_timer(&mut self, id: u64, due: Option<u64>, period_ms: u32) -> bool {
        if let Some(due) = due {
            self.note_deadline(due);
        }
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

    /// Oldest due timer no waiter is draining inline, or one whose
    /// drainer is parked/stalled under the escape hatch.
    fn pop_timer_for_pool(&mut self, now: u64) -> Option<(u64, u64, u64, bool)> {
        let index = self.timer_queue.iter().position(|id| {
            self.timers.get(id).is_some_and(|timer| {
                drain_escape_permitted(
                    timer.inline_drainers,
                    timer.drain_blocked,
                    timer.stall_turns,
                    timer.escape_spawns,
                ) && timer.pending > 0
                    && timer.due.is_some_and(|due| due <= now)
            })
        })?;
        let id = self.timer_queue.remove(index)?;
        let timer = self.timers.get_mut(&id)?;
        let escape_parallel = timer.inline_drainers > 0;
        if escape_parallel {
            timer.escape_spawns = timer.escape_spawns.saturating_add(1);
        }
        timer.pending = 0;
        timer.running = timer.running.saturating_add(1);
        timer.associated = timer.associated.saturating_add(1);
        Some((id, timer.callback, timer.context, escape_parallel))
    }

    fn requeue_timer(&mut self, id: u64) {
        if let Some(timer) = self.timers.get_mut(&id) {
            if timer.inline_drainers > 0 {
                timer.escape_spawns = timer.escape_spawns.saturating_sub(1);
            }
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
            self.deadline_hint = Some(
                self.deadline_hint
                    .map_or(next_due, |hint| hint.min(next_due)),
            );
            self.deadline_hint_valid = true;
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
                retry_wait_result: None,
                pending: 0,
                running: 0,
                associated: 0,
                inline_drainers: 0,
                stall_turns: 0,
                drain_blocked: false,
                escape_spawns: 0,
                closed: false,
            },
        );
        Some(id)
    }

    fn set_wait(&mut self, id: u64, handle: u64, timeout_ms: Option<u32>, now: u64) -> bool {
        if handle != 0 {
            // Mirror `wait_deadline`/`exact_min_deadline` for the armed
            // registration: only a finite timeout has a deadline.
            match timeout_ms.unwrap_or(super::events::INFINITE) {
                super::events::INFINITE => {}
                0 => self.note_deadline(now),
                ms => self.note_deadline(
                    now.saturating_add(u64::from(ms).saturating_mul(TICKS_PER_MILLI)),
                ),
            }
        }
        let Some(wait) = self.waits.get_mut(&id) else {
            return false;
        };
        wait.wait_handle = if handle == 0 { None } else { Some(handle) };
        wait.retry_wait_result = None;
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
        wait.retry_wait_result = None;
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
        wait.retry_wait_result = None;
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
        if let Some(result) = wait.retry_wait_result {
            return Some(result);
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
        // Confirm the queue entry first: `wait_ready_result` takes a
        // consumable signal (an auto-reset event, a semaphore count), so it
        // must only run when the pop below is guaranteed to commit.
        let index = self.wait_queue.iter().position(|id| *id == target)?;
        let wait_result = self.wait_ready_result(target, state, teb)?;
        self.wait_queue.remove(index);
        let wait_mut = self.waits.get_mut(&target)?;
        wait_mut.retry_wait_result = None;
        wait_mut.pending = 0;
        wait_mut.running = wait_mut.running.saturating_add(1);
        wait_mut.associated = wait_mut.associated.saturating_add(1);
        Some((target, wait_mut.callback, wait_mut.context, wait_result))
    }

    /// Oldest ready wait no waiter is draining inline, or one whose
    /// drainer is parked/stalled under the escape hatch.
    ///
    /// Scans the queue in place: cloning `wait_queue` here allocated a
    /// whole deque on every pump turn, and a candidate is only polled
    /// (which may consume its signal) once its queue entry is known.
    fn pop_wait_for_pool(
        &mut self,
        state: &ServicesState,
        teb: u64,
    ) -> Option<(u64, u64, u64, u32, bool)> {
        let (id, wait_result, escape_parallel) = {
            let mut selected = None;
            for &id in &self.wait_queue {
                let Some(wait) = self.waits.get(&id) else {
                    continue;
                };
                if !drain_escape_permitted(
                    wait.inline_drainers,
                    wait.drain_blocked,
                    wait.stall_turns,
                    wait.escape_spawns,
                ) {
                    continue;
                }
                let escape_parallel = wait.inline_drainers > 0;
                if let Some(wait_result) = self.wait_ready_result(id, state, teb) {
                    selected = Some((id, wait_result, escape_parallel));
                    break;
                }
            }
            selected?
        };
        let index = self
            .wait_queue
            .iter()
            .position(|queued| *queued == id)
            .expect("scanned wait is queued");
        self.wait_queue.remove(index);
        let wait_mut = self.waits.get_mut(&id)?;
        if escape_parallel {
            wait_mut.escape_spawns = wait_mut.escape_spawns.saturating_add(1);
        }
        wait_mut.retry_wait_result = None;
        wait_mut.pending = 0;
        wait_mut.running = wait_mut.running.saturating_add(1);
        wait_mut.associated = wait_mut.associated.saturating_add(1);
        Some((
            id,
            wait_mut.callback,
            wait_mut.context,
            wait_result,
            escape_parallel,
        ))
    }

    fn requeue_wait(&mut self, id: u64, result: u32, now: u64) {
        if let Some(wait) = self.waits.get_mut(&id) {
            if wait.inline_drainers > 0 {
                wait.escape_spawns = wait.escape_spawns.saturating_sub(1);
            }
            wait.running = wait.running.saturating_sub(1);
            wait.associated = wait.associated.saturating_sub(1);
            wait.pending = 1;
            wait.retry_wait_result = Some(result);
        }
        self.wait_queue.push_front(id);
        self.note_deadline(now);
    }

    fn wait_deadline(&self, target: u64, now: u64) -> Option<u64> {
        let wait = self.waits.get(&target)?;
        if wait.pending == 0 || wait.wait_handle.is_none() {
            return None;
        }
        if wait.retry_wait_result.is_some() {
            return Some(now);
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
        wait.retry_wait_result = None;
        wait.wait_handle = None;
        wait.timeout_ms = None;
        wait.armed_at = None;
        self.maybe_remove_wait(id);
    }
}

/// Whether every thread currently draining `object` inline is parked in
/// `blocked_tebs`. Inline drainers are threads with a live instance for
/// the object that are not pool workers of that same object (the
/// exclusion is per object: a pool worker nested inside its own callback
/// that drains another object inline still counts for that other object).
/// Allocation-free with early exit: the first drainer found runnable
/// settles the answer, and the common no-candidate case never reaches
/// here at all (see `note_pump_turn`). A free function over the two
/// tables so `note_pump_turn` can hold `works`/`timers`/`waits` mutably
/// while scanning.
fn drainers_all_blocked(
    object: CallbackObject,
    blocked_tebs: &BTreeSet<u64>,
    callback_instances: &BTreeMap<u64, Vec<CallbackInstance>>,
    pool_workers: &[PoolWorker],
) -> bool {
    let mut any_drainer = false;
    for (teb, stack) in callback_instances {
        if !stack.iter().any(|instance| instance.object == object) {
            continue;
        }
        if pool_workers
            .iter()
            .any(|worker| worker.kind == object && worker.teb == *teb)
        {
            continue;
        }
        any_drainer = true;
        if !blocked_tebs.contains(teb) {
            return false;
        }
    }
    any_drainer
}

/// One object's share of `note_pump_turn`: a candidate whose drainers all
/// park is marked blocked; a candidate whose drainers stay runnable counts
/// a stalled turn; anything else is cleared.
fn apply_stall(
    stall_turns: &mut u32,
    drain_blocked: &mut bool,
    candidate: bool,
    all_blocked: bool,
) {
    if candidate {
        *drain_blocked = all_blocked;
        if !all_blocked {
            *stall_turns = stall_turns.saturating_add(1).min(MAX_DRAIN_STALL_TURNS);
        }
    } else {
        *stall_turns = 0;
        *drain_blocked = false;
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
    /// The current callback was already ended by an earlier `resume`
    /// that parked waiting for escape-parallel workers. The dispatcher
    /// restores the callback frame on `GuestBlocked`, so `resume` runs
    /// again for the same callback return; the instance must end once.
    ended: bool,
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
    tp.refresh_pool_workers(now, &state.hooks);
    if !tp.works.contains_key(&work) {
        return Ok(CallbackStart::Return(0));
    }
    if cancel {
        tp.cancel_work_pending(work);
    }
    let (pending, associated) = tp
        .works
        .get(&work)
        .map_or((0, 0), |work| (work.pending, work.associated));
    // Self-exclusion: a callback waiting on its own object must not
    // park on its own association (see `associated_excluding_self`).
    let associated = tp.associated_excluding_self(teb, CallbackObject::Work(work), associated);
    if associated > 0 {
        // Associated callbacks (pool workers spawned by the pump, or
        // another waiter draining inline) own this object's callbacks
        // now. Block and retry instead of draining inline beside them,
        // so this wait returns only once queued and associated counts
        // reach zero. A callback that disassociated itself no longer
        // counts and does not block the wait. With `cancel`, the retry
        // re-runs the (idempotent) cancellation above and then observes
        // the drained object. No poll deadline: the completion event
        // (finish_*/refresh_pool_workers) wakes the parked thread.
        tp.note_park(None);
        drop(tp);
        state
            .threads
            .lock()
            .expect("guest thread table")
            .waits
            .insert(teb, super::threads::Pending::Threadpool { deadline: None });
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
            ended: false,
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
        let now = self.state.clock.performance_count();
        let mut tp = self.state.threadpool().lock().expect("threadpool state");
        tp.refresh_pool_workers(now, &self.state.hooks);
        if !self.ended {
            tp.end_instance(teb, now);
            tp.notify_completions(&self.state.hooks);
            self.ended = true;
            tp.note_drain_progress(CallbackObject::Work(self.work));
        }
        if let Some((id, callback, context)) = tp.pop_work(self.work) {
            let token = match tp.begin_instance(teb, CallbackObject::Work(id)) {
                Some(token) => token,
                None => {
                    tp.end_inline_drainer(CallbackObject::Work(self.work));
                    return Err(ExitReason::ServiceAbiViolation);
                }
            };
            drop(tp);
            self.work = id;
            self.ended = false;
            return Ok(CallbackStep::Call {
                entry: callback,
                args: [token, context, self.work, 0],
            });
        }
        // No queued item remains for this drain. Escape-parallel pool
        // workers may still be associated with the object's callbacks;
        // the wait must not return before them, so park and retry (the
        // dispatcher restores this task's frame on `GuestBlocked`, and
        // `ended` above keeps the finished callback from ending twice).
        // A disassociated escape worker does not hold the wait.
        let associated = tp.works.get(&self.work).map_or(0, |work| work.associated);
        if associated > 0 {
            tp.note_park(None);
            drop(tp);
            self.state
                .threads
                .lock()
                .expect("guest thread table")
                .waits
                .insert(teb, super::threads::Pending::Threadpool { deadline: None });
            return Err(ExitReason::GuestBlocked);
        }
        tp.end_inline_drainer(CallbackObject::Work(self.work));
        Ok(CallbackStep::Return(0))
    }
}

struct TimerWait {
    state: Arc<ServicesState>,
    timer: u64,
    ended: bool,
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
    tp.refresh_pool_workers(now, &state.hooks);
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
        // Cancel pending callbacks, but do not return yet: with
        // `fCancelPendingCallbacks`, Windows still waits until every
        // already-associated callback completes (a disassociated one
        // no longer counts). Fall through to the associated check
        // below, which blocks and retries; the retry re-runs this
        // idempotent cancellation, then returns once drained.
        tp.cancel_timer_pending(timer);
    }
    // Self-exclusion: a callback waiting on its own timer must not
    // park on its own association (see `associated_excluding_self`).
    let associated = tp.associated_excluding_self(
        teb,
        CallbackObject::Timer(timer),
        tp.timers.get(&timer).map_or(0, |timer| timer.associated),
    );
    if associated > 0 {
        // An associated pool worker (or another waiter) owns the
        // callbacks; block and retry instead of draining inline beside
        // them. A disassociated callback does not hold the wait. A due
        // timer keeps its real deadline; association alone is released
        // by the completion event.
        let deadline = tp.any_timer_due(timer, now);
        tp.note_park(deadline);
        drop(tp);
        state
            .threads
            .lock()
            .expect("guest thread table")
            .waits
            .insert(teb, super::threads::Pending::Threadpool { deadline });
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
                ended: false,
            }),
            entry: callback,
            args: [token, context, timer, 0],
        });
    }
    let deadline = tp.any_timer_due(timer, now);
    let associated = tp.associated_excluding_self(
        teb,
        CallbackObject::Timer(timer),
        tp.timers.get(&timer).map_or(0, |timer| timer.associated),
    ) != 0;
    if deadline.is_some() || associated {
        tp.note_park(deadline);
    }
    drop(tp);
    if deadline.is_some() || associated {
        state
            .threads
            .lock()
            .expect("guest thread table")
            .waits
            .insert(teb, super::threads::Pending::Threadpool { deadline });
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
        tp.refresh_pool_workers(now, &self.state.hooks);
        if !self.ended {
            tp.end_instance(teb, now);
            tp.notify_completions(&self.state.hooks);
            self.ended = true;
            tp.note_drain_progress(CallbackObject::Timer(self.timer));
        }
        if let Some((id, callback, context)) = tp.pop_timer(self.timer, now) {
            let token = match tp.begin_instance(teb, CallbackObject::Timer(id)) {
                Some(token) => token,
                None => {
                    tp.end_inline_drainer(CallbackObject::Timer(self.timer));
                    return Err(ExitReason::ServiceAbiViolation);
                }
            };
            drop(tp);
            self.timer = id;
            self.ended = false;
            return Ok(CallbackStep::Call {
                entry: callback,
                args: [token, context, self.timer, 0],
            });
        }
        // Escape-parallel timer workers may still be associated; park
        // and retry instead of returning before them (see WorkWait).
        let associated = tp
            .timers
            .get(&self.timer)
            .map_or(0, |timer| timer.associated);
        if associated > 0 {
            tp.note_park(None);
            drop(tp);
            self.state
                .threads
                .lock()
                .expect("guest thread table")
                .waits
                .insert(teb, super::threads::Pending::Threadpool { deadline: None });
            return Err(ExitReason::GuestBlocked);
        }
        tp.end_inline_drainer(CallbackObject::Timer(self.timer));
        Ok(CallbackStep::Return(0))
    }
}

struct WaitWait {
    state: Arc<ServicesState>,
    wait: u64,
    ended: bool,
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
    tp.refresh_pool_workers(state.clock.performance_count(), &state.hooks);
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
        // As for timers: cancel pending registrations, but still wait
        // for already-associated callbacks to complete (disassociated
        // callbacks do not count). Fall through to the associated
        // check below; on retry the idempotent cancellation runs
        // again and the wait returns once the associated count is 0.
        tp.cancel_wait_pending(wait);
    }
    // Self-exclusion: a callback waiting on its own wait object must
    // not park on its own association (see `associated_excluding_self`).
    let associated = tp.associated_excluding_self(
        teb,
        CallbackObject::Wait(wait),
        tp.waits.get(&wait).map_or(0, |wait| wait.associated),
    );
    if associated > 0 {
        let now = state.clock.performance_count();
        let deadline = tp.wait_deadline(wait, now);
        tp.note_park(deadline);
        drop(tp);
        state
            .threads
            .lock()
            .expect("guest thread table")
            .waits
            .insert(teb, super::threads::Pending::Threadpool { deadline });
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
                ended: false,
            }),
            entry: callback,
            args: [token, context, wait, wait_result as u64],
        });
    }
    let now = state.clock.performance_count();
    let deadline = tp.wait_deadline(wait, now);
    let has_pending = tp.waits.get(&wait).is_some_and(|w| w.pending > 0);
    let associated = tp.associated_excluding_self(
        teb,
        CallbackObject::Wait(wait),
        tp.waits.get(&wait).map_or(0, |w| w.associated),
    ) != 0;
    if has_pending || associated {
        tp.note_park(deadline);
    }
    drop(tp);
    if has_pending || associated {
        state
            .threads
            .lock()
            .expect("guest thread table")
            .waits
            .insert(teb, super::threads::Pending::Threadpool { deadline });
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
        let now = self.state.clock.performance_count();
        let mut tp = self.state.threadpool().lock().expect("threadpool state");
        tp.refresh_pool_workers(now, &self.state.hooks);
        if !self.ended {
            tp.end_instance(teb, now);
            tp.notify_completions(&self.state.hooks);
            self.ended = true;
            tp.note_drain_progress(CallbackObject::Wait(self.wait));
        }
        if let Some((id, callback, context, wait_result)) =
            tp.pop_wait_ready(self.wait, &self.state, teb)
        {
            let token = match tp.begin_instance(teb, CallbackObject::Wait(id)) {
                Some(token) => token,
                None => {
                    tp.end_inline_drainer(CallbackObject::Wait(self.wait));
                    return Err(ExitReason::ServiceAbiViolation);
                }
            };
            drop(tp);
            self.wait = id;
            self.ended = false;
            return Ok(CallbackStep::Call {
                entry: callback,
                args: [token, context, self.wait, wait_result as u64],
            });
        }
        // Escape-parallel wait workers may still be associated; park
        // and retry instead of returning before them (see WorkWait).
        let associated = tp.waits.get(&self.wait).map_or(0, |wait| wait.associated);
        if associated > 0 {
            tp.note_park(None);
            drop(tp);
            self.state
                .threads
                .lock()
                .expect("guest thread table")
                .waits
                .insert(teb, super::threads::Pending::Threadpool { deadline: None });
            return Err(ExitReason::GuestBlocked);
        }
        tp.end_inline_drainer(CallbackObject::Wait(self.wait));
        Ok(CallbackStep::Return(0))
    }
}

/// Next time pooled threadpool state can make progress on its own:
/// legacy timer queues, modern timer due times, and armed wait timeouts.
/// The scheduler's idle path sleeps until this deadline so due timers
/// and expired wait timeouts are delivered by the pump even when every
/// guest thread is blocked.
///
/// `now` is the caller's clock reading (one per scheduler turn/idle
/// round). The hint is checked before it is ever needed, so a valid hint
/// costs no clock read at all.
pub(crate) fn legacy_deadline(state: &ServicesState, now: u64) -> Option<u64> {
    let mut tp = state.threadpool().lock().expect("threadpool state");
    if tp.deadline_hint_valid {
        // Conservative (never later than the true minimum; see the
        // `deadline_hint` field doc): the scheduler's due-or-not probe
        // and `idle`'s sleep target stay safe on the cached value, and
        // a stale-low hint is corrected by the pump's exact recompute
        // on the turn it triggers. This probe runs on scheduler turns
        // where the interval leg did not already fire the pump, so it
        // must not rescan every timer/wait object per turn.
        return tp.deadline_hint;
    }
    let exact = tp.exact_min_deadline(now);
    tp.deadline_hint = exact;
    tp.deadline_hint_valid = true;
    exact
}

/// Maximum guest workers one pump turn may spawn across all threadpool
/// queues. Ready items beyond the bound wait for the next turn.
const MAX_PUMP_SPAWNS: usize = 8;

/// Pump turns with same-object work pending behind an inline drain and
/// no drainer callback completing after which the pump may spawn
/// same-object work in parallel with a still-runnable (spinning)
/// drainer. A drainer whose thread is parked escapes on the first such
/// turn instead (see `drain_blocked`).
const MAX_DRAIN_STALL_TURNS: u32 = 16;

/// Live escape-parallel workers per inline-drained object. Bounds how
/// far a self-waiting callback chain can be unrolled by the hatch;
/// chains needing more concurrent escapes than this stay serialized on
/// the drainer.
const MAX_DRAIN_ESCAPE_SPAWNS: u32 = 8;

/// Whether the pump may spawn a worker for this object on this turn:
/// always when nobody drains it inline; while a waiter drains it, only
/// under the escape hatch — every drainer thread parked, or the drain
/// stalled for [`MAX_DRAIN_STALL_TURNS`] pump turns — and only while
/// fewer than [`MAX_DRAIN_ESCAPE_SPAWNS`] escape workers are live.
fn drain_escape_permitted(
    inline_drainers: u32,
    drain_blocked: bool,
    stall_turns: u32,
    escape_spawns: u32,
) -> bool {
    inline_drainers == 0
        || ((drain_blocked || stall_turns >= MAX_DRAIN_STALL_TURNS)
            && escape_spawns < MAX_DRAIN_ESCAPE_SPAWNS)
}

/// TEBs of guest threads parked in a service wait right now, snapshotted
/// under the thread-table lock alone (never nested inside the threadpool
/// lock) for `note_pump_turn`. A thread with no saved CPU state — the
/// scheduler holds it only while the thread runs, and the pump runs
/// between slices — reads as not blocked, the conservative answer.
fn blocked_tebs(state: &ServicesState) -> BTreeSet<u64> {
    let table = state.threads.lock().expect("guest thread table");
    table
        .threads
        .values()
        .filter(|thread| matches!(thread.run, RunState::Blocked(_)))
        .filter_map(|thread| thread.cpu.as_ref().map(|cpu| cpu.gs_base))
        .filter(|teb| *teb != 0)
        .collect()
}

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
    let now = state.clock.performance_count();
    pump_legacy_at(state, parent_teb, memory, now)
}

/// [`pump_legacy`] at a caller-supplied clock reading: the scheduler passes
/// its one per-turn `now`, so the pump does not re-read the clock.
pub(crate) fn pump_legacy_at(
    state: &ServicesState,
    parent_teb: u64,
    memory: &mut GuestMemory,
    now: u64,
) -> Result<(), ExitReason> {
    // Phase 1 (threadpool lock): refresh finished workers once, queue
    // due legacy timers, refresh the exact deadline hint, and learn
    // whether any inline drain is stalled behind pending same-object
    // work. The legacy-timer scan and exact recompute run only when
    // the hint is unknown or already due; a valid future hint proves
    // nothing is due (it is never later than the true minimum), and a
    // valid `None` proves nothing is armed. No guest thread runs
    // during the pump, so phase 2 sees the same threadpool state.
    let needs_blocked_snapshot = {
        let mut tp = state.threadpool().lock().expect("threadpool state");
        tp.refresh_legacy_workers();
        tp.notify_completions(&state.hooks);
        tp.refresh_pool_workers(now, &state.hooks);
        if !tp.deadline_hint_valid || tp.deadline_hint.is_none_or(|hint| hint <= now) {
            tp.queue_due_legacy_timers(now);
            tp.deadline_hint = tp.exact_min_deadline(now);
            tp.deadline_hint_valid = true;
        }
        tp.has_drain_candidate()
    };
    // Phase 2: the blocked-thread snapshot (thread-table lock alone,
    // never nested inside the threadpool lock) is only consumed by
    // `note_pump_turn` for stall candidates, so skip its scan and
    // allocation entirely when nobody is draining behind pending work.
    let blocked = if needs_blocked_snapshot {
        blocked_tebs(state)
    } else {
        BTreeSet::new()
    };
    {
        let mut tp = state.threadpool().lock().expect("threadpool state");
        tp.note_pump_turn(&blocked);
    }
    // Spawn loop. A queue whose spawn attempt fails this turn stays
    // failed for the rest of the turn: no guest thread runs while the
    // pump executes, so nothing can enqueue work, arm a due timer, or
    // signal a wait handle from guest code in between (a host-side
    // signal landing mid-pump is picked up by the next pump, at most
    // one interval/deadline leg later, exactly as for any other
    // mid-turn signal). The per-spawn worker refreshes are likewise
    // dropped: phase 1 already refreshed this turn, and no guest
    // thread can exit while the pump runs. Round-robin order and the
    // `MAX_PUMP_SPAWNS` bound are unchanged.
    let mut spawned = 0;
    let (mut legacy_exhausted, mut work_exhausted, mut timer_exhausted, mut wait_exhausted) =
        (false, false, false, false);
    while spawned < MAX_PUMP_SPAWNS {
        let mut progress = false;
        if !legacy_exhausted {
            if spawn_legacy_job(state, parent_teb, memory)? {
                progress = true;
                spawned += 1;
            } else {
                legacy_exhausted = true;
            }
        }
        if spawned < MAX_PUMP_SPAWNS && !work_exhausted {
            if spawn_one_pool_work(state, parent_teb, memory)? {
                progress = true;
                spawned += 1;
            } else {
                work_exhausted = true;
            }
        }
        if spawned < MAX_PUMP_SPAWNS && !timer_exhausted {
            if spawn_one_pool_timer(state, parent_teb, memory, now)? {
                progress = true;
                spawned += 1;
            } else {
                timer_exhausted = true;
            }
        }
        if spawned < MAX_PUMP_SPAWNS && !wait_exhausted {
            if spawn_one_pool_wait(state, parent_teb, memory)? {
                progress = true;
                spawned += 1;
            } else {
                wait_exhausted = true;
            }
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
    // Pop before creating the worker: under the concurrent executor two
    // pumps can run at once, and a peek/create/pop sequence would let both
    // peek the same front job, each create a thread for it, and then pop
    // two entries (double dispatch, and the second job's thread running
    // the first job's callback). A failed creation puts the job back at
    // the front, preserving FIFO order for a later turn.
    let Some(job) = state
        .threadpool()
        .lock()
        .expect("threadpool state")
        .legacy_jobs
        .pop_front()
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
        Err(_) => {
            state
                .threadpool()
                .lock()
                .expect("threadpool state")
                .legacy_jobs
                .push_front(job);
            return Ok(false);
        }
    };
    if handle == 0 {
        state
            .threadpool()
            .lock()
            .expect("threadpool state")
            .legacy_jobs
            .push_front(job);
        return Ok(false);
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
    escape_parallel: bool,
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
        tp.begin_instance_inner(worker_teb, kind, escape_parallel)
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
    // No pool-worker refresh here: `pump_legacy` refreshed once this
    // turn and no guest thread runs during the pump, so no worker can
    // have exited since. (Guest-context wait paths still refresh.)
    let queued = {
        let mut tp = state.threadpool().lock().expect("threadpool state");
        tp.pop_work_for_pool()
    };
    let Some((work, callback, context, escape_parallel)) = queued else {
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
        escape_parallel,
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
    now: u64,
) -> Result<bool, ExitReason> {
    let queued = {
        let mut tp = state.threadpool().lock().expect("threadpool state");
        // Refresh already done once by `pump_legacy` this turn (see
        // `spawn_one_pool_work`); `now` comes from the pump's one reading.
        tp.pop_timer_for_pool(now)
    };
    let Some((timer, callback, context, escape_parallel)) = queued else {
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
        escape_parallel,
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
    // No pool-worker refresh here: `pump_legacy` refreshed once this
    // turn and no guest thread runs during the pump (see
    // `spawn_one_pool_work`).
    let queued = {
        let mut tp = state.threadpool().lock().expect("threadpool state");
        tp.pop_wait_for_pool(state, parent_teb)
    };
    let Some((wait, callback, context, wait_result, escape_parallel)) = queued else {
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
        escape_parallel,
    )?;
    if !spawned {
        state
            .threadpool()
            .lock()
            .expect("threadpool state")
            .requeue_wait(wait, wait_result, state.clock.performance_count());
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
            let due_tick = now.saturating_add(u64::from(due).saturating_mul(TICKS_PER_MILLI));
            tp.legacy_timers.insert(
                id,
                LegacyTimer {
                    callback: args.r8,
                    context: args.r9,
                    due: Some(due_tick),
                    period,
                    running: 0,
                    deleted: false,
                },
            );
            tp.note_deadline(due_tick);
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
            tp.notify_completions(&s.hooks);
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
                tp.note_park(None);
                s.threads
                    .lock()
                    .expect("guest thread table")
                    .waits
                    .insert(teb, super::threads::Pending::Threadpool { deadline: None });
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
    fn blocked_wait_parks_on_completion_event_not_a_fixed_poll() {
        let (state, mut memory, _main_id) = attached_state();
        let work = create_and_submit(&state, 1);
        pump_legacy(&state, MAIN_TEB, &mut memory).unwrap();

        // While the pumped worker owns the callback the waiter parks.
        assert!(matches!(
            start_work_wait(&state, &work_args(work, false), MAIN_TEB),
            Err(ExitReason::GuestBlocked)
        ));
        {
            let tp = state.threadpool().lock().unwrap();
            assert_eq!(tp.parks, 1);
            assert_eq!(
                tp.poll_parks, 0,
                "association wait must not arm a fixed poll deadline"
            );
        }
        {
            let table = state.threads.lock().unwrap();
            assert!(matches!(
                table.waits.get(&MAIN_TEB),
                Some(crate::services::threads::Pending::Threadpool { deadline: None })
            ));
        }

        // The worker exits: the pump reaps it, which records one
        // completion and forwards exactly one batched wake.
        let (object, worker_id) = {
            let tp = state.threadpool().lock().unwrap();
            let worker = &tp.pool_workers[0];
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
        let generation = state.hooks.wake_generation();
        pump_legacy(&state, MAIN_TEB, &mut memory).unwrap();
        {
            let tp = state.threadpool().lock().unwrap();
            assert_eq!(tp.completions, 1, "one completion recorded");
        }
        assert_eq!(
            state.hooks.wake_generation(),
            generation + 1,
            "one wake forwarded for the completion batch"
        );

        // The retry returns instead of parking again: the completion
        // woke it, no poll deadline was needed.
        assert!(matches!(
            start_work_wait(&state, &work_args(work, false), MAIN_TEB),
            Ok(CallbackStart::Return(0))
        ));
        let tp = state.threadpool().lock().unwrap();
        assert_eq!(tp.parks, 1, "completion woke the wait without another park");
        assert_eq!(tp.poll_parks, 0);
        drop(tp);
        state.detach_scheduler(&mut memory, None);
    }

    #[test]
    fn callback_waiting_on_own_work_object_does_not_self_deadlock() {
        let (state, mut memory, _main_id) = attached_state();
        let work = create_and_submit(&state, 1);

        // The waiter drains the only callback inline; its instance is
        // now associated with the work object on this thread.
        let CallbackStart::Call { mut task, .. } =
            start_work_wait(&state, &work_args(work, false), MAIN_TEB).unwrap()
        else {
            panic!("waiter should begin the callback inline");
        };
        {
            let tp = state.threadpool().lock().unwrap();
            let object = tp.works.get(&work).unwrap();
            assert_eq!((object.pending, object.associated), (0, 1));
        }

        // From inside that callback, waiting on the same object must
        // not park on its own association: with nothing pending the
        // wait returns at once instead of deadlocking the latch.
        assert!(matches!(
            start_work_wait(&state, &work_args(work, false), MAIN_TEB),
            Ok(CallbackStart::Return(0))
        ));

        // Ending the callback then completes the outer wait normally.
        assert!(matches!(
            task.resume(0, MAIN_TEB, &mut memory).unwrap(),
            CallbackStep::Return(0)
        ));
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

    /// The same-object self-wait this hatch exists for: the inline
    /// drainer's callback `A` is parked (on synchronization submission
    /// `B` of the same object will signal). While `A` was runnable the
    /// pump kept `B` inline-only; once the drainer thread is blocked,
    /// the pump spawns `B` in parallel, and the waiter does not return
    /// until that escape worker finishes.
    #[test]
    fn blocked_inline_drainer_escapes_to_parallel_worker_and_waiter_waits_for_it() {
        let (state, mut memory, main_id) = attached_state();
        let work = create_and_submit(&state, 2);
        let CallbackStart::Call { mut task, .. } =
            start_work_wait(&state, &work_args(work, false), MAIN_TEB).unwrap()
        else {
            panic!("waiter should begin the first callback inline");
        };

        // Runnable drainer: the pump still spawns nothing for this object.
        pump_legacy(&state, MAIN_TEB, &mut memory).unwrap();
        assert!(state.threadpool().lock().unwrap().pool_workers.is_empty());

        // Callback A blocks waiting on B. The next pump turn sees the
        // drainer parked and spawns B in parallel instead of deadlocking.
        set_main_blocked(&state, main_id);
        pump_legacy(&state, MAIN_TEB, &mut memory).unwrap();
        {
            let tp = state.threadpool().lock().unwrap();
            assert_eq!(tp.pool_workers.len(), 1);
            assert_eq!(tp.pool_workers[0].kind, CallbackObject::Work(work));
            let object = tp.works.get(&work).unwrap();
            assert_eq!(
                (object.pending, object.running, object.escape_spawns),
                (0, 2, 1)
            );
            assert!(object.drain_blocked);
        }

        // A returns while B still runs: the wait parks instead of
        // returning early, and re-resume must not end A's instance twice.
        assert!(matches!(
            task.resume(0, MAIN_TEB, &mut memory),
            Err(ExitReason::GuestBlocked)
        ));
        assert!(state.threads.lock().unwrap().waits.contains_key(&MAIN_TEB));
        assert!(matches!(
            task.resume(0, MAIN_TEB, &mut memory),
            Err(ExitReason::GuestBlocked)
        ));
        {
            let tp = state.threadpool().lock().unwrap();
            let object = tp.works.get(&work).unwrap();
            assert_eq!(
                (
                    object.pending,
                    object.running,
                    object.associated,
                    object.inline_drainers
                ),
                (0, 1, 1, 1)
            );
            assert!(!tp.callback_instances.contains_key(&MAIN_TEB));
        }

        // B exits; the drain re-resume now returns with counts drained.
        finish_pool_worker(&state, &mut memory, 0);
        assert!(matches!(
            task.resume(0, MAIN_TEB, &mut memory).unwrap(),
            CallbackStep::Return(0)
        ));
        let tp = state.threadpool().lock().unwrap();
        let object = tp.works.get(&work).unwrap();
        assert_eq!(
            (
                object.pending,
                object.running,
                object.associated,
                object.inline_drainers,
                object.escape_spawns,
            ),
            (0, 0, 0, 0, 0)
        );
        drop(tp);
        state.detach_scheduler(&mut memory, None);
    }

    /// A drainer that stays runnable but never completes a callback
    /// (spinning on a flag `B` will set) escapes after
    /// `MAX_DRAIN_STALL_TURNS` pump turns with `B` pending, not before.
    #[test]
    fn stalled_inline_drainer_escapes_after_bounded_stall_turns() {
        let (state, mut memory, _main_id) = attached_state();
        let work = create_and_submit(&state, 2);
        let CallbackStart::Call { task, .. } =
            start_work_wait(&state, &work_args(work, false), MAIN_TEB).unwrap()
        else {
            panic!("waiter should begin the first callback inline");
        };

        for _ in 0..MAX_DRAIN_STALL_TURNS - 1 {
            pump_legacy(&state, MAIN_TEB, &mut memory).unwrap();
            assert!(state.threadpool().lock().unwrap().pool_workers.is_empty());
        }
        pump_legacy(&state, MAIN_TEB, &mut memory).unwrap();
        {
            let tp = state.threadpool().lock().unwrap();
            assert_eq!(tp.pool_workers.len(), 1);
            let object = tp.works.get(&work).unwrap();
            assert_eq!(
                (object.pending, object.running, object.escape_spawns),
                (0, 2, 1)
            );
        }
        drop(task);
        state.detach_scheduler(&mut memory, None);
    }

    /// Completing an inline callback resets the stall count, so a drain
    /// that keeps making progress never escapes to parallel workers.
    #[test]
    fn drain_progress_resets_the_stall_escape() {
        let (state, mut memory, _main_id) = attached_state();
        let work = create_and_submit(&state, 3);
        let CallbackStart::Call { mut task, .. } =
            start_work_wait(&state, &work_args(work, false), MAIN_TEB).unwrap()
        else {
            panic!("waiter should begin the first callback inline");
        };

        for _ in 0..MAX_DRAIN_STALL_TURNS - 1 {
            pump_legacy(&state, MAIN_TEB, &mut memory).unwrap();
        }
        assert!(state.threadpool().lock().unwrap().pool_workers.is_empty());

        // A completes and the drain moves to B inline: progress.
        assert!(matches!(
            task.resume(0, MAIN_TEB, &mut memory).unwrap(),
            CallbackStep::Call { .. }
        ));
        assert_eq!(
            state
                .threadpool()
                .lock()
                .unwrap()
                .works
                .get(&work)
                .unwrap()
                .stall_turns,
            0
        );
        for _ in 0..MAX_DRAIN_STALL_TURNS - 1 {
            pump_legacy(&state, MAIN_TEB, &mut memory).unwrap();
        }
        assert!(state.threadpool().lock().unwrap().pool_workers.is_empty());

        assert!(matches!(
            task.resume(0, MAIN_TEB, &mut memory).unwrap(),
            CallbackStep::Call { .. }
        ));
        assert!(matches!(
            task.resume(0, MAIN_TEB, &mut memory).unwrap(),
            CallbackStep::Return(0)
        ));
        state.detach_scheduler(&mut memory, None);
    }

    /// The hatch is bounded: a blocked drainer with many same-object
    /// submissions pending gets at most `MAX_DRAIN_ESCAPE_SPAWNS` live
    /// parallel workers; a freed escape slot is reused on a later turn.
    #[test]
    fn drain_escape_is_bounded_per_object() {
        let (state, mut memory, main_id) = attached_state();
        let work = create_and_submit(&state, 10);
        let CallbackStart::Call { task, .. } =
            start_work_wait(&state, &work_args(work, false), MAIN_TEB).unwrap()
        else {
            panic!("waiter should begin the first callback inline");
        };
        set_main_blocked(&state, main_id);

        pump_legacy(&state, MAIN_TEB, &mut memory).unwrap();
        {
            let tp = state.threadpool().lock().unwrap();
            let bound = MAX_DRAIN_ESCAPE_SPAWNS as usize;
            assert_eq!(tp.pool_workers.len(), bound);
            let object = tp.works.get(&work).unwrap();
            assert_eq!(
                (object.pending, object.escape_spawns),
                (10 - 1 - bound as u32, MAX_DRAIN_ESCAPE_SPAWNS)
            );
        }
        // No slot freed: another blocked turn spawns nothing more.
        pump_legacy(&state, MAIN_TEB, &mut memory).unwrap();
        assert_eq!(
            state.threadpool().lock().unwrap().pool_workers.len(),
            MAX_DRAIN_ESCAPE_SPAWNS as usize
        );

        // One escape worker exits: its slot is reused for the next
        // pending submission in the same pump turn.
        finish_pool_worker(&state, &mut memory, 0);
        {
            let tp = state.threadpool().lock().unwrap();
            assert_eq!(tp.pool_workers.len(), MAX_DRAIN_ESCAPE_SPAWNS as usize);
            let object = tp.works.get(&work).unwrap();
            assert_eq!(object.escape_spawns, MAX_DRAIN_ESCAPE_SPAWNS);
            // The freed slot consumed the last pending submission.
            assert_eq!(object.pending, 0);
        }
        drop(task);
        state.detach_scheduler(&mut memory, None);
    }

    /// The timer shape of the same hatch: a re-armed timer whose inline
    /// drainer blocks before returning spawns its next fire in parallel,
    /// and the timer wait parks until that worker finishes.
    #[test]
    fn blocked_timer_drainer_escapes_and_wait_parks_for_the_worker() {
        let (state, mut memory, main_id) = attached_state();
        let timer = {
            let mut tp = state.threadpool().lock().unwrap();
            let timer = tp.create_timer(CALLBACK, CONTEXT).unwrap();
            assert!(tp.set_timer(timer, Some(0), 0));
            timer
        };
        let CallbackStart::Call { mut task, .. } =
            start_timer_wait(&state, &work_args(timer, false), MAIN_TEB).unwrap()
        else {
            panic!("due timer should begin its callback inline");
        };
        // The callback re-arms the timer, then blocks on its next fire.
        {
            let mut tp = state.threadpool().lock().unwrap();
            assert!(tp.set_timer(timer, Some(0), 0));
        }
        set_main_blocked(&state, main_id);
        pump_legacy(&state, MAIN_TEB, &mut memory).unwrap();
        {
            let tp = state.threadpool().lock().unwrap();
            assert_eq!(tp.pool_workers.len(), 1);
            assert_eq!(tp.pool_workers[0].kind, CallbackObject::Timer(timer));
            let object = tp.timers.get(&timer).unwrap();
            assert_eq!(
                (object.pending, object.running, object.escape_spawns),
                (0, 2, 1)
            );
        }

        assert!(matches!(
            task.resume(0, MAIN_TEB, &mut memory),
            Err(ExitReason::GuestBlocked)
        ));
        finish_pool_worker(&state, &mut memory, 0);
        assert!(matches!(
            task.resume(0, MAIN_TEB, &mut memory).unwrap(),
            CallbackStep::Return(0)
        ));
        let tp = state.threadpool().lock().unwrap();
        let object = tp.timers.get(&timer).unwrap();
        assert_eq!(
            (
                object.pending,
                object.running,
                object.inline_drainers,
                object.escape_spawns
            ),
            (0, 0, 0, 0)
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

    fn set_main_blocked(state: &Arc<ServicesState>, main_id: u32) {
        let mut table = state.threads.lock().unwrap();
        table.threads.get_mut(&main_id).unwrap().run = RunState::Blocked(1);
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
    fn consumed_wait_result_survives_worker_retry() {
        let (state, mut memory, _) = attached_state();

        let event = super::super::events::create_event_typed(&state, MAIN_TEB, 0, 0, 1, 0).unwrap();

        let mut tp = state.threadpool().lock().unwrap();
        let wait = tp.create_wait(CALLBACK, CONTEXT).unwrap();

        assert!(tp.set_wait(wait, event, None, 0));

        let first = tp.pop_wait_for_pool(&state, MAIN_TEB).unwrap();
        assert_eq!(first.0, wait);
        assert_eq!(first.3, 0);

        // The auto-reset event has already been consumed.
        assert_eq!(
            super::super::events::wait_for_objects(&state, MAIN_TEB, &[event], false, 0).unwrap(),
            WAIT_TIMEOUT
        );

        // Simulate temporary worker allocation failure.
        tp.requeue_wait(wait, first.3, 0);

        // The callback must remain ready without another signal.
        assert_eq!(tp.wait_deadline(wait, 0), Some(0));

        let retry = tp.pop_wait_for_pool(&state, MAIN_TEB).unwrap();
        assert_eq!(retry.0, wait);
        assert_eq!(retry.3, 0);

        assert!(tp.pop_wait_for_pool(&state, MAIN_TEB).is_none());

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

    /// Run the registered `DisassociateCurrentThreadFromCallback`
    /// handler for one callback instance, as the guest callback would.
    fn disassociate_via_handler(
        state: &Arc<ServicesState>,
        memory: &mut GuestMemory,
        teb: u64,
        token: u64,
    ) {
        use crate::import_table::ImportName;
        let mut registry = ImportRegistry::new();
        register(&mut registry, state);
        let mut cpu = CpuState::default();
        cpu.gs_base = teb;
        cpu.set(Register::Rcx, token);
        let descriptor = registry
            .resolve(
                KERNEL32,
                &ImportName::Name("DisassociateCurrentThreadFromCallback".to_owned()),
            )
            .unwrap();
        assert_eq!(
            (descriptor.handler)(&Win64Args::new(&cpu), &mut cpu, memory).unwrap(),
            0
        );
    }

    /// The documented disassociation escape, external shape: a pool
    /// callback disassociates itself and then synchronously needs the
    /// thread blocked in `WaitForThreadpoolWorkCallbacks` to proceed.
    /// The wait returns while the callback still physically runs, but
    /// the work object is not removed until it actually finishes.
    #[test]
    fn disassociated_pool_callback_releases_work_wait_but_object_outlives_it() {
        let (state, mut memory, _main_id) = attached_state();
        let work = create_and_submit(&state, 1);
        pump_legacy(&state, MAIN_TEB, &mut memory).unwrap();
        let (worker_teb, worker_token) = {
            let tp = state.threadpool().lock().unwrap();
            assert_eq!(tp.pool_workers.len(), 1);
            (tp.pool_workers[0].teb, tp.pool_workers[0].token)
        };
        assert!(matches!(
            start_work_wait(&state, &work_args(work, false), MAIN_TEB),
            Err(ExitReason::GuestBlocked)
        ));

        disassociate_via_handler(&state, &mut memory, worker_teb, worker_token);
        {
            let tp = state.threadpool().lock().unwrap();
            let object = tp.works.get(&work).unwrap();
            assert_eq!((object.running, object.associated), (1, 0));
        }
        assert!(matches!(
            start_work_wait(&state, &work_args(work, false), MAIN_TEB),
            Ok(CallbackStart::Return(0))
        ));
        assert!(!state.threads.lock().unwrap().waits.contains_key(&MAIN_TEB));

        // Closing now still keeps the object alive for the callback
        // that is physically still running.
        {
            let mut tp = state.threadpool().lock().unwrap();
            tp.close_work(work);
            assert!(tp.works.contains_key(&work));
        }
        finish_pool_worker(&state, &mut memory, 0);
        {
            let tp = state.threadpool().lock().unwrap();
            assert!(!tp.works.contains_key(&work));
            assert!(tp.pool_workers.is_empty());
            assert!(!tp.callback_instances.contains_key(&worker_teb));
        }
        state.detach_scheduler(&mut memory, None);
    }

    /// Self-wait from inside the callback: the wait-entry checks
    /// exclude the calling thread's own instances, so a still-
    /// associated callback waiting on its own object drains the
    /// queued submission inline instead of parking on its own
    /// association forever (the guest job-latch shape). The inner
    /// wait still parks behind the outer callback's association
    /// until the outer callback disassociates itself; then the
    /// inner wait returns while the outer callback still runs.
    #[test]
    fn disassociated_inline_callback_may_wait_for_own_object() {
        let (state, mut memory, _main_id) = attached_state();
        let work = create_and_submit(&state, 2);
        let CallbackStart::Call {
            mut task,
            args: outer_args,
            ..
        } = start_work_wait(&state, &work_args(work, false), MAIN_TEB).unwrap()
        else {
            panic!("outer work should begin inline");
        };
        let outer_token = outer_args[0];

        // Still associated, but self-excluded: the wait drains the
        // queued submission inline instead of blocking on itself.
        let CallbackStart::Call {
            task: mut inner_task,
            entry,
            args,
        } = start_work_wait(&state, &work_args(work, false), MAIN_TEB).unwrap()
        else {
            panic!("self-wait should drain the queued submission inline");
        };
        assert_eq!(entry, CALLBACK);
        assert_ne!(args[0], outer_token);
        assert_eq!((args[1], args[2]), (CONTEXT, work));
        {
            let tp = state.threadpool().lock().unwrap();
            let object = tp.works.get(&work).unwrap();
            assert_eq!(
                (
                    object.pending,
                    object.running,
                    object.associated,
                    object.inline_drainers
                ),
                (0, 2, 2, 2)
            );
        }

        // The inner callback ends, but the outer callback is still
        // associated, so the inner wait parks and retries.
        assert!(matches!(
            inner_task.resume(0, MAIN_TEB, &mut memory),
            Err(ExitReason::GuestBlocked)
        ));

        // Disassociating the outer callback releases its association;
        // the inner wait then returns while the outer callback still
        // physically runs.
        disassociate_via_handler(&state, &mut memory, MAIN_TEB, outer_token);
        assert!(matches!(
            inner_task.resume(0, MAIN_TEB, &mut memory).unwrap(),
            CallbackStep::Return(0)
        ));
        {
            let tp = state.threadpool().lock().unwrap();
            let stack = tp.callback_instances.get(&MAIN_TEB).unwrap();
            assert_eq!(stack.len(), 1);
            assert_eq!(stack[0].token, outer_token);
            let object = tp.works.get(&work).unwrap();
            assert_eq!(
                (object.running, object.associated, object.inline_drainers),
                (1, 0, 1)
            );
        }

        assert!(matches!(
            task.resume(0, MAIN_TEB, &mut memory).unwrap(),
            CallbackStep::Return(0)
        ));
        let tp = state.threadpool().lock().unwrap();
        assert!(!tp.callback_instances.contains_key(&MAIN_TEB));
        let object = tp.works.get(&work).unwrap();
        assert_eq!(
            (
                object.pending,
                object.running,
                object.associated,
                object.inline_drainers
            ),
            (0, 0, 0, 0)
        );
        drop(tp);
        state.detach_scheduler(&mut memory, None);
    }

    /// Timer and wait objects gate their waits on the associated count
    /// the same way: a disassociated pool callback releases
    /// `WaitForThreadpoolTimerCallbacks` / `WaitForThreadpoolWaitCallbacks`
    /// while it still physically runs.
    #[test]
    fn disassociated_timer_and_wait_callbacks_release_their_waits() {
        let (state, mut memory, _main_id) = attached_state();

        let timer = {
            let mut tp = state.threadpool().lock().unwrap();
            let timer = tp.create_timer(CALLBACK, CONTEXT).unwrap();
            assert!(tp.set_timer(timer, Some(0), 0));
            timer
        };
        pump_legacy(&state, MAIN_TEB, &mut memory).unwrap();
        let (worker_teb, worker_token) = {
            let tp = state.threadpool().lock().unwrap();
            assert_eq!(tp.pool_workers.len(), 1);
            assert_eq!(tp.pool_workers[0].kind, CallbackObject::Timer(timer));
            (tp.pool_workers[0].teb, tp.pool_workers[0].token)
        };
        assert!(matches!(
            start_timer_wait(&state, &work_args(timer, false), MAIN_TEB),
            Err(ExitReason::GuestBlocked)
        ));
        disassociate_via_handler(&state, &mut memory, worker_teb, worker_token);
        assert!(matches!(
            start_timer_wait(&state, &work_args(timer, false), MAIN_TEB),
            Ok(CallbackStart::Return(0))
        ));
        {
            let tp = state.threadpool().lock().unwrap();
            let object = tp.timers.get(&timer).unwrap();
            assert_eq!((object.running, object.associated), (1, 0));
        }
        finish_pool_worker(&state, &mut memory, 0);

        let event = super::super::events::create_event_typed(&state, MAIN_TEB, 0, 1, 1, 0).unwrap();
        let wait = {
            let mut tp = state.threadpool().lock().unwrap();
            let wait = tp.create_wait(CALLBACK, CONTEXT).unwrap();
            assert!(tp.set_wait(wait, event, None, 0));
            wait
        };
        pump_legacy(&state, MAIN_TEB, &mut memory).unwrap();
        let (worker_teb, worker_token) = {
            let tp = state.threadpool().lock().unwrap();
            assert_eq!(tp.pool_workers.len(), 1);
            assert_eq!(tp.pool_workers[0].kind, CallbackObject::Wait(wait));
            (tp.pool_workers[0].teb, tp.pool_workers[0].token)
        };
        assert!(matches!(
            start_wait_wait(&state, &work_args(wait, false), MAIN_TEB),
            Err(ExitReason::GuestBlocked)
        ));
        disassociate_via_handler(&state, &mut memory, worker_teb, worker_token);
        assert!(matches!(
            start_wait_wait(&state, &work_args(wait, false), MAIN_TEB),
            Ok(CallbackStart::Return(0))
        ));
        {
            let tp = state.threadpool().lock().unwrap();
            let object = tp.waits.get(&wait).unwrap();
            assert_eq!((object.running, object.associated), (1, 0));
        }
        finish_pool_worker(&state, &mut memory, 0);
        {
            let tp = state.threadpool().lock().unwrap();
            let timer = tp.timers.get(&timer).unwrap();
            assert_eq!((timer.running, timer.associated), (0, 0));
            let wait_object = tp.waits.get(&wait).unwrap();
            assert_eq!((wait_object.running, wait_object.associated), (0, 0));
            assert!(tp.pool_workers.is_empty());
        }
        state.detach_scheduler(&mut memory, None);
    }

    /// `fCancelPendingCallbacks = TRUE` cancels pending timer/wait
    /// callbacks but must still wait for already-associated callbacks
    /// to finish; a disassociated callback releases the cancel-wait
    /// while still physically running (same rule as work objects).
    #[test]
    fn cancelling_timer_and_wait_waits_for_associated_callbacks() {
        let (state, mut memory, _main_id) = attached_state();

        let timer = {
            let mut tp = state.threadpool().lock().unwrap();
            let timer = tp.create_timer(CALLBACK, CONTEXT).unwrap();
            assert!(tp.set_timer(timer, Some(0), 0));
            timer
        };
        pump_legacy(&state, MAIN_TEB, &mut memory).unwrap();
        let (worker_teb, worker_token) = {
            let tp = state.threadpool().lock().unwrap();
            assert_eq!(tp.pool_workers.len(), 1);
            assert_eq!(tp.pool_workers[0].kind, CallbackObject::Timer(timer));
            (tp.pool_workers[0].teb, tp.pool_workers[0].token)
        };
        assert!(matches!(
            start_timer_wait(&state, &work_args(timer, true), MAIN_TEB),
            Err(ExitReason::GuestBlocked)
        ));
        {
            let tp = state.threadpool().lock().unwrap();
            let object = tp.timers.get(&timer).unwrap();
            assert_eq!(
                (
                    object.pending,
                    object.due,
                    object.running,
                    object.associated
                ),
                (0, None, 1, 1)
            );
        }
        disassociate_via_handler(&state, &mut memory, worker_teb, worker_token);
        assert!(matches!(
            start_timer_wait(&state, &work_args(timer, true), MAIN_TEB),
            Ok(CallbackStart::Return(0))
        ));
        {
            let tp = state.threadpool().lock().unwrap();
            let object = tp.timers.get(&timer).unwrap();
            assert_eq!((object.running, object.associated), (1, 0));
        }
        finish_pool_worker(&state, &mut memory, 0);

        let event = super::super::events::create_event_typed(&state, MAIN_TEB, 0, 1, 1, 0).unwrap();
        let wait = {
            let mut tp = state.threadpool().lock().unwrap();
            let wait = tp.create_wait(CALLBACK, CONTEXT).unwrap();
            assert!(tp.set_wait(wait, event, None, 0));
            wait
        };
        pump_legacy(&state, MAIN_TEB, &mut memory).unwrap();
        let (worker_teb, worker_token) = {
            let tp = state.threadpool().lock().unwrap();
            assert_eq!(tp.pool_workers.len(), 1);
            assert_eq!(tp.pool_workers[0].kind, CallbackObject::Wait(wait));
            (tp.pool_workers[0].teb, tp.pool_workers[0].token)
        };
        assert!(matches!(
            start_wait_wait(&state, &work_args(wait, true), MAIN_TEB),
            Err(ExitReason::GuestBlocked)
        ));
        {
            let tp = state.threadpool().lock().unwrap();
            let object = tp.waits.get(&wait).unwrap();
            assert_eq!(
                (
                    object.pending,
                    object.wait_handle,
                    object.running,
                    object.associated
                ),
                (0, None, 1, 1)
            );
        }
        disassociate_via_handler(&state, &mut memory, worker_teb, worker_token);
        assert!(matches!(
            start_wait_wait(&state, &work_args(wait, true), MAIN_TEB),
            Ok(CallbackStart::Return(0))
        ));
        {
            let tp = state.threadpool().lock().unwrap();
            let object = tp.waits.get(&wait).unwrap();
            assert_eq!((object.running, object.associated), (1, 0));
        }
        finish_pool_worker(&state, &mut memory, 0);
        {
            let tp = state.threadpool().lock().unwrap();
            let timer = tp.timers.get(&timer).unwrap();
            assert_eq!((timer.running, timer.associated), (0, 0));
            let wait_object = tp.waits.get(&wait).unwrap();
            assert_eq!((wait_object.running, wait_object.associated), (0, 0));
            assert!(tp.pool_workers.is_empty());
        }
        state.detach_scheduler(&mut memory, None);
    }

    /// `spawn_legacy_job` owns a job from its first lock, not from the pop
    /// after the guest thread exists: when worker creation is refused the
    /// job returns to the front exactly once (never duplicated, never
    /// lost), and a later turn with a free slot consumes it. Two pumps
    /// racing under the concurrent executor can no longer both create a
    /// thread for the same front job.
    #[test]
    fn legacy_job_is_owned_before_its_worker_exists() {
        use crate::services::threads::MAX_THREADS;

        let (state, mut memory, main_id) = attached_state();
        let mut created = 0;
        loop {
            let handle = state
                .create_thread(
                    MAIN_TEB,
                    &mut memory,
                    &ThreadRequest {
                        stack: 0,
                        start: CALLBACK,
                        parameter: 0,
                        suspended: false,
                        reservation: false,
                        id_output: 0,
                    },
                )
                .unwrap();
            if handle == 0 {
                break;
            }
            created += 1;
            assert!(created <= MAX_THREADS, "guest thread table never filled");
        }
        {
            let mut tp = state.threadpool().lock().unwrap();
            tp.legacy_jobs.push_back(LegacyJob {
                callback: CALLBACK,
                context: CONTEXT,
                timer: None,
            });
        }
        // Table at its ceiling: the job must be put back, exactly once.
        assert!(!spawn_legacy_job(&state, MAIN_TEB, &mut memory).unwrap());
        {
            let tp = state.threadpool().lock().unwrap();
            assert_eq!(tp.legacy_jobs.len(), 1);
            assert_eq!(tp.legacy_jobs.front().unwrap().context, CONTEXT);
            assert!(tp.legacy_workers.is_empty());
        }

        // One slot frees: the next turn consumes the job.
        {
            let mut table = state.threads.lock().unwrap();
            let victim = *table
                .threads
                .keys()
                .find(|id| **id != main_id)
                .expect("a filler thread");
            table.threads.remove(&victim);
            table.queue.retain(|id| *id != victim);
        }
        assert!(spawn_legacy_job(&state, MAIN_TEB, &mut memory).unwrap());
        {
            let tp = state.threadpool().lock().unwrap();
            assert!(tp.legacy_jobs.is_empty());
            assert_eq!(tp.legacy_workers.len(), 1);
        }
        state.detach_scheduler(&mut memory, None);
    }

    /// A pending wait that is not in the delivery queue must not have its
    /// waitable polled: polling a signaled auto-reset event consumes the
    /// signal, and a failed pop would drop it. Both pop helpers check the
    /// queue entry before they touch the object.
    #[test]
    fn wait_poll_without_queue_entry_preserves_signal() {
        let (state, _memory, _main_id) = attached_state();
        let event = super::super::events::create_event_typed(&state, MAIN_TEB, 0, 0, 1, 0).unwrap();
        let wait = {
            let mut tp = state.threadpool().lock().unwrap();
            let wait = tp.create_wait(CALLBACK, CONTEXT).unwrap();
            assert!(tp.set_wait(wait, event, None, 0));
            // A racing cancel/close can leave the registration pending
            // while the queue entry is gone; model that state directly.
            tp.wait_queue.retain(|id| *id != wait);
            wait
        };
        let mut tp = state.threadpool().lock().unwrap();
        assert!(tp.pop_wait_ready(wait, &state, MAIN_TEB).is_none());
        assert!(tp.pop_wait_for_pool(&state, MAIN_TEB).is_none());
        drop(tp);
        // The auto-reset event is still signaled for the next poller.
        assert_eq!(
            super::super::events::wait_for_objects(&state, MAIN_TEB, &[event], false, 0).unwrap(),
            0
        );
    }
}
