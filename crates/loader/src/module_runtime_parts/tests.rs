#[cfg(test)]
mod tests {
    #[test]
    fn wave79_standard_services_provider_selection() {
        let name = "xenora_fixture.dll";

        for image_selected in [false, true] {
            let mut registry = if image_selected {
                ImportRegistry::with_image_providers(&[name]).unwrap()
            } else {
                ImportRegistry::new()
            };

            register_standard_services(
                &mut registry,
                Arc::new(ServicesState::new(Arc::new(MockClock::new(0)))),
            );

            for symbol in [
                "CreateGraphicsDevice",
                "SubmitGuestDraw",
                "SubmitFixtureTask",
                "OpenFixturePlatform",
                "GetFixtureApplicationId",
            ] {
                assert_eq!(
                    registry.has_binding(name, symbol),
                    !image_selected,
                    "unexpected provider for {symbol}"
                );
            }

            // Essential system services remain unaffected.
            for symbol in [
                "LoadLibraryExW",
                "GetProcAddress",
                "FreeLibrary",
                "ExitProcess",
                "GetCurrentThreadId",
            ] {
                assert!(
                    registry.has_binding("kernel32.dll", symbol),
                    "lost essential service {symbol}"
                );
            }

            let keys = RuntimeServiceKeys::capture(&registry);

            assert_eq!(keys.owns_module(name), !image_selected);

            let mut store = ProvisionedModuleStore::new();

            let admission =
                store.insert_system_fixture(name, fixture_bytes("xenora_loadlib.dll"), &registry);

            if !image_selected {
                assert!(admission.is_err());
                assert!(store.is_empty());
                continue;
            }

            admission.expect("selected image admission");

            assert!(store.is_system_fixture(name));
            assert_eq!(store.len(), 1);

            let catalog = registry.module_catalog.clone();
            let modules = catalog.get().unwrap();

            let mut memory = GuestMemory::new();

            memory
                .map_region(0x30000, 0x1000, MemoryPermissions::READ_WRITE)
                .unwrap();

            let prepared = prepare_runtime_module_load(
                &store,
                name,
                &keys,
                modules,
                0x30000,
                &[],
                &mut memory,
            )
            .expect("selected image preparation");

            assert_ne!(prepared.root_handle, 0);
        }
    }

    #[test]
    fn wave79_provider_selection_is_registry_local() {
        let name = "xenora_fixture.dll";

        let mut image_registry = ImportRegistry::with_image_providers(&[name]).unwrap();

        let mut host_registry = ImportRegistry::new();

        register_standard_services(
            &mut image_registry,
            Arc::new(ServicesState::new(Arc::new(MockClock::new(0)))),
        );

        register_standard_services(
            &mut host_registry,
            Arc::new(ServicesState::new(Arc::new(MockClock::new(0)))),
        );

        assert!(!image_registry.has_binding(name, "OpenFixturePlatform"));

        assert!(host_registry.has_binding(name, "OpenFixturePlatform"));
    }

    use super::*;
    use crate::memory::MemoryPermissions;
    use crate::services::MockClock;
    use crate::services::{ServicesState, register_standard_services};
    use std::sync::Arc;

    use crate::imports::CallbackTask;

    fn fixture_bytes(name: &str) -> Arc<[u8]> {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../..")
            .join("fixtures/pe/loadlib")
            .join(name);
        std::fs::read(path).expect("loadlib fixture bytes").into()
    }

    /// Drive one unload task to completion, answering zero for every guest
    /// callback the way a detached module is allowed to be ignored.
    fn drive_unload(task: &mut RuntimeUnloadTask, memory: &mut GuestMemory) -> u64 {
        let mut result = 0;
        loop {
            match task.resume(result, 0, memory).expect("unload task steps") {
                crate::imports::CallbackStep::Call { entry, .. } => {
                    assert_ne!(entry, 0, "detach entries are guest addresses");
                    result = 0;
                }
                crate::imports::CallbackStep::Return(value) => return value,
            }
        }
    }

