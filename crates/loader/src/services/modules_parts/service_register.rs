pub(super) fn register(registry: &mut ImportRegistry, state: &Arc<ServicesState>) {
    let modules = registry.module_catalog.clone();
    state.set_thread_module_catalog(modules.clone());
    let catalog = |modules: &ModuleCatalog| modules.clone();

    let notification_catalog = modules.clone();
    let notification_state = Arc::clone(state);
    registry.register_with_status(
        KERNEL32,
        "DisableThreadLibraryCalls",
        ServiceStatus::Partial,
        move |args, cpu, memory| {
            let modules = notification_catalog.get().expect("module catalog");
            let mut dynamic = modules.dynamic.lock().expect("dynamic module catalog");
            let Some(&index) = dynamic.by_base.get(&args.rcx) else {
                return notification_state.fail(cpu.gs_base, ERROR_INVALID_HANDLE, 0);
            };
            if memory.module_has_runtime_tls(args.rcx) {
                return notification_state.fail(cpu.gs_base, ERROR_INVALID_PARAMETER, 0);
            }
            if dynamic.notifying != 0 || dynamic.modules[index].phase == ModulePhase::Unloading {
                return notification_state.fail(cpu.gs_base, ERROR_NOT_SUPPORTED, 0);
            }
            dynamic.modules[index].thread_notifications_disabled = true;
            Ok(1)
        },
    );
    registry.alias(LOADER_API, KERNEL32, "DisableThreadLibraryCalls");

    for (symbol, wide, extended) in [
        ("LoadLibraryA", false, false),
        ("LoadLibraryW", true, false),
        ("LoadLibraryExA", false, true),
        ("LoadLibraryExW", true, true),
    ] {
        let state = Arc::clone(state);
        let load_state = Arc::clone(&state);
        let modules = catalog(&modules);
        registry.register_callback_task(
            KERNEL32,
            symbol,
            ServiceStatus::Partial,
            move |args, teb, memory, _scratch| {
                let catalog_handle = modules.clone();
                let modules = modules.get().expect("built-in module catalog");
                if modules.notifying() || state.process_shutdown_started() {
                    return state.fail(teb, ERROR_NOT_SUPPORTED, CallbackStart::Return(0));
                }
                let flags = if extended { args.r8 as u32 } else { 0 };
                let diagnostic = std::env::var_os("XENORA_MODULE_TRACE").is_some();
                if diagnostic {
                    eprintln!(
                        "[module-load] entry flags={flags:#x} file-handle={:#x} name-pointer={:#x}",
                        args.rdx, args.rcx
                    );
                }
                if extended
                    && (args.rdx != 0
                        || flags & (AS_DATAFILE | AS_DATAFILE_EXCLUSIVE)
                            == AS_DATAFILE | AS_DATAFILE_EXCLUSIVE)
                {
                    if diagnostic {
                        eprintln!(
                            "[module-load] result=invalid-parameter last-error={ERROR_INVALID_PARAMETER}"
                        );
                    }
                    return state.fail(teb, ERROR_INVALID_PARAMETER, CallbackStart::Return(0));
                }
                if flags & !(DATA_FLAGS | SEARCH_FLAGS) != 0 {
                    if diagnostic {
                        eprintln!(
                            "[module-load] result=unsupported-flags last-error={ERROR_NOT_SUPPORTED}"
                        );
                    }
                    return state.fail(teb, ERROR_NOT_SUPPORTED, CallbackStart::Return(0));
                }
                let data_load = flags & DATA_FLAGS != 0;
                // Already-loaded executable module: count one more reference.
                let existing = match args.rcx {
                    0 => None,
                    name => modules
                        .named(memory, name, wide)
                        .map_err(ExitReason::MemoryFault)?,
                };
                // A transitioning dynamic module remains named even when
                // the last counted reference has already been removed.
                if existing.is_some_and(|handle| !modules.can_acquire_dynamic_reference(handle)) {
                    return state.fail(teb, ERROR_NOT_SUPPORTED, CallbackStart::Return(0));
                }
                let existing = existing.filter(|handle| {
                    !data_load
                        || modules
                            .references
                            .lock()
                            .expect("module references")
                            .is_loaded(memory, *handle)
                });
                if let Some(handle) = existing {
                    let mut references = modules.references.lock().expect("module references");
                    if !references.add(handle) {
                        return state.fail(teb, ERROR_NOT_ENOUGH_MEMORY, CallbackStart::Return(0));
                    }
                    if diagnostic {
                        eprintln!("[module-load] result=resident handle={handle:#x} flags={flags:#x}");
                    }
                    return Ok(CallbackStart::Return(handle));
                }
                // Not loaded: the provisioned store is the primary source.
                // Only a name absent from the store may fall back to the
                // bounded beside-executable directory (see below); a name
                // the store holds but the search flags reject stays rejected.
                if args.rcx == 0 {
                    return state.fail(teb, MODULE_NOT_FOUND, CallbackStart::Return(0));
                }
                let Some(name) =
                    read_name(memory, args.rcx, wide).map_err(ExitReason::MemoryFault)?
                else {
                    return state.fail(teb, MODULE_NOT_FOUND, CallbackStart::Return(0));
                };
                let canonical = crate::module_graph::normalize_module_reference(&name);
                if diagnostic {
                    eprintln!(
                        "[module-load] requested={name:?} normalized={canonical:?} flags={flags:#x} data_load={data_load}"
                    );
                }
                let Some(store) = load_state.provisioned_modules() else {
                    if diagnostic {
                        eprintln!(
                            "[module-load] result=missing-store last-error={MODULE_NOT_FOUND}"
                        );
                    }
                    return state.fail(teb, MODULE_NOT_FOUND, CallbackStart::Return(0));
                };
                if diagnostic {
                    eprintln!(
                        "[module-load] provisioned={:?}",
                        store.modules()
                            .map(|module| (module.canonical_name(), module.location()))
                            .collect::<Vec<_>>()
                    );
                }
                // Beside-executable fallback, on a clone so the shared
                // provisioned store is never mutated by a guest request:
                // only when the name is absent from the store entirely.
                // The directory is the store's recorded one when the host
                // set it, otherwise the directory of argv[0]'s program
                // path. Admission excludes every host-provided name, so a
                // title file can never shadow an HLE/built-in module; the
                // admitted snapshot then flows through the same
                // prepare/map/bind/initialize machinery as a `--module`
                // provisioned load (datafile loads take the same snapshot
                // path). Search-flag filtering below still applies: a
                // beside-executable admission sits at the application
                // location.
                let mut resolved_store = (*store).clone();
                if resolved_store.get(&canonical).is_none() {
                    if resolved_store.beside_exe_dir().is_none()
                        && let Some(dir) = beside_exe_directory(&load_state)
                    {
                        resolved_store.set_beside_exe_dir(dir);
                    }
                    match resolved_store.admit_beside_exe(&canonical, |candidate| {
                        modules.host_owned_module(candidate, &load_state)
                    }) {
                        Ok(admitted) => {
                            if diagnostic {
                                eprintln!(
                                    "[module-load] beside-exe-exact={canonical:?} admitted={admitted}"
                                );
                            }
                        }
                        Err(error) => {
                            use crate::module_store::ModuleStoreError;
                            let code = match error {
                                ModuleStoreError::InvalidImage { .. }
                                | ModuleStoreError::InvalidImportTable { .. }
                                | ModuleStoreError::InvalidExportTable { .. } => {
                                    ERROR_BAD_EXE_FORMAT
                                }
                                // A separator/drive-bearing or otherwise
                                // non-flat name is simply not in the flat
                                // beside-executable namespace.
                                ModuleStoreError::InvalidName { .. } => MODULE_NOT_FOUND,
                                ModuleStoreError::TooManyModules { .. }
                                | ModuleStoreError::AggregateBudgetExceeded { .. } => {
                                    ERROR_NOT_ENOUGH_MEMORY
                                }
                                ModuleStoreError::BesideImageUnreadable { .. } => {
                                    ERROR_BAD_EXE_FORMAT
                                }
                                ModuleStoreError::DuplicateModule { .. }
                                | ModuleStoreError::ServiceNameCollision { .. } => {
                                    MODULE_NOT_FOUND
                                }
                            };
                            if diagnostic {
                                eprintln!(
                                    "[module-load] result=beside-exe-admission-failed last-error={code} detail={error}"
                                );
                            }
                            return state.fail(teb, code, CallbackStart::Return(0));
                        }
                    }
                }
                let Some(snapshot) = resolved_store
                    .get(&canonical)
                    .filter(|module| matches_search(module.location(), flags))
                else {
                    if diagnostic {
                        let reason = if resolved_store.get(&canonical).is_some() {
                            "search-location-rejected"
                        } else {
                            "module-not-provisioned"
                        };
                        eprintln!("[module-load] result={reason} last-error={MODULE_NOT_FOUND}");
                    }
                    return state.fail(teb, MODULE_NOT_FOUND, CallbackStart::Return(0));
                };
                if data_load {
                    let mut data = modules.data.lock().expect("data module mappings");
                    if data.mappings.len() >= MAX_DATA_MAPPINGS {
                        return state.fail(teb, ERROR_NOT_ENOUGH_MEMORY, CallbackStart::Return(0));
                    }
                    let Some(serial) = data.serial.checked_add(1) else {
                        return state.fail(teb, ERROR_NOT_ENOUGH_MEMORY, CallbackStart::Return(0));
                    };
                    let base = match crate::module_runtime::map_module_data(
                        snapshot.bytes(),
                        flags & AS_IMAGE_RESOURCE != 0,
                        memory,
                    ) {
                        Ok(base) => base,
                        Err(error) => {
                            let code = match error {
                                crate::pe::PeError::SectionMappingError(
                                    MemoryError::AllocationFailed,
                                ) => ERROR_NOT_ENOUGH_MEMORY,
                                _ => ERROR_BAD_EXE_FORMAT,
                            };
                            return state.fail(teb, code, CallbackStart::Return(0));
                        }
                    };
                    let tag = if flags & AS_IMAGE_RESOURCE != 0 { 2 } else { 1 };
                    let handle = DATA_HANDLE_BASE + u64::from(serial) * 4 + tag;
                    data.serial = serial;
                    data.mappings.insert(handle, base);
                    return Ok(CallbackStart::Return(handle));
                }
                let selected_store = resolved_store.selected(|module| {
                    matches_search(module.location(), flags)
                        || modules
                            .handle_for_normalized(module.canonical_name())
                            .is_some()
                });
                let tls_base = memory
                    .read_u64(teb + crate::startup::TEB_TLS_POINTER)
                    .map_err(ExitReason::MemoryFault)?;
                let other_tls_bases = match state.other_static_tls_arrays(teb, tls_base, memory) {
                    Ok(arrays) => arrays,
                    Err(_) => {
                        return state.fail(teb, ERROR_DLL_INIT_FAILED, CallbackStart::Return(0));
                    }
                };
                let keys = modules.runtime_keys.as_ref().expect("runtime service keys");
                let preparation =
                    match crate::module_runtime::prepare_runtime_module_load(
                        &selected_store,
                        &canonical,
                        keys,
                        modules,
                        tls_base,
                        &other_tls_bases,
                        memory,
                    ) {
                        Ok(preparation) => preparation,
                        Err(error) => {
                            let code = match error {
                        crate::module_runtime::RuntimeLoadError::BindingFailures { code, .. } => code,
                        crate::module_runtime::RuntimeLoadError::UnknownModule { .. } => {
                            MODULE_NOT_FOUND
                        }
                        crate::module_runtime::RuntimeLoadError::MissingImageExport { .. } => {
                            PROCEDURE_NOT_FOUND
                        }
                        crate::module_runtime::RuntimeLoadError::UnsupportedDataImport { .. }
                        | crate::module_runtime::RuntimeLoadError::StubService { .. }
                        | crate::module_runtime::RuntimeLoadError::SharedCycle { .. }
                        | crate::module_runtime::RuntimeLoadError::TransitioningProvider { .. } => {
                            ERROR_NOT_SUPPORTED
                        }
                        _ => ERROR_DLL_INIT_FAILED,
                    };
                            if diagnostic {
                                eprintln!("[module-load] result=preparation-failed last-error={code} detail={error}");
                            }
                            return state.fail(teb, code, CallbackStart::Return(0));
                        }
                    };
                // Registration publishes each image in the catalog before its
                // initializer runs, matching the visibility a `DllMain` expects
                // of its own module. Ownership is reference-counted, but another
                // load cannot acquire the image until initialization completes.
                let bases: Vec<u64> = preparation
                    .registrations
                    .iter()
                    .map(|(_, base, _, _)| *base)
                    .collect();
                // Capture each module's detach initializers from the attach
                // sequence before it is consumed: the same TLS callbacks and
                // DllMain entry run again with the detach reason when the
                // module unloads.
                let mut detach_inits: std::collections::BTreeMap<
                    u64,
                    crate::services::modules::DetachInit,
                > = std::collections::BTreeMap::new();
                for call in &preparation.initializers {
                    let base = call.args[0];
                    let init = detach_inits.entry(base).or_insert_with(|| {
                        crate::services::modules::DetachInit {
                            tls_callbacks: Vec::new(),
                            dll_main: 0,
                        }
                    });
                    if call.dll_main {
                        init.dll_main = call.entry;
                    } else {
                        init.tls_callbacks.push(call.entry);
                    }
                }
                for (name, base, size, exports) in preparation.registrations {
                    let detach = detach_inits.get(&base).cloned();
                    let batch_members = preparation
                        .dependencies
                        .get(&base)
                        .cloned()
                        .unwrap_or_default();
                    if modules
                        .register_dynamic(crate::services::modules::DynamicModuleRegistration {
                            name,
                            base,
                            size,
                            exports,
                            detach,
                            batch_members,
                        })
                        .is_err()
                    {
                        return state.fail(teb, ERROR_DLL_INIT_FAILED, CallbackStart::Return(0));
                    }
                    modules.set_dynamic_phase(base, ModulePhase::Initializing);
                }
                // Publish each incoming edge only after the whole fresh
                // batch has been registered, before any guest initializer.
                for &base in preparation
                    .additional_refs
                    .iter()
                    .chain(&preparation.resident_refs)
                {
                    assert!(
                        modules.increment_count(base),
                        "reference increase was preflighted"
                    );
                }
                if preparation.cyclic_batch {
                    modules.restrict_cycle_batch_members(&bases, preparation.root_handle);
                }
                // Static TLS replication publishes with the catalog: workers
                // created afterwards initialize correct storage for the
                // runtime-loaded modules through the shared template list.
                state.append_static_tls_templates(preparation.tls_templates.clone());
                // Batch modules carry no process-resident pin: one count is
                // the batch's own reference, so the root unloads when the
                // guest's count reaches zero and the cascade then drops the
                // batch reference of every member in reverse order.
                let mut calls: std::collections::VecDeque<_> = preparation.initializers.into();
                match calls.pop_front() {
                    None => {
                        for &base in &bases {
                            modules.set_dynamic_phase(base, ModulePhase::Ready);
                        }
                        Ok(CallbackStart::Return(preparation.root_handle))
                    }
                    Some(first) => {
                        let task = crate::module_runtime::RuntimeLoadTask {
                            calls,
                            handle: preparation.root_handle,
                            pending_dll_main: first.dll_main,
                            state: Arc::clone(&load_state),
                            catalog: catalog_handle,
                            tls_templates: state.static_tls_templates_shared(),
                            bases,
                            resident_refs: preparation.resident_refs,
                            failure_unload: None,
                            initialized: Vec::new(),
                            in_flight: first.args[0],
                            unwinding: false,
                        };
                        Ok(CallbackStart::Call {
                            task: Box::new(task),
                            entry: first.entry,
                            args: first.args,
                        })
                    }
                }
            },
        );
    }

    let release = catalog(&modules);
    let release_state = Arc::clone(state);
    let release_trampolines = registry.dynamic_trampolines();
    registry.register_callback_task(
        KERNEL32,
        "FreeLibrary",
        ServiceStatus::Implemented,
        move |args, teb, memory, _scratch| {
            let catalog_handle = release.clone();
            let modules = release.get().expect("built-in module catalog");
            if modules.notifying() || release_state.process_shutdown_started() {
                return release_state.fail(teb, ERROR_NOT_SUPPORTED, CallbackStart::Return(0));
            }
            {
                let mut data = modules.data.lock().expect("data module mappings");
                if let Some(&base) = data.mappings.get(&args.rcx) {
                    if !memory.release_module_data(base) {
                        return release_state.fail(
                            teb,
                            ERROR_INVALID_HANDLE,
                            CallbackStart::Return(0),
                        );
                    }
                    data.mappings.remove(&args.rcx);
                    return Ok(CallbackStart::Return(1));
                }
            }
            if !modules.can_acquire_dynamic_reference(args.rcx) {
                return release_state.fail(teb, ERROR_NOT_SUPPORTED, CallbackStart::Return(0));
            }
            let unload_dynamic = {
                let mut references = modules.references.lock().expect("module references");
                let Some(count) = references.counts.get_mut(&args.rcx) else {
                    return release_state.fail(
                        teb,
                        ERROR_INVALID_HANDLE,
                        crate::imports::CallbackStart::Return(0),
                    );
                };
                *count -= 1;
                if *count != 0 {
                    return Ok(crate::imports::CallbackStart::Return(1));
                }
                references.counts.remove(&args.rcx);
                if references.is_loaded(memory, args.rcx) {
                    return Ok(crate::imports::CallbackStart::Return(1));
                }
                if let Some(exports) = modules.exports.get(&args.rcx) {
                    release_trampolines.revoke(exports.values().copied());
                    return Ok(crate::imports::CallbackStart::Return(1));
                }
                modules.is_dynamic_module(args.rcx)
            };
            if !unload_dynamic {
                return Ok(crate::imports::CallbackStart::Return(1));
            }
            // Drive the same dependency task whether or not the root has
            // callbacks. A zero-reference dependency releases its own edges
            // only once its detach sequence finishes.
            let mut task = crate::module_runtime::RuntimeUnloadTask::new(
                args.rcx,
                catalog_handle,
                Arc::clone(&release_state),
            );
            match crate::imports::CallbackTask::resume(&mut task, 0, teb, memory)? {
                crate::imports::CallbackStep::Return(value) => {
                    Ok(crate::imports::CallbackStart::Return(value))
                }
                crate::imports::CallbackStep::Call { entry, args } => {
                    Ok(crate::imports::CallbackStart::Call {
                        task: Box::new(task),
                        entry,
                        args,
                    })
                }
            }
        },
    );

    for symbol in ["FreeLibrary"] {
        for module in LOADER_APIS {
            registry.alias(module, KERNEL32, symbol);
        }
        registry.set_status(KERNEL32, symbol, ServiceStatus::Partial);
    }
    for symbol in [
        "LoadLibraryA",
        "LoadLibraryW",
        "LoadLibraryExA",
        "LoadLibraryExW",
    ] {
        for module in LOAD_LIBRARY_APIS {
            registry.alias(module, KERNEL32, symbol);
        }
        // Not on Microsoft's list, but registered here before it was checked.
        registry.alias(LOADER_API, KERNEL32, symbol);
        registry.set_status(KERNEL32, symbol, ServiceStatus::Partial);
    }

    // PHOENIX 186: The closed-world runtime has no host shell broker.
    // Reject external launches with the documented ShellExecute error, not
    // a fake HINSTANCE or an attempt to execute arbitrary host applications.
    if !registry.has_binding("shell32.dll", "ShellExecuteW") {
        let shell_state = Arc::clone(state);
        registry.register_with_status(
            "shell32.dll",
            "ShellExecuteW",
            ServiceStatus::Partial,
            move |_, cpu, _| shell_state.fail(cpu.gs_base, 5, 5u64),
        );
    }
    register_phoenix_delay(registry, state, &modules);
}
