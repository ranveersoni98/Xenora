// These are representation operations only. Do not interpret a version
// as proof of platform support, identity, authorization or entitlement.
fn split_version_words(raw: u64) -> (u32, u32) {
    (raw as u32, (raw >> 32) as u32)
}

/// Why an initialization attempt was refused, with the HRESULT it answers.
/// The reason exists so the trace can name the exact rejected input instead
/// of a generic invalid-arguments line.
struct InitReject {
    hresult: u64,
    reason: &'static str,
}

fn decode_init_request(
    generation: u8,
    args: &Win64Args,
    memory: &GuestMemory,
) -> Result<InitRequest, InitReject> {
    fn reject(hresult: u64, reason: &'static str) -> InitReject {
        InitReject { hresult, reason }
    }
    if generation > 2 {
        return Err(reject(E_INVALIDARG, "generation-out-of-range"));
    }
    // The no-mode wrapper supplies zero flags. The reference rejects flag
    // bits outside the low nibble; only 0 and 2 have fixture coverage here.
    let flags = if generation == 0 { 0 } else { args.r8 };
    if flags & !0xf != 0 {
        return Err(reject(E_INVALIDARG, "flags-outside-low-nibble"));
    }
    if flags != 0 && flags != 2 {
        return Err(reject(ERROR_NOT_SUPPORTED, "unsupported-mode"));
    }
    let mut options = false;
    if generation == 2 && args.r9 != 0 {
        // Admit only the documented default payload shape. Any other
        // payload (including an unreadable pointer) requests behaviour this
        // provider does not model: refuse it, never ignore it and never
        // fault on an unvalidated guest pointer.
        if !is_default_ex2_options(ex2_options_words(memory, args.r9)) {
            return Err(reject(ERROR_NOT_SUPPORTED, "unsupported-options"));
        }
        options = true;
    }
    if flags == 0 && (args.rcx > u64::from(u32::MAX) || args.rdx > u64::from(u32::MAX)) {
        return Err(reject(E_INVALIDARG, "version-word-too-wide"));
    }
    Ok(InitRequest {
        generation,
        gdk: args.rcx,
        services: args.rdx,
        mode: (generation != 0).then_some(flags as u8),
        options,
    })
}

fn initialize(
    inner: &Arc<Mutex<Inner>>,
    generation: u8,
    name: &'static str,
    args: &Win64Args,
    memory: &GuestMemory,
) -> u64 {
    eprintln!(
        "[runtime-private] api={name} raw-args rcx={:#018x} rdx={:#018x} r8={:#018x} r9={:#018x}",
        args.rcx, args.rdx, args.r8, args.r9
    );
    let request = match decode_init_request(generation, args, memory) {
        Ok(request) => request,
        Err(reject) => {
            eprintln!(
                "[runtime-private] api={name} result=rejected reason={} generation={generation} hresult={:#x}",
                reject.reason, reject.hresult
            );
            // Name the exact rejected input on one line (effective flags,
            // options pointer and, when readable, its payload words), but
            // sample repeats of the identical argument set so a guest retry
            // loop cannot flood the trace.
            if std::env::var_os("XENORA_MODULE_TRACE").is_some() {
                let words = if generation == 2 && args.r9 != 0 {
                    ex2_options_words(memory, args.r9)
                } else {
                    (None, None, None)
                };
                let key: InitRejectionKey = (
                    generation,
                    args.rcx,
                    args.rdx,
                    args.r8,
                    args.r9,
                    reject.hresult,
                    words.0,
                    words.1,
                    words.2,
                );
                let occurrence = inner
                    .lock()
                    .expect("private runtime state")
                    .record_init_rejection(key);
                if init_rejection_sampled(occurrence) {
                    let flags = if generation == 0 { 0 } else { args.r8 };
                    let mut line = format!(
                        "api={name} result=rejected reason={} generation={generation} \
                         flags={flags:#x} options={:#018x} gdk={:#x} services={:#x} \
                         hresult={:#x} occurrence={occurrence}",
                        reject.reason, args.r9, args.rcx, args.rdx, reject.hresult
                    );
                    if generation == 2 && args.r9 != 0 {
                        line.push_str(&format!(" options-words={}", format_options_words(words)));
                    }
                    trace(line);
                }
            }
            return reject.hresult;
        }
    };
    if request.mode == Some(2) {
        let (gdk_low, gdk_high) = split_version_words(request.gdk);
        let (services_low, services_high) = split_version_words(request.services);
        trace(format_args!(
            "api={name} encoding=split32 gdk_low={gdk_low} gdk_high={gdk_high} services_low={services_low} services_high={services_high}"
        ));
    }
    let mut inner = inner.lock().expect("private runtime state");
    let Some(refs) = inner.refs.checked_add(1) else {
        return E_UNEXPECTED;
    };
    inner.refs = refs;
    let changed = inner.request.is_some_and(|previous| previous != request);
    if inner.request.is_none() {
        inner.request = Some(request);
    }
    trace(format_args!(
        "api={name} generation={} gdk={} services={} mode={} options={} refs={} result=initialized",
        request.generation,
        request.gdk,
        request.services,
        request
            .mode
            .map_or_else(|| "none".to_owned(), |mode| mode.to_string()),
        if request.options { "present" } else { "none" },
        refs
    ));
    if changed {
        // The compatible implementation does not gate a later call on the
        // first version pair; the change is recorded, not invented into an
        // error the real runtime does not return.
        trace(format_args!(
            "api={name} result=version-pair-changed gdk={} services={}",
            request.gdk, request.services
        ));
    }
    S_OK
}