    fn unload_fixture() -> (
        crate::services::modules::ModuleCatalog,
        Arc<ServicesState>,
        GuestMemory,
        u64,
        u64,
    ) {
        let mut registry = ImportRegistry::new();
        let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
        register_standard_services(&mut registry, Arc::clone(&state));
        let catalog = registry.module_catalog.clone();
        let mut memory = GuestMemory::new();
        let root = 0x180_0000_0000u64;
        let dep = 0x180_0001_0000u64;
        for (name, base) in [("dep.dll", dep), ("root.dll", root)] {
            memory
                .map_region(base, 0x1000, MemoryPermissions::READ_WRITE)
                .unwrap();
            memory
                .reserve_module_image_span(base, base + 0x1000)
                .unwrap();
            catalog
                .register_dynamic_module(crate::services::modules::DynamicModuleRegistration {
                    name: name.to_owned(),
                    base,
                    size: 0x1000,
                    exports: None,
                    detach: Some(crate::services::modules::DetachInit {
                        tls_callbacks: Vec::new(),
                        dll_main: base + 0x100,
                    }),
                    batch_members: if base == root { vec![dep] } else { Vec::new() },
                })
                .expect("fresh registration");
        }
        (catalog, state, memory, root, dep)
    }

    #[test]
    fn process_detach_keeps_images_until_the_last_callback_then_reclaims_tls() {
        let (catalog, state, mut memory, root, dep) = unload_fixture();
        let modules = catalog.get().unwrap();
        let array = memory
            .map_thread_region(0x30000, 4096, MemoryPermissions::READ_WRITE)
            .unwrap();
        let storage = memory
            .map_thread_region(0x40000, 8, MemoryPermissions::READ_WRITE)
            .unwrap();
        memory.write_u64(array + 8, storage).unwrap();
        memory.record_runtime_tls_slot(dep, array, 1, Some(storage));
        let template = crate::module_tls::StaticTlsTemplate {
            tls_index: 1,
            template_start: dep,
            template_len: 4,
            total_size: 8,
            owner_base: dep,
        };
        state.append_static_tls_templates(vec![template]);
        let unrelated_template = crate::module_tls::StaticTlsTemplate {
            owner_base: 0,
            tls_index: 0,
            ..template
        };
        state.append_static_tls_templates(vec![unrelated_template]);
        assert!(modules.increment_count(dep));
        assert_eq!(state.reserve_process_shutdown(41), (41, true));
        let mut task = RuntimeProcessExitTask::new(catalog.clone(), state.clone(), 41);
        for base in [root, dep] {
            match task.resume(0, 0, &mut memory).unwrap() {
                CallbackStep::Call { entry, args } => {
                    assert_eq!(entry, base + 0x100);
                    assert_eq!(args, [base, 0, 1, 0]);
                }
                CallbackStep::Return(_) => panic!("normal exit returned"),
            }
            assert_eq!(memory.read_u64(root), Ok(0));
            assert_eq!(memory.read_u64(dep), Ok(0));
            assert_eq!(memory.read_u64(array + 8), Ok(storage));
            assert_eq!(state.exit_status(), None);
        }
        assert!(matches!(
            task.resume(0, 0, &mut memory),
            Err(ExitReason::ProcessExit(41))
        ));
        assert_eq!(state.exit_process(42), 41);
        assert!(modules.runtime_bases().is_empty());
        assert!(memory.read_u64(root).is_err());
        assert!(memory.read_u64(dep).is_err());
        assert!(memory.read_u64(storage).is_err());
        assert_eq!(memory.read_u64(array + 8), Ok(0));
        assert!(!memory.runtime_tls_index_in_use(1));
        assert_eq!(state.static_tls_templates(), vec![unrelated_template]);
    }

