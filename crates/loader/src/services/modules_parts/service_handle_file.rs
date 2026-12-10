fn export_target(table: &ExportTable, key: &ExportKey) -> Option<ExportTarget> {
    table
        .entries
        .iter()
        .find(|entry| match key {
            ExportKey::Name(name) => entry.names.iter().any(|candidate| candidate == name),
            ExportKey::Ordinal(ordinal) => entry.ordinal == *ordinal,
        })
        .map(|entry| entry.target.clone())
}

use crate::runtime::ServiceContext;

/// The registry-owned handles captured by generated module-service adapters.
/// Each registry keeps its own module catalog and trampoline service indices.
#[derive(Clone)]
pub(crate) struct ModuleServiceContext {
    catalog: ModuleCatalog,
    trampolines: crate::imports::DynamicTrampolines,
}

impl ModuleServiceContext {
    pub(crate) fn new(registry: &ImportRegistry) -> Self {
        Self {
            catalog: registry.module_catalog.clone(),
            trampolines: registry.dynamic_trampolines(),
        }
    }
}

fn module_handle(
    context: &mut ServiceContext<'_>,
    registry: &ModuleServiceContext,
    name: u64,
    wide: bool,
) -> Result<u64, ExitReason> {
    let modules = registry.catalog.get().expect("built-in module catalog");
    let handle = modules.loaded(context.memory, name, wide);
    match handle.map_err(ExitReason::MemoryFault)? {
        Some(handle) => Ok(handle),
        None => context.state.fail(context.teb, MODULE_NOT_FOUND, 0),
    }
}

pub fn get_module_handle_a(
    context: &mut ServiceContext<'_>,
    registry: &ModuleServiceContext,
    name: u64,
) -> Result<u64, ExitReason> {
    module_handle(context, registry, name, false)
}

pub fn get_module_handle_w(
    context: &mut ServiceContext<'_>,
    registry: &ModuleServiceContext,
    name: u64,
) -> Result<u64, ExitReason> {
    module_handle(context, registry, name, true)
}

fn module_file_name(
    context: &mut ServiceContext<'_>,
    registry: &ModuleServiceContext,
    module: u64,
    buffer: u64,
    capacity: u32,
    wide: bool,
) -> Result<u32, ExitReason> {
    let state = context.state;
    let memory = &mut *context.memory;
    let teb = context.teb;
    let modules = registry.catalog.get().expect("module catalog");
    let main = module == 0 || memory.main_image.is_some_and(|image| module == image.base);
    let dynamic_name = (!main).then(|| modules.dynamic_name(module)).flatten();
    if !main && dynamic_name.is_none() {
        return state.fail(teb, MODULE_NOT_FOUND, 0);
    }
    if capacity == 0 {
        return state.fail(teb, ERROR_INVALID_PARAMETER, 0);
    }
    let path = if main {
        // The process image path is the image the process runs, not
        // its first argument: a multi-call binary re-executed under
        // an applet name still has the one image, as busybox-w32's
        // forkshell re-execution does when it passes the shell's
        // name as argv[0] and then stats its own executable before
        // spawning (#1290). The argument form stays as the fallback
        // of a machine that keeps no image.
        let image = state.spawn_image_name();
        if image.is_empty() {
            state
                .crt_arguments()
                .for_command_line()
                .first()
                .cloned()
                .unwrap_or_default()
        } else {
            // Windows always answers an absolute path here, and the
            // guests rely on it: busybox-w32 stats this very path
            // before every spawn, so a relative form stops resolving
            // as soon as the process leaves the directory it started
            // in (#1342). The canonical drive key anchored at the
            // volume root is the absolute form of the provisioned
            // image wherever the working directory stands.
            match ObjectState::drive_path(image.as_bytes()) {
                Some(key) if !key.is_empty() => format!("c:\\{}", key),
                _ => image,
            }
        }
    } else {
        // PHOENIX XXV: report the synthetic absolute module path.
        // Runtime snapshots carry an explicit search location; package images
        // without a store entry reside in the synthetic application directory.
        let name = dynamic_name.expect("validated dynamic module name");
        let location = state.provisioned_modules().and_then(|store| {
            store.get(&name).map(|module| module.location())
        });
        match location {
            Some(crate::module_store::ProvisionedModuleLocation::System) => {
                format!("c:\\windows\\system32\\{name}")
            }
            _ => format!("c:\\{name}"),
        }
    };
    if std::env::var_os("XENORA_MODULE_TRACE").is_some() {
        eprintln!("[module-filename] handle={module:#x} path={path:?} capacity={capacity} wide={wide}");
    }
    // The count semantics are the documented truncation form: a
    // small buffer receives what fits, terminated, and the answer
    // is the capacity itself with ERROR_INSUFFICIENT_BUFFER.
    let units: Vec<u16> = if wide {
        path.encode_utf16().collect()
    } else {
        path.bytes().map(u16::from).collect()
    };
    let width = if wide { 2u64 } else { 1u64 };
    let fits = units.len() < capacity as usize;
    let copied = if fits {
        units.len()
    } else {
        capacity as usize - 1
    };
    // Validate the whole destination, including its terminator, before writing.
    let byte_count = (copied + 1) * width as usize;
    if memory.check_write(buffer, byte_count).is_err() {
        return state.fail(teb, ERROR_NOACCESS, 0);
    }
    for (index, unit) in units.iter().take(copied).enumerate() {
        let at = buffer + index as u64 * width;
        if wide {
            memory
                .write_u16(at, *unit)
                .map_err(ExitReason::MemoryFault)?;
        } else {
            memory
                .write_u8(at, *unit as u8)
                .map_err(ExitReason::MemoryFault)?;
        }
    }
    let end = buffer + copied as u64 * width;
    if wide {
        memory.write_u16(end, 0).map_err(ExitReason::MemoryFault)?;
    } else {
        memory.write_u8(end, 0).map_err(ExitReason::MemoryFault)?;
    }
    if fits {
        Ok(units.len() as u32)
    } else {
        state.fail(teb, ERROR_INSUFFICIENT_BUFFER, capacity)
    }
}

