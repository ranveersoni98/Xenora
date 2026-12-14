#[cfg(test)]
mod phoenix_queue_completion_tests {
    use super::*;

    #[test]
    fn pending_worker_completion_results_survive_until_drain() {
        let mut queues = QueueHandles::default();
        queues.completed_run_results.push((0x1000, None, 0));
        queues.completed_run_results.push((0x2000, Some(7), 0x8000_4004));
        let results = std::mem::take(&mut queues.completed_run_results);
        assert_eq!(
            results,
            vec![(0x1000, None, 0), (0x2000, Some(7), 0x8000_4004)]
        );
        assert!(queues.completed_run_results.is_empty());
    }

    use crate::cpu::CpuState;
    use crate::import_table::ImportName;
    use crate::memory::MemoryPermissions;
    use crate::services::{MockClock, register_standard_services};

    #[test]
    fn composite_queue_preserves_source_port_modes() {
        let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
        let mut registry = ImportRegistry::new();
        register_standard_services(&mut registry, Arc::clone(&state));
        let mut memory = GuestMemory::new();
        memory
            .map_region(0x1000, 0x1000, MemoryPermissions::READ_WRITE)
            .unwrap();
        let mut cpu = CpuState::new(0x1000, 0x1800);
        let create = registry
            .binding(MODULE, "XTaskQueueCreate")
            .unwrap()
            .handler
            .clone();
        let get_port = registry
            .binding(MODULE, "XTaskQueueGetPort")
            .unwrap()
            .handler
            .clone();
        let composite = registry
            .binding(MODULE, "XTaskQueueCreateComposite")
            .unwrap()
            .handler
            .clone();
        let close = registry
            .binding(MODULE, "XTaskQueueCloseHandle")
            .unwrap()
            .handler
            .clone();

        // Queue 1: (IMMEDIATE, MANUAL), Queue 2: (MANUAL, IMMEDIATE)
        assert_eq!(
            create(
                &Win64Args {
                    rcx: u64::from(IMMEDIATE),
                    rdx: u64::from(MANUAL),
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
        let q1 = memory.read_u64(0x1000).unwrap();
        assert_eq!(
            create(
                &Win64Args {
                    rcx: u64::from(MANUAL),
                    rdx: u64::from(IMMEDIATE),
                    r8: 0x1008,
                    r9: 0,
                    rsp: 0x1800,
                },
                &mut cpu,
                &mut memory,
            )
            .unwrap(),
            0
        );
        let q2 = memory.read_u64(0x1008).unwrap();

        assert_eq!(
            get_port(
                &Win64Args {
                    rcx: q1,
                    rdx: 0,
                    r8: 0x1010,
                    r9: 0,
                    rsp: 0x1800,
                },
                &mut cpu,
                &mut memory,
            )
            .unwrap(),
            0
        );
        let p_imm = memory.read_u64(0x1010).unwrap();
        assert_eq!(
            get_port(
                &Win64Args {
                    rcx: q2,
                    rdx: 0,
                    r8: 0x1018,
                    r9: 0,
                    rsp: 0x1800,
                },
                &mut cpu,
                &mut memory,
            )
            .unwrap(),
            0
        );
        let p_man = memory.read_u64(0x1018).unwrap();

        assert_eq!(
            composite(
                &Win64Args {
                    rcx: p_imm,
                    rdx: p_man,
                    r8: 0x1020,
                    r9: 0,
                    rsp: 0x1800,
                },
                &mut cpu,
                &mut memory,
            )
            .unwrap(),
            0
        );
        let comp = memory.read_u64(0x1020).unwrap();
        assert_eq!(
            state.gdk_queues.lock().unwrap().queues[&comp].modes,
            [IMMEDIATE, MANUAL]
        );
        let _ = close(
            &Win64Args {
                rcx: q1,
                rdx: 0,
                r8: 0,
                r9: 0,
                rsp: 0x1800,
            },
            &mut cpu,
            &mut memory,
        );
        let _ = close(
            &Win64Args {
                rcx: q2,
                rdx: 0,
                r8: 0,
                r9: 0,
                rsp: 0x1800,
            },
            &mut cpu,
            &mut memory,
        );
        assert!(state.gdk_queues.lock().unwrap().contains(comp));
    }

    #[test]
    fn immediate_mode_and_monitors_and_waiters_and_time_sensitivity() {
        let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
        let mut registry = ImportRegistry::new();
        register_standard_services(&mut registry, Arc::clone(&state));
        let mut memory = GuestMemory::new();
        memory
            .map_region(0x1000, 0x1000, MemoryPermissions::READ_WRITE)
            .unwrap();
        memory
            .map_region_with_data(0x3000, 0x1000, MemoryPermissions::READ_EXECUTE, &[0xc3])
            .unwrap();
        let mut cpu = CpuState::new(0x1000, 0x1800);

        // Thread time sensitivity
        let set_ts = registry
            .binding(MODULE, "XThreadSetTimeSensitive")
            .unwrap()
            .handler
            .clone();
        let is_ts = registry
            .binding(MODULE, "XThreadIsTimeSensitive")
            .unwrap()
            .handler
            .clone();
        let assert_not_ts = registry
            .binding(MODULE, "XThreadAssertNotTimeSensitive")
            .unwrap()
            .handler
            .clone();
        let base_args = Win64Args {
            rcx: 0,
            rdx: 0,
            r8: 0,
            r9: 0,
            rsp: 0x1800,
        };
        assert_eq!(is_ts(&base_args, &mut cpu, &mut memory).unwrap(), 0);
        assert_eq!(
            set_ts(
                &Win64Args {
                    rcx: 1,
                    ..base_args
                },
                &mut cpu,
                &mut memory,
            )
            .unwrap(),
            0
        );
        assert_eq!(is_ts(&base_args, &mut cpu, &mut memory).unwrap(), 1);
        assert_eq!(
            set_ts(
                &Win64Args {
                    rcx: 0,
                    ..base_args
                },
                &mut cpu,
                &mut memory,
            )
            .unwrap(),
            0
        );
        assert_eq!(is_ts(&base_args, &mut cpu, &mut memory).unwrap(), 0);
        assert_eq!(assert_not_ts(&base_args, &mut cpu, &mut memory).unwrap(), 0);

        // Immediate mode + monitor registration
        let create = registry
            .binding(MODULE, "XTaskQueueCreate")
            .unwrap()
            .handler
            .clone();
        assert_eq!(
            create(
                &Win64Args {
                    rcx: u64::from(IMMEDIATE),
                    rdx: u64::from(MANUAL),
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
        let q = memory.read_u64(0x1000).unwrap();

        let reg_mon = registry
            .binding(MODULE, "XTaskQueueRegisterMonitor")
            .unwrap()
            .handler
            .clone();
        let unreg_mon = registry
            .binding(MODULE, "XTaskQueueUnregisterMonitor")
            .unwrap()
            .handler
            .clone();
        assert_eq!(
            reg_mon(
                &Win64Args {
                    rcx: q,
                    rdx: 0x55,
                    r8: 0x3000,
                    r9: 0x1008,
                    rsp: 0x1800,
                },
                &mut cpu,
                &mut memory,
            )
            .unwrap(),
            0
        );
        let mon_token = memory.read_u64(0x1008).unwrap();
        assert_ne!(mon_token, 0);

        // Submit to IMMEDIATE port 0: monitor fires first, then immediate callback
        let start = registry
            .start_callback_task(
                MODULE,
                &ImportName::Name("XTaskQueueSubmitCallback".into()),
                &Win64Args {
                    rcx: q,
                    rdx: 0,
                    r8: 0x77,
                    r9: 0x3000,
                    rsp: 0x1800,
                },
                0,
                &mut memory,
                0,
            )
            .unwrap();
        let CallbackStart::Call {
            mut task,
            entry,
            args,
        } = start
        else {
            panic!("expected monitor + immediate call chain");
        };
        assert_eq!(entry, 0x3000);
        assert_eq!(args, [0x55, q, 0, 0]);
        let CallbackStep::Call { entry, args } = task.resume(0, 0, &mut memory).unwrap() else {
            panic!("expected immediate callback after monitor");
        };
        assert_eq!(entry, 0x3000);
        assert_eq!(args, [0x77, 0, 0, 0]);
        assert!(matches!(
            task.resume(0, 0, &mut memory).unwrap(),
            CallbackStep::Return(0)
        ));

        // Unregister monitor and verify only immediate callback runs
        assert_eq!(
            unreg_mon(
                &Win64Args {
                    rcx: q,
                    rdx: mon_token,
                    ..base_args
                },
                &mut cpu,
                &mut memory,
            )
            .unwrap(),
            0
        );
        let start = registry
            .start_callback_task(
                MODULE,
                &ImportName::Name("XTaskQueueSubmitCallback".into()),
                &Win64Args {
                    rcx: q,
                    rdx: 0,
                    r8: 0x88,
                    r9: 0x3000,
                    rsp: 0x1800,
                },
                0,
                &mut memory,
                0,
            )
            .unwrap();
        let CallbackStart::Call {
            mut task,
            entry,
            args,
        } = start
        else {
            panic!("expected immediate callback");
        };
        assert_eq!(entry, 0x3000);
        assert_eq!(args, [0x88, 0, 0, 0]);
        assert!(matches!(
            task.resume(0, 0, &mut memory).unwrap(),
            CallbackStep::Return(0)
        ));

        // Waiter registration on MANUAL port 1 with auto-reset event
        let create_event = registry
            .binding("kernel32.dll", "CreateEventW")
            .unwrap()
            .handler
            .clone();
        let set_event = registry
            .binding("kernel32.dll", "SetEvent")
            .unwrap()
            .handler
            .clone();
        let ev = create_event(
            &Win64Args {
                rcx: 0,
                rdx: 0,
                r8: 0,
                r9: 0,
                rsp: 0x1800,
            },
            &mut cpu,
            &mut memory,
        )
        .unwrap();
        assert_ne!(ev, 0);

        let reg_waiter = registry
            .binding(MODULE, "XTaskQueueRegisterWaiter")
            .unwrap()
            .handler
            .clone();
        let unreg_waiter = registry
            .binding(MODULE, "XTaskQueueUnregisterWaiter")
            .unwrap()
            .handler
            .clone();
        memory.write_u64(0x1828, 0x3000).unwrap();
        memory.write_u64(0x1830, 0x1028).unwrap();
        assert_eq!(
            reg_waiter(
                &Win64Args {
                    rcx: q,
                    rdx: 1,
                    r8: ev,
                    r9: 0x99,
                    rsp: 0x1800,
                },
                &mut cpu,
                &mut memory,
            )
            .unwrap(),
            0
        );
        let waiter_token = memory.read_u64(0x1028).unwrap();
        assert_ne!(waiter_token, 0);

        // Unsignaled event -> dispatch returns 0
        assert!(matches!(
            registry
                .start_callback_task(
                    MODULE,
                    &ImportName::Name("XTaskQueueDispatch".into()),
                    &Win64Args {
                        rcx: q,
                        rdx: 1,
                        r8: 0,
                        r9: 0,
                        rsp: 0x1800,
                    },
                    0,
                    &mut memory,
                    0,
                )
                .unwrap(),
            CallbackStart::Return(0)
        ));

        // Signal event -> dispatch fires waiter once
        assert_eq!(
            set_event(
                &Win64Args {
                    rcx: ev,
                    ..base_args
                },
                &mut cpu,
                &mut memory,
            )
            .unwrap(),
            1
        );
        let CallbackStart::Call {
            mut task,
            entry,
            args,
        } = registry
            .start_callback_task(
                MODULE,
                &ImportName::Name("XTaskQueueDispatch".into()),
                &Win64Args {
                    rcx: q,
                    rdx: 1,
                    r8: 0,
                    r9: 0,
                    rsp: 0x1800,
                },
                0,
                &mut memory,
                0,
            )
            .unwrap()
        else {
            panic!("expected waiter callback on dispatch");
        };
        assert_eq!(entry, 0x3000);
        assert_eq!(args, [0x99, 0, 0, 0]);
        assert!(matches!(
            task.resume(0, 0, &mut memory).unwrap(),
            CallbackStep::Return(1)
        ));

        // Auto-reset consumed signal -> second dispatch returns 0
        assert!(matches!(
            registry
                .start_callback_task(
                    MODULE,
                    &ImportName::Name("XTaskQueueDispatch".into()),
                    &Win64Args {
                        rcx: q,
                        rdx: 1,
                        r8: 0,
                        r9: 0,
                        rsp: 0x1800,
                    },
                    0,
                    &mut memory,
                    0,
                )
                .unwrap(),
            CallbackStart::Return(0)
        ));

        // Unregister waiter, signal again -> dispatch returns 0
        assert_eq!(
            unreg_waiter(
                &Win64Args {
                    rcx: q,
                    rdx: waiter_token,
                    ..base_args
                },
                &mut cpu,
                &mut memory,
            )
            .unwrap(),
            0
        );
        assert_eq!(
            set_event(
                &Win64Args {
                    rcx: ev,
                    ..base_args
                },
                &mut cpu,
                &mut memory,
            )
            .unwrap(),
            1
        );
        assert!(matches!(
            registry
                .start_callback_task(
                    MODULE,
                    &ImportName::Name("XTaskQueueDispatch".into()),
                    &Win64Args {
                        rcx: q,
                        rdx: 1,
                        r8: 0,
                        r9: 0,
                        rsp: 0x1800,
                    },
                    0,
                    &mut memory,
                    0,
                )
                .unwrap(),
            CallbackStart::Return(0)
        ));
    }

    #[test]
    fn terminate_does_not_count_the_calling_pool_worker() {
        let mut queues = QueueHandles::default();
        let mut memory = GuestMemory::new();
        memory
            .map_region(0x1000, 0x1000, MemoryPermissions::READ_WRITE)
            .unwrap();
        queues
            .open(None, None, [MANUAL, MANUAL], 0x1000, &mut memory)
            .unwrap();
        let handle = memory.read_u64(0x1000).unwrap();
        let owner = queues.queues[&handle].id;
        queues.pool_workers.push(PoolWorker {
            id: 7,
            owner,
            port: 0,
            kind: CallbackKind::Standard,
            object: Arc::new(Mutex::new(Waitable::Thread {
                id: 7,
                exit_code: None,
            })),
            finished: false,
        });
        // The calling worker (id 7) terminates its own queue: it must not be
        // counted in the drain, or wait=true would wait on itself forever.
        let (started, cancelled) = queues
            .terminate(handle, 0, 0, Instant::now(), None, Some(7))
            .unwrap();
        assert!(started);
        assert!(cancelled.is_empty());
        assert_eq!(queues.terminations[&owner].work_remaining, 0);
        assert!(queues.termination_complete(handle, Instant::now(), None));

        // A different caller still waits for that worker.
        let mut queues = QueueHandles::default();
        let mut memory = GuestMemory::new();
        memory
            .map_region(0x1000, 0x1000, MemoryPermissions::READ_WRITE)
            .unwrap();
        queues
            .open(None, None, [MANUAL, MANUAL], 0x1000, &mut memory)
            .unwrap();
        let handle = memory.read_u64(0x1000).unwrap();
        let owner = queues.queues[&handle].id;
        queues.pool_workers.push(PoolWorker {
            id: 7,
            owner,
            port: 0,
            kind: CallbackKind::Standard,
            object: Arc::new(Mutex::new(Waitable::Thread {
                id: 7,
                exit_code: None,
            })),
            finished: false,
        });
        let (started, cancelled) = queues
            .terminate(handle, 0, 0, Instant::now(), None, Some(9))
            .unwrap();
        assert!(started);
        assert_eq!(cancelled, vec![7]);
        assert_eq!(queues.terminations[&owner].work_remaining, 1);
        assert!(!queues.termination_complete(handle, Instant::now(), None));
    }

    #[test]
    fn dispatch_on_non_manual_port_returns_false_without_waiting() {
        let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
        let mut registry = ImportRegistry::new();
        register_standard_services(&mut registry, Arc::clone(&state));
        let mut memory = GuestMemory::new();
        memory
            .map_region(0x1000, 0x1000, MemoryPermissions::READ_WRITE)
            .unwrap();
        memory
            .map_region_with_data(0x3000, 0x1000, MemoryPermissions::READ_EXECUTE, &[0xc3])
            .unwrap();
        let mut cpu = CpuState::new(0x1000, 0x1800);
        let create = registry
            .binding(MODULE, "XTaskQueueCreate")
            .unwrap()
            .handler
            .clone();
        assert_eq!(
            create(
                &Win64Args {
                    rcx: u64::from(IMMEDIATE),
                    rdx: u64::from(MANUAL),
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
        // An Immediate port is not guest-dispatchable: false at once, even
        // with an INFINITE timeout, instead of waiting or running inline.
        assert!(matches!(
            registry
                .start_callback_task(
                    MODULE,
                    &ImportName::Name("XTaskQueueDispatch".into()),
                    &Win64Args {
                        rcx: queue,
                        rdx: 0,
                        r8: u64::from(u32::MAX),
                        r9: 0,
                        rsp: 0x1800,
                    },
                    0,
                    &mut memory,
                    0,
                )
                .unwrap(),
            CallbackStart::Return(0)
        ));
    }

    /// Device-association delivery on a Manual completion queue (the
    /// Microsoft sample's ThreadPool-work/Manual-completion shape; work
    /// mode is irrelevant here and ThreadPool needs an attached
    /// scheduler in this harness): the callback is queued on
    /// the completion port at sign-in and reaches the guest only when
    /// the title dispatches that port, with `(context, change)` args and
    /// the record (device id, old user 0, new user local id 1) written
    /// into the registration buffer first.
    #[test]
    fn device_association_manual_completion_dispatch_delivers() {
        // Default fixture user (no host profile env in tests): local id 1.
        let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
        let mut registry = ImportRegistry::new();
        register_standard_services(&mut registry, Arc::clone(&state));
        let mut memory = GuestMemory::new();
        memory
            .map_region(0x1000, 0x1000, MemoryPermissions::READ_WRITE)
            .unwrap();
        memory
            .map_region_with_data(0x3000, 0x1000, MemoryPermissions::READ_EXECUTE, &[0xc3])
            .unwrap();
        let mut cpu = CpuState::new(0x1000, 0x1800);
        let call = |registry: &ImportRegistry,
                    name: &str,
                    rcx: u64,
                    rdx: u64,
                    r8: u64,
                    r9: u64,
                    cpu: &mut CpuState,
                    memory: &mut GuestMemory| {
            let handler = &registry.binding(MODULE, name).unwrap().handler;
            handler(
                &Win64Args {
                    rcx,
                    rdx,
                    r8,
                    r9,
                    rsp: 0x1800,
                },
                cpu,
                memory,
            )
        };

        // Queue (ThreadPool work, Manual completion), device noted
        // before any sign-in, association registered on that queue.
        assert_eq!(
            call(&registry, "XTaskQueueCreate", 0, 0, 0x1000, 0, &mut cpu, &mut memory).unwrap(),
            0
        );
        let queue = memory.read_u64(0x1000).unwrap();
        assert!(state
            .xusers
            .lock()
            .unwrap()
            .note_gamepad_device([7u8; 32])
            .is_empty());
        assert_eq!(
            call(
                &registry,
                "XUserRegisterForDeviceAssociationChanged",
                queue,
                0xabc,
                0x3000,
                0x1008,
                &mut cpu,
                &mut memory,
            )
            .unwrap(),
            0
        );
        let token = memory.read_u64(0x1008).unwrap();
        assert_ne!(token, 0);
        assert_eq!(
            state.gdk_queues.lock().unwrap().port_is_empty(queue, 1),
            Some(true)
        );

        // Sign-in: AddAsync completes on the process queue, AddResult
        // hands out the fixture user and announces the known device.
        let block = 0x1100;
        memory.write_u64(block, 0).unwrap();
        memory.write_u64(block + 16, 0x3000).unwrap();
        assert_eq!(
            call(&registry, "XUserAddAsync", 0, block, 0, 0, &mut cpu, &mut memory).unwrap(),
            0
        );
        assert_eq!(
            call(&registry, "XUserAddResult", block, 0x1200, 0, 0, &mut cpu, &mut memory)
                .unwrap(),
            0
        );
        assert_ne!(memory.read_u64(0x1200).unwrap(), 0);
        // Xenora semantics (departing from larp-hle never-fire): sign-in
        // announces the already-noted device, queuing exactly one
        // association delivery on the completion port.
        assert_eq!(
            state.gdk_queues.lock().unwrap().port_is_empty(queue, 1),
            Some(false)
        );

        // Dispatching the completion port delivers that callback (entry
        // is the registered callback, first arg its context); a second
        // dispatch finds nothing left.
        let start = registry
            .start_callback_task(
                MODULE,
                &ImportName::Name("XTaskQueueDispatch".into()),
                &Win64Args {
                    rcx: queue,
                    rdx: 1,
                    r8: 0,
                    r9: 0,
                    rsp: 0x1800,
                },
                0,
                &mut memory,
                0,
            )
            .unwrap();
        let CallbackStart::Call {
            mut task,
            entry,
            args,
        } = start
        else {
            panic!("expected association callback delivery on dispatch");
        };
        assert_eq!(entry, 0x3000);
        assert_eq!(args[0], 0xabc);
        // Dispatch may surface the guest callback as an additional Call
        // step before the task returns; drain to Return(0), requiring
        // every intermediate Call to target the registered callback.
        let mut step = task.resume(0, 0, &mut memory).unwrap();
        for _ in 0..4 {
            match step {
                // XTaskQueueDispatch returns BOOL: 1 when a callback ran.
                CallbackStep::Return(_) => break,
                CallbackStep::Call { entry, .. } => {
                    assert_eq!(entry, 0x3000);
                    step = task.resume(0, 0, &mut memory).unwrap();
                }
            }
        }
        assert_eq!(
            state.gdk_queues.lock().unwrap().port_is_empty(queue, 1),
            Some(true)
        );
        assert!(matches!(
            registry
                .start_callback_task(
                    MODULE,
                    &ImportName::Name("XTaskQueueDispatch".into()),
                    &Win64Args {
                        rcx: queue,
                        rdx: 1,
                        r8: 0,
                        r9: 0,
                        rsp: 0x1800,
                    },
                    0,
                    &mut memory,
                    0,
                )
                .unwrap(),
            CallbackStart::Return(0)
        ));
    }

    /// Unregistering a device-association registration cancels its
    /// still-pending delivery before the change buffer is released, so
    /// a later dispatch finds no callback (and no dangling record).
    #[test]
    fn device_association_unregister_cancels_pending_delivery() {
        let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
        let mut registry = ImportRegistry::new();
        register_standard_services(&mut registry, Arc::clone(&state));
        let mut memory = GuestMemory::new();
        memory
            .map_region(0x1000, 0x1000, MemoryPermissions::READ_WRITE)
            .unwrap();
        memory
            .map_region_with_data(0x3000, 0x1000, MemoryPermissions::READ_EXECUTE, &[0xc3])
            .unwrap();
        let mut cpu = CpuState::new(0x1000, 0x1800);
        let call = |registry: &ImportRegistry,
                    name: &str,
                    rcx: u64,
                    rdx: u64,
                    r8: u64,
                    r9: u64,
                    cpu: &mut CpuState,
                    memory: &mut GuestMemory| {
            let handler = &registry.binding(MODULE, name).unwrap().handler;
            handler(
                &Win64Args {
                    rcx,
                    rdx,
                    r8,
                    r9,
                    rsp: 0x1800,
                },
                cpu,
                memory,
            )
        };

        assert_eq!(
            call(&registry, "XTaskQueueCreate", 0, 0, 0x1000, 0, &mut cpu, &mut memory).unwrap(),
            0
        );
        let queue = memory.read_u64(0x1000).unwrap();
        assert!(state
            .xusers
            .lock()
            .unwrap()
            .note_gamepad_device([7u8; 32])
            .is_empty());
        assert_eq!(
            call(
                &registry,
                "XUserRegisterForDeviceAssociationChanged",
                queue,
                0xabc,
                0x3000,
                0x1008,
                &mut cpu,
                &mut memory,
            )
            .unwrap(),
            0
        );
        let token = memory.read_u64(0x1008).unwrap();
        let block = 0x1100;
        memory.write_u64(block, 0).unwrap();
        memory.write_u64(block + 16, 0x3000).unwrap();
        assert_eq!(
            call(&registry, "XUserAddAsync", 0, block, 0, 0, &mut cpu, &mut memory).unwrap(),
            0
        );
        assert_eq!(
            call(&registry, "XUserAddResult", block, 0x1200, 0, 0, &mut cpu, &mut memory)
                .unwrap(),
            0
        );
        // Sign-in announces the already-noted device: one delivery is
        // pending on the port before unregister cancels it.
        assert_eq!(
            state.gdk_queues.lock().unwrap().port_is_empty(queue, 1),
            Some(false)
        );

        assert_eq!(
            call(
                &registry,
                "XUserUnregisterForDeviceAssociationChanged",
                token,
                0,
                0,
                0,
                &mut cpu,
                &mut memory,
            )
            .unwrap(),
            1
        );
        assert_eq!(
            state.gdk_queues.lock().unwrap().port_is_empty(queue, 1),
            Some(true)
        );
        assert!(matches!(
            registry
                .start_callback_task(
                    MODULE,
                    &ImportName::Name("XTaskQueueDispatch".into()),
                    &Win64Args {
                        rcx: queue,
                        rdx: 1,
                        r8: 0,
                        r9: 0,
                        rsp: 0x1800,
                    },
                    0,
                    &mut memory,
                    0,
                )
                .unwrap(),
            CallbackStart::Return(0)
        ));
    }
}
