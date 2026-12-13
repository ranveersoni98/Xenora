#[test]
fn free_library_does_not_unload_package_owned_image() {
    const BASE: u64 = 0x1_8004_0000;
    let mut registry = ImportRegistry::new();
    let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
    register_standard_services(&mut registry, state);
    let mut memory = GuestMemory::new();
    memory
        .map_region(BASE, 0x1000, MemoryPermissions::READ_EXECUTE)
        .unwrap();
    register_package_module(
        &registry,
        DynamicModuleRegistration {
            name: "package.dll".into(),
            base: BASE,
            size: 0x1000,
            exports: None,
            detach: None,
            batch_members: Vec::new(),
        },
    )
    .unwrap();
    assert_eq!(free_library_service(&registry, &mut memory, BASE), 1);
    let modules = registry.module_catalog.get().unwrap();
    assert!(modules.is_dynamic_module(BASE));
    assert!(modules.references.lock().unwrap().is_loaded(&memory, BASE));
    assert!(memory.fetch_instruction_byte(BASE).is_ok());
}

#[test]
fn dynamic_registration_rejects_collisions_and_out_of_image_exports() {
    const BASE: u64 = 0x1_8004_0000;
    const IMAGE_SIZE: u32 = 0x6000;
    let slots = [slot(Target::Export, &["Value"])];
    let spec = ExportSpec {
        module_name: "provider.dll",
        slots: &slots,
    };
    let image = build_exports_image(&spec);
    let exports = parsed_exports("provider.dll", &image);
    let mut registry = ImportRegistry::new();
    let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
    register_standard_services(&mut registry, Arc::clone(&state));
    let registration = |name: &str, base, exports| DynamicModuleRegistration {
        name: name.to_owned(),
        base,
        size: IMAGE_SIZE,
        exports,

        detach: None,

        batch_members: Vec::new(),
    };
    register_dynamic_module(
        &registry,
        registration("provider.dll", BASE, Some(exports.clone())),
    )
    .unwrap();
    assert!(matches!(
        register_dynamic_module(
            &registry,
            registration("PROVIDER.dll", BASE + 0x10000, Some(exports.clone())),
        ),
        Err(DynamicModuleRegistrationError::NameCollision { .. })
    ));
    assert!(matches!(
        register_dynamic_module(
            &registry,
            registration("overlap.dll", BASE + 0x1000, Some(exports.clone())),
        ),
        Err(DynamicModuleRegistrationError::BaseCollision { .. })
    ));
    assert!(matches!(
        register_dynamic_module(
            &registry,
            registration("bad\\path.dll", BASE + 0x20000, Some(exports.clone())),
        ),
        Err(DynamicModuleRegistrationError::InvalidName { .. })
    ));

    let mut outside = exports;
    outside.entries[0].target = ExportTarget::ExportRva(IMAGE_SIZE);
    assert!(matches!(
        register_dynamic_module(
            &registry,
            registration("outside.dll", BASE + 0x20000, Some(outside)),
        ),
        Err(DynamicModuleRegistrationError::ExportOutsideImage { .. })
    ));
}

#[test]
fn dynamic_forwarders_stop_at_the_eight_hop_bound() {
    const PROVIDER_BASE: u64 = 0x1_8002_0000;
    const CHAIN_BASE: u64 = 0x1_8003_0000;
    const IMAGE_SIZE: u32 = 0x6000;

    let provider_slots = [slot(Target::Export, &["Value"])];
    let provider_spec = ExportSpec {
        module_name: "provider.dll",
        slots: &provider_slots,
    };
    let provider_image = build_exports_image(&provider_spec);
    let provider_exports = parsed_exports("provider.dll", &provider_image);

    let chain_slots = [
        slot(Target::Forward("provider.Value"), &["Hop0"]),
        slot(Target::Forward("chain.Hop0"), &["Hop1"]),
        slot(Target::Forward("chain.Hop1"), &["Hop2"]),
        slot(Target::Forward("chain.Hop2"), &["Hop3"]),
        slot(Target::Forward("chain.Hop3"), &["Hop4"]),
        slot(Target::Forward("chain.Hop4"), &["Hop5"]),
        slot(Target::Forward("chain.Hop5"), &["Hop6"]),
        slot(Target::Forward("chain.Hop6"), &["Hop7"]),
        slot(Target::Forward("chain.Hop7"), &["Hop8"]),
    ];
    let chain_spec = ExportSpec {
        module_name: "chain.dll",
        slots: &chain_slots,
    };
    let chain_image = build_exports_image(&chain_spec);
    let chain_exports = parsed_exports("chain.dll", &chain_image);

    let mut registry = ImportRegistry::new();
    let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
    register_standard_services(&mut registry, Arc::clone(&state));
    for (name, base, exports) in [
        ("provider.dll", PROVIDER_BASE, provider_exports),
        ("chain.dll", CHAIN_BASE, chain_exports),
    ] {
        register_dynamic_module(
            &registry,
            DynamicModuleRegistration {
                name: name.to_owned(),
                base,
                size: IMAGE_SIZE,
                exports: Some(exports),

                detach: None,

                batch_members: Vec::new(),
            },
        )
        .unwrap();
    }

    let mut memory = GuestMemory::new();
    memory
        .map_region(0x30000, 0x1000, MemoryPermissions::READ_WRITE)
        .unwrap();
    memory.write_bytes(0x30000, b"Hop7\0").unwrap();
    memory.write_bytes(0x30020, b"Hop8\0").unwrap();
    let within_bound = call_service(
        &registry,
        &mut memory,
        "GetProcAddress",
        CHAIN_BASE,
        0x30000,
        0,
    );
    assert_eq!(within_bound, PROVIDER_BASE + u64::from(CODE_RVA));
    let beyond_bound = call_service(
        &registry,
        &mut memory,
        "GetProcAddress",
        CHAIN_BASE,
        0x30020,
        0,
    );
    assert_eq!(beyond_bound, 0);
}

#[test]
fn process_shutdown_reclaims_independent_module_data_views() {
    let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
    let mut registry = ImportRegistry::new();
    register_standard_services(&mut registry, Arc::clone(&state));
    let catalog = registry.module_catalog.clone();
    let modules = catalog.get().unwrap();
    let mut memory = GuestMemory::new();
    let file = memory.map_module_data(b"original file view").unwrap();
    let image = memory.map_module_data(b"original image view").unwrap();
    let unrelated = memory
        .map_virtual_allocation(0, 4096, MemoryPermissions::READ_WRITE)
        .unwrap();
    modules
        .data
        .lock()
        .unwrap()
        .mappings
        .extend([(DATA_HANDLE_BASE | 1, file), (DATA_HANDLE_BASE + 6, image)]);
    crate::module_runtime::release_process_modules(&catalog, &state, &mut memory);
    assert!(modules.data.lock().unwrap().mappings.is_empty());
    assert!(memory.read_u8(file).is_err());
    assert!(memory.read_u8(image).is_err());
    assert_eq!(memory.read_u8(unrelated), Ok(0));
}

