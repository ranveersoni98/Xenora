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

/// Queue a callback for pump (or guest dispatch) delivery without the
/// per-port pending cap `QueueHandles::submit` enforces. Used when a
/// ThreadPool submission cannot spawn a worker right now — the guest
/// thread table is at its ceiling — and when the pending queue itself
/// is at `MAX_CALLBACKS_PER_PORT`: the submission must not be dropped
/// or errored (a running callback may be blocked waiting for this one
/// to run), so it waits host-side and the pump delivers it when a
/// thread slot frees. The guest-thread ceiling itself is unchanged;
/// this only moves the wait from the submitting guest to the host
/// pending queue.
fn queue_callback_for_pump(
    queues: &mut QueueHandles,
    handle: u64,
    port: u32,
    mut callback: ScheduledCallback,
) -> Result<(), u32> {
    let queue = queues.queues.get(&handle).ok_or(ERROR_INVALID_HANDLE)?;
    callback.owner = queue.id;
    let port_handle = *queue
        .ports
        .get(port as usize)
        .ok_or(ERROR_INVALID_PARAMETER)?;
    let pending = queues.pending.entry(port_handle).or_default();
    let index = pending.partition_point(|item| match (item.ready_ticks, callback.ready_ticks) {
        (Some(item), Some(callback)) => item <= callback,
        _ => item.ready_at <= callback.ready_at,
    });
    pending.insert(index, callback);
    Ok(())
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

        // Scheduled provider work stays queued even on a ThreadPool port so
        // the pump can apply its generation/cancellation guard before any
        // worker thread reaches the provider entry.
        if mode == THREAD_POOL
            && delay_ms == 0
            && !matches!(kind, CallbackKind::XAsyncScheduleWork { .. })
        {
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
            // At the pending cap this queues host-side for later pump
            // delivery instead of erroring: an error here would drop a
            // submission a blocked callback may be waiting on.
            if let Err(err) = queue_callback_for_pump(&mut queues, handle, port, callback) {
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
    match spawn_pool_worker(state, teb, memory, owner, port, entry, args, kind)? {
        Ok(()) => Ok(Ok(SubmissionOutcome {
            monitors,
            immediate: None,
        })),
        Err(err) if err == ERROR_OUTOFMEMORY => {
            // Grow-on-block within the fixed guest-thread table: every
            // running worker holds a thread, so a callback blocked on a
            // further queued callback can exhaust the table. Queue this
            // submission for the pump to spawn when a slot frees and
            // still answer success, instead of losing the callback to
            // ERROR_OUTOFMEMORY. Monitors keep their submission-time
            // delivery through the returned outcome, exactly as on the
            // queued path above.
            let callback = ScheduledCallback {
                owner: 0,
                termination: false,
                kind,
                ready_at: Instant::now(),
                ready_ticks: Some(state.clock.performance_count()),
                invoke_args,
                callback: GuestCallback {
                    entry,
                    context: if invoke_args.is_none() { args[0] } else { 0 },
                    cancelled: false,
                },
            };
            let queued = {
                let mut queues = state.gdk_queues.lock().expect("GDK queue handle table");
                queue_callback_for_pump(&mut queues, handle, port, callback)
            };
            if let Err(queue_err) = queued {
                return Ok(Err(guest_hresult(Err(queue_err))));
            }
            state.gdk_queue_changed.notify_all();
            state.hooks.signal();
            Ok(Ok(SubmissionOutcome {
                monitors,
                immediate: None,
            }))
        }
        Err(err) => Ok(Err(guest_hresult(Err(err)))),
    }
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
    let kind = CallbackKind::XAsyncCompletion;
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
