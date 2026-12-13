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
            && let Some((entry, args, kind)) = outcome.immediate
        {
            let _ = spawn_pool_worker(state, parent_teb, memory, 0, 1, entry, args, kind)?;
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
            if current
                && let Some(outcome) =
                    super::xasync::complete_from_run(state, parent_teb, memory, block, E_ABORT)?
                && let Some((entry, args, kind)) = outcome.immediate
            {
                let _ = spawn_pool_worker(state, parent_teb, memory, 0, 1, entry, args, kind)?;
            }
            if current
                && let Some((entry, args)) =
                    super::xasync::provider_cleanup_call(state, memory, block)?
            {
                let _ = spawn_pool_worker(
                    state,
                    parent_teb,
                    memory,
                    0,
                    1,
                    entry,
                    args,
                    CallbackKind::Standard,
                )?;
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
