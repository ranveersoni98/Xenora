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
            if let Err(err) = queues.submit(handle, port, callback) {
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
    if let Err(err) = spawn_pool_worker(state, teb, memory, owner, port, entry, args, kind)? {
        return Ok(Err(guest_hresult(Err(err))));
    }
    Ok(Ok(SubmissionOutcome {
        monitors,
        immediate: None,
    }))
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