#[test]
fn load_library_ex_uses_independent_readonly_data_and_image_mappings() {
    // Microsoft LoadLibraryEx: resource/data views are separate mappings,
    // invisible to executable lookup and individually released by FreeLibrary.
    let mut registry = ImportRegistry::new();
    let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
    register_standard_services(&mut registry, Arc::clone(&state));
    let mut store = crate::module_store::ProvisionedModuleStore::new();
    let mut bytes = build_exports_image(&ExportSpec {
        module_name: "payload.dll",
        slots: &[slot(Target::Export, &["Example"])],
    });
    // Fill bytes at file offsets different from their virtual addresses.
    bytes[0x200] = 0xc3;
    bytes[DATA_RAW + 0x1200] = 0x5a;
    store.insert("payload.dll", bytes, &registry).unwrap();
    state.set_provisioned_modules(store);
    let mut memory = GuestMemory::new();
    memory
        .map_region(0x10000, 4096, MemoryPermissions::READ_WRITE)
        .unwrap();
    memory.write_bytes(0x10000, b"PAYLOAD\0").unwrap();
    memory.write_bytes(0x10100, b"Example\0").unwrap();
    for (index, unit) in "payload.dll".encode_utf16().chain([0]).enumerate() {
        memory
            .write_u16(0x10200 + (index as u64) * 2, unit)
            .unwrap();
    }

    let load = |memory: &mut GuestMemory, symbol: &str, name, file, flags| {
        let mut cpu = CpuState::default();
        cpu.set(Register::Rcx, name);
        cpu.set(Register::Rdx, file);
        cpu.set(Register::R8, flags);
        match registry
            .start_callback_task(
                LOADER_API,
                &ImportName::Name(symbol.to_owned()),
                &Win64Args::new(&cpu),
                cpu.gs_base,
                memory,
                0x10f00,
            )
            .unwrap()
        {
            CallbackStart::Return(value) => value,
            CallbackStart::Call { .. } => panic!("data mapping must not run an initializer"),
        }
    };
    let modules = registry.module_catalog.get().unwrap();
    let handle = load(&mut memory, "LoadLibraryExA", 0x10000, 0, 0x2);
    let exclusive = load(&mut memory, "LoadLibraryExW", 0x10200, 0, 0x40);
    let image = load(&mut memory, "LoadLibraryExW", 0x10200, 0, 0x20 | 0x40);
    assert_ne!(handle, exclusive);
    assert_eq!(handle & 3, 1);
    assert_eq!(exclusive & 3, 1);
    assert_eq!(image & 3, 2);
    let raw_base = modules.data.lock().unwrap().mappings[&handle];
    let exclusive_base = modules.data.lock().unwrap().mappings[&exclusive];
    let image_base = modules.data.lock().unwrap().mappings[&image];
    assert_ne!(raw_base, exclusive_base);
    assert_ne!(raw_base, image_base);
    assert_eq!(memory.read_u8(raw_base + 0x200), Ok(0xc3));
    assert_eq!(memory.read_u8(image_base + 0x1000), Ok(0xc3));
    assert_eq!(
        memory.read_u8(raw_base + DATA_RAW as u64 + 0x1200),
        Ok(0x5a)
    );
    assert_eq!(
        memory.read_u8(image_base + u64::from(DATA_RVA) + 0x1200),
        Ok(0x5a)
    );
    assert!(memory.write_u8(raw_base, 0).is_err());
    assert!(memory.fetch_instruction_byte(image_base + 0x1000).is_err());
    assert!(
        memory
            .protect_committed_range(
                image_base,
                image_base + 0x1000,
                MemoryPermissions::READ_WRITE_EXECUTE
            )
            .is_err()
    );
    assert_eq!(
        call_service(&registry, &mut memory, "GetModuleHandleA", 0x10000, 0, 0),
        0
    );
    assert_eq!(
        call_service(&registry, &mut memory, "GetProcAddress", image, 0x10100, 0),
        0
    );
    assert_eq!(
        call_service(
            &registry,
            &mut memory,
            "GetModuleHandleExA",
            4,
            image_base,
            0x10300
        ),
        0
    );
    assert_eq!(free_library_service(&registry, &mut memory, handle), 1);
    assert!(memory.read_u8(raw_base).is_err());
    assert_eq!(memory.read_u8(exclusive_base), Ok(b'M'));
    assert_eq!(free_library_service(&registry, &mut memory, handle), 0);
    assert_eq!(free_library_service(&registry, &mut memory, image), 1);
    assert!(memory.read_u8(image_base).is_err());
    assert_eq!(free_library_service(&registry, &mut memory, exclusive), 1);
    assert!(modules.data.lock().unwrap().mappings.is_empty());
    let later = load(&mut memory, "LoadLibraryExA", 0x10000, 0, 0x2);
    assert_ne!(handle, later);
    assert_eq!(free_library_service(&registry, &mut memory, handle), 0);
    assert_eq!(free_library_service(&registry, &mut memory, later), 1);
    for (file, flags, error) in [
        (1, 0, 87),
        (0, 0x42, 87),
        (0, 0x1, 50),
        (0, 0x10, 50),
        (0, 0x80, 50),
        (0, 0x8000_0000, 50),
    ] {
        assert_eq!(load(&mut memory, "LoadLibraryExA", 0x10000, file, flags), 0);
        assert_eq!(state.last_error(0), error);
    }
}