    #[test]
    fn unload_cascades_through_the_batch_in_reverse_order() {
        let (catalog, state, mut memory, root, dep) = unload_fixture();
        // The cascade the service start computes: registration order, popped
        // from the end. Root teardown already happened in this direct drive,
        // so the task starts at the dependency with empty initial calls.
        let modules = catalog.get().expect("built-in module catalog");
        assert_eq!(modules.batch_members(root), vec![dep]);
        let mut task = RuntimeUnloadTask {
            calls: VecDeque::new(),
            base: root,
            catalog: catalog.clone(),
            state: state.clone(),
            cascade: vec![dep],
        };
        // The root teardown runs first inside the task; the dependency's
        // DllMain detach is then entered before its teardown.
        assert_eq!(drive_unload(&mut task, &mut memory), 1);
        let modules = catalog.get().expect("built-in module catalog");
        assert!(!modules.is_dynamic_module(root));
        assert!(!modules.is_dynamic_module(dep));
        assert!(memory.read_u64(root).is_err());
        assert!(memory.read_u64(dep).is_err());
    }

    #[test]
    fn separately_counted_member_survives_the_cascade() {
        let (catalog, state, mut memory, root, dep) = unload_fixture();
        // The guest loaded the dependency by name as well: one extra count.
        {
            let modules = catalog.get().expect("built-in module catalog");
            assert!(modules.increment_count(dep));
        }
        let mut task = RuntimeUnloadTask {
            calls: VecDeque::new(),
            base: root,
            catalog: catalog.clone(),
            state: state.clone(),
            cascade: vec![dep],
        };
        assert_eq!(drive_unload(&mut task, &mut memory), 1);
        let modules = catalog.get().expect("built-in module catalog");
        assert!(!modules.is_dynamic_module(root));
        assert!(
            modules.is_dynamic_module(dep),
            "the separately counted dependency stays resident"
        );
        assert!(memory.read_u64(root).is_err());
        assert!(memory.read_u64(dep).is_ok());
    }

    #[test]
    fn retained_intermediate_module_keeps_its_own_dependency() {
        use crate::services::modules::{DetachInit, DynamicModuleRegistration};
        let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
        let mut registry = ImportRegistry::new();
        register_standard_services(&mut registry, state.clone());
        let catalog = registry.module_catalog.clone();
        let modules = catalog.get().unwrap();
        let mut memory = GuestMemory::new();
        let leaf = 0x180_0000_0000;
        let middle = leaf + 0x10000;
        let root = middle + 0x10000;
        for (name, base, dependencies) in [
            ("leaf.dll", leaf, vec![]),
            ("middle.dll", middle, vec![leaf]),
            ("root.dll", root, vec![middle]),
        ] {
            memory
                .map_region(base, 0x1000, MemoryPermissions::READ_WRITE)
                .unwrap();
            memory
                .reserve_module_image_span(base, base + 0x1000)
                .unwrap();
            catalog
                .register_dynamic_module(DynamicModuleRegistration {
                    name: name.into(),
                    base,
                    size: 0x1000,
                    exports: None,
                    detach: Some(DetachInit {
                        tls_callbacks: vec![],
                        dll_main: base + 0x100,
                    }),
                    batch_members: dependencies,
                })
                .unwrap();
        }
        // The middle module also has an explicit LoadLibrary reference.
        assert!(modules.increment_count(middle));
        let mut task = RuntimeUnloadTask::new(root, catalog.clone(), state.clone());
        assert_eq!(drive_unload(&mut task, &mut memory), 1);
        assert!(!modules.is_dynamic_module(root));
        assert!(modules.is_dynamic_module(middle));
        assert!(modules.is_dynamic_module(leaf));
        assert!(memory.read_u64(leaf).is_ok());
        assert!(modules.release_dependency_reference(middle));
        let mut task = RuntimeUnloadTask::new(middle, catalog.clone(), state);
        assert_eq!(drive_unload(&mut task, &mut memory), 1);
        assert!(!modules.is_dynamic_module(middle));
        assert!(!modules.is_dynamic_module(leaf));
        assert!(memory.read_u64(leaf).is_err());
    }

