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
        let run_block = match self.current_kind.take() {
            Some(CallbackKind::XAsyncRunWork { block }) => Some((block, None)),
            Some(CallbackKind::XAsyncScheduleWork { block, generation }) => {
                Some((block, Some(generation)))
            }
            _ => None,
        };
        if let Some((block, generation)) = run_block {
            let hr = result & 0xffff_ffff;
            // Scheduled DoWork auto-completes on any terminal return
            // (reference model); the generation guard keeps a stale item
            // from completing a reused block's new operation.
            let applicable = generation.is_none_or(|generation| {
                super::xasync::scheduled_work_is_current(&self.state, block, generation)
            });
            if applicable
                && hr != 0x8000_000A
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
        while let Some((_, _, kind)) = self.remaining.front()
            && kind
                .as_ref()
                .is_some_and(|kind| schedule_work_stale(&self.state, kind))
        {
            self.remaining.pop_front();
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

/// A scheduled DoWork item is stale when its operation generation no longer
/// matches the operation now living at the block address (or the operation
/// is already complete). Stale items are dropped without invoking the
/// provider, as a scheduled-work closure that finds its call gone does.
fn schedule_work_stale(state: &ServicesState, kind: &CallbackKind) -> bool {
    matches!(
        kind,
        CallbackKind::XAsyncScheduleWork { block, generation }
            if !super::xasync::scheduled_work_is_current(state, *block, *generation)
    )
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
    while let Some((_, _, kind)) = remaining.front()
        && kind
            .as_ref()
            .is_some_and(|kind| schedule_work_stale(state, kind))
    {
        remaining.pop_front();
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

/// Resolve where a pump-delivered completion call retries when no guest
/// thread slot is free: the block's own queue (its first word, as the
/// XAsync resolve path reads it) or the process queue. Prefers the
/// completion port; falls back to the work port when only it is
/// pump-driven, so a retry is never queued behind a Manual-only pair
/// the pump cannot reach.
fn pump_retry_target(
    state: &ServicesState,
    memory: &GuestMemory,
    block: u64,
) -> Option<(u64, u32)> {
    let named = memory.read_u64(block).ok().filter(|handle| *handle != 0);
    let mut queues = state.gdk_queues.lock().expect("GDK queue handle table");
    let handle = match named {
        Some(handle) if queues.contains(handle) => handle,
        _ => {
            let process = queues.ensure_process_queue();
            (process != 0 && queues.contains(process)).then_some(process)?
        }
    };
    let modes = queues.queues.get(&handle)?.modes;
    let port = if modes[1] != MANUAL {
        1
    } else if modes[0] != MANUAL {
        0
    } else {
        1
    };
    Some((handle, port))
}

/// Requeue calls the pump could not spawn (guest thread table at its
/// ceiling) for a later pump turn, in their original order, instead of
/// dropping them. Fails the turn only when no queue remains to hold
/// them host-side.
fn queue_pump_retry(
    state: &ServicesState,
    memory: &GuestMemory,
    block: u64,
    calls: Vec<(u64, [u64; 4], CallbackKind)>,
) -> Result<(), ExitReason> {
    let Some((handle, port)) = pump_retry_target(state, memory, block) else {
        return Err(ExitReason::ServiceAbiViolation);
    };
    let now_ticks = state.clock.performance_count();
    {
        let mut queues = state.gdk_queues.lock().expect("GDK queue handle table");
        for (entry, args, kind) in calls {
            queue_callback_for_pump(
                &mut queues,
                handle,
                port,
                ScheduledCallback {
                    owner: 0,
                    termination: false,
                    kind,
                    ready_at: Instant::now(),
                    ready_ticks: Some(now_ticks),
                    invoke_args: Some(args),
                    callback: GuestCallback {
                        entry,
                        context: args[0],
                        cancelled: false,
                    },
                },
            )
            .map_err(|_| ExitReason::ServiceAbiViolation)?;
        }
    }
    state.gdk_queue_changed.notify_all();
    state.hooks.signal();
    Ok(())
}

/// Spawn a scheduled-completion outcome's calls as pool workers on the
/// pump path: monitors first, then the immediate completion call, the
/// same order `finish_submission` chains them on a task path. A call
/// that cannot spawn because the guest thread table is full is requeued
/// (with everything behind it, preserving order) for a later pump turn
/// rather than dropped.
fn deliver_pump_outcome(
    state: &ServicesState,
    teb: u64,
    memory: &mut GuestMemory,
    outcome: SubmissionOutcome,
    block: u64,
) -> Result<(), ExitReason> {
    let mut calls: Vec<(u64, [u64; 4], CallbackKind)> = outcome
        .monitors
        .into_iter()
        .map(|(entry, args)| (entry, args, CallbackKind::Standard))
        .collect();
    if let Some((entry, args, kind)) = outcome.immediate {
        calls.push((entry, args, kind));
    }
    let mut calls = calls.into_iter();
    loop {
        let Some((entry, args, kind)) = calls.next() else {
            return Ok(());
        };
        match spawn_pool_worker(state, teb, memory, 0, 1, entry, args, kind)? {
            Ok(()) => {}
            Err(ERROR_OUTOFMEMORY) => {
                let mut remaining = vec![(entry, args, kind)];
                remaining.extend(calls);
                return queue_pump_retry(state, memory, block, remaining);
            }
            Err(_) => return Err(ExitReason::ServiceAbiViolation),
        }
    }
}

/// Start at most one queued callback for a serialized port on each scheduler
/// turn. The next worker starts only after the prior worker's guest thread
/// has returned, so callback entry and thread affinity remain guest-visible.
pub(crate) fn pump_serialized_callback(
    state: &ServicesState,
    parent_teb: u64,
    memory: &mut GuestMemory,
) -> Result<(), ExitReason> {
    let now_ticks = state.clock.performance_count();
    pump_serialized_callback_at(state, parent_teb, memory, now_ticks)
}

/// [`pump_serialized_callback`] at a caller-supplied guest-clock reading:
/// the scheduler passes its one per-turn `now`; the host `Instant` used for
/// worker refresh is still taken here.
pub(crate) fn pump_serialized_callback_at(
    state: &ServicesState,
    parent_teb: u64,
    memory: &mut GuestMemory,
    now_ticks: u64,
) -> Result<(), ExitReason> {
    let (completed_runs, item) = {
        let mut queues = state.gdk_queues.lock().expect("GDK queue handle table");
        let now = Instant::now();
        queues.refresh_pool_workers(now, Some(now_ticks));
        let worker_changed = std::mem::take(
            &mut queues.worker_notification_pending
        );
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
                ) && (!queues.terminated.contains(&queue.id)
                    || queues
                        .terminations
                        .get(&queue.id)
                        .is_some_and(|termination| !termination.sync_waiters.is_empty()))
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
    for (block, generation, exit_code) in completed_runs {
        let hr = u64::from(exit_code);
        // Scheduled DoWork: a terminal provider return completes the
        // operation (reference model), unless the scheduled generation is
        // no longer current. E_PENDING leaves the operation pending.
        if let Some(generation) = generation
            && !super::xasync::scheduled_work_is_current(state, block, generation)
        {
            continue;
        }
        if hr != 0x8000_000A
            && let Some(outcome) =
                super::xasync::complete_from_run(state, parent_teb, memory, block, hr)?
        {
            // Monitors and any cleanup call ride the outcome ahead of
            // the completion routine; deliver all of them in that order
            // instead of dropping everything but the immediate call.
            deliver_pump_outcome(state, parent_teb, memory, outcome, block)?;
        }
    }
    let Some((owner, port, callback)) = item else {
        return Ok(());
    };
    if let CallbackKind::XAsyncScheduleWork { block, generation } = callback.kind {
        let current = super::xasync::scheduled_work_is_current(state, block, generation);
        if !current || callback.callback.cancelled {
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
                    Instant::now(),
                    Some(now_ticks),
                );
            }
            if current {
                let outcome =
                    super::xasync::complete_from_run(state, parent_teb, memory, block, E_ABORT)?;
                // Provider Cleanup is spawned separately below, after
                // the completion calls, so take it first and strip
                // complete_from_run's duplicate cleanup monitor (the
                // same entry and arguments) from the outcome; the
                // remaining monitors still precede the immediate call.
                let cleanup = super::xasync::provider_cleanup_call(state, memory, block)?;
                if let Some(mut outcome) = outcome {
                    if let Some((cleanup_entry, cleanup_args)) = cleanup {
                        outcome.monitors.retain(|(entry, args)| {
                            !(*entry == cleanup_entry && *args == cleanup_args)
                        });
                    }
                    deliver_pump_outcome(state, parent_teb, memory, outcome, block)?;
                }
                if let Some((entry, args)) = cleanup {
                    deliver_pump_outcome(
                        state,
                        parent_teb,
                        memory,
                        SubmissionOutcome {
                            monitors: vec![(entry, args)],
                            immediate: None,
                        },
                        block,
                    )?;
                }
            }
            state.gdk_queue_changed.notify_all();
            state.hooks.signal();
            return Ok(());
        }
    }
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
        {
            deliver_pump_outcome(state, parent_teb, memory, outcome, block)?;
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
    match spawn_pool_worker(
        state,
        parent_teb,
        memory,
        owner,
        port,
        callback.callback.entry,
        args,
        callback.kind,
    )? {
        Ok(()) => Ok(()),
        Err(_) => {
            // The guest thread table is at its ceiling (for example,
            // every running callback is blocked on further queued
            // work): put this item back for a later pump turn instead
            // of faulting the turn and losing it. The pump spawns at
            // most one such worker per turn, so delivery resumes as
            // soon as a slot frees.
            let handle = {
                let queues = state.gdk_queues.lock().expect("GDK queue handle table");
                queues
                    .queues
                    .iter()
                    .find(|(_, queue)| queue.id == owner)
                    .map(|(handle, _)| *handle)
            };
            let Some(handle) = handle else {
                return Err(ExitReason::ServiceAbiViolation);
            };
            {
                let mut queues = state.gdk_queues.lock().expect("GDK queue handle table");
                queue_callback_for_pump(
                    &mut queues,
                    handle,
                    port,
                    ScheduledCallback {
                        owner,
                        termination: callback.termination,
                        kind: callback.kind,
                        ready_at: callback.ready_at,
                        ready_ticks: callback.ready_ticks,
                        invoke_args: callback.invoke_args,
                        callback: callback.callback,
                    },
                )
                .map_err(|_| ExitReason::ServiceAbiViolation)?;
            }
            state.gdk_queue_changed.notify_all();
            state.hooks.signal();
            Ok(())
        }
    }
}

#[cfg(test)]
mod pump_delivery_tests {
    use super::*;
    use crate::cpu::{CpuState, Register};
    use crate::import_table::ImportName;
    use crate::memory::MemoryPermissions;
    use crate::services::threads::{MAX_THREADS, ThreadRequest};
    use crate::services::{MockClock, register_standard_services};

    const PROVIDER: u64 = 0x3000;
    const MONITOR: u64 = 0x4000;
    const COMPLETION: u64 = 0x5000;
    const BLOCK: u64 = 0x1400;

    fn worker_call(state: &ServicesState, id: u32) -> (u64, [u64; 4]) {
        let table = state.threads.lock().expect("guest thread table");
        let cpu = table
            .threads
            .get(&id)
            .and_then(|thread| thread.cpu.as_ref())
            .expect("pool worker cpu");
        (
            cpu.rip,
            [
                cpu.get(Register::Rcx),
                cpu.get(Register::Rdx),
                cpu.get(Register::R8),
                cpu.get(Register::R9),
            ],
        )
    }

    fn fixture(
        work_mode: u32,
        completion_mode: u32,
    ) -> (
        Arc<ServicesState>,
        Arc<MockClock>,
        ImportRegistry,
        GuestMemory,
        u64,
        u32,
        u64,
    ) {
        let clock = Arc::new(MockClock::new(0));
        let state = Arc::new(ServicesState::new(clock.clone()));
        let mut registry = ImportRegistry::new();
        register_standard_services(&mut registry, Arc::clone(&state));
        let mut memory = GuestMemory::new();
        memory
            .map_region(0x1000, 0x1000, MemoryPermissions::READ_WRITE)
            .unwrap();
        for code in [PROVIDER, MONITOR, COMPLETION] {
            memory
                .map_region_with_data(code, 0x1000, MemoryPermissions::READ_EXECUTE, &[0xc3])
                .unwrap();
        }
        let mut main = CpuState::new(0, 0x1800);
        main.gs_base = 0x1f00;
        let main_id = state.attach_scheduler(&main, &memory).unwrap();
        let create = registry
            .binding(MODULE, "XTaskQueueCreate")
            .unwrap()
            .handler
            .clone();
        let mut cpu = CpuState::new(0, 0x1800);
        assert_eq!(
            create(
                &Win64Args {
                    rcx: u64::from(work_mode),
                    rdx: u64::from(completion_mode),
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
        let queue = memory.read_u64(0x1000).unwrap();
        (state, clock, registry, memory, queue, main_id, main.gs_base)
    }

    #[test]
    fn pump_delivered_scheduled_completion_fires_monitor_before_completion() {
        let (state, _clock, registry, mut memory, queue, _main_id, teb) =
            fixture(THREAD_POOL, IMMEDIATE);
        memory.write_u64(BLOCK, queue).unwrap();
        memory.write_u64(BLOCK + 16, COMPLETION).unwrap();
        memory.write_u64(0x1800 + 40, PROVIDER).unwrap();
        let begin = registry
            .start_callback_task(
                MODULE,
                &ImportName::Name("XAsyncBegin".into()),
                &Win64Args {
                    rcx: BLOCK,
                    rdx: 0x55,
                    r8: 0,
                    r9: 0,
                    rsp: 0x1800,
                },
                teb,
                &mut memory,
                0,
            )
            .unwrap();
        assert!(matches!(begin, CallbackStart::Call { .. }));
        // Scheduled DoWork stays queued on the ThreadPool work port.
        let scheduled = registry
            .start_callback_task(
                MODULE,
                &ImportName::Name("XAsyncSchedule".into()),
                &Win64Args {
                    rcx: BLOCK,
                    rdx: 0,
                    r8: 0,
                    r9: 0,
                    rsp: 0x1800,
                },
                teb,
                &mut memory,
                0,
            )
            .unwrap();
        assert!(matches!(scheduled, CallbackStart::Return(0)));
        // Register the monitor after scheduling, so the completion
        // outcome snapshots it on the pump path.
        let mut cpu = CpuState::new(0, 0x1800);
        let reg_mon = registry
            .binding(MODULE, "XTaskQueueRegisterMonitor")
            .unwrap()
            .handler
            .clone();
        assert_eq!(
            reg_mon(
                &Win64Args {
                    rcx: queue,
                    rdx: 0x55,
                    r8: MONITOR,
                    r9: 0x1008,
                    rsp: 0x1800,
                },
                &mut cpu,
                &mut memory,
            )
            .unwrap(),
            0
        );

        // First pump spawns the DoWork worker; simulate its return.
        pump_serialized_callback(&state, teb, &mut memory).unwrap();
        {
            let mut queues = state.gdk_queues.lock().expect("GDK queue handle table");
            assert_eq!(queues.pool_workers.len(), 1);
            assert!(matches!(
                queues.pool_workers[0].kind,
                CallbackKind::XAsyncScheduleWork { .. }
            ));
            if let Waitable::Thread { exit_code, .. } =
                &mut *queues.pool_workers[0].object.lock().expect("worker object")
            {
                *exit_code = Some(0);
            }
        }

        // Second pump completes the operation and must spawn the
        // monitor worker ahead of the completion-routine worker.
        pump_serialized_callback(&state, teb, &mut memory).unwrap();
        let calls: Vec<(u64, [u64; 4])> = {
            let queues = state.gdk_queues.lock().expect("GDK queue handle table");
            assert_eq!(queues.pool_workers.len(), 3);
            assert_eq!(queues.pool_workers[1].kind, CallbackKind::Standard);
            assert_eq!(queues.pool_workers[2].kind, CallbackKind::XAsyncCompletion);
            let monitor_id = queues.pool_workers[1].id;
            let completion_id = queues.pool_workers[2].id;
            drop(queues);
            vec![
                worker_call(&state, monitor_id),
                worker_call(&state, completion_id),
            ]
        };
        assert_eq!(calls[0], (MONITOR, [0x55, queue, 1, 0]));
        assert_eq!(calls[1], (COMPLETION, [BLOCK, 0, 0, 0]));
        state.detach_scheduler(&mut memory, None);
    }

    #[test]
    fn threadpool_submit_at_pending_cap_queues_and_pump_delivers() {
        let (state, clock, registry, mut memory, queue, _main_id, teb) =
            fixture(THREAD_POOL, MANUAL);
        // Fill the work port's pending queue to its cap (the seam the
        // cap enforces), then submit a delayed ThreadPool callback.
        let port_handle = {
            let queues = state.gdk_queues.lock().expect("GDK queue handle table");
            queues.queues[&queue].ports[0]
        };
        {
            let mut queues = state.gdk_queues.lock().expect("GDK queue handle table");
            let pending = queues.pending.entry(port_handle).or_default();
            for i in 0..MAX_CALLBACKS_PER_PORT as u64 {
                pending.push_back(ScheduledCallback {
                    owner: 0,
                    termination: false,
                    kind: CallbackKind::Standard,
                    ready_at: Instant::now(),
                    ready_ticks: Some(0),
                    invoke_args: Some([0xd000 + i, 0, 0, 0]),
                    callback: GuestCallback {
                        entry: PROVIDER,
                        context: 0xd000 + i,
                        cancelled: false,
                    },
                });
            }
        }
        memory.write_u64(0x1800 + 40, PROVIDER).unwrap();
        let start = registry
            .start_callback_task(
                MODULE,
                &ImportName::Name("XTaskQueueSubmitDelayedCallback".into()),
                &Win64Args {
                    rcx: queue,
                    rdx: 0,
                    r8: 1,
                    r9: 0xabcd,
                    rsp: 0x1800,
                },
                teb,
                &mut memory,
                0,
            )
            .unwrap();
        // S_OK, not ERROR_OUTOFMEMORY: the submission queued host-side.
        assert!(
            matches!(start, CallbackStart::Return(0)),
            "over-cap ThreadPool submit must queue with S_OK"
        );
        {
            let queues = state.gdk_queues.lock().expect("GDK queue handle table");
            assert_eq!(
                queues.pending[&port_handle].len(),
                MAX_CALLBACKS_PER_PORT + 1
            );
        }
        // Drop the dummies and make the delayed item due; the pump
        // then delivers exactly the queued submission.
        clock.advance(TICKS_PER_MILLI);
        {
            let mut queues = state.gdk_queues.lock().expect("GDK queue handle table");
            queues
                .pending
                .get_mut(&port_handle)
                .expect("port pending")
                .retain(|item| item.callback.context == 0xabcd);
        }
        pump_serialized_callback(&state, teb, &mut memory).unwrap();
        let (worker_id, kind) = {
            let queues = state.gdk_queues.lock().expect("GDK queue handle table");
            assert_eq!(queues.pool_workers.len(), 1);
            (queues.pool_workers[0].id, queues.pool_workers[0].kind)
        };
        assert_eq!(kind, CallbackKind::Standard);
        assert_eq!(
            worker_call(&state, worker_id),
            (PROVIDER, [0xabcd, 0, 0, 0])
        );
        state.detach_scheduler(&mut memory, None);
    }

    #[test]
    fn threadpool_submit_at_thread_ceiling_queues_until_slot_frees() {
        let (state, _clock, _registry, mut memory, queue, main_id, teb) =
            fixture(THREAD_POOL, MANUAL);
        // Fill the guest thread table to its ceiling.
        let mut created = 0;
        loop {
            let handle = state
                .create_thread(
                    teb,
                    &mut memory,
                    &ThreadRequest {
                        stack: 0,
                        start: PROVIDER,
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
        assert_eq!(
            state
                .threads
                .lock()
                .expect("guest thread table")
                .threads
                .len(),
            MAX_THREADS
        );

        // A direct ThreadPool submission cannot spawn a worker: it must
        // queue (S_OK outcome) instead of erroring out of memory.
        let outcome = schedule_callback_plan(
            &state,
            teb,
            &mut memory,
            queue,
            0,
            PROVIDER,
            [0xabcd, 0, 0, 0],
            None,
            0,
            CallbackKind::Standard,
            guest_hresult(Err(995)),
        )
        .unwrap();
        assert!(
            matches!(&outcome, Ok(outcome) if outcome.immediate.is_none()),
            "over-ceiling ThreadPool submit must queue with an S_OK outcome"
        );
        let port_handle = {
            let queues = state.gdk_queues.lock().expect("GDK queue handle table");
            queues.queues[&queue].ports[0]
        };
        {
            let queues = state.gdk_queues.lock().expect("GDK queue handle table");
            assert_eq!(queues.pending[&port_handle].len(), 1);
        }

        // The pump retries while the table is full: it must keep the
        // item queued and return Ok rather than faulting or dropping.
        pump_serialized_callback(&state, teb, &mut memory).unwrap();
        {
            let queues = state.gdk_queues.lock().expect("GDK queue handle table");
            assert_eq!(queues.pending[&port_handle].len(), 1);
            assert!(queues.pool_workers.is_empty());
        }

        // Free one slot; the next pump turn delivers the queued call.
        {
            let mut table = state.threads.lock().expect("guest thread table");
            let victim = *table
                .threads
                .keys()
                .find(|id| **id != main_id)
                .expect("a created worker thread");
            table.threads.remove(&victim);
            table.queue.retain(|id| *id != victim);
        }
        pump_serialized_callback(&state, teb, &mut memory).unwrap();
        let (worker_id, kind) = {
            let queues = state.gdk_queues.lock().expect("GDK queue handle table");
            assert_eq!(queues.pending[&port_handle].len(), 0);
            assert_eq!(queues.pool_workers.len(), 1);
            (queues.pool_workers[0].id, queues.pool_workers[0].kind)
        };
        assert_eq!(kind, CallbackKind::Standard);
        assert_eq!(
            worker_call(&state, worker_id),
            (PROVIDER, [0xabcd, 0, 0, 0])
        );
        state.detach_scheduler(&mut memory, None);
    }

    #[test]
    fn serialized_deadline_treats_none_ready_as_due_now() {
        // (a) Pump reachability with every guest thread Blocked:
        // `idle()` chains `serialized_deadline`, so a pumpable port
        // holding deliverable host-queued work must report a
        // deadline (due-now for `ready_ticks: None`, matching the
        // pump's own selection) instead of letting `idle()` declare
        // Deadlock. Manual ports stay excluded: only a guest
        // dispatch can deliver those, so no host progress is owed.
        let (manual_state, _mc, _mr, mut manual_memory, manual_queue, _mid, _mteb) =
            fixture(MANUAL, MANUAL);
        {
            let mut queues = manual_state
                .gdk_queues
                .lock()
                .expect("GDK queue handle table");
            let queue = queues.queues[&manual_queue];
            queues
                .pending
                .entry(queue.ports[0])
                .or_default()
                .push_back(ScheduledCallback {
                    owner: queue.id,
                    termination: false,
                    kind: CallbackKind::Standard,
                    ready_at: Instant::now(),
                    ready_ticks: None,
                    invoke_args: Some([0xbeef, 0, 0, 0]),
                    callback: GuestCallback {
                        entry: PROVIDER,
                        context: 0xbeef,
                        cancelled: false,
                    },
                });
        }
        assert_eq!(
            serialized_deadline(&manual_state, manual_state.clock.performance_count()),
            None,
            "Manual-only queued work reports no pump deadline"
        );
        manual_state.detach_scheduler(&mut manual_memory, None);

        let (state, clock, _registry, mut memory, queue, _main_id, _teb) =
            fixture(THREAD_POOL, MANUAL);
        let port_handle = {
            let queues = state.gdk_queues.lock().expect("GDK queue handle table");
            queues.queues[&queue].ports[0]
        };
        assert_eq!(
            serialized_deadline(&state, state.clock.performance_count()),
            None,
            "empty queues: no deadline"
        );
        let push = |state: &ServicesState, ready_ticks: Option<u64>| {
            let mut queues = state.gdk_queues.lock().expect("GDK queue handle table");
            let owner = queues.queues[&queue].id;
            queues
                .pending
                .entry(port_handle)
                .or_default()
                .push_back(ScheduledCallback {
                    owner,
                    termination: false,
                    kind: CallbackKind::Standard,
                    ready_at: Instant::now(),
                    ready_ticks,
                    invoke_args: Some([0xbeef, 0, 0, 0]),
                    callback: GuestCallback {
                        entry: PROVIDER,
                        context: 0xbeef,
                        cancelled: false,
                    },
                });
        };
        // A `None`-ready item (completion/association submissions,
        // detached-hook submissions, ceiling requeues preserving
        // `None`) is due now, exactly as the pump selects it.
        let now = clock.performance_count.load(std::sync::atomic::Ordering::Relaxed);
        push(&state, None);
        assert_eq!(
            serialized_deadline(&state, now),
            Some(now),
            "ready_ticks: None must be due-now for idle()"
        );
        // A future-only queue reports that future tick; clearing the
        // queue reports no deadline again.
        {
            let mut queues = state.gdk_queues.lock().expect("GDK queue handle table");
            queues.pending.get_mut(&port_handle).unwrap().clear();
        }
        let future = now + 5 * TICKS_PER_MILLI;
        push(&state, Some(future));
        assert_eq!(serialized_deadline(&state, now), Some(future));
        {
            let mut queues = state.gdk_queues.lock().expect("GDK queue handle table");
            queues.pending.get_mut(&port_handle).unwrap().clear();
        }
        assert_eq!(serialized_deadline(&state, now), None);
        state.detach_scheduler(&mut memory, None);
    }

    #[test]
    fn threadpool_submit_at_ceiling_with_blocked_callbacks_eventually_delivers() {
        // (c) Ceiling-fill regression: fill the guest thread table
        // with Blocked callbacks, submit one more whose completion
        // a blocked callback waits on. The submission must queue
        // host-side with S_OK (never E_OUTOFMEMORY), `idle()` must
        // see a pump deadline while it is queued (even after its
        // ready tick degrades to the pump's own `None` requeue
        // shape), and once a slot frees the pump delivers it.
        use crate::services::threads::RunState;
        let (state, _clock, _registry, mut memory, queue, main_id, teb) =
            fixture(THREAD_POOL, MANUAL);
        let mut created = 0;
        loop {
            let handle = state
                .create_thread(
                    teb,
                    &mut memory,
                    &ThreadRequest {
                        stack: 0,
                        start: PROVIDER,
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
        assert_eq!(
            state
                .threads
                .lock()
                .expect("guest thread table")
                .threads
                .len(),
            MAX_THREADS
        );
        // Every filler callback is now Blocked waiting (the shape a
        // callback waiting on the submission below leaves behind).
        {
            let mut table = state.threads.lock().expect("guest thread table");
            for (id, thread) in table.threads.iter_mut() {
                if *id != main_id {
                    thread.run = RunState::Blocked(1);
                }
            }
        }

        let outcome = schedule_callback_plan(
            &state,
            teb,
            &mut memory,
            queue,
            0,
            PROVIDER,
            [0xabcd, 0, 0, 0],
            None,
            0,
            CallbackKind::Standard,
            guest_hresult(Err(995)),
        )
        .unwrap();
        assert!(
            matches!(&outcome, Ok(outcome) if outcome.immediate.is_none()),
            "over-ceiling submit with blocked callbacks must queue S_OK, not E_OUTOFMEMORY"
        );
        let port_handle = {
            let queues = state.gdk_queues.lock().expect("GDK queue handle table");
            queues.queues[&queue].ports[0]
        };
        // Degrade the queued item to the `ready_ticks: None` shape
        // the pump's ceiling requeue preserves, then prove the two
        // reachability halves: the pump keeps it queued Ok while the
        // table stays full of blocked threads, and `idle()`'s
        // deadline source still reports due-now work.
        {
            let mut queues = state.gdk_queues.lock().expect("GDK queue handle table");
            let pending = queues.pending.get_mut(&port_handle).expect("pending");
            assert_eq!(pending.len(), 1);
            pending[0].ready_ticks = None;
        }
        let now = state.clock.performance_count();
        assert_eq!(serialized_deadline(&state, now), Some(now));
        pump_serialized_callback(&state, teb, &mut memory).unwrap();
        {
            let queues = state.gdk_queues.lock().expect("GDK queue handle table");
            assert_eq!(queues.pending[&port_handle].len(), 1);
            assert!(queues.pool_workers.is_empty());
        }
        assert_eq!(serialized_deadline(&state, now), Some(now));

        // A slot frees (a blocked callback exits/times out): the next
        // pump turn delivers the queued submission.
        {
            let mut table = state.threads.lock().expect("guest thread table");
            let victim = *table
                .threads
                .keys()
                .find(|id| **id != main_id)
                .expect("a blocked filler thread");
            table.threads.remove(&victim);
            table.queue.retain(|id| *id != victim);
        }
        pump_serialized_callback(&state, teb, &mut memory).unwrap();
        let (worker_id, kind) = {
            let queues = state.gdk_queues.lock().expect("GDK queue handle table");
            assert_eq!(queues.pending[&port_handle].len(), 0);
            assert_eq!(queues.pool_workers.len(), 1);
            (queues.pool_workers[0].id, queues.pool_workers[0].kind)
        };
        assert_eq!(kind, CallbackKind::Standard);
        assert_eq!(
            worker_call(&state, worker_id),
            (PROVIDER, [0xabcd, 0, 0, 0])
        );
        state.detach_scheduler(&mut memory, None);
    }
}

/// Earliest tick at which the serialized/thread-pool pump can make
/// progress on host-queued GDK work, for the scheduler's `idle()`
/// path: while this returns `Some`, `idle()` must not declare
/// Deadlock merely because every guest thread is Blocked -- the
/// pump runs at every turn boundary (before `idle()` is reached)
/// and this deadline keeps the turns coming until due work is
/// delivered. An item with `ready_ticks: None` is due immediately,
/// exactly as `pump_serialized_callback` selects it
/// (`is_none_or(|deadline| deadline <= now)`): such items are
/// produced by `schedule_completion`/`schedule_association` and by
/// submissions made while no scheduler hooks are attached, and by
/// the pump's own ceiling requeue preserving an item's original
/// `None`. Ignoring them (the previous `filter_map`) let `idle()`
/// declare Deadlock with deliverable host-queued work still pending
/// whenever no other deadline existed. A serialized port with a
/// live worker (`serialized_dispatches`/an unfinished pool worker)
/// is excluded: its pending items cannot be delivered until that
/// worker's guest thread returns, and that thread's own
/// wake/deadline state governs progress -- reporting a deadline
/// here would spin `idle()` without ever making the port
/// deliverable. Manual ports are excluded likewise (only a guest
/// dispatch can deliver them).
pub(crate) fn serialized_deadline(state: &ServicesState, now: u64) -> Option<u64> {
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
                        .map(|item| item.ready_ticks.unwrap_or(now))
                        .min()
                })
            })
        })
        .min()
}