#[test]
fn load_library_ex_cannot_create_data_mapping_during_detach() {
    let mut registry = ImportRegistry::new();
    let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
    register_standard_services(&mut registry, Arc::clone(&state));
    let mut store = crate::module_store::ProvisionedModuleStore::new();
    let mut bytes = build_exports_image(&ExportSpec {
        module_name: "transition.dll",
        slots: &[slot(Target::Export, &["Example"])],
    });
    let preferred_base = crate::module_runtime::RUNTIME_MODULE_ARENA.base;
    put(&mut bytes, OPTIONAL + 24, &preferred_base.to_le_bytes());
    put32(&mut bytes, OPTIONAL + 16, CODE_RVA);
    store.insert("transition.dll", bytes, &registry).unwrap();
    state.set_provisioned_modules(store);
    let mut memory = GuestMemory::new();
    memory
        .map_region(0x10000, 0x1000, MemoryPermissions::READ_WRITE)
        .unwrap();
    memory
        .map_region(0, 0x1000, MemoryPermissions::READ_WRITE)
        .unwrap();
    memory
        .write_u64(crate::startup::TEB_TLS_POINTER, 0x12000)
        .unwrap();
    memory.write_bytes(0x10000, b"transition.dll\0").unwrap();
    let start = |memory: &mut GuestMemory, symbol: &str, first, flags| {
        let mut cpu = CpuState::default();
        cpu.set(Register::Rcx, first);
        cpu.set(Register::R8, flags);
        registry
            .start_callback_task(
                LOADER_API,
                &ImportName::Name(symbol.to_owned()),
                &Win64Args::new(&cpu),
                cpu.gs_base,
                memory,
                0x10f00,
            )
            .unwrap()
    };
    let modules = registry.module_catalog.get().unwrap();
    let CallbackStart::Call {
        mut task, entry, ..
    } = start(&mut memory, "LoadLibraryExA", 0x10000, 0)
    else {
        panic!("fixture has an attach callback");
    };
    assert_eq!(entry, preferred_base + u64::from(CODE_RVA));
    // Simulate the callback dispatcher's reentrant service call before
    // delivering the guest's TRUE attach result.
    assert!(matches!(
        start(&mut memory, "LoadLibraryExA", 0x10000, 0x2),
        CallbackStart::Return(0)
    ));
    assert_eq!(state.last_error(0), ERROR_NOT_SUPPORTED);
    assert!(matches!(task.resume(1, 0, &mut memory).unwrap(),
            crate::imports::CallbackStep::Return(handle) if handle == preferred_base));

    let CallbackStart::Call {
        mut task, entry, ..
    } = start(&mut memory, "FreeLibrary", preferred_base, 0)
    else {
        panic!("fixture has a detach callback");
    };
    assert_eq!(entry, preferred_base + u64::from(CODE_RVA));
    assert!(
        !modules
            .references
            .lock()
            .unwrap()
            .is_loaded(&memory, preferred_base)
    );
    for flags in [0, 0x2, 0x20, 0x40] {
        assert!(matches!(
            start(&mut memory, "LoadLibraryExA", 0x10000, flags),
            CallbackStart::Return(0)
        ));
        assert_eq!(state.last_error(0), ERROR_NOT_SUPPORTED);
    }
    assert!(modules.data.lock().unwrap().mappings.is_empty());
    assert!(matches!(
        task.resume(1, 0, &mut memory).unwrap(),
        crate::imports::CallbackStep::Return(1)
    ));
    assert!(modules.handle_for_normalized("transition.dll").is_none());

    // The same authorized snapshot is available once detach completes.
    let CallbackStart::Return(handle) = start(&mut memory, "LoadLibraryExA", 0x10000, 0x2) else {
        panic!("data view must not start an initializer");
    };
    assert_eq!(handle & 3, 1);
    assert_eq!(free_library_service(&registry, &mut memory, handle), 1);
}

#[test]
fn load_library_ex_searches_only_selected_provisioned_locations() {
    let mut registry = ImportRegistry::new();
    let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
    register_standard_services(&mut registry, Arc::clone(&state));
    let mut store = crate::module_store::ProvisionedModuleStore::new();
    let mut bytes = build_exports_image(&ExportSpec {
        module_name: "scope.dll",
        slots: &[slot(Target::Export, &["Example"])],
    });
    let preferred_base = crate::module_runtime::RUNTIME_MODULE_ARENA.base;
    put(&mut bytes, OPTIONAL + 24, &preferred_base.to_le_bytes());
    store
        .insert_at(
            crate::module_store::ProvisionedModuleLocation::System,
            "scope.dll",
            bytes,
            &registry,
        )
        .unwrap();
    state.set_provisioned_modules(store);
    let mut memory = GuestMemory::new();
    memory
        .map_region(0x10000, 4096, MemoryPermissions::READ_WRITE)
        .unwrap();
    memory
        .map_region(0, 4096, MemoryPermissions::READ_WRITE)
        .unwrap();
    memory
        .write_u64(crate::startup::TEB_TLS_POINTER, 0x12000)
        .unwrap();
    memory.write_bytes(0x10000, b"scope.dll\0").unwrap();
    let load = |memory: &mut GuestMemory, flags| {
        let mut cpu = CpuState::default();
        cpu.set(Register::Rcx, 0x10000);
        cpu.set(Register::R8, flags);
        match registry
            .start_callback_task(
                LOADER_API,
                &ImportName::Name("LoadLibraryExA".to_owned()),
                &Win64Args::new(&cpu),
                cpu.gs_base,
                memory,
                0x10f00,
            )
            .unwrap()
        {
            CallbackStart::Return(value) => value,
            CallbackStart::Call { .. } => panic!("fixture has no entry point"),
        }
    };
    assert_eq!(load(&mut memory, 0x200), 0);
    assert_eq!(state.last_error(0), 126);
    assert_eq!(load(&mut memory, 0x200 | 0x2), 0);
    assert_eq!(state.last_error(0), 126);
    let data = load(&mut memory, 0x800 | 0x2);
    assert_ne!(data, 0);
    let executable = load(&mut memory, 0);
    assert_eq!(executable, preferred_base);
    // A system snapshot has a synthetic System32 path in both ABI forms.
    let path = "c:\\windows\\system32\\scope.dll";
    let narrow = call_service(
        &registry,
        &mut memory,
        "GetModuleFileNameA",
        executable,
        0x10100,
        64,
    );
    assert_eq!(narrow, path.len() as u64);
    let mut actual = vec![0u8; path.len() + 1];
    memory.read_bytes(0x10100, &mut actual).unwrap();
    assert_eq!(&actual[..path.len()], path.as_bytes());
    assert_eq!(actual[path.len()], 0);
    let wide = call_service(
        &registry,
        &mut memory,
        "GetModuleFileNameW",
        executable,
        0x10200,
        64,
    );
    assert_eq!(wide, path.len() as u64);
    for (i, ch) in path.encode_utf16().chain(std::iter::once(0)).enumerate() {
        assert_eq!(memory.read_u16(0x10200 + (i as u64) * 2).unwrap(), ch);
    }

    // Existing executable reference takes precedence over search filters
    // and data mappings, even if the requested search location differs.
    assert_eq!(load(&mut memory, 0x200 | 0x40), executable);
    assert_eq!(free_library_service(&registry, &mut memory, data), 1);
    assert_eq!(free_library_service(&registry, &mut memory, executable), 1);
    assert_eq!(
        call_service(&registry, &mut memory, "GetModuleHandleA", 0x10000, 0, 0),
        executable
    );
    assert_eq!(free_library_service(&registry, &mut memory, executable), 1);
    assert_eq!(
        call_service(&registry, &mut memory, "GetModuleHandleA", 0x10000, 0, 0),
        0
    );
    assert_eq!(load(&mut memory, 0x1000), preferred_base);
    assert_eq!(
        free_library_service(&registry, &mut memory, preferred_base),
        1
    );
}