fn uninitialize(inner: &Arc<Mutex<Inner>>) -> u64 {
    let mut inner = inner.lock().expect("private runtime state");
    if inner.refs > 0 {
        inner.refs -= 1;
    }
    trace(format_args!(
        "api=UninitializeApiImpl active-objects={} refs={} result=uninitialized",
        inner.objects.len(),
        inner.refs
    ));
    S_OK
}

fn dll_can_unload(inner: &Arc<Mutex<Inner>>) -> u64 {
    let inner = inner.lock().expect("private runtime state");
    if inner.refs == 0
        && inner.objects.is_empty()
        && inner.user_objects.is_empty()
        && inner.storage_objects.is_empty()
        && inner.package_objects.is_empty()
        && inner.networking_objects.is_empty()
        && inner.display_objects.is_empty()
        && inner.speech_objects.is_empty()
        && inner.system_objects.is_empty()
        && inner.analytics_objects.is_empty()
        && inner.gameui_objects.is_empty()
        && inner.gamesave_objects.is_empty()
        && inner.store_objects.is_empty()
        && inner.game_title_objects.is_empty()
        && inner.game_features_objects.is_empty()
        && inner.game_invites_objects.is_empty()
        && inner.game_events_objects.is_empty()
        && inner.display_shell_objects.is_empty()
        && inner.display_capture_objects.is_empty()
        && inner.user_gamertag_objects.is_empty()
        && inner.user_device_objects.is_empty()
    {
        S_OK
    } else {
        S_FALSE
    }
}

fn bounded_message(memory: &GuestMemory, at: u64) -> Option<Vec<u8>> {
    if at == 0 {
        return Some(Vec::new());
    }
    let mut result = Vec::new();
    for index in 0..MAX_MESSAGE {
        let mut byte = [0];
        memory
            .read_bytes(at.checked_add(index as u64)?, &mut byte)
            .ok()?;
        if byte[0] == 0 {
            return Some(result);
        }
        result.push(byte[0]);
    }
    None
}