    #[test]
    fn cyclic_load_with_resident_member_refuses_before_mapping() {
        use crate::services::modules::DynamicModuleRegistration;
        let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
        let mut registry = ImportRegistry::new();
        register_standard_services(&mut registry, state);
        let mut store = ProvisionedModuleStore::new();
        let directory =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/pe/cycle");
        for name in ["xenora_cycle_a.dll", "xenora_cycle_b.dll"] {
            store
                .insert(
                    name,
                    std::fs::read(directory.join(name)).unwrap(),
                    &registry,
                )
                .unwrap();
        }
        let keys = RuntimeServiceKeys::capture(&registry);
        let catalog = registry.module_catalog.clone();
        let modules = catalog.get().unwrap();
        let mut memory = GuestMemory::new();
        memory
            .map_region(0x30000, 0x1000, MemoryPermissions::READ_WRITE)
            .unwrap();
        let base = 0x180_0000_0000;
        memory
            .map_region(base, 0x1000, MemoryPermissions::READ_WRITE)
            .unwrap();
        memory.write_u64(base, 0x1234).unwrap();
        catalog
            .register_dynamic_module(DynamicModuleRegistration {
                name: "xenora_cycle_b.dll".into(),
                base,
                size: 0x1000,
                exports: None,
                detach: None,
                batch_members: Vec::new(),
            })
            .unwrap();
        let before = memory.occupied_intervals();
        assert!(matches!(
            prepare_runtime_module_load(&store, "xenora_cycle_a.dll", &keys, modules, 0x30000, &[], &mut memory),
            Err(RuntimeLoadError::SharedCycle { name }) if name == "xenora_cycle_b.dll"
        ));
        assert_eq!(memory.occupied_intervals(), before);
        assert_eq!(memory.read_u64(base).unwrap(), 0x1234);
        assert!(
            modules
                .handle_for_normalized("xenora_cycle_a.dll")
                .is_none()
        );
        assert_eq!(
            modules.handle_for_normalized("xenora_cycle_b.dll"),
            Some(base)
        );
        assert!(
            modules.release_dependency_reference(base),
            "the refusal acquired no reference"
        );
    }

    /// Two modules prepared into one address space while both stay loaded:
    /// the second layout must plan around the first module's retained span
    /// even though its committed headers and sections lie inside it.

    #[test]
    fn wave78_selected_image_prepares_without_host_collision() {
        let name = "xenora_provider_test.dll";

        let mut registry = ImportRegistry::with_image_providers(&[name]).unwrap();

        register_standard_services(
            &mut registry,
            Arc::new(ServicesState::new(Arc::new(MockClock::new(0)))),
        );

        let mut store = ProvisionedModuleStore::new();

        store
            .insert_system_fixture(name, fixture_bytes("xenora_loadlib.dll"), &registry)
            .unwrap();

        let keys = RuntimeServiceKeys::capture(&registry);
        assert!(!keys.owns_module(name));

        let catalog = registry.module_catalog.clone();
        let modules = catalog.get().unwrap();

        let mut memory = GuestMemory::new();

        memory
            .map_region(0x30000, 0x1000, MemoryPermissions::READ_WRITE)
            .unwrap();

        let result =
            prepare_runtime_module_load(&store, name, &keys, modules, 0x30000, &[], &mut memory)
                .expect("selected image must prepare");

        assert_ne!(result.root_handle, 0);
    }

    #[test]
    fn wave77_active_registry_owns_module() {
        let mut registry = ImportRegistry::new();

        registry.register("xenora_owner_test.dll", "OwnerProbe", |_, _, _| Ok(77));

        let keys = RuntimeServiceKeys::capture(&registry);

        assert!(keys.owns_module("xenora_owner_test.dll"));
        assert!(keys.owns_module("XENORA_OWNER_TEST.DLL"));
        assert!(!keys.owns_module("different.dll"));
    }

