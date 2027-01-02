    #[test]
    fn lxxxiii_mode2_records_both_version_words_without_truncation() {
        let (_state, registry, private, mut memory) = setup();
        // Arbitrary authored values; no title-specific version constants.
        let gdk = 0x1234_5678_0000_0009u64;
        let services = 0xabcd_ef01_0000_000au64;
        assert_eq!(split_version_words(gdk), (9, 0x1234_5678));
        assert_eq!(split_version_words(services), (10, 0xabcd_ef01));
        for (name, flags, options, expected) in [
            ("InitializeApiImpl", 0, 0, E_INVALIDARG),
            ("InitializeApiImplEx2", 0, 0, E_INVALIDARG),
            ("InitializeApiImplEx2", 0x12, 0, E_INVALIDARG),
            ("InitializeApiImplEx2", 0x1_0000_0002, 0, E_INVALIDARG),
            ("InitializeApiImplEx2", 3, 0, ERROR_NOT_SUPPORTED),
            ("InitializeApiImplEx2", 2, 0xdead_0000, ERROR_NOT_SUPPORTED),
        ] {
            assert_eq!(
                call(
                    &registry,
                    &mut memory,
                    name,
                    [gdk, services, flags, options]
                ),
                expected
            );
            assert_eq!(private.inner.lock().unwrap().refs, 0);
            assert!(private.inner.lock().unwrap().request.is_none());
        }
        assert_eq!(
            call(
                &registry,
                &mut memory,
                "InitializeApiImplEx2",
                [gdk, services, 2, 0]
            ),
            S_OK
        );
        {
            let inner = private.inner.lock().unwrap();
            assert_eq!(inner.refs, 1);
            assert_eq!(
                inner.request,
                Some(InitRequest {
                    generation: 2,
                    gdk,
                    services,
                    mode: Some(2),
                    options: false,
                })
            );
        }
        assert_eq!(
            call(&registry, &mut memory, "UninitializeApiImpl", [0; 4]),
            S_OK
        );
        assert_eq!(private.inner.lock().unwrap().refs, 0);
    }

    #[test]
    fn ex2_default_options_payload_is_accepted_and_recorded() {
        let (_state, registry, private, mut memory) = setup();
        // The documented default payload shape (authored contract): words
        // 1, 0 and a zero qword at offsets 0, 4 and 8.
        memory.write_u32(0x10080, 1).unwrap();
        memory.write_u32(0x10084, 0).unwrap();
        memory.write_u64(0x10088, 0).unwrap();
        let gdk = 0x1234_5678_0000_0009u64;
        let services = 0xabcd_ef01_0000_000au64;
        assert_eq!(
            call(
                &registry,
                &mut memory,
                "InitializeApiImplEx2",
                [gdk, services, 2, 0x10080]
            ),
            S_OK
        );
        {
            let inner = private.inner.lock().unwrap();
            assert_eq!(inner.refs, 1);
            assert_eq!(
                inner.request,
                Some(InitRequest {
                    generation: 2,
                    gdk,
                    services,
                    mode: Some(2),
                    options: true,
                })
            );
        }
        // Mode 0 with checked 32-bit versions admits the same payload.
        assert_eq!(
            call(
                &registry,
                &mut memory,
                "InitializeApiImplEx2",
                [10002, 7901, 0, 0x10080]
            ),
            S_OK
        );
        assert_eq!(private.inner.lock().unwrap().refs, 2);
        assert_eq!(
            call(&registry, &mut memory, "UninitializeApiImpl", [0; 4]),
            S_OK
        );
        assert_eq!(
            call(&registry, &mut memory, "UninitializeApiImpl", [0; 4]),
            S_OK
        );
        assert_eq!(private.inner.lock().unwrap().refs, 0);
    }

    #[test]
    fn ex2_nondefault_options_payloads_are_refused_without_faulting() {
        let (_state, registry, private, mut memory) = setup();
        fn write_payload(memory: &mut GuestMemory, at: u64, w0: u32, w1: u32, w2: u64) {
            memory.write_u32(at, w0).unwrap();
            memory.write_u32(at + 4, w1).unwrap();
            memory.write_u64(at + 8, w2).unwrap();
        }
        for (w0, w1, w2) in [
            (0, 0, 0),
            (2, 0, 0),
            (1, 1, 0),
            (1, 0, 1),
            (u32::MAX, u32::MAX, u64::MAX),
        ] {
            write_payload(&mut memory, 0x10080, w0, w1, w2);
            assert_eq!(
                call(
                    &registry,
                    &mut memory,
                    "InitializeApiImplEx2",
                    [10002, 7901, 2, 0x10080]
                ),
                ERROR_NOT_SUPPORTED,
                "payload {w0:#x} {w1:#x} {w2:#x}"
            );
            let inner = private.inner.lock().unwrap();
            assert_eq!(inner.refs, 0);
            assert!(inner.request.is_none());
        }
        // A payload truncated by the end of the mapped region (0x12000):
        // the third word is unreadable, so the shape is not the default.
        write_payload(&mut memory, 0x11ff0, 1, 0, 0);
        memory.write_u32(0x11ff8, 1).unwrap();
        memory.write_u32(0x11ffc, 0).unwrap();
        assert_eq!(
            call(
                &registry,
                &mut memory,
                "InitializeApiImplEx2",
                [10002, 7901, 2, 0x11ff8]
            ),
            ERROR_NOT_SUPPORTED
        );
        // An entirely unreadable options pointer is refused, not faulted.
        assert_eq!(
            call(
                &registry,
                &mut memory,
                "InitializeApiImplEx2",
                [10002, 7901, 2, 0xdead_0000]
            ),
            ERROR_NOT_SUPPORTED
        );
        let inner = private.inner.lock().unwrap();
        assert_eq!(inner.refs, 0);
        assert!(inner.request.is_none());
    }

    #[test]
    fn init_rejection_sampling_emits_first_then_every_1024th() {
        let mut inner = Inner::default();
        let key: InitRejectionKey = (2, 10002, 7901, 3, 0, ERROR_NOT_SUPPORTED, None, None, None);
        let mut emitted = Vec::new();
        for occurrence in 1..=2049 {
            assert_eq!(inner.record_init_rejection(key), occurrence);
            if init_rejection_sampled(occurrence) {
                emitted.push(occurrence);
            }
        }
        assert_eq!(emitted, vec![1, 1024, 2048]);
        // A different payload behind the options pointer is a new first
        // occurrence, with its own count.
        let other: InitRejectionKey = (
            2,
            10002,
            7901,
            2,
            0x10080,
            ERROR_NOT_SUPPORTED,
            Some(2),
            Some(0),
            Some(0),
        );
        assert_eq!(inner.record_init_rejection(other), 1);
        assert!(init_rejection_sampled(1));
    }

    #[test]
    fn guid_trace_bytes_are_two_digit_hex() {
        // The searchable byte-list form captured runs are grepped by.
        assert_eq!(
            format_guid_bytes(&THREADING_CLASS),
            "[cb, 7d, 3b, 07, cf, 1f, 30, 40, 94, be, e3, c9, eb, 62, 34, 28]"
        );
        assert_eq!(
            format_guid_bytes(&IID_UNKNOWN),
            "[00, 00, 00, 00, 00, 00, 00, 00, c0, 00, 00, 00, 00, 00, 00, 46]"
        );
    }

    #[test]
    fn query_probe_recording_counts_each_exact_pair_separately() {
        // Sampling is once per exact (class, iid, outcome) pair: the same
        // pair counts up, a different iid or outcome starts at one again.
        let mut inner = Inner::default();
        assert_eq!(inner.record_query_probe(THREADING_CLASS, IID_UNKNOWN, 1), 1);
        assert_eq!(inner.record_query_probe(THREADING_CLASS, IID_UNKNOWN, 1), 2);
        assert_eq!(inner.record_query_probe(THREADING_CLASS, [1; 16], 1), 1);
        assert_eq!(inner.record_query_probe(THREADING_CLASS, IID_UNKNOWN, 0), 1);
    }

    #[test]
    fn initialization_is_refcounted_and_records_the_measured_pair() {
        let (_state, registry, private, mut memory) = setup();
        assert_eq!(
            call(
                &registry,
                &mut memory,
                "InitializeApiImpl",
                [10002, 7901, 0, 0]
            ),
            S_OK
        );
        assert_eq!(
            call(
                &registry,
                &mut memory,
                "InitializeApiImplEx",
                [10002, 7901, 2, 0]
            ),
            S_OK
        );
        assert_eq!(
            call(
                &registry,
                &mut memory,
                "InitializeApiImplEx2",
                [10002, 7901, 2, 0]
            ),
            S_OK
        );
        {
            let inner = private.inner.lock().unwrap();
            assert_eq!(inner.refs, 3);
            assert_eq!(
                inner.request,
                Some(InitRequest {
                    generation: 0,
                    gdk: 10002,
                    services: 7901,
                    mode: None,
                    options: false,
                })
            );
        }
        // A version wider than the measured 32-bit word is refused, not
        // truncated.
        assert_eq!(
            call(
                &registry,
                &mut memory,
                "InitializeApiImpl",
                [u64::from(u32::MAX) + 1, 7901, 0, 0]
            ),
            E_INVALIDARG
        );
        assert_eq!(private.inner.lock().unwrap().refs, 3);
        for expected in [2, 1, 0] {
            assert_eq!(
                call(&registry, &mut memory, "UninitializeApiImpl", [0; 4]),
                S_OK
            );
            assert_eq!(private.inner.lock().unwrap().refs, expected);
        }
        // The measured ABI answers S_OK even when nothing was initialized.
        assert_eq!(
            call(&registry, &mut memory, "UninitializeApiImpl", [0; 4]),
            S_OK
        );
    }

    #[test]
    fn query_api_impl_at_the_threading_object_limit_refuses_instead_of_trapping() {
        let (_state, registry, _private, mut memory) = setup();
        assert_eq!(
            call(
                &registry,
                &mut memory,
                "InitializeApiImplEx2",
                [10002, 7901, 2, 0]
            ),
            S_OK
        );
        memory.write_bytes(0x10000, &THREADING_CLASS).unwrap();
        memory.write_bytes(0x10010, &THREADING_CLASS).unwrap();
        for _ in 0..OBJECT_LIMIT {
            memory.write_u64(0x10020, u64::MAX).unwrap();
            assert_eq!(
                call(
                    &registry,
                    &mut memory,
                    "QueryApiImpl",
                    [0x10000, 0x10010, 0x10020, 0]
                ),
                S_OK
            );
            assert_ne!(memory.read_u64(0x10020).unwrap(), 0);
        }
        // The next query is a plain refusal with a zeroed output, never
        // a guest trap (the heap-map failures take the same `None` path).
        memory.write_u64(0x10020, u64::MAX).unwrap();
        assert_eq!(
            call(
                &registry,
                &mut memory,
                "QueryApiImpl",
                [0x10000, 0x10010, 0x10020, 0]
            ),
            ERROR_NOT_SUPPORTED
        );
        assert_eq!(memory.read_u64(0x10020).unwrap(), 0);
    }

    #[test]
    fn query_api_impl_refuses_null_and_unknown_identity() {
        let (_state, registry, private, mut memory) = setup();
        assert_eq!(
            call(
                &registry,
                &mut memory,
                "QueryApiImpl",
                [0x10000, 0x10010, 0, 0]
            ),
            ERROR_NOT_SUPPORTED
        );
        assert_eq!(
            call(&registry, &mut memory, "QueryApiImpl", [0, 0, 0x10020, 0]),
            ERROR_NOT_SUPPORTED
        );
        memory.write_u64(0x10020, u64::MAX).unwrap();
        assert_eq!(
            call(&registry, &mut memory, "QueryApiImpl", [0, 0, 0x10020, 0]),
            ERROR_NOT_SUPPORTED
        );
        assert_eq!(memory.read_u64(0x10020).unwrap(), 0);

        // An unreadable output pointer faults; it is never silently dropped.
        let mut cpu = CpuState::new(0x1000, 0x8000);
        let handler = registry
            .binding(DLL, "QueryApiImpl")
            .unwrap()
            .handler
            .clone();
        let error = handler(
            &Win64Args {
                rcx: 0x10000,
                rdx: 0x10010,
                r8: 0x9000_0000,
                r9: 0,
                rsp: 0x8000,
            },
            &mut cpu,
            &mut memory,
        )
        .unwrap_err();
        assert!(matches!(error, ExitReason::MemoryFault(_)));

        // An uninitialized session has no interface to hand out.
        assert_eq!(private.inner.lock().unwrap().refs, 0);
        assert_eq!(private.inner.lock().unwrap().objects.len(), 0);

        // Unknown class, then the served class with a foreign interface id.
        memory.write_bytes(0x10000, &[0x5a; 16]).unwrap();
        assert_eq!(
            call(
                &registry,
                &mut memory,
                "QueryApiImpl",
                [0x10000, 0x10010, 0x10020, 0]
            ),
            ERROR_NOT_SUPPORTED
        );
        memory.write_bytes(0x10000, &THREADING_CLASS).unwrap();
        memory.write_bytes(0x10010, &[0x5a; 16]).unwrap();
        assert_eq!(
            call(
                &registry,
                &mut memory,
                "QueryApiImpl",
                [0x10000, 0x10010, 0x10020, 0]
            ),
            E_NOINTERFACE
        );
        assert_eq!(memory.read_u64(0x10020).unwrap(), 0);
        assert_eq!(private.inner.lock().unwrap().objects.len(), 0);
    }

    #[test]
    fn repeated_queries_share_the_vtable_but_create_distinct_objects() {
        let (_state, registry, _private, mut memory) = setup();
        let first = acquire(&registry, &mut memory);
        let second = acquire(&registry, &mut memory);
        assert_ne!(first, second);
        let vtable = memory.read_u64(first).unwrap();
        assert_ne!(vtable, 0);
        assert_eq!(memory.read_u64(second).unwrap(), vtable);
        assert_eq!(memory.read_u32(first + 8).unwrap(), 1);
        assert_eq!(memory.read_u32(second + 8).unwrap(), 1);
        let serial = memory.read_u32(first + 12).unwrap();
        assert_eq!(memory.read_u32(second + 12).unwrap(), serial.wrapping_add(1));
    }

    #[test]
    fn threading_object_has_the_declared_vtable_and_refcounts() {
        let (_state, registry, private, mut memory) = setup();
        let object = acquire(&registry, &mut memory);
        let vtable = memory.read_u64(object).unwrap();
        for slot in 0..THREADING_VTABLE_SLOTS {
            assert_ne!(
                memory.read_u64(vtable + slot as u64 * 8).unwrap(),
                0,
                "slot {slot}"
            );
        }
        assert_eq!(memory.read_u32(object + 8).unwrap(), 1);
        assert_eq!(
            call(&registry, &mut memory, "DllCanUnloadNow", [0; 4]),
            S_FALSE
        );
        // QueryInterface for the class id and for IUnknown returns the same
        // object; a foreign interface id is refused.
        memory.write_bytes(0x10030, &THREADING_CLASS).unwrap();
        memory.write_bytes(0x10040, &IID_UNKNOWN).unwrap();
        memory.write_u64(0x10050, 0).unwrap();
        let mut cpu = CpuState::new(0x1000, 0x8000);
        let query = registry
            .binding(SLOTS, "QueryInterface")
            .unwrap()
            .handler
            .clone();
        for iid in [0x10030, 0x10040] {
            assert_eq!(
                query(
                    &Win64Args {
                        rcx: object,
                        rdx: iid,
                        r8: 0x10050,
                        r9: 0,
                        rsp: 0x8000
                    },
                    &mut cpu,
                    &mut memory
                )
                .unwrap(),
                S_OK
            );
            assert_eq!(memory.read_u64(0x10050).unwrap(), object);
        }
        assert_eq!(memory.read_u32(object + 8).unwrap(), 3);
        memory.write_bytes(0x10030, &[0x11; 16]).unwrap();
        assert_eq!(
            query(
                &Win64Args {
                    rcx: object,
                    rdx: 0x10030,
                    r8: 0x10050,
                    r9: 0,
                    rsp: 0x8000
                },
                &mut cpu,
                &mut memory
            )
            .unwrap(),
            E_NOINTERFACE
        );
        let release = registry.binding(SLOTS, "Release").unwrap().handler.clone();
        for expected in [2, 1, 0] {
            assert_eq!(
                release(
                    &Win64Args {
                        rcx: object,
                        rdx: 0,
                        r8: 0,
                        r9: 0,
                        rsp: 0x8000
                    },
                    &mut cpu,
                    &mut memory
                )
                .unwrap(),
                expected
            );
        }
        assert_eq!(private.inner.lock().unwrap().objects.len(), 0);
        // One initialization is still held, so the module is not unloadable.
        assert_eq!(
            call(&registry, &mut memory, "DllCanUnloadNow", [0; 4]),
            S_FALSE
        );
        assert_eq!(
            call(&registry, &mut memory, "UninitializeApiImpl", [0; 4]),
            S_OK
        );
        assert_eq!(
            call(&registry, &mut memory, "DllCanUnloadNow", [0; 4]),
            S_OK
        );
    }

    #[test]
    fn interface_slot_rejects_an_object_it_does_not_own() {
        let (_state, registry, _private, mut memory) = setup();
        let object = acquire(&registry, &mut memory);
        let vtable = memory.read_u64(object).unwrap();
        let create = memory.read_u64(vtable + 12 * 8).unwrap();

        let mut cpu = CpuState::new(0x1000, 0x8000);
        cpu.set(Register::Rsp, 0x10100);
        memory.write_u64(0x10100, RETURN).unwrap();
        cpu.set(Register::Rcx, object + 0x100);
        cpu.set(Register::Rdx, 0);
        cpu.set(Register::R8, 0);
        cpu.set(Register::R9, 0x10080);
        registry.dispatch(create, &mut cpu, &mut memory).unwrap();
        assert_eq!(cpu.get(Register::Rax), E_INVALIDARG);
        assert_eq!(cpu.rip, RETURN);
        assert_eq!(memory.read_u64(0x10080).unwrap(), 0);
    }

    #[test]
    fn short_argument_list_faults_instead_of_zero_filling() {
        let (_state, registry, _private, mut memory) = setup();
        let object = acquire(&registry, &mut memory);
        let vtable = memory.read_u64(object).unwrap();
        // Slot 18 (XTaskQueueSubmitCallback) takes four arguments after
        // `this`, so its callback pointer arrives on the stack. Put the
        // return address in the last mapped slot so that stack argument is
        // unmapped.
        let submit = memory.read_u64(vtable + 18 * 8).unwrap();
        let mut cpu = CpuState::new(0x1000, 0x8000);
        cpu.set(Register::Rsp, 0x11FF8);
        memory.write_u64(0x11FE0, RETURN).unwrap();
        cpu.set(Register::Rcx, object);
        cpu.set(Register::Rdx, 0);
        cpu.set(Register::R8, 0);
        cpu.set(Register::R9, 0);
        let error = registry
            .dispatch(submit, &mut cpu, &mut memory)
            .unwrap_err();
        assert!(
            matches!(error, ExitReason::MemoryFault(_)),
            "expected a fault, got {error:?}"
        );
    }

    #[test]
    fn task_queue_is_empty_reads_live_queue_state() {
        let (_state, registry, _private, mut memory) = setup();
        memory
            .map_region(0x1000, 0x1000, MemoryPermissions::READ_WRITE_EXECUTE)
            .unwrap();
        memory.write_bytes(0x1000, &[0xc3]).unwrap();
        let object = acquire(&registry, &mut memory);
        let vtable = memory.read_u64(object).unwrap();
        let mut cpu = CpuState::new(0x1000, 0x8000);
        cpu.set(Register::Rsp, 0x10100);
        memory.write_u64(0x10100, RETURN).unwrap();

        // XTaskQueueCreate(MANUAL, MANUAL, &queue).
        let create = memory.read_u64(vtable + 12 * 8).unwrap();
        cpu.set(Register::Rcx, object);
        cpu.set(Register::Rdx, 0);
        cpu.set(Register::R8, 0);
        cpu.set(Register::R9, 0x10080);
        registry.dispatch(create, &mut cpu, &mut memory).unwrap();
        assert_eq!(cpu.get(Register::Rax), S_OK);
        let queue = memory.read_u64(0x10080).unwrap();
        assert_ne!(queue, 0);

        let is_empty = memory.read_u64(vtable + 28 * 8).unwrap();
        let empty = |cpu: &mut CpuState, memory: &mut GuestMemory| {
            cpu.set(Register::Rsp, 0x10100);
            cpu.set(Register::Rcx, object);
            cpu.set(Register::Rdx, queue);
            cpu.set(Register::R8, 0);
            cpu.set(Register::R9, 0);
            registry.dispatch(is_empty, cpu, memory).unwrap();
            cpu.get(Register::Rax)
        };
        assert_eq!(empty(&mut cpu, &mut memory), 1);

        // XTaskQueueSubmitCallback(queue, MANUAL, 0, stub) makes it non-empty.
        let submit = memory.read_u64(vtable + 18 * 8).unwrap();
        cpu.set(Register::Rsp, 0x10100);
        cpu.set(Register::Rcx, object);
        cpu.set(Register::Rdx, queue);
        cpu.set(Register::R8, 0);
        cpu.set(Register::R9, 0);
        memory.write_u64(0x10128, 0x1000).unwrap();
        registry.dispatch(submit, &mut cpu, &mut memory).unwrap();
        assert_eq!(cpu.get(Register::Rax), S_OK);
        assert_eq!(empty(&mut cpu, &mut memory), 0);

        // XTaskQueueDispatch(queue, MANUAL, 0) starts the guest stub.
        let dispatch = memory.read_u64(vtable + 16 * 8).unwrap();
        cpu.set(Register::Rsp, 0x10100);
        cpu.set(Register::Rcx, object);
        cpu.set(Register::Rdx, queue);
        cpu.set(Register::R8, 0);
        cpu.set(Register::R9, 0);
        registry.dispatch(dispatch, &mut cpu, &mut memory).unwrap();
        // Dispatch hands control to the guest callback; the task frame
        // resumes the original caller when the callback returns. The PE
        // fixture below checks the callback actually ran and that the queue
        // became empty again.
        assert_eq!(cpu.rip, 0x1000);
    }

    #[test]
    fn unreadable_error_message_is_refused_not_replaced() {
        let (_state, registry, private, mut memory) = setup();
        assert_eq!(
            call(
                &registry,
                &mut memory,
                "XErrorReport",
                [0x8000_4005, 0, 0, 0]
            ),
            S_OK
        );
        assert_eq!(
            call(
                &registry,
                &mut memory,
                "XErrorReport",
                [0x8000_4005, 0x9000_0000, 0, 0]
            ),
            E_INVALIDARG
        );
        memory.write_bytes(0x10000, b"private error\0").unwrap();
        assert_eq!(
            call(
                &registry,
                &mut memory,
                "XErrorReport",
                [0x8000_4005, 0x10000, 0, 0]
            ),
            S_OK
        );
        let reports = private.inner.lock().unwrap().reports.clone();
        assert_eq!(reports.len(), 2);
        assert_eq!(reports[1].message, b"private error".to_vec());
    }

    #[test]
    fn authored_pe_initializes_queries_and_runs_a_queue_callback() {
        use crate::startup::{StartupLayout, run_synthetic_startup};

        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let out = root.join("artifacts/runtime-private-fixture");
        assert!(
            std::process::Command::new("sh")
                .arg(root.join("tests/compat_fixtures/build-xbox-launch.sh"))
                .arg(&out)
                .status()
                .unwrap()
                .success()
        );
        let image = std::fs::read(out.join("authored-runtime-private.exe")).unwrap();
        let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
        let mut registry = ImportRegistry::new();
        let private = register_private_runtime_exports(&mut registry, &state).unwrap();
        super::super::select_runtime_backend(
            &mut registry,
            Arc::clone(&state),
            &crate::module_store::ProvisionedModuleStore::new(),
            super::super::RuntimeBackend::Synthetic,
        )
        .unwrap();
        register_standard_services(&mut registry, Arc::clone(&state));
        private.bind_interface_slots(&mut registry).unwrap();

        let result = run_synthetic_startup(
            &image,
            StartupLayout {
                image_base: 0x1_4000_0000,
                stack_top: 0x2_0001_0000,
                tls_base: 0x3_0000_0000,
            },
            registry,
            1_000_000,
        )
        .unwrap();
        assert_eq!(result.execution.exit_reason, ExitReason::ProcessExit(0));
        assert_eq!(private.inner.lock().unwrap().refs, 0);
        assert_eq!(private.inner.lock().unwrap().objects.len(), 0);
    }