pub fn get_module_file_name_a(
    context: &mut ServiceContext<'_>,
    registry: &ModuleServiceContext,
    module: u64,
    buffer: u64,
    capacity: u32,
) -> Result<u32, ExitReason> {
    module_file_name(context, registry, module, buffer, capacity, false)
}

pub fn get_module_file_name_w(
    context: &mut ServiceContext<'_>,
    registry: &ModuleServiceContext,
    module: u64,
    buffer: u64,
    capacity: u32,
) -> Result<u32, ExitReason> {
    module_file_name(context, registry, module, buffer, capacity, true)
}

fn module_handle_ex(
    context: &mut ServiceContext<'_>,
    registry: &ModuleServiceContext,
    flags: u32,
    name: u64,
    output: u64,
    wide: bool,
) -> Result<bool, ExitReason> {
    let state = context.state;
    let memory = &mut *context.memory;
    let teb = context.teb;
    let modules = registry.catalog.get().expect("built-in module catalog");
    if output == 0 {
        return state.fail(teb, ERROR_INVALID_PARAMETER, false);
    }
    // The handle is null on failure, so it is written first.
    if memory.write_u64(output, 0).is_err() {
        return state.fail(teb, ERROR_NOACCESS, false);
    }
    if flags & !(PIN | UNCHANGED_REFCOUNT | FROM_ADDRESS) != 0
        || flags & (PIN | UNCHANGED_REFCOUNT) == PIN | UNCHANGED_REFCOUNT
        || (flags & FROM_ADDRESS != 0 && name == 0)
    {
        return state.fail(teb, ERROR_INVALID_PARAMETER, false);
    }
    let handle = if flags & FROM_ADDRESS != 0 {
        modules.containing(memory, name)
    } else {
        modules
            .loaded(memory, name, wide)
            .map_err(ExitReason::MemoryFault)?
    };
    let Some(handle) = handle else {
        return state.fail(teb, MODULE_NOT_FOUND, false);
    };
    if flags & UNCHANGED_REFCOUNT == 0
        && (modules.notifying()
            || state.process_shutdown_started()
            || !modules.can_acquire_dynamic_reference(handle))
    {
        return state.fail(teb, ERROR_NOT_SUPPORTED, false);
    }
    let mut references = modules.references.lock().expect("module references");
    if flags & PIN != 0 {
        references.pinned.insert(handle);
    } else if flags & UNCHANGED_REFCOUNT == 0 && !references.add(handle) {
        return state.fail(teb, ERROR_NOT_ENOUGH_MEMORY, false);
    }
    memory
        .write_u64(output, handle)
        .map_err(ExitReason::MemoryFault)?;
    Ok(true)
}

pub fn get_module_handle_ex_a(
    context: &mut ServiceContext<'_>,
    registry: &ModuleServiceContext,
    flags: u32,
    name: u64,
    output: u64,
) -> Result<bool, ExitReason> {
    module_handle_ex(context, registry, flags, name, output, false)
}

pub fn get_module_handle_ex_w(
    context: &mut ServiceContext<'_>,
    registry: &ModuleServiceContext,
    flags: u32,
    name: u64,
    output: u64,
) -> Result<bool, ExitReason> {
    module_handle_ex(context, registry, flags, name, output, true)
}

// Microsoft documents `RtlPcToFileHeader` as a search of loaded module
// images. Xenora has the main image and prepared guest-module images; it
// has no built-in service images, so those identity handles are not PC
// containers. A null output pointer asks only for the return value; a
// non-null output receives the base on success and zero on failure, which
// is Xenora's explicit choice where the public page leaves it undefined.
pub fn rtl_pc_to_file_header(
    context: &mut ServiceContext<'_>,
    registry: &ModuleServiceContext,
    pc: u64,
    base_output: u64,
) -> Result<u64, ExitReason> {
    let modules = registry.catalog.get().expect("built-in module catalog");
    let base = modules.image_containing(context.memory, pc);
    if base_output != 0 {
        context
            .memory
            .write_u64(base_output, base.unwrap_or(0))
            .map_err(ExitReason::MemoryFault)?;
    }
    Ok(base.unwrap_or(0))
}
