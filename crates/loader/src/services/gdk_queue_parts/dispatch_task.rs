struct DispatchTask {
    state: Arc<ServicesState>,
    owner: u64,
    port: u32,
    termination: bool,
    kind: CallbackKind,
    follow_up: VecDeque<(u64, [u64; 4])>,
    in_follow_up: bool,
}

impl CallbackTask for DispatchTask {
    fn resume(
        &mut self,
        result: u64,
        teb: u64,
        memory: &mut GuestMemory,
    ) -> Result<CallbackStep, ExitReason> {
        if self.in_follow_up {
            if let Some((entry, args)) = self.follow_up.pop_front() {
                return Ok(CallbackStep::Call { entry, args });
            }
            return Ok(CallbackStep::Return(1));
        }
        let now = Instant::now();
        let now_ticks = self
            .state
            .hooks
            .is_attached()
            .then(|| self.state.clock.performance_count());
        let changed = {
            let mut queues = self
                .state
                .gdk_queues
                .lock()
                .expect("GDK queue handle table");
            queues.callback_returned(
                ReadyCallback {
                    owner: self.owner,
                    port: self.port,
                    termination: self.termination,
                    kind: self.kind,
                    callback: GuestCallback {
                        entry: 0,
                        context: 0,
                        cancelled: false,
                    },
                    invoke_args: None,
                },
                now,
                now_ticks,
            )
        };
        if changed {
            self.state.gdk_queue_changed.notify_all();
            self.state.hooks.signal();
        }
        let run_block = match self.kind {
            CallbackKind::XAsyncRunWork { block } => Some((block, None)),
            CallbackKind::XAsyncScheduleWork { block, generation } => {
                Some((block, Some(generation)))
            }
            _ => None,
        };
        if let Some((block, generation)) = run_block {
            let hr = result & 0xffff_ffff;
            // Scheduled DoWork auto-completes on any terminal return
            // (reference model), generation-guarded like the pump paths.
            let applicable = generation.is_none_or(|generation| {
                super::xasync::scheduled_work_is_current(&self.state, block, generation)
            });
            if applicable && hr != 0x8000_000A {
                if let Some(outcome) =
                    super::xasync::complete_from_run(&self.state, teb, memory, block, hr)?
                {
                    for monitor in outcome.monitors {
                        self.follow_up.push_back(monitor);
                    }
                    if let Some((entry, args, _)) = outcome.immediate {
                        self.follow_up.push_back((entry, args));
                    }
                }
            }
        }
        if let Some((entry, args)) = self.follow_up.pop_front() {
            self.in_follow_up = true;
            return Ok(CallbackStep::Call { entry, args });
        }
        Ok(CallbackStep::Return(1))
    }
}

fn dispatch_start(
    state: &Arc<ServicesState>,
    args: &Win64Args,
    teb: u64,
    memory: &mut GuestMemory,
) -> Result<CallbackStart, ExitReason> {
    let timeout = args.r8 as u32;
    let scheduled = state
        .threads
        .lock()
        .expect("guest thread table")
        .id_of(teb)
        .is_some();
    let ready = if scheduled {
        dispatch_scheduled(state, args, teb, timeout, memory)?
    } else {
        dispatch_host(state, args, timeout, memory)?
    };
    let Some(ready) = ready else {
        return Ok(CallbackStart::Return(0));
    };
    if let CallbackKind::XAsyncScheduleWork { block, generation } = ready.kind {
        let current = super::xasync::scheduled_work_is_current(state, block, generation);
        if !current || ready.callback.cancelled {
            let now = Instant::now();
            let now_ticks = state
                .hooks
                .is_attached()
                .then(|| state.clock.performance_count());
            let changed = {
                let mut queues = state.gdk_queues.lock().expect("GDK queue handle table");
                queues.callback_returned(ready, now, now_ticks)
            };
            if changed {
                state.gdk_queue_changed.notify_all();
                state.hooks.signal();
            }
            if !current {
                // The operation that scheduled this DoWork is complete or its
                // block now serves a different call: drop the item without
                // invoking the provider on the wrong operation.
                return Ok(CallbackStart::Return(1));
            }
            // Termination cancelled the scheduled work: the provider's DoWork
            // does not run; the operation aborts through the completion path.
            return super::xasync::abort_provider_start(state, teb, memory, block, E_ABORT, 1);
        }
    }
    if let CallbackKind::XAsyncRunWork { block } = ready.kind
        && ready.callback.cancelled
    {
        let now = Instant::now();
        let now_ticks = state
            .hooks
            .is_attached()
            .then(|| state.clock.performance_count());
        let changed = {
            let mut queues = state.gdk_queues.lock().expect("GDK queue handle table");
            queues.callback_returned(ready, now, now_ticks)
        };
        if changed {
            state.gdk_queue_changed.notify_all();
            state.hooks.signal();
        }
        let outcome = super::xasync::complete_from_run(state, teb, memory, block, E_ABORT)?;
        return if let Some(outcome) = outcome {
            finish_submission(state, outcome, None, 1)
        } else {
            Ok(CallbackStart::Return(1))
        };
    }
    let args = ready.invoke_args.unwrap_or([
        ready.callback.context,
        u64::from(ready.callback.cancelled),
        0,
        0,
    ]);
    Ok(CallbackStart::Call {
        task: Box::new(DispatchTask {
            state: Arc::clone(state),
            owner: ready.owner,
            port: ready.port,
            termination: ready.termination,
            kind: ready.kind,
            follow_up: VecDeque::new(),
            in_follow_up: false,
        }),
        entry: ready.callback.entry,
        args,
    })
}