#[test]
fn wave108_runtime_image_identity_and_wide_scope() {
    let mut registry = ImportRegistry::new();
    let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
    register_standard_services(&mut registry, Arc::clone(&state));
    let mut store = crate::module_store::ProvisionedModuleStore::new();
    let mut bytes = build_exports_image(&ExportSpec {
        module_name: "scope.dll",
        slots: &[slot(Target::Export, &["Example"])],
    });
    let preferred_base = crate::module_runtime::RUNTIME_MODULE_ARENA.base;
    put(&mut bytes, OPTIONAL + 24, &preferred_base.to_le_bytes());
    // Identity mismatch must not admit a snapshot or mark it as runtime.
    assert!(
        store
            .insert_runtime_image("wrong.dll".to_owned(), bytes.clone(), &registry)
            .is_err()
    );
    assert!(store.get("wrong.dll").is_none());
    assert!(!store.is_runtime_image("wrong.dll"));
    store
        .insert_runtime_image("scope.dll".to_owned(), bytes, &registry)
        .unwrap();
    assert!(store.is_runtime_image("SCOPE.DLL"));
    assert!(!store.is_system_fixture("scope.dll"));
    state.set_provisioned_modules(store);
    let mut memory = GuestMemory::new();
    memory
        .map_region(0x10000, 4096, MemoryPermissions::READ_WRITE)
        .unwrap();
    memory
        .map_region(0, 4096, MemoryPermissions::READ_WRITE)
        .unwrap();
    memory
        .write_u64(crate::startup::TEB_TLS_POINTER, 0x12000)
        .unwrap();
    let wide: Vec<u8> = "scope.dll\0"
        .encode_utf16()
        .flat_map(u16::to_le_bytes)
        .collect();
    memory.write_bytes(0x10000, &wide).unwrap();
    let load = |memory: &mut GuestMemory, flags| {
        let mut cpu = CpuState::default();
        cpu.set(Register::Rcx, 0x10000);
        cpu.set(Register::R8, flags);
        match registry
            .start_callback_task(
                LOADER_API,
                &ImportName::Name("LoadLibraryExW".to_owned()),
                &Win64Args::new(&cpu),
                cpu.gs_base,
                memory,
                0x10f00,
            )
            .unwrap()
        {
            CallbackStart::Return(value) => value,
            CallbackStart::Call { .. } => panic!("fixture has no entry point"),
        }
    };
    assert_eq!(load(&mut memory, 0x200), 0);
    assert_eq!(state.last_error(0), 126);
    assert_eq!(load(&mut memory, 0x200 | 0x2), 0);
    assert_eq!(state.last_error(0), 126);
    let data = load(&mut memory, 0x800 | 0x2);
    assert_ne!(data, 0);
    let executable = load(&mut memory, 0);
    assert_eq!(executable, preferred_base);
    // Existing executable reference takes precedence over search filters
    // and data mappings, even if the requested search location differs.
    assert_eq!(load(&mut memory, 0x200 | 0x40), executable);
    assert_eq!(free_library_service(&registry, &mut memory, data), 1);
    assert_eq!(free_library_service(&registry, &mut memory, executable), 1);
    assert_eq!(
        call_service(&registry, &mut memory, "GetModuleHandleW", 0x10000, 0, 0),
        executable
    );
    assert_eq!(free_library_service(&registry, &mut memory, executable), 1);
    assert_eq!(
        call_service(&registry, &mut memory, "GetModuleHandleW", 0x10000, 0, 0),
        0
    );
    assert_eq!(load(&mut memory, 0x1000), preferred_base);
    assert_eq!(
        free_library_service(&registry, &mut memory, preferred_base),
        1
    );
}

#[test]
fn guest_module_references_control_dynamic_export_lifetime() {
    let mut registry = ImportRegistry::new();
    registry.register(UCRT, "SyntheticOrdinalExport", |_, _, _| Ok(42));
    registry
        .try_ordinal_alias(UCRT, "SyntheticOrdinalExport", 42)
        .unwrap();
    registry.register(UCRT, "OtherSyntheticExport", |_, _, _| Ok(43));
    assert!(
        registry
            .try_ordinal_alias(UCRT, "OtherSyntheticExport", 42)
            .is_err()
    );
    register_standard_services(
        &mut registry,
        Arc::new(ServicesState::new(Arc::new(MockClock::new(0)))),
    );
    let mut memory = GuestMemory::new();
    memory
        .map_region(0x10000, 4096, MemoryPermissions::READ_WRITE)
        .unwrap();
    memory.write_bytes(0x10000, b"UCRTBASE\0").unwrap();
    memory.write_bytes(0x10100, b"sqrt\0").unwrap();
    memory.write_bytes(0x10200, b"/unknown.dll\0").unwrap();
    memory.write_bytes(0x10300, b"Ordinal#42\0").unwrap();
    let call = |memory: &mut GuestMemory, symbol: &str, first, second| {
        let mut cpu = CpuState::default();
        cpu.set(Register::Rcx, first);
        cpu.set(Register::Rdx, second);
        let service = registry
            .resolve(LOADER_API, &ImportName::Name(symbol.to_owned()))
            .unwrap();
        (service.handler)(&Win64Args::new(&cpu), &mut cpu, memory).unwrap()
    };
    // `LoadLibrary` is a callback task now: its start closure answers the
    // already-loaded and unknown-name cases immediately, so the test can
    // assert the returned value without guest-code execution.
    let load_library = |memory: &mut GuestMemory, first| {
        let mut cpu = CpuState::default();
        cpu.set(Register::Rcx, first);
        match registry
            .start_callback_task(
                LOADER_API,
                &ImportName::Name("LoadLibraryA".to_owned()),
                &Win64Args::new(&cpu),
                cpu.gs_base,
                memory,
                0x10F00,
            )
            .unwrap()
        {
            crate::imports::CallbackStart::Return(value) => value,
            crate::imports::CallbackStart::Call { .. } => {
                panic!("built-in module loads never start guest initializers")
            }
        }
    };
    assert_eq!(load_library(&mut memory, 0x10200), 0);
    let handle = call(&mut memory, "GetModuleHandleA", 0x10000, 0);
    assert_ne!(handle, 0);
    assert_eq!(load_library(&mut memory, 0x10000), handle);
    let export = call(&mut memory, "GetProcAddress", handle, 0x10100);
    let ordinal = call(&mut memory, "GetProcAddress", handle, 42);
    assert!(registry.is_service_trampoline(ordinal));
    assert_ne!(ordinal, export);
    assert_eq!(call(&mut memory, "GetProcAddress", handle, 43), 0);
    assert_eq!(call(&mut memory, "GetProcAddress", handle, 0x10300), 0);
    assert!(registry.is_service_trampoline(export));
    assert_eq!(free_library_service(&registry, &mut memory, handle), 1);
    assert!(registry.is_service_trampoline(export));
    assert_eq!(free_library_service(&registry, &mut memory, handle), 1);
    assert!(!registry.is_service_trampoline(export));
    assert!(!registry.is_service_trampoline(ordinal));
    assert_eq!(call(&mut memory, "GetModuleHandleA", 0x10000, 0), 0);
    assert_eq!(call(&mut memory, "GetProcAddress", handle, 0x10100), 0);
    assert_eq!(free_library_service(&registry, &mut memory, handle), 0);
    assert_eq!(load_library(&mut memory, 0x10000), handle);
    assert_ne!(call(&mut memory, "GetProcAddress", handle, 0x10100), 0);
    let ordinal = call(&mut memory, "GetProcAddress", handle, 42);
    let mut cpu = CpuState::new(ordinal, 0x10400);
    memory.write_u64(0x10400, 0x1234).unwrap();
    registry.dispatch(ordinal, &mut cpu, &mut memory).unwrap();
    assert_eq!(cpu.get(Register::Rax), 42);
    assert_eq!(cpu.rip, 0x1234);
}