    #[test]
    fn wave77_collision_rejected_before_memory_mutation() {
        // Admit the fixture using a registry that does not own its name.
        let admission = ImportRegistry::new();
        let mut store = ProvisionedModuleStore::new();

        store
            .insert_system_fixture(
                "xenora_owner_test.dll",
                fixture_bytes("xenora_loadlib.dll"),
                &admission,
            )
            .unwrap();

        // Execute using a different registry that owns the same identity.
        let mut registry = ImportRegistry::new();

        registry.register("xenora_owner_test.dll", "OwnerProbe", |_, _, _| Ok(77));

        register_standard_services(
            &mut registry,
            Arc::new(ServicesState::new(Arc::new(MockClock::new(0)))),
        );

        let keys = RuntimeServiceKeys::capture(&registry);
        let catalog = registry.module_catalog.clone();
        let modules = catalog.get().unwrap();

        let mut memory = GuestMemory::new();

        memory
            .map_region(0x30000, 0x1000, MemoryPermissions::READ_WRITE)
            .unwrap();

        memory.write_u64(0x30000, 0x123456789abcdef0).unwrap();

        let before = memory.occupied_intervals();

        let result = prepare_runtime_module_load(
            &store,
            "XENORA_OWNER_TEST.DLL",
            &keys,
            modules,
            0x30000,
            &[],
            &mut memory,
        );

        assert!(matches!(result, Err(RuntimeLoadError::Registration { .. })));

        assert_eq!(memory.occupied_intervals(), before);

        assert_eq!(memory.read_u64(0x30000).unwrap(), 0x123456789abcdef0,);
    }

    #[test]
    fn wave77_distinct_module_remains_admissible() {
        let mut registry = ImportRegistry::new();

        register_standard_services(
            &mut registry,
            Arc::new(ServicesState::new(Arc::new(MockClock::new(0)))),
        );

        let mut store = ProvisionedModuleStore::new();

        store
            .insert_system_fixture(
                "xenora_distinct_test.dll",
                fixture_bytes("xenora_loadlib.dll"),
                &registry,
            )
            .unwrap();

        let keys = RuntimeServiceKeys::capture(&registry);
        let catalog = registry.module_catalog.clone();
        let modules = catalog.get().unwrap();

        let mut memory = GuestMemory::new();

        memory
            .map_region(0x30000, 0x1000, MemoryPermissions::READ_WRITE)
            .unwrap();

        let prepared = prepare_runtime_module_load(
            &store,
            "xenora_distinct_test.dll",
            &keys,
            modules,
            0x30000,
            &[],
            &mut memory,
        )
        .expect("distinct fixture must prepare");

        assert_ne!(prepared.root_handle, 0);
    }

    #[test]
    fn two_concurrent_runtime_loads_both_prepare() {
        let mut registry = ImportRegistry::new();
        register_standard_services(
            &mut registry,
            Arc::new(ServicesState::new(Arc::new(MockClock::new(0)))),
        );
        let mut store = ProvisionedModuleStore::new();
        store
            .insert("aaa.dll", fixture_bytes("xenora_loadlib.dll"), &registry)
            .expect("first provisioned module");
        store
            .insert(
                "bbb.dll",
                fixture_bytes("xenora_loadlib_missing.dll"),
                &registry,
            )
            .expect("second provisioned module");
        let keys = RuntimeServiceKeys::capture(&registry);
        let mut memory = GuestMemory::new();
        memory
            .map_region(0x30000, 0x1000, MemoryPermissions::READ_WRITE)
            .unwrap();
        let catalog = registry.module_catalog.clone();
        let modules = catalog.get().expect("built-in module catalog");
        let first = prepare_runtime_module_load(
            &store,
            "aaa.dll",
            &keys,
            modules,
            0x30000,
            &[],
            &mut memory,
        )
        .expect("first runtime load prepares");
        let second = prepare_runtime_module_load(
            &store,
            "bbb.dll",
            &keys,
            modules,
            0x30000,
            &[],
            &mut memory,
        )
        .expect("second concurrent runtime load prepares");
        assert_ne!(first.root_handle, second.root_handle);
        let intervals = memory.occupied_intervals();
        for pair in intervals.windows(2) {
            assert!(pair[0].1 <= pair[1].0, "overlapping emission: {pair:?}");
        }
    }