fn guest_hresult(result: Result<(), u32>) -> u64 {
    match result {
        Ok(()) => HResult::OK.guest_return(),
        Err(error) => HResult::from_win32(error).guest_return(),
    }
}

#[cfg(test)]
mod lost_wakeup_dispatch_task_tests {
    use super::*;
    use crate::cpu::CpuState;
    use crate::memory::MemoryPermissions;
    use crate::services::MockClock;

    #[test]
    fn terminated_callback_return_bumps_wake_generation() {
        let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
        let mut memory = GuestMemory::new();
        memory
            .map_region(0x1000, 0x1000, MemoryPermissions::READ_WRITE)
            .unwrap();
        let main = CpuState::default();
        state.attach_scheduler(&main, &memory).unwrap();

        let handle = {
            let mut queues = state.gdk_queues.lock().expect("GDK queue handle table");
            queues
                .open(None, None, [MANUAL, MANUAL], 0x1000, &mut memory)
                .unwrap();
            memory.read_u64(0x1000).unwrap()
        };
        let owner = queues_owner_id(&state, handle);
        {
            let mut queues = state.gdk_queues.lock().expect("GDK queue handle table");
            let (started, _) = queues
                .terminate(handle, 0xAA, 0x1800, Instant::now(), Some(0), None)
                .unwrap();
            assert!(started);
        }

        let generation = state.hooks.wake_generation();
        let mut task = DispatchTask {
            state: Arc::clone(&state),
            owner,
            port: 1,
            termination: true,
            kind: CallbackKind::Standard,
            follow_up: VecDeque::new(),
            in_follow_up: false,
        };
        assert!(matches!(
            task.resume(0, 0, &mut memory).unwrap(),
            CallbackStep::Return(1)
        ));
        assert!(
            state.hooks.wake_generation() > generation,
            "a termination callback return that completes the drain must signal (loss-free) so a parked Terminate waiter retries"
        );
        {
            let mut queues = state.gdk_queues.lock().expect("GDK queue handle table");
            assert!(queues.termination_complete(handle, Instant::now(), Some(0)));
        }
        state.detach_scheduler(&mut memory, None);
    }


    #[test]
    fn lost_wakeup_work_drain_releases_completion() {
        let state = Arc::new(ServicesState::new(
            Arc::new(MockClock::new(0))
        ));
        let mut memory = GuestMemory::new();

        memory.map_region(
            0x1000, 0x1000, MemoryPermissions::READ_WRITE
        ).unwrap();

        memory.map_region_with_data(
            0x3000, 0x1000,
            MemoryPermissions::READ_EXECUTE,
            &[0xc3]
        ).unwrap();

        let main = CpuState::default();
        state.attach_scheduler(&main, &memory).unwrap();

        let handle = {
            let mut queues = state.gdk_queues.lock().unwrap();

            queues.open(
                None, None, [MANUAL, MANUAL],
                0x1000, &mut memory
            ).unwrap();

            let handle = memory.read_u64(0x1000).unwrap();
            let queue = queues.queues[&handle];

            for port in 0..2 {
                queues.pending.entry(queue.ports[port])
                    .or_default()
                    .push_back(ScheduledCallback {
                        owner: queue.id,
                        termination: false,
                        kind: CallbackKind::Standard,
                        ready_at: Instant::now(),
                        ready_ticks: Some(0),
                        invoke_args: None,
                        callback: GuestCallback {
                            entry: 0x3000,
                            context: port as u64 + 1,
                            cancelled: false,
                        },
                    });
            }

            queues.terminate(
                handle, 0x33, 0x3000,
                Instant::now(), Some(0), None
            ).unwrap();

            handle
        };

        let args = |port| Win64Args {
            rcx: handle,
            rdx: port,
            r8: 0,
            r9: 0,
            rsp: 0x1800,
        };

        // Completion must not overtake unfinished work.
        assert!(matches!(
            dispatch_start(
                &state, &args(1), 0, &mut memory
            ).unwrap(),
            CallbackStart::Return(0)
        ));

        let CallbackStart::Call { mut task, .. } =
            dispatch_start(
                &state, &args(0), 0, &mut memory
            ).unwrap()
        else {
            panic!("work callback was not dispatched");
        };

        let generation = state.hooks.wake_generation();

        assert!(matches!(
            task.resume(0, 0, &mut memory).unwrap(),
            CallbackStep::Return(1)
        ));

        assert!(
            state.hooks.wake_generation() > generation,
            "work drain must notify completion waiters"
        );

        let CallbackStart::Call { mut task, .. } =
            dispatch_start(
                &state, &args(1), 0, &mut memory
            ).unwrap()
        else {
            panic!("completion callback was not released");
        };

        assert!(matches!(
            task.resume(0, 0, &mut memory).unwrap(),
            CallbackStep::Return(1)
        ));

        let CallbackStart::Call { mut task, .. } =
            dispatch_start(
                &state, &args(1), 0, &mut memory
            ).unwrap()
        else {
            panic!("termination callback was not released");
        };

        assert!(matches!(
            task.resume(0, 0, &mut memory).unwrap(),
            CallbackStep::Return(1)
        ));

        assert!(
            state.gdk_queues.lock().unwrap()
                .termination_complete(
                    handle, Instant::now(), Some(0)
                )
        );

        state.detach_scheduler(&mut memory, None);
    }