#[test]
fn unwound_dynamic_module_leaves_no_catalog_or_memory_state() {
    let mut registry = ImportRegistry::new();
    registry.register(UCRT, "SyntheticOrdinalExport", |_, _, _| Ok(42));
    register_standard_services(
        &mut registry,
        Arc::new(ServicesState::new(Arc::new(MockClock::new(0)))),
    );
    let modules = registry.module_catalog.clone();
    let base = 0x180_0000_0000;
    modules
        .get()
        .expect("built-in module catalog")
        .register_dynamic(crate::services::modules::DynamicModuleRegistration {
            name: "synthetic_failed.dll".to_owned(),
            base,
            size: 0x1000,
            exports: None,

            detach: None,

            batch_members: Vec::new(),
        })
        .expect("fresh registration");
    let mut memory = GuestMemory::new();
    memory
        .map_region(base, 0x1000, MemoryPermissions::READ_WRITE)
        .unwrap();
    memory
        .reserve_module_image_span(base, base + 0x1000)
        .unwrap();
    {
        let catalog = modules.get().expect("built-in module catalog");
        let references = catalog.references.lock().expect("module references");
        assert!(references.is_loaded(&memory, base));
    }
    // The failed-attach unwind path: catalog removal, then memory release.
    let catalog = modules.get().expect("built-in module catalog");
    assert_eq!(
        catalog.remove_dynamic(base).as_deref(),
        Some("synthetic_failed.dll")
    );
    assert!(memory.release_module_image(base));
    // The name no longer resolves anywhere, and the memory is gone.
    assert!(
        catalog
            .handle_for_normalized("synthetic_failed.dll")
            .is_none()
    );
    assert!(memory.read_u64(base).is_err());
    // The name can register again: the batch is fully unwound.
    assert!(
        catalog
            .register_dynamic(crate::services::modules::DynamicModuleRegistration {
                name: "synthetic_failed.dll".to_owned(),
                base,
                size: 0x1000,
                exports: None,
                detach: None,
                batch_members: Vec::new(),
            })
            .is_ok()
    );
}

#[test]
fn clean_references_drops_count_and_pin() {
    let mut registry = ImportRegistry::new();
    registry.register(UCRT, "SyntheticOrdinalExport", |_, _, _| Ok(42));
    register_standard_services(
        &mut registry,
        Arc::new(ServicesState::new(Arc::new(MockClock::new(0)))),
    );
    let modules = registry.module_catalog.clone();
    let base = 0x180_0000_0000u64;
    modules
        .register_dynamic_module(crate::services::modules::DynamicModuleRegistration {
            name: "synthetic_clean.dll".to_owned(),
            base,
            size: 0x1000,
            exports: None,
            detach: None,
            batch_members: Vec::new(),
        })
        .expect("fresh registration");
    let catalog = modules.get().expect("built-in module catalog");
    {
        let references = catalog.references.lock().expect("module references");
        assert!(references.counts.contains_key(&base));
    }
    catalog.clean_references(base);
    let references = catalog.references.lock().expect("module references");
    assert!(!references.counts.contains_key(&base));
    assert!(!references.pinned.contains(&base));
}

