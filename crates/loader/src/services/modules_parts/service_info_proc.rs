
/// Decode the documented MODULEINFO metadata from a registered mapped image.
/// No data-file handles, built-in identities or unregistered addresses enter here.
fn dynamic_module_information(memory: &GuestMemory, base: u64, size: u32) -> Option<MainImage> {
    let read16 = |offset: u64| {
        if offset.checked_add(2)? > u64::from(size) { return None; }
        memory.read_u16(base.checked_add(offset)?).ok()
    };
    let read32 = |offset: u64| {
        if offset.checked_add(4)? > u64::from(size) { return None; }
        memory.read_u32(base.checked_add(offset)?).ok()
    };
    if read16(0)? != 0x5a4d { return None; }
    let nt = u64::from(read32(0x3c)?);
    if nt < 0x40 || read32(nt)? != 0x0000_4550 { return None; }
    if read16(nt + 4)? != 0x8664 || read16(nt + 20)? < 64 { return None; }
    let optional = nt + 24;
    if read16(optional)? != 0x20b || read32(optional + 56)? != size { return None; }
    let rva = read32(optional + 16)?;
    if rva >= size { return None; }
    let entry_point = if rva == 0 { 0 } else { base.checked_add(u64::from(rva))? };
    Some(MainImage { base, size, entry_point })
}

fn module_information(
    context: &mut ServiceContext<'_>,
    registry: &ModuleServiceContext,
    process: u64,
    handle: u64,
    output: u64,
    size: u32,
) -> Result<bool, ExitReason> {
    let state = context.state;
    let memory = &mut *context.memory;
    let teb = context.teb;
    let modules = registry.catalog.get().expect("built-in module catalog");
    let size = size as usize;
    let fail = |error| state.fail(teb, error, false);
    if process != CURRENT_PROCESS {
        return fail(ERROR_INVALID_HANDLE);
    }
    let image = memory.main_image.filter(|image| image.base == handle).or_else(|| {
        let dynamic = modules.dynamic.lock().expect("dynamic module catalog");
        let module = &dynamic.modules[*dynamic.by_base.get(&handle)?];
        // Only registered executable images with a readable PE32+ header.
        // The catalog bounds remain authoritative; do not trust arbitrary
        // addresses supplied in guest header fields.
        dynamic_module_information(memory, module.base, module.size)
    });
    let Some(MainImage {
        base,
        size: image_size,
        entry_point,
    }) = image
    else {
        let references = modules.references.lock().expect("module references");
        // A built-in module has no image to describe.
        return fail(if references.is_loaded(memory, handle) {
            ERROR_NOT_SUPPORTED
        } else {
            ERROR_INVALID_HANDLE
        });
    };
    if size < MODULE_INFO_SIZE {
        return fail(ERROR_INSUFFICIENT_BUFFER);
    }
    let mut info = [0; MODULE_INFO_SIZE];
    info[..8].copy_from_slice(&base.to_le_bytes());
    info[8..12].copy_from_slice(&image_size.to_le_bytes());
    info[16..].copy_from_slice(&entry_point.to_le_bytes());
    if memory.write_bytes(output, &info).is_err() {
        return fail(ERROR_NOACCESS);
    }
    Ok(true)
}

pub fn k32_get_module_information(
    context: &mut ServiceContext<'_>,
    registry: &ModuleServiceContext,
    process: u64,
    handle: u64,
    output: u64,
    size: u32,
) -> Result<bool, ExitReason> {
    module_information(context, registry, process, handle, output, size)
}

pub fn get_proc_address(
    context: &mut ServiceContext<'_>,
    registry: &ModuleServiceContext,
    module: u64,
    name: u64,
) -> Result<u64, ExitReason> {
    let state = context.state;
    let memory = &mut *context.memory;
    let teb = context.teb;
    let modules = registry.catalog.get().expect("module catalog");
    let loaded = {
        let references = modules.references.lock().expect("module references");
        references.is_loaded(memory, module)
    };
    if !loaded {
        if std::env::var_os("XENORA_MODULE_TRACE").is_some() {
            eprintln!("[proc-lookup] module={module:#x} result=invalid-handle last-error={ERROR_INVALID_HANDLE}");
        }
        return state.fail(teb, ERROR_INVALID_HANDLE, 0);
    }
    let export = if let Ok(ordinal) = u16::try_from(name) {
        ImportName::Ordinal(ordinal)
    } else {
        let Some(symbol) = read_name(memory, name, false).map_err(ExitReason::MemoryFault)? else {
            return state.fail(teb, PROCEDURE_NOT_FOUND, 0);
        };
        ImportName::Name(symbol)
    };
    // The program's own export table is not read. Dynamic guest exports
    // resolve to image addresses; only a chain ending in a built-in service
    // produces a service trampoline.
    if std::env::var_os("XENORA_MODULE_TRACE").is_some() {
        eprintln!(
            "[proc-lookup] module={module:#x} export={export:?}"
        );
    }
    match modules.procedure_address(memory, module, &export, &registry.trampolines) {
        Some(address) => {
            if std::env::var_os("XENORA_MODULE_TRACE").is_some() {
                eprintln!("[proc-lookup] result=resolved guest-address={address:#x}");
            }
            Ok(address)
        }
        None => {
            if std::env::var_os("XENORA_MODULE_TRACE").is_some() {
                eprintln!("[proc-lookup] result=missing-export last-error={PROCEDURE_NOT_FOUND}");
                if private_runtime_export(&export)
                    && (module == SYNTHETIC_GDK_HANDLE || modules.is_runtime_image(module)) {
                    let provider = if module == SYNTHETIC_GDK_HANDLE {
                        "synthetic"
                    } else {
                        "provisioned-image"
                    };
                    let reason = if provider == "synthetic" {
                        "private-abi-unavailable"
                    } else {
                        "image-export-absent"
                    };
                    eprintln!("[runtime-interface] provider={provider} result={reason} export={export:?} last-error={PROCEDURE_NOT_FOUND}");
                }
            }
            state.fail(teb, PROCEDURE_NOT_FOUND, 0)
        }
    }
}