    #[test]
    fn lost_wakeup_pool_retirement_notifies_once() {
        let mut queues = QueueHandles::default();
        let mut memory = GuestMemory::new();

        memory.map_region(
            0x1000, 0x1000,
            MemoryPermissions::READ_WRITE
        ).unwrap();

        queues.open(
            None, None, [MANUAL, MANUAL],
            0x1000, &mut memory
        ).unwrap();

        let handle = memory.read_u64(0x1000).unwrap();
        let owner = queues.queues[&handle].id;

        let object = Arc::new(Mutex::new(
            Waitable::Thread {
                id: 7,
                exit_code: None,
            }
        ));

        queues.pool_workers.push(PoolWorker {
            id: 7,
            owner,
            port: 0,
            kind: CallbackKind::XAsyncRunWork {
                block: 0x1800,
            },
            object: Arc::clone(&object),
            finished: false,
        });

        let now = Instant::now();

        assert!(!queues.refresh_pool_workers(
            now, Some(0)
        ));

        *object.lock().unwrap() = Waitable::Thread {
            id: 7,
            exit_code: Some(0),
        };

        assert!(queues.refresh_pool_workers(
            now, Some(0)
        ));

        assert_eq!(
            queues.completed_run_results,
            vec![(0x1800, None, 0)]
        );

        assert!(!queues.refresh_pool_workers(
            now, Some(0)
        ));

        assert_eq!(
            queues.completed_run_results.len(), 1
        );
    }

    #[test]
    fn lost_wakeup_serialized_release_notifies() {
        let state = Arc::new(ServicesState::new(
            Arc::new(MockClock::new(0))
        ));
        let mut memory = GuestMemory::new();

        memory.map_region(
            0x1000, 0x1000,
            MemoryPermissions::READ_WRITE
        ).unwrap();

        let main = CpuState::default();
        state.attach_scheduler(&main, &memory).unwrap();

        let owner = {
            let mut queues = state.gdk_queues.lock().unwrap();

            queues.open(
                None, None,
                [SERIALIZED_THREAD_POOL, MANUAL],
                0x1000, &mut memory
            ).unwrap();

            let handle = memory.read_u64(0x1000).unwrap();
            let owner = queues.queues[&handle].id;

            queues.serialized_dispatches.insert((owner, 0));

            owner
        };

        let generation = state.hooks.wake_generation();

        let mut task = DispatchTask {
            state: Arc::clone(&state),
            owner,
            port: 0,
            termination: false,
            kind: CallbackKind::Standard,
            follow_up: VecDeque::new(),
            in_follow_up: false,
        };

        assert!(matches!(
            task.resume(0, 0, &mut memory).unwrap(),
            CallbackStep::Return(1)
        ));

        assert!(
            state.hooks.wake_generation() > generation,
            "serialized slot release must notify waiters"
        );

        assert!(
            !state.gdk_queues.lock().unwrap()
                .serialized_dispatches.contains(&(owner, 0))
        );

        state.detach_scheduler(&mut memory, None);
    }