#[test]
fn the_module_file_name_answers_the_program_path_with_truncation() {
    let mut registry = ImportRegistry::new();
    let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
    state
        .set_program_arguments(&["c:\\games\\probe.exe"])
        .unwrap();
    register_standard_services(&mut registry, state);
    let mut memory = GuestMemory::new();
    memory
        .map_region(0x20000, 4096, MemoryPermissions::READ_WRITE)
        .unwrap();
    memory.main_image = Some(MainImage {
        base: 0x150000000,
        size: 0x1000,
        entry_point: 0x150001000,
    });
    let narrow_length;
    let wide_length;
    let truncated_length;
    let foreign;
    {
        let memory = &mut memory;
        let mut call = |symbol: &str, module, buffer, capacity| {
            let mut cpu = CpuState::default();
            cpu.set(Register::Rcx, module);
            cpu.set(Register::Rdx, buffer);
            cpu.set(Register::R8, capacity);
            let service = registry
                .resolve(LOADER_API, &ImportName::Name(symbol.to_owned()))
                .unwrap();
            (service.handler)(&Win64Args::new(&cpu), &mut cpu, memory).unwrap()
        };
        narrow_length = call("GetModuleFileNameA", 0, 0x20000, 64);
        wide_length = call("GetModuleFileNameW", 0x150000000, 0x20100, 64);
        truncated_length = call("GetModuleFileNameA", 0, 0x20200, 8);
        foreign = call("GetModuleFileNameA", 0xdead0000, 0x20000, 64);
    }
    // The narrow form copies the whole path and answers its length.
    let length = narrow_length;
    assert_eq!(length, 18);
    let mut bytes = [0u8; 20];
    memory.read_bytes(0x20000, &mut bytes).unwrap();
    assert_eq!(&bytes[..18], b"c:\\games\\probe.exe");
    assert_eq!(bytes[18], 0);
    // The wide form counts wide units; the main-image handle is the
    // module itself.
    assert_eq!(wide_length, 18);
    assert_eq!(memory.read_u16(0x20100).unwrap(), u16::from(b'c'));
    // A small buffer truncates, terminates and answers the capacity
    // with ERROR_INSUFFICIENT_BUFFER - the documented truncation form.
    assert_eq!(truncated_length, 8);
    let mut small = [0u8; 8];
    memory.read_bytes(0x20200, &mut small).unwrap();
    assert_eq!(&small[..7], b"c:\\game");
    assert_eq!(small[7], 0);
    // A foreign module does not exist here.
    assert_eq!(foreign, 0);
}
#[test]
fn disable_thread_notifications_preserves_process_detach_and_rejects_tls() {
    let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
    let mut registry = ImportRegistry::new();
    register_standard_services(&mut registry, state);
    let modules = registry.module_catalog.get().unwrap();
    let base = 0x180000000;
    modules
        .register_dynamic(DynamicModuleRegistration {
            name: "notifications.dll".into(),
            base,
            size: 0x1000,
            exports: None,
            detach: Some(DetachInit {
                tls_callbacks: Vec::new(),
                dll_main: base + 0x100,
            }),
            batch_members: Vec::new(),
        })
        .unwrap();
    let mut memory = GuestMemory::new();
    assert_eq!(
        modules
            .begin_thread_notification(Some(u64::MAX))
            .unwrap()
            .len(),
        1
    );
    modules.end_thread_notification();
    assert_eq!(
        call_service(
            &registry,
            &mut memory,
            "DisableThreadLibraryCalls",
            base,
            0,
            0
        ),
        1
    );
    assert!(
        modules
            .begin_thread_notification(Some(u64::MAX))
            .unwrap()
            .is_empty()
    );
    assert!(modules.begin_thread_notification(None).unwrap().is_empty());
    assert_eq!(modules.detach_init(base).unwrap().dll_main, base + 0x100);
    memory.record_runtime_tls_slot(base, 0x30000, 0, None);
    assert_eq!(
        call_service(
            &registry,
            &mut memory,
            "DisableThreadLibraryCalls",
            base,
            0,
            0
        ),
        0
    );
    assert_eq!(
        call_service(&registry, &mut memory, "DisableThreadLibraryCalls", 0, 0, 0),
        0
    );
}

#[test]
fn proc_lookup_without_export_table_falls_through_to_builtin_exports() {
    // A guest module registered without an export inventory (the
    // package-detach shape) has no authoritative table, so a lookup
    // falls through to the built-in export map for the same handle.
    // A module WITH a parsed table stays authoritative: an absent
    // name resolves to null even when a same-handle built-in entry
    // exists, matching the package binder's no-hybrid-provider rule.
    // Tested at the Modules level: the finalized catalog cannot be
    // mutated after registration (and dynamic registration collides
    // with built-in handles), so seed a local catalog directly.
    const NO_TABLE_BASE: u64 = 0x1_8006_0000;
    const EMPTY_TABLE_BASE: u64 = 0x1_8007_0000;
    const BUILTIN_INDEX: usize = 7;
    let mut modules = Modules::default();
    for base in [NO_TABLE_BASE, EMPTY_TABLE_BASE] {
        modules.exports.insert(
            base,
            HashMap::from([(ImportName::Name("BinkOpen".to_owned()), BUILTIN_INDEX)]),
        );
    }
    modules
        .register_dynamic(DynamicModuleRegistration {
            name: "bink2scarlett.dll".into(),
            base: NO_TABLE_BASE,
            size: 0x1000,
            exports: None,
            detach: None,
            batch_members: Vec::new(),
        })
        .unwrap();
    modules
        .register_dynamic(DynamicModuleRegistration {
            name: "authoritative.dll".into(),
            base: EMPTY_TABLE_BASE,
            size: 0x1000,
            exports: Some(crate::export_table::ExportTable {
                time_date_stamp: 0,
                major_version: 0,
                minor_version: 0,
                module: "authoritative.dll".into(),
                ordinal_base: 1,
                address_table_entries: 0,
                name_pointers: 0,
                entries: Vec::new(),
            }),
            detach: None,
            batch_members: Vec::new(),
        })
        .unwrap();
    let memory = GuestMemory::new();
    let trampolines = DynamicTrampolines::default();
    let name = ImportName::Name("BinkOpen".to_owned());
    assert_eq!(
        modules.procedure_address(&memory, NO_TABLE_BASE, &name, &trampolines),
        Some(trampolines.expose(BUILTIN_INDEX))
    );
    assert_eq!(
        modules.procedure_address(&memory, EMPTY_TABLE_BASE, &name, &trampolines),
        None
    );
}

