pub(super) fn register(registry: &mut ImportRegistry, state: &Arc<ServicesState>) {
    for (symbol, delayed) in [
        ("XTaskQueueSubmitCallback", false),
        ("XTaskQueueSubmitDelayedCallback", true),
    ] {
        let submit = Arc::clone(state);
        registry.register_callback_task(
            MODULE,
            symbol,
            ServiceStatus::Partial,
            move |args, teb, memory, _| {
                let (delay, context, entry) = if delayed {
                    let Ok(entry) = args.get(4, memory) else {
                        return Ok(CallbackStart::Return(guest_hresult(Err(
                            ERROR_INVALID_PARAMETER,
                        ))));
                    };
                    (args.r8 as u32, args.r9, entry)
                } else {
                    (0, args.r8, args.r9)
                };
                match schedule_callback_plan(
                    &submit,
                    teb,
                    memory,
                    args.rcx,
                    args.rdx as u32,
                    entry,
                    [context, 0, 0, 0],
                    None,
                    delay,
                    CallbackKind::Standard,
                    E_ABORT,
                )? {
                    Ok(outcome) => {
                        finish_submission(&submit, outcome, None, HResult::OK.guest_return())
                    }
                    Err(hr) => Ok(CallbackStart::Return(hr)),
                }
            },
        );
    }

    let register_monitor = Arc::clone(state);
    registry.register_with_status(
        MODULE,
        "XTaskQueueRegisterMonitor",
        ServiceStatus::Partial,
        move |args, _, memory| {
            let mut queues = register_monitor
                .gdk_queues
                .lock()
                .expect("GDK queue handle table");
            Ok(guest_hresult(queues.register_monitor(
                args.rcx, args.rdx, args.r8, args.r9, memory,
            )))
        },
    );

    let unregister_monitor = Arc::clone(state);
    registry.register_with_status(
        MODULE,
        "XTaskQueueUnregisterMonitor",
        ServiceStatus::Partial,
        move |args, _, _| {
            unregister_monitor
                .gdk_queues
                .lock()
                .expect("GDK queue handle table")
                .unregister_monitor(args.rcx, args.rdx);
            Ok(0)
        },
    );

    let register_waiter = Arc::clone(state);
    registry.register_with_status(
        MODULE,
        "XTaskQueueRegisterWaiter",
        ServiceStatus::Partial,
        move |args, _, memory| {
            let queue = args.rcx;
            let port = args.rdx as u32;
            let wait_handle = args.r8;
            let context = args.r9;
            let Ok(entry) = args.get(4, memory) else {
                return Ok(guest_hresult(Err(ERROR_INVALID_PARAMETER)));
            };
            let Ok(token_out) = args.get(5, memory) else {
                return Ok(guest_hresult(Err(ERROR_INVALID_PARAMETER)));
            };
            let waitable = {
                let objects = register_waiter.objects.lock().expect("guest object state");
                match super::events::waitable_for_handle(
                    objects.handles.get(&wait_handle),
                    wait_handle,
                ) {
                    Ok(waitable) => Arc::clone(waitable),
                    Err(err) => return Ok(guest_hresult(Err(err))),
                }
            };
            let result = {
                let mut queues = register_waiter
                    .gdk_queues
                    .lock()
                    .expect("GDK queue handle table");
                queues.register_waiter(queue, port, waitable, context, entry, token_out, memory)
            };
            match result {
                Ok(()) => {
                    register_waiter.gdk_queue_changed.notify_all();
                    register_waiter.hooks.signal();
                    Ok(HResult::OK.guest_return())
                }
                Err(hr) => Ok(hr),
            }
        },
    );

    let unregister_waiter = Arc::clone(state);
    registry.register_with_status(
        MODULE,
        "XTaskQueueUnregisterWaiter",
        ServiceStatus::Partial,
        move |args, _, _| {
            unregister_waiter
                .gdk_queues
                .lock()
                .expect("GDK queue handle table")
                .unregister_waiter(args.rcx, args.rdx);
            Ok(0)
        },
    );

    let is_empty = Arc::clone(state);
    registry.register_with_status(
        MODULE,
        "XTaskQueueIsEmpty",
        ServiceStatus::Partial,
        move |args, _, _| {
            let empty = is_empty
                .gdk_queues
                .lock()
                .expect("GDK queue handle table")
                .port_is_empty(args.rcx, args.rdx as u32);
            Ok(u64::from(empty == Some(true)))
        },
    );

    let set_time_sensitive = Arc::clone(state);
    registry.register_with_status(
        MODULE,
        "XThreadSetTimeSensitive",
        ServiceStatus::Partial,
        move |args, cpu, _| {
            let mut queues = set_time_sensitive
                .gdk_queues
                .lock()
                .expect("GDK queue handle table");
            if args.rcx & 0xff != 0 {
                queues.time_sensitive.insert(cpu.gs_base);
            } else {
                queues.time_sensitive.remove(&cpu.gs_base);
            }
            Ok(HResult::OK.guest_return())
        },
    );

    let is_time_sensitive = Arc::clone(state);
    registry.register_with_status(
        MODULE,
        "XThreadIsTimeSensitive",
        ServiceStatus::Partial,
        move |_, cpu, _| {
            let queues = is_time_sensitive
                .gdk_queues
                .lock()
                .expect("GDK queue handle table");
            Ok(u64::from(queues.time_sensitive.contains(&cpu.gs_base)))
        },
    );

    registry.register_with_status(
        MODULE,
        "XThreadAssertNotTimeSensitive",
        ServiceStatus::Partial,
        move |_, _, _| Ok(0),
    );
    // The process queue pair: one machine-wide slot the blockless XAsync
    // operations fall back to, exactly as the documentation describes the
    // arrangement. Set validates the handle is a live queue; Get answers
    // zero when nothing was set, as a null pointer answers there.
    let terminate = Arc::clone(state);
    registry.register_with_status(
        MODULE,
        "XTaskQueueTerminate",
        ServiceStatus::Partial,
        move |args, cpu, memory| {
            let wait = args.rdx as u8 != 0;
            let (context, entry) = (args.r8, args.r9);
            if entry != 0 && memory.fetch_instruction_byte(entry).is_err() {
                return Ok(guest_hresult(Err(ERROR_INVALID_PARAMETER)));
            }
            let now = Instant::now();
            let now_ticks = terminate
                .hooks
                .is_attached()
                .then(|| terminate.clock.performance_count());
            let caller_thread_id = terminate
                .threads
                .lock()
                .expect("guest thread table")
                .id_of(cpu.gs_base);
            let started = {
                let mut queues = terminate.gdk_queues.lock().expect("GDK queue handle table");
                queues.terminate(args.rcx, context, entry, now, now_ticks, caller_thread_id)
            };
            let (started, pool_worker_ids) = match started {
                Ok(started) => started,
                Err(error) => return Ok(guest_hresult(Err(error))),
            };
            if started {
                if !pool_worker_ids.is_empty() {
                    let mut table = terminate.threads.lock().expect("guest thread table");
                    for id in pool_worker_ids {
                        if let Some(thread) = table.threads.get_mut(&id)
                            && let Some(cpu) = &mut thread.cpu
                        {
                            cpu.set(Register::Rdx, 1);
                        }
                    }
                }
                terminate.gdk_queue_changed.notify_all();
                terminate.hooks.signal();
            }
            if !wait {
                return Ok(0);
            }
            if terminate.hooks.is_attached() {
                let complete = {
                    let now = Instant::now();
                    let now_ticks = terminate
                        .hooks
                        .is_attached()
                        .then(|| terminate.clock.performance_count());
                    terminate
                        .gdk_queues
                        .lock()
                        .expect("GDK queue handle table")
                        .termination_complete(args.rcx, now, now_ticks)
                };
                if complete {
                    clear_task_wait(&terminate, cpu.gs_base);
                    return Ok(0);
                }
                update_task_wait(&terminate, cpu.gs_base, None, None);
                return Err(ExitReason::GuestBlocked);
            }
            let mut queues = terminate.gdk_queues.lock().expect("GDK queue handle table");
            loop {
                let now = Instant::now();
                if queues.termination_complete(args.rcx, now, None) {
                    break;
                }
                queues = terminate
                    .gdk_queue_changed
                    .wait(queues)
                    .expect("GDK queue handle table");
            }
            Ok(0)
        },
    );
    let dispatch = Arc::clone(state);
    registry.register_callback_task(
        MODULE,
        "XTaskQueueDispatch",
        ServiceStatus::Partial,
        move |args, teb, memory, _| dispatch_start(&dispatch, args, teb, memory),
    );
}
