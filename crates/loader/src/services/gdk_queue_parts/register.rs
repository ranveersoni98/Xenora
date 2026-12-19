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
                    let mut queues =
                        terminate.gdk_queues.lock().expect("GDK queue handle table");
                    // Record the synchronous waiter: only it needs the pump
                    // to drain the queue's cancelled callbacks, because it
                    // cannot dispatch the ports itself while blocked here.
                    let owner = queues.queues.get(&args.rcx).map(|queue| queue.id);
                    if let Some(owner) = owner
                        && let Some(termination) = queues.terminations.get_mut(&owner)
                    {
                        termination.sync_waiters.insert(cpu.gs_base);
                    }
                    let complete = queues.termination_complete(args.rcx, now, now_ticks);
                    if complete
                        && let Some(owner) = owner
                        && let Some(termination) = queues.terminations.get_mut(&owner)
                    {
                        termination.sync_waiters.remove(&cpu.gs_base);
                    }
                    complete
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

#[cfg(test)]
mod lost_wakeup_register_tests {
    use super::*;
    use crate::cpu::CpuState;
    use crate::imports::Win64Args;
    use crate::memory::MemoryPermissions;
    use crate::services::{MockClock, register_standard_services};

    #[test]
    fn register_waiter_bumps_wake_generation() {
        let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
        let mut registry = ImportRegistry::new();
        register_standard_services(&mut registry, Arc::clone(&state));
        let mut memory = GuestMemory::new();
        memory
            .map_region(0x1000, 0x2000, MemoryPermissions::READ_WRITE)
            .unwrap();
        memory
            .map_region_with_data(0x3000, 0x1000, MemoryPermissions::READ_EXECUTE, &[0xc3])
            .unwrap();
        let main = CpuState::default();
        state.attach_scheduler(&main, &memory).unwrap();
        let mut cpu = CpuState::default();

        let handle = {
            let mut queues = state.gdk_queues.lock().expect("GDK queue handle table");
            queues
                .open(None, None, [MANUAL, MANUAL], 0x1000, &mut memory)
                .unwrap();
            memory.read_u64(0x1000).unwrap()
        };
        let event = crate::services::events::create_event_typed(&state, 0, 0, 0, 0, 0).unwrap();
        assert_ne!(event, 0);
        // Stack args: arg4 = callback entry (executable), arg5 = token output.
        memory.write_u64(0x1800 + 0x28, 0x3000).unwrap();
        memory.write_u64(0x1800 + 0x30, 0x1010).unwrap();

        let reg_waiter = registry
            .binding(MODULE, "XTaskQueueRegisterWaiter")
            .unwrap()
            .handler
            .clone();
        let generation = state.hooks.wake_generation();
        let result = reg_waiter(
            &Win64Args {
                rcx: handle,
                rdx: 0,
                r8: event,
                r9: 0x99,
                rsp: 0x1800,
            },
            &mut cpu,
            &mut memory,
        )
        .unwrap();
        assert_eq!(result, 0);
        assert_ne!(memory.read_u64(0x1010).unwrap(), 0);
        assert!(
            state.hooks.wake_generation() > generation,
            "XTaskQueueRegisterWaiter must signal (loss-free) so a parked dispatcher retries and materializes an already-signaled waiter"
        );
        state.detach_scheduler(&mut memory, None);
    }
}
