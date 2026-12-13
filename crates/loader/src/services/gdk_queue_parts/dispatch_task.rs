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

    fn queues_owner_id(state: &Arc<ServicesState>, handle: u64) -> u64 {
        let queues = state.gdk_queues.lock().expect("GDK queue handle table");
        queues.queues[&handle].id
    }
}