fn error_report(
    inner: &Arc<Mutex<Inner>>,
    args: &Win64Args,
    memory: &GuestMemory,
) -> Result<u64, ExitReason> {
    // A non-null message must be readable and bounded. Nothing is substituted
    // for a message this call cannot read.
    let Some(message) = bounded_message(memory, args.rdx) else {
        return Ok(E_INVALIDARG);
    };
    let mut inner = inner.lock().expect("private runtime state");
    if inner.reports.len() == MAX_REPORTS {
        inner.reports.pop_front();
    }
    inner.reports.push_back(ErrorRecord {
        status: args.rcx as u32,
        message,
    });
    // Local capture only: no telemetry leaves the process.
    Ok(S_OK)
}

fn query_api_impl(
    inner: &Arc<Mutex<Inner>>,
    args: &Win64Args,
    memory: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    let output = args.r8;
    if output == 0 {
        trace("api=QueryApiImpl result=no-output");
        return Ok(ERROR_NOT_SUPPORTED);
    }
    memory.check_write(output, 8).map_err(fault)?;
    if args.rcx == 0 {
        memory.write_u64(output, 0).map_err(fault)?;
        trace("api=QueryApiImpl result=no-class");
        return Ok(ERROR_NOT_SUPPORTED);
    }
    // Capture both identities before the output is written, so an output
    // pointer that aliases either input cannot change the request.
    let class = read_guid(memory, args.rcx)?;
    let iid = if args.rdx == 0 {
        [0; 16]
    } else {
        read_guid(memory, args.rdx)?
    };
    memory.write_u64(output, 0).map_err(fault)?;
    let (served_class, served_name) = if class == THREADING_CLASS {
        (InterfaceClass::Threading, "XThreadingImpl")
    } else if class == USER_CLASS && iid == USER_GAMERTAG_IID {
        (InterfaceClass::UserGamertag, "XUserGamertagImpl")
    } else if class == USER_CLASS {
        (InterfaceClass::User, "XUserImpl")
    } else if class == STORAGE_CLASS {
        (InterfaceClass::Storage, "XPersistentLocalStorageImpl")
    } else if class == PACKAGE_CLASS {
        (InterfaceClass::Package, "XPackageImpl")
    } else if class == NETWORKING_CLASS {
        (InterfaceClass::Networking, "XNetworkingImpl")
    } else if class == DISPLAY_HDR_CLASS {
        (InterfaceClass::Display, "XDisplayHdrImpl")
    } else if class == SPEECH_CLASS {
        (InterfaceClass::Speech, "XAccessibilityImpl")
    } else if class == SYSTEM_CLASS {
        (InterfaceClass::System, "XSystemImpl")
    } else if class == ANALYTICS_CLASS {
        (InterfaceClass::Analytics, "XAnalyticsImpl")
    } else if class == GAMEUI_CLASS {
        (InterfaceClass::GameUi, "XGameUiImpl")
    } else if class == GAMESAVE_CLASS {
        (InterfaceClass::GameSave, "XGameSaveImpl")
    } else if class == STORE_CLASS {
        (InterfaceClass::Store, "XStoreImpl")
    } else if class == GAME_TITLE_CLASS {
        (InterfaceClass::GameTitle, "XGameTitleImpl")
    } else if class == GAME_FEATURES_CLASS {
        (InterfaceClass::GameFeatures, "XGameFeaturesImpl")
    } else if class == GAME_INVITES_CLASS {
        (InterfaceClass::GameInvites, "XGameInvitesImpl")
    } else if class == GAME_EVENTS_CLASS {
        (InterfaceClass::GameEvents, "XGameEventsImpl")
    } else if class == DISPLAY_SHELL_CLASS {
        (InterfaceClass::DisplayShell, "XDisplayShellImpl")
    } else if class == DISPLAY_CAPTURE_CLASS {
        (InterfaceClass::DisplayCapture, "XDisplayCaptureImpl")
    } else if class == USER_DEVICE_CLASS {
        (InterfaceClass::UserDevice, "XUserDeviceImpl")
    } else {
        // Outcome tag 0: unknown class. Sampled once per exact pair so a
        // probing retry loop cannot flood the trace; both GUIDs are the
        // full 16 bytes, exactly as read from the guest.
        if let Some(occurrence) = query_probe_occurrence(inner, &class, &iid, 0) {
            trace(format_args!(
                "api=QueryApiImpl class={} iid={} result=not-supported occurrence={occurrence}",
                format_guid_bytes(&class),
                format_guid_bytes(&iid)
            ));
        }
        return Ok(ERROR_NOT_SUPPORTED);
    };
    let known_iid = match served_class {
        InterfaceClass::Threading => iid == THREADING_CLASS || iid == IID_UNKNOWN,
        InterfaceClass::User => iid == USER_CLASS || iid == USER_IID || iid == IID_UNKNOWN,
        InterfaceClass::Storage => {
            iid == STORAGE_CLASS
                || iid == STORAGE_IID
                || iid == STORAGE_IID_V1
                || iid == IID_UNKNOWN
        }
        InterfaceClass::Package => iid == PACKAGE_CLASS || iid == PACKAGE_IID || iid == IID_UNKNOWN,
        InterfaceClass::Networking => {
            iid == NETWORKING_CLASS || iid == NETWORKING_IID || iid == IID_UNKNOWN
        }
        InterfaceClass::Display => {
            iid == DISPLAY_HDR_CLASS || iid == DISPLAY_HDR_IID || iid == IID_UNKNOWN
        }
        InterfaceClass::Speech => iid == SPEECH_CLASS || iid == SPEECH_IID || iid == IID_UNKNOWN,
        InterfaceClass::System => {
            iid == SYSTEM_CLASS || iid == SYSTEM_IID || iid == SYSTEM_IID_2026 || iid == IID_UNKNOWN
        }
        InterfaceClass::Analytics => iid == ANALYTICS_CLASS || iid == IID_UNKNOWN,
        InterfaceClass::GameUi => iid == GAMEUI_CLASS || iid == GAMEUI_IID || iid == IID_UNKNOWN,
        InterfaceClass::GameSave => {
            iid == GAMESAVE_CLASS || iid == GAMESAVE_IID_2026 || iid == IID_UNKNOWN
        }
        InterfaceClass::Store => {
            iid == STORE_CLASS
                || iid == STORE_IID_2026
                || iid == STORE_DURABLES_IID
                || iid == IID_UNKNOWN
        }
        InterfaceClass::GameTitle => {
            iid == GAME_TITLE_CLASS || iid == GAME_TITLE_IID || iid == IID_UNKNOWN
        }
        InterfaceClass::GameFeatures => iid == GAME_FEATURES_CLASS || iid == IID_UNKNOWN,
        InterfaceClass::GameInvites => iid == GAME_INVITES_CLASS || iid == IID_UNKNOWN,
        InterfaceClass::GameEvents => iid == GAME_EVENTS_CLASS || iid == IID_UNKNOWN,
        InterfaceClass::DisplayShell => iid == DISPLAY_SHELL_CLASS || iid == IID_UNKNOWN,
        InterfaceClass::DisplayCapture => {
            iid == DISPLAY_CAPTURE_CLASS || iid == DISPLAY_CAPTURE_IID_2026 || iid == IID_UNKNOWN
        }
        InterfaceClass::UserGamertag => {
            iid == USER_GAMERTAG_IID || iid == USER_CLASS || iid == IID_UNKNOWN
        }
        InterfaceClass::UserDevice => {
            iid == USER_DEVICE_CLASS || iid == USER_DEVICE_IID || iid == IID_UNKNOWN
        }
    };
    if !known_iid {
        // Outcome tag 1: known class, unknown interface. Sampled once per
        // exact pair; `class-bytes` carries the exact class GUID alongside
        // the served name so the captured `(class, iid)` pair is complete.
        if let Some(occurrence) = query_probe_occurrence(inner, &class, &iid, 1) {
            trace(format_args!(
                "api=QueryApiImpl class={served_name} result=no-interface iid={} class-bytes={} occurrence={occurrence}",
                format_guid_bytes(&iid),
                format_guid_bytes(&class)
            ));
        }
        return Ok(E_NOINTERFACE);
    }
    let mut inner = inner.lock().expect("private runtime state");
    match inner.allocate(memory, served_class)? {
        Some(object) => {
            memory.write_u64(output, object).map_err(fault)?;
            trace(format_args!(
                "api=QueryApiImpl class={served_name} result=served object={object:#x}"
            ));
            Ok(S_OK)
        }
        None => {
            trace(format_args!(
                "api=QueryApiImpl class={served_name} result=vtable-unbound"
            ));
            Ok(ERROR_NOT_SUPPORTED)
        }
    }
}