    /// A refused attach runs the detach sequences of the modules whose own
    /// attach already completed, in reverse initialization order, then tears
    /// the whole batch down exactly once: catalog entries, reference traces
    /// and image memory all leave.
    #[test]
    fn refused_attach_detaches_initialized_members_before_teardown() {
        check_refused_attach(0);
    }

    #[test]
    fn phoenix_xvii_batch04_attach_false_ignores_upper_rax_bits() {
        check_refused_attach(1u64 << 32);
    }

    fn check_refused_attach(initial_result: u64) {
        use crate::services::modules::{DetachInit, DynamicModuleRegistration};

        let mut registry = ImportRegistry::new();
        register_standard_services(
            &mut registry,
            Arc::new(ServicesState::new(Arc::new(MockClock::new(0)))),
        );
        let catalog_handle = registry.module_catalog.clone();
        let mut memory = GuestMemory::new();
        let dep = 0x180_0000_0000u64;
        let mid = 0x180_0001_0000u64;
        let root = 0x180_0002_0000u64;
        for (name, base) in [("dep.dll", dep), ("mid.dll", mid), ("root.dll", root)] {
            memory
                .map_region(base, 0x1000, MemoryPermissions::READ_WRITE)
                .unwrap();
            memory
                .reserve_module_image_span(base, base + 0x1000)
                .unwrap();
            catalog_handle
                .register_dynamic_module(DynamicModuleRegistration {
                    name: name.to_owned(),
                    base,
                    size: 0x1000,
                    exports: None,
                    detach: Some(DetachInit {
                        tls_callbacks: vec![base + 0x100],
                        dll_main: base + 0x200,
                    }),
                    batch_members: Vec::new(),
                })
                .expect("registration");
        }
        let modules = catalog_handle.get().expect("module catalog");
        // Initialization in progress: dep and mid attached, root's DllMain
        // is in flight and about to refuse.
        let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
        let tls_templates = state.static_tls_templates_shared();
        let mut task = RuntimeLoadTask {
            calls: VecDeque::new(),
            handle: root,
            pending_dll_main: true,
            state,
            catalog: catalog_handle.clone(),
            bases: vec![dep, mid, root],
            resident_refs: Vec::new(),
            failure_unload: None,
            initialized: vec![dep, mid],
            in_flight: root,
            unwinding: false,
            tls_templates,
        };
        // The refusing module receives PROCESS_DETACH, then its previously
        // initialized dependencies detach in reverse order.
        use crate::imports::CallbackTask;

        let mut sequence = Vec::new();
        let mut result = initial_result;
        loop {
            match task.resume(result, 0, &mut memory).expect("task steps") {
                crate::imports::CallbackStep::Call { entry, args } => {
                    sequence.push(entry);
                    assert_eq!(args[1], 0, "detach reason");
                    result = 0;
                }
                crate::imports::CallbackStep::Return(value) => {
                    assert_eq!(value, 0, "a refused attach answers null");
                    break;
                }
            }
        }
        assert_eq!(
            sequence,
            vec![
                root + 0x100,
                root + 0x200,
                mid + 0x100,
                mid + 0x200,
                dep + 0x100,
                dep + 0x200,
            ],
            "refusing root detaches first; mid detaches fully before dep"
        );
        // The teardown unwound everything: no catalog entry resolves, the
        // image memory is gone, and reference traces left nothing behind.
        for base in [dep, mid, root] {
            assert!(modules.detach_init(base).is_none(), "catalog {base:x}");
            assert!(memory.read_u64(base).is_err(), "memory {base:x}");
        }
    }
}