/// A unique empty host directory for beside-executable fixtures.
fn beside_exe_fixture_dir(tag: &str) -> std::path::PathBuf {
    let unique = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos())
        .unwrap_or(0);
    let dir = std::env::temp_dir().join(format!(
        "xenora-beside-exe-{tag}-{}-{unique}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).expect("beside-exe fixture directory");
    dir
}

/// `mov rax, sentinel; mov dword [rax], value; mov eax, 1; hlt`:
/// a `DllMain` that records that it ran, answers TRUE, and stops the
/// interpreter instead of returning to a caller address.
fn dll_main_sentinel_code(sentinel: u64, value: u32) -> Vec<u8> {
    let mut code = vec![0x48, 0xb8];
    code.extend_from_slice(&sentinel.to_le_bytes());
    code.extend_from_slice(&[0xc7, 0x00]);
    code.extend_from_slice(&value.to_le_bytes());
    code.extend_from_slice(&[0xb8, 1, 0, 0, 0, 0xf4]);
    code
}

#[test]
fn load_library_admits_beside_exe_dll_and_runs_dll_main_deps_first() {
    // A title DLL neither provisioned nor statically discovered, with
    // its own beside-executable dependency, loads late through the
    // same prepare/map/bind/initialize path as a `--module` image:
    // the dependency's DllMain runs first, then the root's.
    let dir = beside_exe_fixture_dir("late");
    let dep_sentinel = 0x12f00;
    let late_sentinel = 0x12f10;
    let mut dep = build_exports_image(&ExportSpec {
        module_name: "dep.dll",
        slots: &[slot(Target::Export, &["DepExport"])],
    });
    put32(&mut dep, OPTIONAL + 16, CODE_RVA);
    put(
        &mut dep,
        0x200,
        &dll_main_sentinel_code(dep_sentinel, 0x1122_3344),
    );
    let mut late = build_exports_image(&ExportSpec {
        module_name: "late.dll",
        slots: &[slot(Target::Export, &["LateExport"])],
    });
    put32(&mut late, OPTIONAL + 16, CODE_RVA);
    put(
        &mut late,
        0x200,
        &dll_main_sentinel_code(late_sentinel, 0x5566_7788),
    );
    // `late.dll` imports `dep.dll!DepExport` (ordinary import):
    // descriptor and one named 64-bit thunk, outside the exports.
    const DESC: u32 = 0x3200;
    const DLL: u32 = 0x3240;
    const LOOKUP: u32 = 0x3280;
    const IAT: u32 = 0x32a0;
    const NAME: u32 = 0x32c0;
    put32(&mut late, OPTIONAL + 120, DESC);
    put32(&mut late, OPTIONAL + 124, 40);
    put32_rva(&mut late, DESC, LOOKUP);
    put32_rva(&mut late, DESC + 12, DLL);
    put32_rva(&mut late, DESC + 16, IAT);
    put(&mut late, data_offset(DLL), b"dep.dll");
    put(&mut late, data_offset(NAME) + 2, b"DepExport");
    put(
        &mut late,
        data_offset(LOOKUP),
        &u64::from(NAME).to_le_bytes(),
    );
    put(&mut late, data_offset(IAT), &u64::from(NAME).to_le_bytes());
    std::fs::write(dir.join("Dep.dll"), &dep).unwrap();
    std::fs::write(dir.join("late.dll"), &late).unwrap();

    let mut registry = ImportRegistry::new();
    let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
    // argv[0] is the full program path, as the runner supplies it; the
    // beside-executable directory is derived from it.
    let argv0 = dir.join("game.exe");
    state
        .set_program_arguments(&[argv0.to_str().unwrap()])
        .unwrap();
    register_standard_services(&mut registry, Arc::clone(&state));
    // Empty closed-world store: neither DLL is provisioned.
    state.set_provisioned_modules(crate::module_store::ProvisionedModuleStore::new());
    let mut memory = GuestMemory::new();
    memory
        .map_region(0, 0x1000, MemoryPermissions::READ_WRITE)
        .unwrap();
    memory
        .map_region(0x10000, 0x3000, MemoryPermissions::READ_WRITE)
        .unwrap();
    memory
        .write_u64(crate::startup::TEB_TLS_POINTER, 0x12000)
        .unwrap();
    memory.write_bytes(0x10000, b"late.dll\0").unwrap();
    let mut cpu = CpuState::default();
    cpu.set(Register::Rcx, 0x10000);
    let CallbackStart::Call {
        mut task,
        entry,
        args,
    } = registry
        .start_callback_task(
            LOADER_API,
            &ImportName::Name("LoadLibraryA".to_owned()),
            &Win64Args::new(&cpu),
            cpu.gs_base,
            &mut memory,
            0x10f00,
        )
        .unwrap()
    else {
        panic!(
            "beside-executable late load must start DllMain: {}",
            state.last_error(0)
        );
    };
    // Dependencies first: the first initializer is dep.dll's DllMain.
    let dep_base = args[0];
    assert_eq!(entry, dep_base + u64::from(CODE_RVA));
    {
        let mut guest = CpuState::new(entry, 0x12100);
        guest.set(Register::Rcx, dep_base);
        guest.set(Register::Rdx, 1);
        let result = crate::cpu::Interpreter::new(guest, &mut memory, 16).run();
        assert_eq!(result.exit_reason, crate::cpu::ExitReason::Halt);
    }
    assert_eq!(memory.read_u32(dep_sentinel), Ok(0x1122_3344));
    let crate::imports::CallbackStep::Call { entry, args } =
        task.resume(1, 0, &mut memory).unwrap()
    else {
        panic!("root initializer must follow its dependency");
    };
    let late_base = args[0];
    assert_eq!(entry, late_base + u64::from(CODE_RVA));
    assert_ne!(late_base, dep_base);
    {
        let mut guest = CpuState::new(entry, 0x12100);
        guest.set(Register::Rcx, late_base);
        guest.set(Register::Rdx, 1);
        let result = crate::cpu::Interpreter::new(guest, &mut memory, 16).run();
        assert_eq!(result.exit_reason, crate::cpu::ExitReason::Halt);
    }
    assert_eq!(memory.read_u32(late_sentinel), Ok(0x5566_7788));
    assert!(matches!(
        task.resume(1, 0, &mut memory).unwrap(),
        crate::imports::CallbackStep::Return(handle) if handle == late_base
    ));
    let modules = registry.module_catalog.get().unwrap();
    assert_eq!(modules.handle_for_normalized("late.dll"), Some(late_base));
    assert_eq!(modules.handle_for_normalized("dep.dll"), Some(dep_base));
    // The dependent import bound to the dependency image export.
    assert_eq!(
        memory.read_u64(late_base + u64::from(IAT)),
        Ok(dep_base + u64::from(CODE_RVA))
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn load_library_beside_exe_never_shadows_host_provided() {
    // Beside-executable files carrying host-provided names are never
    // admitted: built-ins keep their identity handles and other HLE
    // names stay unresolved rather than loading the title file.
    let dir = beside_exe_fixture_dir("host");
    for name in ["kernel32.dll", "user32.dll"] {
        let bytes = build_exports_image(&ExportSpec {
            module_name: if name == "kernel32.dll" {
                "kernel32.dll"
            } else {
                "user32.dll"
            },
            slots: &[slot(Target::Export, &["Example"])],
        });
        std::fs::write(dir.join(name), bytes).unwrap();
    }
    let mut registry = ImportRegistry::new();
    let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
    let argv0 = dir.join("game.exe");
    state
        .set_program_arguments(&[argv0.to_str().unwrap()])
        .unwrap();
    register_standard_services(&mut registry, Arc::clone(&state));
    state.set_provisioned_modules(crate::module_store::ProvisionedModuleStore::new());
    let mut memory = GuestMemory::new();
    memory
        .map_region(0x10000, 0x1000, MemoryPermissions::READ_WRITE)
        .unwrap();
    memory.write_bytes(0x10000, b"kernel32.dll\0").unwrap();
    memory.write_bytes(0x10100, b"user32.dll\0").unwrap();
    memory.write_bytes(0x10200, b"..\\late.dll\0").unwrap();
    let load = |memory: &mut GuestMemory, name| {
        let mut cpu = CpuState::default();
        cpu.set(Register::Rcx, name);
        match registry
            .start_callback_task(
                LOADER_API,
                &ImportName::Name("LoadLibraryA".to_owned()),
                &Win64Args::new(&cpu),
                cpu.gs_base,
                memory,
                0x10f00,
            )
            .unwrap()
        {
            CallbackStart::Return(value) => value,
            CallbackStart::Call { .. } => {
                panic!("host-provided name must not start an initializer")
            }
        }
    };
    assert_eq!(load(&mut memory, 0x10000), MODULE_BASE);
    assert_eq!(load(&mut memory, 0x10100), 0);
    assert_eq!(state.last_error(0), MODULE_NOT_FOUND);
    let modules = registry.module_catalog.get().unwrap();
    assert_eq!(modules.handle_for_normalized("user32.dll"), None);
    // A separator-bearing name is not a flat beside-executable name.
    assert_eq!(load(&mut memory, 0x10200), 0);
    assert_eq!(state.last_error(0), MODULE_NOT_FOUND);
    let _ = std::fs::remove_dir_all(&dir);
}

/// Beside-executable registry+state standing in for the runner: argv[0]
/// points inside `dir`, standard services (including the fallback Bink
/// fixture) are registered, and the shared provisioned store is empty.
fn beside_bink_setup(dir: &std::path::Path) -> (Arc<ServicesState>, ImportRegistry) {
    let mut registry = ImportRegistry::new();
    let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
    state
        .set_program_arguments(&[dir.join("game.exe").to_str().unwrap()])
        .unwrap();
    register_standard_services(&mut registry, Arc::clone(&state));
    state.set_provisioned_modules(crate::module_store::ProvisionedModuleStore::new());
    (state, registry)
}

fn beside_bink_memory() -> GuestMemory {
    let mut memory = GuestMemory::new();
    memory
        .map_region(0, 0x1000, MemoryPermissions::READ_WRITE)
        .unwrap();
    memory
        .map_region(0x10000, 0x3000, MemoryPermissions::READ_WRITE)
        .unwrap();
    memory
        .write_u64(crate::startup::TEB_TLS_POINTER, 0x12000)
        .unwrap();
    memory
}

fn load_library_a(registry: &ImportRegistry, memory: &mut GuestMemory, name: u64) -> u64 {
    let mut cpu = CpuState::default();
    cpu.set(Register::Rcx, name);
    match registry
        .start_callback_task(
            LOADER_API,
            &ImportName::Name("LoadLibraryA".to_owned()),
            &Win64Args::new(&cpu),
            cpu.gs_base,
            memory,
            0x10f00,
        )
        .unwrap()
    {
        CallbackStart::Return(value) => value,
        CallbackStart::Call { .. } => {
            panic!("entry-point-free fixture must not start an initializer")
        }
    }
}

#[test]
fn load_library_beside_exe_bink_wins_over_fallback_fixture() {
    // The real `Bink2Scarlett.dll` beside the executable must load by name
    // and win over the fallback HLE fixture registered under the same
    // module name: standard services hold the fixture keys, yet the load
    // maps the title image and its `BinkOpenWithOptions` export resolves
    // inside that image, never to a fixture trampoline.
    let dir = beside_exe_fixture_dir("bink");
    let bink = build_exports_image(&ExportSpec {
        module_name: "Bink2Scarlett.dll",
        slots: &[slot(Target::Export, &["BinkOpen", "BinkOpenWithOptions"])],
    });
    std::fs::write(dir.join("Bink2Scarlett.dll"), &bink).unwrap();
    let (state, registry) = beside_bink_setup(&dir);
    let mut memory = beside_bink_memory();
    memory.write_bytes(0x10000, b"Bink2Scarlett.dll\0").unwrap();

    let handle = load_library_a(&registry, &mut memory, 0x10000);
    assert_ne!(
        handle,
        0,
        "beside-exe Bink must load: {}",
        state.last_error(0)
    );
    let modules = registry.module_catalog.get().unwrap();
    assert_eq!(
        modules.handle_for_normalized("bink2scarlett.dll"),
        Some(handle)
    );
    assert_eq!(
        modules.procedure_address(
            &memory,
            handle,
            &ImportName::Name("BinkOpenWithOptions".to_owned()),
            &DynamicTrampolines::default(),
        ),
        Some(handle + u64::from(CODE_RVA)),
        "BinkOpenWithOptions must resolve from the real image, not the fixture",
    );
    // Admission happened on a cloned store: the shared store stays empty.
    assert!(
        state
            .provisioned_modules()
            .unwrap()
            .get("bink2scarlett.dll")
            .is_none()
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn load_library_beside_exe_transitive_bink_dep_wins_over_fixture() {
    // A beside-executable consumer importing the real Bink by name must
    // bind its `BinkOpenWithOptions` slot to the admitted title image
    // (transitive beside admission), not to the fallback fixture that
    // the service registry could otherwise supply for the same key.
    let dir = beside_exe_fixture_dir("binkdep");
    let bink = build_exports_image(&ExportSpec {
        module_name: "Bink2Scarlett.dll",
        slots: &[slot(Target::Export, &["BinkOpenWithOptions"])],
    });
    std::fs::write(dir.join("Bink2Scarlett.dll"), &bink).unwrap();
    let mut consumer = build_exports_image(&ExportSpec {
        module_name: "latebink.dll",
        slots: &[slot(Target::Export, &["LateExport"])],
    });
    const DESC: u32 = 0x3200;
    const DLL: u32 = 0x3240;
    const LOOKUP: u32 = 0x3280;
    const IAT: u32 = 0x32a0;
    const NAME: u32 = 0x32c0;
    put32(&mut consumer, OPTIONAL + 120, DESC);
    put32(&mut consumer, OPTIONAL + 124, 40);
    put32_rva(&mut consumer, DESC, LOOKUP);
    put32_rva(&mut consumer, DESC + 12, DLL);
    put32_rva(&mut consumer, DESC + 16, IAT);
    put(&mut consumer, data_offset(DLL), b"Bink2Scarlett.dll");
    put(&mut consumer, data_offset(NAME) + 2, b"BinkOpenWithOptions");
    put(
        &mut consumer,
        data_offset(LOOKUP),
        &u64::from(NAME).to_le_bytes(),
    );
    put(
        &mut consumer,
        data_offset(IAT),
        &u64::from(NAME).to_le_bytes(),
    );
    std::fs::write(dir.join("latebink.dll"), &consumer).unwrap();

    let (state, registry) = beside_bink_setup(&dir);
    let mut memory = beside_bink_memory();
    memory.write_bytes(0x10000, b"latebink.dll\0").unwrap();

    let consumer_handle = load_library_a(&registry, &mut memory, 0x10000);
    assert_ne!(
        consumer_handle,
        0,
        "beside-exe consumer must load: {}",
        state.last_error(0)
    );
    let modules = registry.module_catalog.get().unwrap();
    let bink_base = modules
        .handle_for_normalized("bink2scarlett.dll")
        .expect("transitive Bink dependency must be admitted and registered");
    assert_eq!(
        memory.read_u64(consumer_handle + u64::from(IAT)),
        Ok(bink_base + u64::from(CODE_RVA)),
        "consumer BinkOpenWithOptions slot must bind the real image export",
    );
    let _ = std::fs::remove_dir_all(&dir);
}