fn query_interface(
    inner: &Arc<Mutex<Inner>>,
    args: &Win64Args,
    memory: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    let object = args.rcx;
    let output = args.r8;
    if output == 0 || args.rdx == 0 {
        return Ok(E_POINTER);
    }
    memory.check_write(output, 8).map_err(fault)?;
    let iid = read_guid(memory, args.rdx)?;
    memory.write_u64(output, 0).map_err(fault)?;
    if !owned(inner, object) {
        return Ok(E_INVALIDARG);
    }
    let known_iid = match class_of(inner, object) {
        Some(InterfaceClass::User) => iid == USER_CLASS || iid == USER_IID || iid == IID_UNKNOWN,
        Some(InterfaceClass::Storage) => {
            iid == STORAGE_CLASS
                || iid == STORAGE_IID
                || iid == STORAGE_IID_V1
                || iid == IID_UNKNOWN
        }
        Some(InterfaceClass::Package) => {
            iid == PACKAGE_CLASS || iid == PACKAGE_IID || iid == IID_UNKNOWN
        }
        Some(InterfaceClass::Networking) => {
            iid == NETWORKING_CLASS || iid == NETWORKING_IID || iid == IID_UNKNOWN
        }
        Some(InterfaceClass::Display) => {
            iid == DISPLAY_HDR_CLASS || iid == DISPLAY_HDR_IID || iid == IID_UNKNOWN
        }
        Some(InterfaceClass::Speech) => {
            iid == SPEECH_CLASS || iid == SPEECH_IID || iid == IID_UNKNOWN
        }
        Some(InterfaceClass::System) => {
            iid == SYSTEM_CLASS || iid == SYSTEM_IID || iid == SYSTEM_IID_2026 || iid == IID_UNKNOWN
        }
        Some(InterfaceClass::Analytics) => iid == ANALYTICS_CLASS || iid == IID_UNKNOWN,
        Some(InterfaceClass::GameUi) => {
            iid == GAMEUI_CLASS || iid == GAMEUI_IID || iid == IID_UNKNOWN
        }
        Some(InterfaceClass::GameSave) => {
            iid == GAMESAVE_CLASS || iid == GAMESAVE_IID_2026 || iid == IID_UNKNOWN
        }
        Some(InterfaceClass::Store) => {
            iid == STORE_CLASS
                || iid == STORE_IID_2026
                || iid == STORE_DURABLES_IID
                || iid == IID_UNKNOWN
        }
        Some(InterfaceClass::GameTitle) => {
            iid == GAME_TITLE_CLASS || iid == GAME_TITLE_IID || iid == IID_UNKNOWN
        }
        Some(InterfaceClass::GameFeatures) => iid == GAME_FEATURES_CLASS || iid == IID_UNKNOWN,
        Some(InterfaceClass::GameInvites) => iid == GAME_INVITES_CLASS || iid == IID_UNKNOWN,
        Some(InterfaceClass::GameEvents) => iid == GAME_EVENTS_CLASS || iid == IID_UNKNOWN,
        Some(InterfaceClass::DisplayShell) => iid == DISPLAY_SHELL_CLASS || iid == IID_UNKNOWN,
        Some(InterfaceClass::DisplayCapture) => {
            iid == DISPLAY_CAPTURE_CLASS || iid == DISPLAY_CAPTURE_IID_2026 || iid == IID_UNKNOWN
        }
        Some(InterfaceClass::UserGamertag) => {
            iid == USER_GAMERTAG_IID || iid == USER_CLASS || iid == IID_UNKNOWN
        }
        Some(InterfaceClass::UserDevice) => {
            iid == USER_DEVICE_CLASS || iid == USER_DEVICE_IID || iid == IID_UNKNOWN
        }
        _ => iid == THREADING_CLASS || iid == IID_UNKNOWN,
    };
    if !known_iid {
        return Ok(E_NOINTERFACE);
    }
    let refs = reference_count(memory, object)?;
    let Some(next) = refs.checked_add(1) else {
        return Ok(E_INVALIDARG);
    };
    write_reference_count(memory, object, next)?;
    memory.write_u64(output, object).map_err(fault)?;
    Ok(S_OK)
}

