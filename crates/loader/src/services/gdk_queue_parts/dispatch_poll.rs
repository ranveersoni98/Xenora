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
/// Termination itself no longer depends on this delivery: the scheduler pump
/// drains the cancelled items (and the termination callback) internally, so
/// a guest blocked in Terminate(wait=true) cannot deadlock waiting for a
/// dispatch no thread will make. A dispatch that races the pump still
/// delivers a terminated item exactly once, under the same lock.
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
    // Only a Manual port is guest-dispatchable. ThreadPool, Serialized and
    // Immediate ports deliver on their own delivery paths (pool workers and
    // the serialized pump), so dispatch reports false at once instead of
    // running one of their callbacks on the dispatching thread, matching
    // the reference XTaskQueueDispatch mode check.
    //
    // A terminated queue is the exception: Terminate flips its Manual ports
    // to Serialized so the pump can drain them internally, and a guest
    // dispatch racing that drain may still take a cancelled item (exactly
    // once, under the queue lock) instead of reporting false while the
    // item sits queued. The serialized in-flight check below keeps a
    // dispatch from running a second item concurrently with the pump's.
    if queue.modes[selector as usize] != MANUAL && !queues.terminated.contains(&queue.id) {
        return Ok(DispatchPoll::Done);
    }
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