    #[test]
    fn lost_wakeup_waiter_capacity_preserves_signal() {
        let mut queues = QueueHandles::default();
        let mut memory = GuestMemory::new();

        memory.map_region(
            0x1000, 0x1000,
            MemoryPermissions::READ_WRITE
        ).unwrap();

        memory.map_region_with_data(
            0x3000, 0x1000,
            MemoryPermissions::READ_EXECUTE,
            &[0xc3]
        ).unwrap();

        queues.open(
            None, None, [MANUAL, MANUAL],
            0x1000, &mut memory
        ).unwrap();

        let handle = memory.read_u64(0x1000).unwrap();
        let queue = queues.queues[&handle];
        let port = queue.ports[0];
        let now = Instant::now();

        // Leave exactly one available callback slot.
        for _ in 0..(MAX_CALLBACKS_PER_PORT - 1) {
            queues.pending.entry(port).or_default()
                .push_back(ScheduledCallback {
                    owner: queue.id,
                    termination: false,
                    kind: CallbackKind::Standard,
                    ready_at: now,
                    ready_ticks: Some(0),
                    invoke_args: None,
                    callback: GuestCallback {
                        entry: 0x3000,
                        context: 0,
                        cancelled: false,
                    },
                });
        }

        let events: Vec<_> = (0..2).map(|_| {
            Arc::new(Mutex::new(Waitable::Event {
                manual_reset: false,
                signaled: true,
                pending: 0,
                pulse_epoch: 0,
            }))
        }).collect();

        for (i, event) in events.iter().enumerate() {
            queues.register_waiter(
                handle, 0, Arc::clone(event),
                i as u64, 0x3000,
                0x1008 + i as u64 * 8,
                &mut memory
            ).unwrap();
        }

        assert!(queues.poll_waiters(
            None, 0, now, Some(0)
        ));

        assert_eq!(
            queues.pending[&port].len(),
            MAX_CALLBACKS_PER_PORT
        );

        assert!(queues.waiters[&queue.id][0].in_flight);
        assert!(!queues.waiters[&queue.id][1].in_flight);

        assert!(matches!(
            *events[1].lock().unwrap(),
            Waitable::Event { signaled: true, .. }
        ), "full queue must not consume a signal");

        // Release a slot: second waiter must now be admitted.
        queues.pending.get_mut(&port).unwrap().pop_front();

        assert!(queues.poll_waiters(
            None, 0, now, Some(0)
        ));

        assert!(queues.waiters[&queue.id][1].in_flight);

        assert!(matches!(
            *events[1].lock().unwrap(),
            Waitable::Event { signaled: false, .. }
        ));
    }


    #[test]
    fn lost_wakeup_uncounted_worker_preserves_drain() {
        for already_exited in [false, true] {
            let mut queues = QueueHandles::default();
            let mut memory = GuestMemory::new();

            memory.map_region(
                0x1000, 0x1000,
                MemoryPermissions::READ_WRITE
            ).unwrap();

            queues.open(
                None, None, [MANUAL, MANUAL],
                0x1000, &mut memory
            ).unwrap();

            let handle = memory.read_u64(0x1000).unwrap();
            let owner = queues.queues[&handle].id;

            let excluded = Arc::new(Mutex::new(
                Waitable::Thread {
                    id: 7,
                    exit_code: already_exited.then_some(0),
                }
            ));

            let counted = Arc::new(Mutex::new(
                Waitable::Thread {
                    id: 8,
                    exit_code: None,
                }
            ));

            for (id, object) in [
                (7, Arc::clone(&excluded)),
                (8, Arc::clone(&counted)),
            ] {
                queues.pool_workers.push(PoolWorker {
                    id,
                    owner,
                    port: 0,
                    kind: CallbackKind::Standard,
                    object,
                    finished: false,
                });
            }

            let now = Instant::now();

            let caller = if already_exited {
                Some(99)
            } else {
                Some(7)
            };

            let (_, workers) = queues.terminate(
                handle, 0, 0, now, Some(0), caller
            ).unwrap();

            assert_eq!(workers, vec![8]);

            assert_eq!(
                queues.terminations[&owner].work_remaining,
                1
            );

            *excluded.lock().unwrap() = Waitable::Thread {
                id: 7,
                exit_code: Some(0),
            };

            queues.refresh_pool_workers(now, Some(0));

            assert_eq!(
                queues.terminations[&owner].work_remaining,
                1,
                "uncounted worker must not decrement drain"
            );

            assert!(!queues.termination_complete(
                handle, now, Some(0)
            ));

            *counted.lock().unwrap() = Waitable::Thread {
                id: 8,
                exit_code: Some(0),
            };

            queues.refresh_pool_workers(now, Some(0));

            assert_eq!(
                queues.terminations[&owner].work_remaining,
                0
            );

            assert!(queues.termination_complete(
                handle, now, Some(0)
            ));
        }
    }

    fn queues_owner_id(state: &Arc<ServicesState>, handle: u64) -> u64 {
        let queues = state.gdk_queues.lock().expect("GDK queue handle table");
        queues.queues[&handle].id
    }
}
