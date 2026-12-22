/// Register an `E_NOTIMPL` stub slot (error-complete: the caller fails
/// instead of waiting on an answer Xenora does not model).
fn register_stub_slot(
    registry: &mut ImportRegistry,
    module: &str,
    name: &str,
    shared: Arc<Mutex<Inner>>,
) {
    registry.register_with_status(module, name, ServiceStatus::Stub, move |args, _, _| {
        Ok(not_implemented(&shared, args))
    });
}

fn expose(registry: &ImportRegistry, module: &str, symbol: &str) -> Result<u64, &'static str> {
    let index = registry
        .service_index(module, symbol)
        .ok_or("interface slot registration missing")?;
    Ok(registry.dynamic_trampolines().expose(index))
}

/// Register the six private exports and `DllCanUnloadNow` under
/// `xgameruntime.dll`.
///
/// Call before the standard services, so the synthetic runtime module's export
/// table captures the names and `GetProcAddress` resolves them. Interface
/// slots are bound later with [`PrivateRuntimeApi::bind_interface_slots`],
/// after the named exports they forward to exist.
pub fn register_private_runtime_exports(
    registry: &mut ImportRegistry,
    state: &Arc<ServicesState>,
) -> Result<PrivateRuntimeApi, &'static str> {
    if registry.is_image_provider(DLL)
        || EXPORTS.iter().any(|(name, ordinal)| {
            registry.has_binding(DLL, name)
                || registry.has_binding_key(DLL, &ImportName::Ordinal(*ordinal))
        })
    {
        return Err("runtime export ownership conflict");
    }
    let inner = Arc::new(Mutex::new(Inner {
        state: Arc::downgrade(state),
        next_token: 1,
        ..Inner::default()
    }));

    for (generation, name) in [
        "InitializeApiImpl",
        "InitializeApiImplEx",
        "InitializeApiImplEx2",
    ]
    .into_iter()
    .enumerate()
    {
        let shared = Arc::clone(&inner);
        registry.register_with_status(DLL, name, ServiceStatus::Partial, move |args, _, memory| {
            Ok(initialize(&shared, generation as u8, name, args, memory))
        });
    }
    let shared = Arc::clone(&inner);
    registry.register_with_status(
        DLL,
        "QueryApiImpl",
        ServiceStatus::Partial,
        move |args, _, memory| query_api_impl(&shared, args, memory),
    );
    let shared = Arc::clone(&inner);
    registry.register_with_status(
        DLL,
        "UninitializeApiImpl",
        ServiceStatus::Partial,
        move |_, _, _| Ok(uninitialize(&shared)),
    );
    let shared = Arc::clone(&inner);
    registry.register_with_status(
        DLL,
        "XErrorReport",
        ServiceStatus::Partial,
        move |args, _, memory| error_report(&shared, args, memory),
    );
    let shared = Arc::clone(&inner);
    registry.register_with_status(
        DLL,
        "DllCanUnloadNow",
        ServiceStatus::Partial,
        move |_, _, _| Ok(dll_can_unload(&shared)),
    );

    for (name, ordinal) in EXPORTS {
        registry
            .try_ordinal_alias(DLL, name, ordinal)
            .map_err(|_| "runtime export ordinal conflict")?;
    }
    Ok(PrivateRuntimeApi { inner })
}