fn add_ref(
    inner: &Arc<Mutex<Inner>>,
    args: &Win64Args,
    memory: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    let object = args.rcx;
    if !owned(inner, object) {
        return Ok(E_INVALIDARG);
    }
    let refs = reference_count(memory, object)?;
    let Some(next) = refs.checked_add(1) else {
        return Ok(E_INVALIDARG);
    };
    write_reference_count(memory, object, next)?;
    Ok(u64::from(next))
}

fn release(
    inner: &Arc<Mutex<Inner>>,
    args: &Win64Args,
    memory: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    let object = args.rcx;
    let mut inner = inner.lock().expect("private runtime objects");
    if !inner.objects.contains(&object)
        && !inner.user_objects.contains(&object)
        && !inner.storage_objects.contains(&object)
        && !inner.package_objects.contains(&object)
        && !inner.networking_objects.contains(&object)
        && !inner.display_objects.contains(&object)
        && !inner.speech_objects.contains(&object)
        && !inner.system_objects.contains(&object)
        && !inner.analytics_objects.contains(&object)
        && !inner.gameui_objects.contains(&object)
        && !inner.gamesave_objects.contains(&object)
        && !inner.store_objects.contains(&object)
        && !inner.game_title_objects.contains(&object)
        && !inner.game_features_objects.contains(&object)
        && !inner.game_invites_objects.contains(&object)
        && !inner.game_events_objects.contains(&object)
        && !inner.display_shell_objects.contains(&object)
        && !inner.display_capture_objects.contains(&object)
        && !inner.user_gamertag_objects.contains(&object)
        && !inner.user_device_objects.contains(&object)
    {
        return Ok(E_INVALIDARG);
    }
    let refs = reference_count(memory, object)?;
    if refs == 0 {
        return Ok(E_INVALIDARG);
    }
    let remaining = refs - 1;
    write_reference_count(memory, object, remaining)?;
    if remaining == 0 {
        inner.objects.remove(&object);
        inner.user_objects.remove(&object);
        inner.storage_objects.remove(&object);
        inner.package_objects.remove(&object);
        inner.networking_objects.remove(&object);
        inner.display_objects.remove(&object);
        inner.speech_objects.remove(&object);
        inner.system_objects.remove(&object);
        inner.analytics_objects.remove(&object);
        inner.gameui_objects.remove(&object);
        inner.gamesave_objects.remove(&object);
        inner.store_objects.remove(&object);
        inner.game_title_objects.remove(&object);
        inner.game_features_objects.remove(&object);
        inner.game_invites_objects.remove(&object);
        inner.game_events_objects.remove(&object);
        inner.display_shell_objects.remove(&object);
        inner.display_capture_objects.remove(&object);
        inner.user_gamertag_objects.remove(&object);
        inner.user_device_objects.remove(&object);
        if let Some(heap) = inner.heap.filter(|heap| memory.has_heap(*heap)) {
            memory.release_heap_allocation(heap, object);
        }
    }
    Ok(u64::from(remaining))
}

fn not_implemented(inner: &Arc<Mutex<Inner>>, args: &Win64Args) -> u64 {
    if !owned(inner, args.rcx) {
        return E_INVALIDARG;
    }
    E_NOTIMPL
}

