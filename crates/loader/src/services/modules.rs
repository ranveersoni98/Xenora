// SPDX-License-Identifier: GPL-3.0-or-later

//! Module handles and export lookup for the program, built-in services and
//! registered guest modules.
//!
//! The program's handle is the base address its image was loaded at. Kernel32,
//! KernelBase and the UCRT are built in: their handles are identities with no
//! image behind them. Kernel32 and KernelBase, like the program, are never
//! unloaded; the UCRT is when its last reference is released. Prepared guest
//! modules admitted through the crate-internal catalog hook use their image
//! base as their handle and are process-resident because unloading does not
//! exist yet.
//!
//! Documented (Microsoft Learn): the meaning of a null name, the appended `.dll`,
//! case-insensitive comparison, the `GetModuleHandleEx` flags and the exclusion
//! of pinning with an unchanged count, and that a module a call did not count
//! must not be freed. Microsoft gives no error codes here; the ones used are
//! Xenora's choice. No host library is ever searched for or loaded.

use super::{
    CURRENT_PROCESS, ERROR_INVALID_HANDLE, ERROR_INVALID_PARAMETER, ERROR_NOACCESS,
    ERROR_NOT_ENOUGH_MEMORY, ERROR_NOT_SUPPORTED, KERNEL32, ObjectState, ServicesState,
};
use crate::cpu::ExitReason;
use crate::export_table::{ExportTable, ExportTarget};
use crate::import_table::ImportName;
use crate::imports::{DynamicTrampolines, ImportRegistry, ServiceStatus};
use crate::memory::{GuestMemory, MainImage, MemoryError};
use crate::module_graph::{
    ExportKey, FileNameError, normalize_module_reference, parse_forwarder, validate_file_name,
};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt;
use std::sync::{Arc, Mutex, OnceLock};

use crate::imports::CallbackStart;

/// `ERROR_DLL_INIT_FAILED`: initialization of a dynamically loaded module failed.
const ERROR_DLL_INIT_FAILED: u32 = 1114;

const KERNELBASE: &str = "kernelbase.dll";
const PSAPI: &str = "psapi.dll";
const UCRT: &str = "ucrtbase.dll";
/// Where Microsoft's pages list `GetModuleHandle`, `GetModuleHandleEx`,
/// `GetProcAddress` and `FreeLibrary`, besides `kernel32.dll`.
const LOADER_APIS: [&str; 8] = [
    "api-ms-win-core-libraryloader-l1-1-0.dll",
    "api-ms-win-core-libraryloader-l1-1-1.dll",
    LOADER_API,
    "api-ms-win-core-libraryloader-l1-2-1.dll",
    "api-ms-win-core-libraryloader-l1-2-2.dll",
    "api-ms-win-core-libraryloader-l1-2-3.dll",
    "api-ms-win-downlevel-kernel32-l1-1-0.dll",
    KERNELBASE,
];
const LOADER_API: &str = "api-ms-win-core-libraryloader-l1-2-0.dll";
/// The same for `LoadLibraryA` and `LoadLibraryW`.
const LOAD_LIBRARY_APIS: [&str; 12] = [
    "api-ms-win-core-libraryloader-l1-2-1.dll",
    "api-ms-win-core-libraryloader-l1-2-2.dll",
    "api-ms-win-core-libraryloader-l1-2-3.dll",
    "api-ms-win-core-kernel32-legacy-l1-1-0.dll",
    "api-ms-win-core-kernel32-legacy-l1-1-1.dll",
    "api-ms-win-core-kernel32-legacy-l1-1-2.dll",
    "api-ms-win-core-kernel32-legacy-l1-1-3.dll",
    "api-ms-win-core-kernel32-legacy-l1-1-4.dll",
    "api-ms-win-core-kernel32-legacy-l1-1-5.dll",
    "api-ms-win-core-kernel32-legacy-l1-1-6.dll",
    "api-ms-win-downlevel-kernel32-l2-1-0.dll",
    KERNELBASE,
];
/// API sets listed for `GetModuleInformation` and `K32GetModuleInformation`
/// together.
const PSAPI_APIS: [&str; 2] = [
    "api-ms-win-core-psapi-l1-1-0.dll",
    "api-ms-win-core-psapi-obsolete-l1-1-0.dll",
];
/// API sets listed for `RtlPcToFileHeader` on its Microsoft Learn page.
const RTL_SUPPORT_APIS: [&str; 4] = [
    "api-ms-win-core-rtlsupport-l1-1-0.dll",
    "api-ms-win-core-rtlsupport-l1-2-0.dll",
    "api-ms-win-core-rtlsupport-l1-2-1.dll",
    "api-ms-win-core-rtlsupport-l1-2-2.dll",
];

const MODULE_NOT_FOUND: u32 = 126;
const PROCEDURE_NOT_FOUND: u32 = 127;
const ERROR_INSUFFICIENT_BUFFER: u32 = 122;
const MODULE_BASE: u64 = 0x0000_0007_e000_0000;
const UCRT_HANDLE: u64 = MODULE_BASE + 0x10000;
const KERNELBASE_HANDLE: u64 = MODULE_BASE + 0x20000;
const RUNTIME_FIXTURE_HANDLE: u64 = MODULE_BASE + 0x30000;

/// `GET_MODULE_HANDLE_EX_FLAG_*`.
const PIN: u32 = 1;
const UNCHANGED_REFCOUNT: u32 = 2;
const FROM_ADDRESS: u32 = 4;

/// Size of `MODULEINFO` on x64: a pointer, a DWORD and a pointer.
const MODULE_INFO_SIZE: usize = 24;
/// Maximum number of forwarder edges followed by a dynamic export lookup.
/// This is the same Xenora policy bound as static package import resolution.
const MAX_DYNAMIC_FORWARDER_HOPS: usize = crate::module_graph::MAX_FORWARDER_HOPS;

#[derive(Default)]
pub(crate) struct Modules {
    names: BTreeMap<String, u64>,
    exports: BTreeMap<u64, HashMap<ImportName, usize>>,
    references: Mutex<References>,
    dynamic: Mutex<DynamicModules>,
    /// Service resolution keys captured at registration time, for runtime
    /// module loading after the registry has moved into the engine.
    runtime_keys: Option<crate::module_runtime::RuntimeServiceKeys>,
}

#[derive(Default)]
struct References {
    counts: BTreeMap<u64, u32>,
    pinned: BTreeSet<u64>,
}

/// Cloneable handle to the process module catalog. The catalog is initialized
/// once when kernel32 services are registered; dynamic registrations then
/// mutate only the closed-world table inside it.
#[derive(Clone, Default)]
pub(crate) struct ModuleCatalog {
    inner: Arc<OnceLock<Modules>>,
}

impl ModuleCatalog {
    pub(crate) fn get(&self) -> Option<&Modules> {
        self.inner.get()
    }

    /// Register one already prepared guest image. The registration is a
    /// metadata operation only: the caller has already mapped, relocated and
    /// bound the image, and this hook neither loads nor executes anything.
    #[allow(dead_code)] // Consumed by the later crate-internal LoadLibrary integration (#923).
    pub(crate) fn register_dynamic_module(
        &self,
        registration: DynamicModuleRegistration,
    ) -> Result<u64, DynamicModuleRegistrationError> {
        let modules = self
            .get()
            .ok_or(DynamicModuleRegistrationError::CatalogUnavailable)?;
        modules.register_dynamic(registration)
    }
}

/// Metadata for one prepared guest module admitted to the in-memory catalog.
/// `name` is the closed-world logical file name, never a host path. `exports`
/// is the already validated export inventory retained by the loader pipeline.
#[allow(dead_code)] // Constructed by the later crate-internal LoadLibrary integration (#923).
pub(crate) struct DynamicModuleRegistration {
    pub name: String,
    pub base: u64,
    pub size: u32,
    pub exports: Option<ExportTable>,
    /// Guest entry points the unload path runs before teardown: the module's
    /// TLS callbacks and its `DllMain`, captured at load time. `None` for a
    /// module without detach initializers.
    pub detach: Option<DetachInit>,
}

/// Guest entry points one dynamic module runs when it unloads, in load-order
/// capture. All addresses are guest virtual addresses inside the module's own
/// image; they stay valid until the image memory releases after the detach
/// sequence completes.
#[derive(Clone, Debug)]
pub(crate) struct DetachInit {
    /// TLS callback entries in declaration order.
    pub tls_callbacks: Vec<u64>,
    /// The module's `DllMain` entry point.
    pub dll_main: u64,
}

/// Why a prepared guest module was not admitted to the catalog.
#[derive(Debug)]
#[allow(dead_code)] // Returned through the crate-internal registration hook for #923.
pub(crate) enum DynamicModuleRegistrationError {
    CatalogUnavailable,
    InvalidName { name: String, reason: FileNameError },
    InvalidRange { base: u64, size: u32 },
    NameCollision { name: String },
    BaseCollision { base: u64 },
    ExportOutsideImage { name: String, rva: u32 },
}

impl fmt::Display for DynamicModuleRegistrationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::CatalogUnavailable => f.write_str("the module catalog is not initialized"),
            Self::InvalidName { name, reason } => {
                write!(f, "dynamic module name {name:?} is invalid: {reason}")
            }
            Self::InvalidRange { base, size } => write!(
                f,
                "dynamic module range base 0x{base:x}, size 0x{size:x} is invalid"
            ),
            Self::NameCollision { name } => {
                write!(f, "dynamic module name {name:?} is already registered")
            }
            Self::BaseCollision { base } => {
                write!(f, "dynamic module base 0x{base:x} is already registered")
            }
            Self::ExportOutsideImage { name, rva } => write!(
                f,
                "dynamic module {name:?} has an export RVA 0x{rva:x} outside its image"
            ),
        }
    }
}

impl std::error::Error for DynamicModuleRegistrationError {}

#[derive(Default)]
struct DynamicModules {
    modules: Vec<DynamicModule>,
    by_name: BTreeMap<String, usize>,
    by_base: BTreeMap<u64, usize>,
}

struct DynamicModule {
    /// Logical closed-world file name, with its original ASCII casing.
    name: String,
    base: u64,
    size: u32,
    exports: Option<ExportTable>,
    detach: Option<DetachInit>,
}

/// Register a prepared guest image in the process module catalog. This is the
/// crate-internal hook consumed by the later LoadLibrary integration; it is
/// deliberately unavailable outside the loader crate.
#[allow(dead_code)] // Consumed by the later crate-internal LoadLibrary integration (#923).
pub(crate) fn register_dynamic_module(
    registry: &ImportRegistry,
    registration: DynamicModuleRegistration,
) -> Result<u64, DynamicModuleRegistrationError> {
    registry
        .module_catalog
        .register_dynamic_module(registration)
}

/// Modules that are loaded for as long as the process runs.
fn is_resident(memory: &GuestMemory, handle: u64) -> bool {
    matches!(handle, MODULE_BASE | KERNELBASE_HANDLE)
        || memory.main_image.is_some_and(|image| image.base == handle)
}

impl References {
    fn is_loaded(&self, memory: &GuestMemory, handle: u64) -> bool {
        is_resident(memory, handle)
            || self.counts.contains_key(&handle)
            || self.pinned.contains(&handle)
    }

    /// Add a reference. False if the count cannot grow.
    fn add(&mut self, handle: u64) -> bool {
        let count = self.counts.entry(handle).or_default();
        let next = count.checked_add(1);
        if let Some(next) = next {
            *count = next;
        }
        next.is_some()
    }

    /// Remove the process-resident pin of one handle, keeping any count.
    fn unpin(&mut self, handle: u64) {
        self.pinned.remove(&handle);
    }
}

fn read_name(
    memory: &GuestMemory,
    address: u64,
    wide: bool,
) -> Result<Option<String>, MemoryError> {
    let mut name = String::new();
    let width = if wide { 2 } else { 1 };
    for index in 0..260 {
        let slot = address
            .checked_add(index * width)
            .ok_or(MemoryError::Overflow)?;
        let unit = if wide {
            memory.read_u16(slot)?
        } else {
            u16::from(memory.read_u8(slot)?)
        };
        if unit == 0 {
            return Ok(Some(name));
        }
        if !(0x20..=0x7e).contains(&unit) {
            return Ok(None);
        }
        name.push(char::from(unit as u8));
    }
    Ok(None)
}

// Opt-in diagnostics use the same bounded name reader as module resolution.
// A diagnostic read must never change the actual API result.
fn wave58_module_request(
    memory: &GuestMemory,
    address: u64,
    wide: bool,
) -> Result<Option<String>, MemoryError> {
    if address == 0 {
        Ok(None)
    } else {
        read_name(memory, address, wide)
    }
}

impl Modules {
    /// Handle of a module a normalized closed-world reference names. Built-in
    /// identities are checked first because provisioned stores refuse a module
    /// identity already owned by the service registry.
    fn handle_for_normalized(&self, normalized: &str) -> Option<u64> {
        if let Some(handle) = self.names.get(normalized) {
            return Some(*handle);
        }
        let dynamic = self.dynamic.lock().expect("dynamic module catalog");
        dynamic
            .by_name
            .get(normalized)
            .map(|&index| dynamic.modules[index].base)
    }

    /// Handle of the module a guest name refers to, loaded or not. Without a
    /// dot `.dll` is appended; a trailing dot stands for no extension.
    fn named(
        &self,
        memory: &GuestMemory,
        address: u64,
        wide: bool,
    ) -> Result<Option<u64>, MemoryError> {
        let Some(name) = read_name(memory, address, wide)? else {
            return Ok(None);
        };
        let normalized = normalize_module_reference(&name);
        Ok(self.handle_for_normalized(&normalized))
    }

    /// Handle of a loaded module by name; a null name is the program.
    fn loaded(
        &self,
        memory: &GuestMemory,
        address: u64,
        wide: bool,
    ) -> Result<Option<u64>, MemoryError> {
        if address == 0 {
            return Ok(memory.main_image.map(|image| image.base));
        }
        let handle = self.named(memory, address, wide)?;
        let references = self.references.lock().expect("module references");
        Ok(handle.filter(|&handle| references.is_loaded(memory, handle)))
    }

    /// Handle of the loaded module that contains an address. A built-in module
    /// has no image, so only its base address is inside it.
    fn containing(&self, memory: &GuestMemory, address: u64) -> Option<u64> {
        if let Some(image) = memory.main_image
            && address
                .checked_sub(image.base)
                .is_some_and(|offset| offset < u64::from(image.size))
        {
            return Some(image.base);
        }
        if let Some(base) = self.dynamic_containing(address) {
            return Some(base);
        }
        let references = self.references.lock().expect("module references");
        let built_in = self.exports.contains_key(&address);
        (built_in && references.is_loaded(memory, address)).then_some(address)
    }

    /// Base of the loaded image whose half-open range contains an address.
    /// Built-in service identities are not images and are deliberately
    /// excluded: this is the range lookup behind `RtlPcToFileHeader`, not the
    /// broader handle lookup behind `GetModuleHandleEx(FROM_ADDRESS)`.
    fn image_containing(&self, memory: &GuestMemory, address: u64) -> Option<u64> {
        if let Some(image) = memory.main_image
            && address
                .checked_sub(image.base)
                .is_some_and(|offset| offset < u64::from(image.size))
        {
            return Some(image.base);
        }
        self.dynamic_containing(address)
    }

    fn dynamic_containing(&self, address: u64) -> Option<u64> {
        let dynamic = self.dynamic.lock().expect("dynamic module catalog");
        dynamic.modules.iter().find_map(|module| {
            let inside = address
                .checked_sub(module.base)
                .is_some_and(|offset| offset < u64::from(module.size));
            inside.then_some(module.base)
        })
    }

    fn dynamic_name(&self, base: u64) -> Option<String> {
        let dynamic = self.dynamic.lock().expect("dynamic module catalog");
        dynamic
            .by_base
            .get(&base)
            .map(|&index| dynamic.modules[index].name.clone())
    }

    /// Admit one prepared module. Dynamic modules are pinned and carry one
    /// loader-owned reference: Xenora does not yet implement unloading, so a
    /// guest `FreeLibrary` can release references but never unmaps the image.
    /// This is a deliberate process-resident deviation rather than emulation
    /// of Windows loader reference-count teardown.
    #[allow(dead_code)] // Reached through the crate-internal registration hook for #923.
    /// Every registration check that does not require mutating the catalog.
    /// The LoadLibrary integration runs this for a whole batch before the
    /// memory transaction, so a registration failure can never leave prepared
    /// memory behind; execution is single-threaded and cooperative, so the
    /// validation stays exact through the registration itself.
    fn validate_dynamic_registration(
        &self,
        registration: &DynamicModuleRegistration,
    ) -> Result<(), DynamicModuleRegistrationError> {
        let name = &registration.name;
        if let Err(reason) = validate_file_name(name) {
            return Err(DynamicModuleRegistrationError::InvalidName {
                name: name.clone(),
                reason,
            });
        }
        let canonical_name = name.to_ascii_lowercase();
        let base = registration.base;
        let size = registration.size;
        if base == 0 || size == 0 {
            return Err(DynamicModuleRegistrationError::InvalidRange { base, size });
        }
        let Some(end) = base.checked_add(u64::from(size)) else {
            return Err(DynamicModuleRegistrationError::InvalidRange { base, size });
        };
        if self.names.values().any(|&handle| handle == base) {
            return Err(DynamicModuleRegistrationError::BaseCollision { base });
        }
        if self.names.contains_key(&canonical_name) {
            return Err(DynamicModuleRegistrationError::NameCollision { name: name.clone() });
        }
        if let Some(table) = &registration.exports {
            for entry in &table.entries {
                if let ExportTarget::ExportRva(rva) = entry.target
                    && rva >= size
                {
                    return Err(DynamicModuleRegistrationError::ExportOutsideImage {
                        name: name.clone(),
                        rva,
                    });
                }
            }
        }

        let dynamic = self.dynamic.lock().expect("dynamic module catalog");
        if dynamic.by_name.contains_key(&canonical_name) {
            return Err(DynamicModuleRegistrationError::NameCollision { name: name.clone() });
        }
        let overlaps = dynamic.modules.iter().any(|module| {
            let existing_end = module.base + u64::from(module.size);
            base < existing_end && module.base < end
        });
        if overlaps || dynamic.by_base.contains_key(&base) {
            return Err(DynamicModuleRegistrationError::BaseCollision { base });
        }
        Ok(())
    }

    /// Validate a whole batch of registrations, including collisions between
    /// the batch's own members, before any memory mutation.
    pub(crate) fn validate_dynamic_batch(
        &self,
        registrations: &[DynamicModuleRegistration],
    ) -> Result<(), DynamicModuleRegistrationError> {
        for registration in registrations {
            self.validate_dynamic_registration(registration)?;
        }
        for (index, registration) in registrations.iter().enumerate() {
            let canonical = registration.name.to_ascii_lowercase();
            for other in &registrations[index + 1..] {
                if other.name.to_ascii_lowercase() == canonical {
                    return Err(DynamicModuleRegistrationError::NameCollision {
                        name: registration.name.clone(),
                    });
                }
                let end = registration.base + u64::from(registration.size);
                let other_end = other.base + u64::from(other.size);
                if registration.base < other_end && other.base < end {
                    return Err(DynamicModuleRegistrationError::BaseCollision {
                        base: registration.base,
                    });
                }
            }
        }
        Ok(())
    }

    fn register_dynamic(
        &self,
        registration: DynamicModuleRegistration,
    ) -> Result<u64, DynamicModuleRegistrationError> {
        self.validate_dynamic_registration(&registration)?;
        let canonical_name = registration.name.to_ascii_lowercase();
        let base = registration.base;
        let size = registration.size;

        let mut dynamic = self.dynamic.lock().expect("dynamic module catalog");
        let mut references = self.references.lock().expect("module references");
        let index = dynamic.modules.len();
        dynamic.by_name.insert(canonical_name.clone(), index);
        dynamic.by_base.insert(base, index);
        dynamic.modules.push(DynamicModule {
            name: registration.name,
            base,
            size,
            exports: registration.exports,
            detach: registration.detach,
        });
        references.counts.insert(base, 1);
        references.pinned.insert(base);
        Ok(base)
    }

    /// Remove the process-resident pin of a freshly registered module. The
    /// LoadLibrary integration unpins exactly the root the guest receives:
    /// dependency modules keep their pin in this iteration because reference
    /// tracking across a batch is not yet implemented, so they stay resident
    /// for the process lifetime rather than dangling inside a consumer.
    pub(crate) fn unpin_dynamic_reference(&self, base: u64) {
        self.references
            .lock()
            .expect("module references")
            .unpin(base);
    }

    /// Whether a base belongs to the dynamic catalog.
    pub(crate) fn is_dynamic_module(&self, base: u64) -> bool {
        self.dynamic
            .lock()
            .expect("dynamic module catalog")
            .by_base
            .contains_key(&base)
    }

    /// Remove one dynamic module from the catalog, returning its logical
    /// name. The name becomes available for a fresh load again. The caller
    /// releases the image memory in the same service invocation, so no guest
    /// observation can separate the two.
    /// Detach initializers of one dynamic module, when it registered any.
    pub(crate) fn detach_init(&self, base: u64) -> Option<DetachInit> {
        let dynamic = self.dynamic.lock().expect("dynamic module catalog");
        let index = *dynamic.by_base.get(&base)?;
        dynamic.modules.get(index)?.detach.clone()
    }

    /// Drop every reference-counting trace of one module: its load count and
    /// any process-resident pin. Used by teardown paths that remove the
    /// catalog entry — leaving either behind would leak invisible entries
    /// keyed by a base a later unrelated load can reuse.
    pub(crate) fn clean_references(&self, base: u64) {
        let mut references = self.references.lock().expect("module references");
        references.counts.remove(&base);
        references.pinned.remove(&base);
    }

    pub(crate) fn remove_dynamic(&self, base: u64) -> Option<String> {
        let mut dynamic = self.dynamic.lock().expect("dynamic module catalog");
        let index = dynamic.by_base.get(&base).copied()?;
        let removed = dynamic.modules.remove(index);
        let entries: Vec<(u64, String)> = dynamic
            .modules
            .iter()
            .map(|module| (module.base, module.name.to_ascii_lowercase()))
            .collect();
        dynamic.by_base.clear();
        dynamic.by_name.clear();
        for (index, (base, name)) in entries.into_iter().enumerate() {
            dynamic.by_base.insert(base, index);
            dynamic.by_name.insert(name, index);
        }
        Some(removed.name)
    }

    /// Resolve a procedure export. Guest-module direct exports are guest image
    /// addresses. A forwarder may cross to another guest module or terminate in
    /// a captured built-in service export, in which case the existing dynamic
    /// service trampoline is exposed. At most eight forwarder edges are used.
    fn procedure_address(
        &self,
        memory: &GuestMemory,
        start_handle: u64,
        export: &ImportName,
        trampolines: &DynamicTrampolines,
    ) -> Option<u64> {
        let mut handle = start_handle;
        let mut key = match export {
            ImportName::Name(name) => ExportKey::Name(name.clone()),
            ImportName::Ordinal(ordinal) => ExportKey::Ordinal(u32::from(*ordinal)),
        };
        let mut forwarder_hops = 0usize;
        loop {
            let dynamic_lookup = {
                let dynamic = self.dynamic.lock().expect("dynamic module catalog");
                dynamic.by_base.get(&handle).map(|&index| {
                    let module = &dynamic.modules[index];
                    let target = module
                        .exports
                        .as_ref()
                        .and_then(|table| export_target(table, &key));
                    (module.base, target)
                })
            };
            if let Some((base, target)) = dynamic_lookup {
                match target? {
                    ExportTarget::Empty => return None,
                    ExportTarget::ExportRva(rva) => {
                        return base.checked_add(u64::from(rva));
                    }
                    ExportTarget::Forwarder { target, .. } => {
                        if forwarder_hops >= MAX_DYNAMIC_FORWARDER_HOPS {
                            return None;
                        }
                        forwarder_hops += 1;
                        let (target_module, target_export) = parse_forwarder(&target).ok()?;
                        let target_handle = self.handle_for_normalized(&target_module)?;
                        let target_loaded = {
                            let references = self.references.lock().expect("module references");
                            references.is_loaded(memory, target_handle)
                        };
                        if !target_loaded {
                            return None;
                        }
                        handle = target_handle;
                        key = target_export;
                        continue;
                    }
                }
            }

            let exports = self.exports.get(&handle)?;
            let import = match key {
                ExportKey::Name(name) => ImportName::Name(name),
                ExportKey::Ordinal(ordinal) => ImportName::Ordinal(u16::try_from(ordinal).ok()?),
            };
            return exports.get(&import).map(|&index| trampolines.expose(index));
        }
    }
}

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

/// Model ordinary executable loads and the explicitly admitted guest-only
/// system fixture scope. Other search combinations and data-file loading
/// remain unsupported; never turn a guest name into a host path.
const WAVE61_SYSTEM_SCOPE: u32 = 0x800;

fn wave60_ex_parameters(file: u64, flags: u32) -> Result<(), u32> {
    if file != 0 {
        return Err(ERROR_INVALID_PARAMETER);
    }
    if flags != 0 && flags != WAVE61_SYSTEM_SCOPE {
        return Err(ERROR_NOT_SUPPORTED);
    }
    Ok(())
}

/// Scope eligibility must precede even an existing-handle lookup. Validate
/// every in-store dependency, not just the root. Built-in services continue
/// to resolve through the ordinary registry during import binding.
fn wave61_check_system_scope(
    store: &crate::module_store::ProvisionedModuleStore,
    name: &str,
) -> Result<(), u32> {
    if validate_file_name(name).is_err() {
        return Err(ERROR_INVALID_PARAMETER);
    }
    let canonical = normalize_module_reference(name);
    if !store.is_system_fixture(&canonical) {
        return Err(MODULE_NOT_FOUND);
    }
    let closure = crate::module_runtime::runtime_dependency_names(store, &canonical)
        .map_err(|_| MODULE_NOT_FOUND)?;
    if closure
        .iter()
        .any(|dependency| !store.is_system_fixture(dependency))
    {
        return Err(ERROR_NOT_SUPPORTED);
    }
    Ok(())
}

pub(super) fn register(registry: &mut ImportRegistry, state: &Arc<ServicesState>) {
    let modules = registry.module_catalog.clone();
    let catalog = |modules: &ModuleCatalog| modules.clone();

    for (symbol, wide) in [("GetModuleHandleA", false), ("GetModuleHandleW", true)] {
        let state = Arc::clone(state);
        let modules = catalog(&modules);
        registry.register(KERNEL32, symbol, move |args, cpu, memory| {
            let modules = modules.get().expect("built-in module catalog");
            let handle = modules.loaded(memory, args.rcx, wide);
            match handle.map_err(ExitReason::MemoryFault)? {
                Some(handle) => Ok(handle),
                None => state.fail(cpu.gs_base, MODULE_NOT_FOUND, 0),
            }
        });
    }

    // Microsoft documents `RtlPcToFileHeader` as a search of loaded module
    // images. Xenora has the main image and prepared guest-module images; it
    // has no built-in service images, so those identity handles are not PC
    // containers. A null output pointer asks only for the return value; a
    // non-null output receives the base on success and zero on failure, which
    // is Xenora's explicit choice where the public page leaves it undefined.
    let pc = catalog(&modules);
    registry.register(KERNEL32, "RtlPcToFileHeader", move |args, _, memory| {
        let modules = pc.get().expect("built-in module catalog");
        let base = modules.image_containing(memory, args.rcx);
        if args.rdx != 0 {
            memory
                .write_u64(args.rdx, base.unwrap_or(0))
                .map_err(ExitReason::MemoryFault)?;
        }
        Ok(base.unwrap_or(0))
    });
    for api_set in RTL_SUPPORT_APIS {
        registry.alias(api_set, KERNEL32, "RtlPcToFileHeader");
    }
    registry.set_status(KERNEL32, "RtlPcToFileHeader", ServiceStatus::Partial);

    // `GetModuleFileName` answers the path the program was started with for
    // its own image - the same string the command line is built from. Any
    // other module does not exist here, as no library is ever loaded into
    // the address space as an image.
    for (symbol, wide) in [("GetModuleFileNameA", false), ("GetModuleFileNameW", true)] {
        let state = Arc::clone(state);
        let modules = catalog(&modules);
        registry.register(KERNEL32, symbol, move |args, cpu, memory| {
            let modules = modules.get().expect("module catalog");
            let (module, buffer, capacity) = (args.rcx, args.rdx, args.r8 as u32);
            let main = module == 0 || memory.main_image.is_some_and(|image| module == image.base);
            let dynamic_name = (!main).then(|| modules.dynamic_name(module)).flatten();
            if !main && dynamic_name.is_none() {
                return state.fail(cpu.gs_base, MODULE_NOT_FOUND, 0);
            }
            if capacity == 0 {
                return state.fail(cpu.gs_base, ERROR_INVALID_PARAMETER, 0);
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
                dynamic_name.expect("validated dynamic module name")
            };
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
                Ok(units.len() as u64)
            } else {
                state.fail(cpu.gs_base, ERROR_INSUFFICIENT_BUFFER, u64::from(capacity))
            }
        });
    }

    for (symbol, wide) in [("GetModuleHandleExA", false), ("GetModuleHandleExW", true)] {
        let state = Arc::clone(state);
        let modules = catalog(&modules);
        registry.register(KERNEL32, symbol, move |args, cpu, memory| {
            let modules = modules.get().expect("built-in module catalog");
            let (flags, name, output) = (args.rcx as u32, args.rdx, args.r8);
            if output == 0 {
                return state.fail(cpu.gs_base, ERROR_INVALID_PARAMETER, 0);
            }
            // The handle is null on failure, so it is written first.
            if memory.write_u64(output, 0).is_err() {
                return state.fail(cpu.gs_base, ERROR_NOACCESS, 0);
            }
            if flags & !(PIN | UNCHANGED_REFCOUNT | FROM_ADDRESS) != 0
                || flags & (PIN | UNCHANGED_REFCOUNT) == PIN | UNCHANGED_REFCOUNT
                || (flags & FROM_ADDRESS != 0 && name == 0)
            {
                return state.fail(cpu.gs_base, ERROR_INVALID_PARAMETER, 0);
            }
            let handle = if flags & FROM_ADDRESS != 0 {
                modules.containing(memory, name)
            } else {
                modules
                    .loaded(memory, name, wide)
                    .map_err(ExitReason::MemoryFault)?
            };
            let Some(handle) = handle else {
                return state.fail(cpu.gs_base, MODULE_NOT_FOUND, 0);
            };
            let mut references = modules.references.lock().expect("module references");
            if flags & PIN != 0 {
                references.pinned.insert(handle);
            } else if flags & UNCHANGED_REFCOUNT == 0 && !references.add(handle) {
                return state.fail(cpu.gs_base, ERROR_NOT_ENOUGH_MEMORY, 0);
            }
            memory
                .write_u64(output, handle)
                .map_err(ExitReason::MemoryFault)?;
            Ok(1)
        });
    }

    // Wave 60: all four APIs use the same closed-world loader and callback
    // initialization path. Ex search flags are not silently treated as zero.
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
                if extended {
                    let tracing = std::env::var_os("XENORA_LOADER_TRACE").is_some();
                    if tracing {
                        eprintln!(
                            "[loader-lookup] api={symbol} name={:?} hfile={:#x} flags={:#x}",
                            wave58_module_request(memory, args.rcx, wide), args.rdx, args.r8
                        );
                    }
                    if let Err(error) = wave60_ex_parameters(args.rdx, args.r8 as u32) {
                        if tracing {
                            eprintln!("[loader-result] api={symbol} error={error} reason=unsupported_parameters");
                        }
                        return state.fail(teb, error, CallbackStart::Return(0));
                    }
                }
                // The restricted scope is opt-in through the host fixture
                // provisioning API. Do not reuse arbitrary application handles
                // or treat a bare service module as a provisioned system DLL.
                if extended && args.r8 as u32 == WAVE61_SYSTEM_SCOPE {
                    let result = match (wave58_module_request(memory, args.rcx, wide)
                        .map_err(ExitReason::MemoryFault)?, load_state.provisioned_modules()) {
                        (Some(name), Some(store)) => wave61_check_system_scope(&store, &name),
                        _ => Err(MODULE_NOT_FOUND),
                    };
                    if let Err(error) = result {
                        if std::env::var_os("XENORA_LOADER_TRACE").is_some() {
                            eprintln!("[loader-result] api={symbol} error={error} reason=system_fixture_scope_miss");
                        }
                        return state.fail(teb, error, CallbackStart::Return(0));
                    }
                }
                let catalog_handle = modules.clone();
                let modules = modules.get().expect("built-in module catalog");
                // Already-loaded built-in or dynamic module: count one more reference.
                let existing = match args.rcx {
                    0 => None,
                    name => modules
                        .named(memory, name, wide)
                        .map_err(ExitReason::MemoryFault)?,
                };
                if let Some(handle) = existing {
                    let mut references = modules.references.lock().expect("module references");
                    if !references.add(handle) {
                        return state.fail(teb, ERROR_NOT_ENOUGH_MEMORY, CallbackStart::Return(0));
                    }
                    return Ok(CallbackStart::Return(handle));
                }
                // Not loaded: the closed-world provisioned store is the only source.
                if args.rcx == 0 {
                    return state.fail(teb, MODULE_NOT_FOUND, CallbackStart::Return(0));
                }
                let Some(name) =
                    read_name(memory, args.rcx, wide).map_err(ExitReason::MemoryFault)?
                else {
                    return state.fail(teb, MODULE_NOT_FOUND, CallbackStart::Return(0));
                };
                let canonical = crate::module_graph::normalize_module_reference(&name);
                let Some(store) = load_state.provisioned_modules() else {
                    return state.fail(teb, MODULE_NOT_FOUND, CallbackStart::Return(0));
                };
                if store.get(&canonical).is_none() {
                    return state.fail(teb, MODULE_NOT_FOUND, CallbackStart::Return(0));
                }
                // A dependency that is already resident cannot be re-loaded or
                // shared in this iteration; fail honestly before any mutation.
                let closure =
                    match crate::module_runtime::runtime_dependency_names(&store, &canonical) {
                        Ok(closure) => closure,
                        Err(_) => {
                            return state.fail(teb, MODULE_NOT_FOUND, CallbackStart::Return(0));
                        }
                    };
                // The closure order is unspecified, so exclude the root by
                // name rather than by position: a dependency already resident
                // means the unsupported sharing is refused before mutation.
                let overlaps_resident = closure
                    .iter()
                    .filter(|dependency| dependency.as_str() != canonical.as_str())
                    .any(|dependency| modules.handle_for_normalized(dependency).is_some());
                if overlaps_resident {
                    return state.fail(teb, ERROR_NOT_SUPPORTED, CallbackStart::Return(0));
                }
                let tls_base = memory
                    .read_u64(teb + crate::startup::TEB_TLS_POINTER)
                    .map_err(ExitReason::MemoryFault)?;
                let keys = modules.runtime_keys.as_ref().expect("runtime service keys");
                let preparation =
                    match crate::module_runtime::prepare_runtime_module_load(
                        &store, &canonical, keys, modules, tls_base, memory,
                    ) {
                        Ok(preparation) => preparation,
                        Err(error) => {
                            let code = match error {
                        crate::module_runtime::RuntimeLoadError::UnknownModule { .. } => {
                            MODULE_NOT_FOUND
                        }
                        crate::module_runtime::RuntimeLoadError::UnsupportedDataImport { .. }
                        | crate::module_runtime::RuntimeLoadError::StubService { .. }
                        | crate::module_runtime::RuntimeLoadError::CircularDependency { .. } => {
                            ERROR_NOT_SUPPORTED
                        }
                        _ => ERROR_DLL_INIT_FAILED,
                    };
                            return state.fail(teb, code, CallbackStart::Return(0));
                        }
                    };
                // Registration publishes each image in the catalog before its
                // initializer runs, matching the visibility a `DllMain` expects
                // of its own module. Registration pins the module process-resident;
                // unloading does not exist.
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
                    let detach = detach_inits
                        .get(&base)
                        .filter(|init| init.dll_main != 0)
                        .cloned();
                    if modules
                        .register_dynamic(crate::services::modules::DynamicModuleRegistration {
                            name,
                            base,
                            size,
                            exports,
                            detach,
                        })
                        .is_err()
                    {
                        return state.fail(teb, ERROR_DLL_INIT_FAILED, CallbackStart::Return(0));
                    }
                }
                // Exactly the root the guest receives is unpinned: it unloads
                // when its count reaches zero. Dependency modules keep their
                // process-resident pin until inter-module reference tracking
                // exists.
                modules.unpin_dynamic_reference(preparation.root_handle);
                let mut calls: std::collections::VecDeque<_> = preparation.initializers.into();
                match calls.pop_front() {
                    None => Ok(CallbackStart::Return(preparation.root_handle)),
                    Some(first) => {
                        let task = crate::module_runtime::RuntimeLoadTask {
                            calls,
                            handle: preparation.root_handle,
                            pending_dll_main: first.dll_main,
                            state: Arc::clone(&load_state),
                            catalog: catalog_handle,
                            bases,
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
            // A dynamic module whose last reference is gone unloads for real.
            // Its detach sequence runs first — TLS callbacks, then DllMain,
            // each with the detach reason — and the teardown happens only
            // when the sequence completes. Dependency modules keep their
            // process-resident pin, so only an explicitly unpinned root can
            // reach this path.
            let mut calls: std::collections::VecDeque<crate::module_runtime::InitializerCall> =
                std::collections::VecDeque::new();
            if let Some(init) = modules.detach_init(args.rcx) {
                for callback in init.tls_callbacks {
                    calls.push_back(crate::module_runtime::InitializerCall {
                        entry: callback,
                        args: [args.rcx, 0, 0, 0],
                        dll_main: false,
                    });
                }
                if init.dll_main != 0 {
                    calls.push_back(crate::module_runtime::InitializerCall {
                        entry: init.dll_main,
                        args: [args.rcx, 0, 0, 0],
                        dll_main: true,
                    });
                }
            }
            match calls.pop_front() {
                None => {
                    // No detach initializers: the teardown is immediate.
                    let _name = modules.remove_dynamic(args.rcx);
                    memory.release_module_image(args.rcx);
                    Ok(crate::imports::CallbackStart::Return(1))
                }
                Some(first) => {
                    let task = crate::module_runtime::RuntimeUnloadTask {
                        calls,
                        base: args.rcx,
                        catalog: catalog_handle,
                    };
                    Ok(crate::imports::CallbackStart::Call {
                        task: Box::new(task),
                        entry: first.entry,
                        args: first.args,
                    })
                }
            }
        },
    );

    let lookup = catalog(&modules);
    let trampolines = registry.dynamic_trampolines();
    let lookup_state = Arc::clone(state);
    registry.register(KERNEL32, "GetProcAddress", move |args, cpu, memory| {
        let modules = lookup.get().expect("module catalog");
        let loaded = {
            let references = modules.references.lock().expect("module references");
            references.is_loaded(memory, args.rcx)
        };
        if !loaded {
            return lookup_state.fail(cpu.gs_base, ERROR_INVALID_HANDLE, 0);
        }
        let export = if let Ok(ordinal) = u16::try_from(args.rdx) {
            ImportName::Ordinal(ordinal)
        } else {
            let Some(symbol) =
                read_name(memory, args.rdx, false).map_err(ExitReason::MemoryFault)?
            else {
                return lookup_state.fail(cpu.gs_base, PROCEDURE_NOT_FOUND, 0);
            };
            ImportName::Name(symbol)
        };
        // The program's own export table is not read. Dynamic guest exports
        // resolve to image addresses; only a chain ending in a built-in service
        // produces a service trampoline.
        match modules.procedure_address(memory, args.rcx, &export, &trampolines) {
            Some(address) => Ok(address),
            None => lookup_state.fail(cpu.gs_base, PROCEDURE_NOT_FOUND, 0),
        }
    });

    // kernel32.dll exports this with a K32 prefix and psapi.dll without.
    for (module, symbol) in [
        (KERNEL32, "K32GetModuleInformation"),
        (PSAPI, "GetModuleInformation"),
    ] {
        let state = Arc::clone(state);
        let modules = catalog(&modules);
        registry.register(module, symbol, move |args, cpu, memory| {
            let modules = modules.get().expect("built-in module catalog");
            let (process, handle, output, size) =
                (args.rcx, args.rdx, args.r8, args.r9 as u32 as usize);
            let fail = |error| state.fail(cpu.gs_base, error, 0);
            if process != CURRENT_PROCESS {
                return fail(ERROR_INVALID_HANDLE);
            }
            let image = memory.main_image.filter(|image| image.base == handle);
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
            Ok(1)
        });
        for api_set in PSAPI_APIS {
            registry.alias(api_set, module, symbol);
        }
        registry.set_status(module, symbol, ServiceStatus::Partial);
    }
    registry.alias(KERNELBASE, KERNEL32, "K32GetModuleInformation");

    for symbol in [
        "GetModuleHandleA",
        "GetModuleHandleW",
        "GetModuleHandleExA",
        "GetModuleHandleExW",
        "GetModuleFileNameA",
        "GetModuleFileNameW",
        "GetProcAddress",
        "FreeLibrary",
    ] {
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

    let mut built_in = Modules::default();
    // Preserve the startup UCRT binding.
    let references = built_in.references.get_mut().expect("module references");
    references.counts.insert(UCRT_HANDLE, 1);
    for (module, handle) in [(KERNEL32, MODULE_BASE), (UCRT, UCRT_HANDLE)] {
        built_in.names.insert(module.to_owned(), handle);
        built_in.exports.insert(
            handle,
            registry
                .canonical_exports(module)
                .map(|(key, index)| (key.clone(), index))
                .collect(),
        );
        for (alias, _, canonical) in registry.iter_aliases() {
            if canonical == module {
                built_in.names.insert(alias.to_owned(), handle);
            }
        }
    }
    // A module of its own, not another name for kernel32.
    built_in
        .names
        .insert(KERNELBASE.to_owned(), KERNELBASE_HANDLE);
    built_in.exports.insert(
        KERNELBASE_HANDLE,
        registry
            .aliased_exports(KERNELBASE)
            .map(|(key, index)| (key.clone(), index))
            .collect(),
    );
    // An original test harness can explicitly register the synthetic runtime
    // before the catalog is finalized. Never substitute it for a real DLL.
    let fixture_name = super::gaming_runtime::FIXTURE_MODULE;
    let fixture_exports: HashMap<ImportName, usize> = registry
        .canonical_exports(fixture_name)
        .map(|(key, index)| (key.clone(), index))
        .collect();
    if !fixture_exports.is_empty() {
        built_in
            .names
            .insert(fixture_name.to_owned(), RUNTIME_FIXTURE_HANDLE);
        built_in
            .exports
            .insert(RUNTIME_FIXTURE_HANDLE, fixture_exports);
    }
    built_in.runtime_keys = Some(crate::module_runtime::RuntimeServiceKeys::capture(registry));
    assert!(modules.inner.set(built_in).is_ok());
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cpu::{CpuState, Register};
    use crate::imports::Win64Args;
    use crate::memory::MemoryPermissions;
    use crate::module_graph::{ModuleGraph, PackageModule};
    use crate::services::{MockClock, register_standard_services};

    #[test]
    fn wave58_module_request_reads_bounded_guest_names() {
        let mut memory = GuestMemory::new();
        memory
            .map_region_with_data(0x1000, 16, MemoryPermissions::READ_WRITE, b"fixture.dll\0")
            .unwrap();
        assert_eq!(
            wave58_module_request(&memory, 0x1000, false)
                .unwrap()
                .as_deref(),
            Some("fixture.dll")
        );
        assert_eq!(wave58_module_request(&memory, 0, false).unwrap(), None);
        assert!(wave58_module_request(&memory, 0x9000, false).is_err());
        let units: Vec<u8> = "test.dll\0"
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect();
        memory
            .map_region_with_data(0x2000, units.len(), MemoryPermissions::READ_WRITE, &units)
            .unwrap();
        assert_eq!(
            wave58_module_request(&memory, 0x2000, true)
                .unwrap()
                .as_deref(),
            Some("test.dll")
        );
    }

    #[test]
    fn wave59_runtime_fixture_is_explicit_and_not_a_real_runtime_alias() {
        for enabled in [false, true] {
            let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
            let mut registry = ImportRegistry::new();
            if enabled {
                super::super::gaming_runtime::register_fixture_lifecycle(
                    &mut registry,
                    Arc::clone(&state),
                );
            }
            register_standard_services(&mut registry, Arc::clone(&state));
            let mut memory = GuestMemory::new();
            memory
                .map_region(0x30000, 0x1000, MemoryPermissions::READ_WRITE)
                .unwrap();
            memory
                .write_bytes(0x30000, b"xenora_gaming_runtime_fixture.dll\0")
                .unwrap();
            memory.write_bytes(0x30100, b"xgameruntime.dll\0").unwrap();
            memory
                .write_bytes(0x30200, b"XGameRuntimeInitialize\0")
                .unwrap();
            memory
                .write_bytes(0x30300, b"XGameRuntimeUninitialize\0")
                .unwrap();
            memory.write_bytes(0x30400, b"UnsupportedExport\0").unwrap();
            assert_eq!(
                call_service(&registry, &mut memory, "LoadLibraryExA", 0x30100, 0, 0),
                0
            );
            assert_eq!(
                call_service(&registry, &mut memory, "GetModuleHandleA", 0x30000, 0, 0),
                0
            );
            let handle = call_service(&registry, &mut memory, "LoadLibraryExA", 0x30000, 0, 0);
            if !enabled {
                assert_eq!(handle, 0);
                continue;
            }
            assert_eq!(handle, RUNTIME_FIXTURE_HANDLE);
            assert_eq!(
                call_service(&registry, &mut memory, "GetModuleHandleA", 0x30000, 0, 0),
                handle
            );
            for ptr in [0x30200, 0x30300] {
                let address =
                    call_service(&registry, &mut memory, "GetProcAddress", handle, ptr, 0);
                assert_ne!(address, 0);
                assert!(registry.is_service_trampoline(address));
            }
            assert_eq!(
                call_service(&registry, &mut memory, "GetProcAddress", handle, 0x30400, 0),
                0
            );
            assert_eq!(free_library_service(&registry, &mut memory, handle), 1);
            assert_eq!(
                call_service(&registry, &mut memory, "GetModuleHandleA", 0x30000, 0, 0),
                0
            );
            assert_eq!(
                call_service(&registry, &mut memory, "GetProcAddress", handle, 0x30200, 0),
                0
            );
        }
    }

    #[test]
    fn wave60_ex_flags_preserve_closed_world_policy() {
        assert_eq!(wave60_ex_parameters(0, 0), Ok(()));
        assert_eq!(wave60_ex_parameters(1, 0), Err(ERROR_INVALID_PARAMETER));
        assert_eq!(wave60_ex_parameters(0, WAVE61_SYSTEM_SCOPE), Ok(()));
        for flags in [1, 2, 8, 0x100, 0x200, 0x400, 0x801, 0x1000, u32::MAX] {
            assert_eq!(wave60_ex_parameters(0, flags), Err(ERROR_NOT_SUPPORTED));
        }
    }

    #[test]
    fn wave60_ex_catalog_lookup_and_rejected_flags() {
        let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
        let mut registry = ImportRegistry::new();
        register_standard_services(&mut registry, state);
        let mut memory = GuestMemory::new();
        memory
            .map_region(0x30000, 0x1000, MemoryPermissions::READ_WRITE)
            .unwrap();
        memory.write_bytes(0x30000, b"kernel32.dll\0").unwrap();
        let wide: Vec<u8> = "kernel32.dll\0"
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect();
        memory.write_bytes(0x30100, &wide).unwrap();
        memory
            .write_bytes(0x30200, b"missing_fixture.dll\0")
            .unwrap();
        for (api, name) in [("LoadLibraryExA", 0x30000), ("LoadLibraryExW", 0x30100)] {
            assert_eq!(call_service(&registry, &mut memory, api, name, 1, 0), 0);
            assert_eq!(call_service(&registry, &mut memory, api, name, 0, 0x800), 0);
            assert_eq!(
                call_service(&registry, &mut memory, api, name, 0, 0),
                MODULE_BASE
            );
        }
        assert_eq!(
            call_service(&registry, &mut memory, "LoadLibraryExA", 0x30200, 0, 0),
            0
        );
    }

    #[test]
    fn wave60_ex_provisioned_fixture_starts_initializers() {
        // Original repository-authored PE, no commercial or host DLLs.
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../fixtures/pe/loadlib/xenora_loadlib.dll");
        let bytes: Arc<[u8]> = std::fs::read(path).unwrap().into();
        for (api, wide) in [("LoadLibraryExA", false), ("LoadLibraryExW", true)] {
            let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
            let mut registry = ImportRegistry::new();
            register_standard_services(&mut registry, Arc::clone(&state));
            let mut store = crate::module_store::ProvisionedModuleStore::new();
            store
                .insert("xenora_loadlib.dll", Arc::clone(&bytes), &registry)
                .unwrap();
            state.set_provisioned_modules(store);
            let mut memory = GuestMemory::new();
            const TLS: u64 = 0x30000;
            const TEB: u64 = 0x40000;
            const NAME: u64 = 0x50000;
            for base in [TLS, TEB, NAME] {
                memory
                    .map_region(base, 0x1000, MemoryPermissions::READ_WRITE)
                    .unwrap();
            }
            memory
                .write_u64(TEB + crate::startup::TEB_TLS_POINTER, TLS)
                .unwrap();
            let name = "xenora_loadlib.dll\0";
            if wide {
                let encoded: Vec<u8> = name.encode_utf16().flat_map(u16::to_le_bytes).collect();
                memory.write_bytes(NAME, &encoded).unwrap();
            } else {
                memory.write_bytes(NAME, name.as_bytes()).unwrap();
            }
            let mut cpu = CpuState::default();
            cpu.gs_base = TEB;
            cpu.set(Register::Rcx, NAME);
            cpu.set(Register::Rdx, 0);
            cpu.set(Register::R8, 0);
            let start = registry
                .start_callback_task(
                    LOADER_API,
                    &ImportName::Name(api.to_owned()),
                    &Win64Args::new(&cpu),
                    TEB,
                    &mut memory,
                    0x10F00,
                )
                .unwrap();
            match start {
                CallbackStart::Call { entry, args, .. } => {
                    assert_ne!(entry, 0);
                    assert_ne!(args[0], 0);
                    assert_eq!(args[1], 1); // DLL_PROCESS_ATTACH
                }
                CallbackStart::Return(value) => {
                    panic!("expected fixture initializer, got {value:#x}")
                }
            }
        }
    }

    #[test]
    fn wave61_system_scope_checks_transitive_fixture_admission() {
        let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
        let mut registry = ImportRegistry::new();
        register_standard_services(&mut registry, state);
        let root =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/pe/multidll");
        let chain: Arc<[u8]> = std::fs::read(root.join("xenora_chain.dll")).unwrap().into();
        let math: Arc<[u8]> = std::fs::read(root.join("xenora_math.dll")).unwrap().into();
        let mut store = crate::module_store::ProvisionedModuleStore::new();
        store
            .insert_system_fixture("xenora_chain.dll", Arc::clone(&chain), &registry)
            .unwrap();
        store
            .insert("xenora_math.dll", Arc::clone(&math), &registry)
            .unwrap();
        assert!(store.is_system_fixture("XENORA_CHAIN.DLL"));
        assert!(!store.is_system_fixture("xenora_math.dll"));
        assert_eq!(
            wave61_check_system_scope(&store, "xenora_math.dll"),
            Err(MODULE_NOT_FOUND)
        );
        assert_eq!(
            wave61_check_system_scope(&store, "xenora_chain.dll"),
            Err(ERROR_NOT_SUPPORTED)
        );
        assert!(
            store
                .insert_system_fixture("xenora_math.dll", Arc::clone(&math), &registry)
                .is_err()
        );
        assert!(!store.is_system_fixture("xenora_math.dll"));
        let mut both = crate::module_store::ProvisionedModuleStore::new();
        both.insert_system_fixture("xenora_chain.dll", chain, &registry)
            .unwrap();
        both.insert_system_fixture("xenora_math.dll", math, &registry)
            .unwrap();
        assert_eq!(wave61_check_system_scope(&both, "XENORA_CHAIN.DLL"), Ok(()));
        assert_eq!(
            wave61_check_system_scope(&both, "missing.dll"),
            Err(MODULE_NOT_FOUND)
        );
        assert_eq!(
            wave61_check_system_scope(&both, "../xenora_chain.dll"),
            Err(ERROR_INVALID_PARAMETER)
        );
    }

    #[test]
    fn wave61_system_fixture_starts_initializers() {
        // Original repository-authored PE, no commercial or host DLLs.
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../fixtures/pe/loadlib/xenora_loadlib.dll");
        let bytes: Arc<[u8]> = std::fs::read(path).unwrap().into();
        for (api, wide) in [("LoadLibraryExA", false), ("LoadLibraryExW", true)] {
            let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
            let mut registry = ImportRegistry::new();
            register_standard_services(&mut registry, Arc::clone(&state));
            let mut store = crate::module_store::ProvisionedModuleStore::new();
            store
                .insert_system_fixture("xenora_loadlib.dll", Arc::clone(&bytes), &registry)
                .unwrap();
            state.set_provisioned_modules(store);
            let mut memory = GuestMemory::new();
            const TLS: u64 = 0x30000;
            const TEB: u64 = 0x40000;
            const NAME: u64 = 0x50000;
            for base in [TLS, TEB, NAME] {
                memory
                    .map_region(base, 0x1000, MemoryPermissions::READ_WRITE)
                    .unwrap();
            }
            memory
                .write_u64(TEB + crate::startup::TEB_TLS_POINTER, TLS)
                .unwrap();
            let name = "xenora_loadlib.dll\0";
            if wide {
                let encoded: Vec<u8> = name.encode_utf16().flat_map(u16::to_le_bytes).collect();
                memory.write_bytes(NAME, &encoded).unwrap();
            } else {
                memory.write_bytes(NAME, name.as_bytes()).unwrap();
            }
            let mut cpu = CpuState::default();
            cpu.gs_base = TEB;
            cpu.set(Register::Rcx, NAME);
            cpu.set(Register::Rdx, 0);
            cpu.set(Register::R8, u64::from(WAVE61_SYSTEM_SCOPE));
            let start = registry
                .start_callback_task(
                    LOADER_API,
                    &ImportName::Name(api.to_owned()),
                    &Win64Args::new(&cpu),
                    TEB,
                    &mut memory,
                    0x10F00,
                )
                .unwrap();
            match start {
                CallbackStart::Call { entry, args, .. } => {
                    assert_ne!(entry, 0);
                    assert_ne!(args[0], 0);
                    assert_eq!(args[1], 1); // DLL_PROCESS_ATTACH
                }
                CallbackStart::Return(value) => {
                    panic!("expected fixture initializer, got {value:#x}")
                }
            }
        }
    }

    const OPTIONAL: usize = 0x98;
    const CODE_RVA: u32 = 0x1000;
    const DATA_RVA: u32 = 0x2000;
    const DATA_RAW: usize = 0x400;
    const DATA_LEN: usize = 0x4000;
    const EXPORT_RVA: u32 = DATA_RVA;
    const EXPORT_LEN: u32 = 0x1000;
    const EXPORT_END: u32 = EXPORT_RVA + EXPORT_LEN;
    const EAT_RVA: u32 = EXPORT_RVA + 0x100;
    const NPT_RVA: u32 = EXPORT_RVA + 0x200;
    const EOT_RVA: u32 = EXPORT_RVA + 0x280;
    const EXPORT_STRINGS: u32 = EXPORT_RVA + 0x300;

    enum Target {
        Export,
        Forward(&'static str),
    }

    struct ExportSlot {
        target: Target,
        names: &'static [&'static str],
    }

    struct ExportSpec<'a> {
        module_name: &'static str,
        slots: &'a [ExportSlot],
    }

    const fn slot(target: Target, names: &'static [&'static str]) -> ExportSlot {
        ExportSlot { target, names }
    }

    fn put(pe: &mut [u8], at: usize, bytes: &[u8]) {
        pe[at..at + bytes.len()].copy_from_slice(bytes);
    }

    fn put16(pe: &mut [u8], at: usize, value: u16) {
        put(pe, at, &value.to_le_bytes());
    }

    fn put32(pe: &mut [u8], at: usize, value: u32) {
        put(pe, at, &value.to_le_bytes());
    }

    fn data_offset(rva: u32) -> usize {
        DATA_RAW + (rva - DATA_RVA) as usize
    }

    fn put32_rva(pe: &mut [u8], rva: u32, value: u32) {
        put32(pe, data_offset(rva), value);
    }

    fn allocate(cursor: &mut u32, len: usize) -> u32 {
        let start = *cursor;
        let next = start + u32::try_from(len).unwrap();
        *cursor = next.next_multiple_of(8);
        assert!(*cursor <= EXPORT_END);
        start
    }

    fn write_string(pe: &mut [u8], cursor: &mut u32, text: &str) -> u32 {
        let rva = allocate(cursor, text.len() + 1);
        put(pe, data_offset(rva), text.as_bytes());
        rva
    }

    fn write_exports(pe: &mut [u8], exports: &ExportSpec<'_>) {
        put32(pe, OPTIONAL + 112, EXPORT_RVA);
        put32(pe, OPTIONAL + 116, EXPORT_LEN);
        let mut cursor = EXPORT_STRINGS;
        let module = write_string(pe, &mut cursor, exports.module_name);
        let mut named = Vec::new();
        for (index, export_slot) in exports.slots.iter().enumerate() {
            for name in export_slot.names {
                named.push((*name, index));
            }
        }
        named.sort();
        for (position, (name, index)) in named.iter().enumerate() {
            let name_rva = write_string(pe, &mut cursor, name);
            put32_rva(pe, NPT_RVA + 4 * position as u32, name_rva);
            put16(
                pe,
                data_offset(EOT_RVA) + 2 * position,
                u16::try_from(*index).unwrap(),
            );
        }
        for (index, export_slot) in exports.slots.iter().enumerate() {
            let value = match export_slot.target {
                Target::Export => CODE_RVA + 4 * index as u32,
                Target::Forward(text) => write_string(pe, &mut cursor, text),
            };
            put32_rva(pe, EAT_RVA + 4 * index as u32, value);
        }
        let name_count = named.len() as u32;
        put32_rva(pe, EXPORT_RVA + 12, module);
        put32_rva(pe, EXPORT_RVA + 16, 1);
        put32_rva(pe, EXPORT_RVA + 20, exports.slots.len() as u32);
        put32_rva(pe, EXPORT_RVA + 24, name_count);
        put32_rva(pe, EXPORT_RVA + 28, EAT_RVA);
        put32_rva(pe, EXPORT_RVA + 32, NPT_RVA);
        put32_rva(pe, EXPORT_RVA + 36, EOT_RVA);
    }

    /// Build an original byte-built synthetic PE32+ DLL fixture. It is only
    /// export inventory input for this test; no fixture code is executed.
    fn build_exports_image(exports: &ExportSpec<'_>) -> Vec<u8> {
        let mut pe = vec![0; DATA_RAW + DATA_LEN];
        put(&mut pe, 0, b"MZ");
        put32(&mut pe, 0x3c, 0x80);
        put(&mut pe, 0x80, b"PE\0\0");
        put16(&mut pe, 0x84, 0x8664);
        put16(&mut pe, 0x86, 2);
        put16(&mut pe, 0x94, 240);
        put16(&mut pe, 0x96, 0x2000);
        put16(&mut pe, OPTIONAL, 0x20b);
        put32(&mut pe, OPTIONAL + 32, 0x1000);
        put32(&mut pe, OPTIONAL + 36, 0x200);
        put32(&mut pe, OPTIONAL + 56, DATA_RVA + DATA_LEN as u32);
        put32(&mut pe, OPTIONAL + 60, 0x200);
        put32(&mut pe, OPTIONAL + 108, 16);
        for (index, (name, rva, raw, len, flags)) in [
            (b".text", CODE_RVA, 0x200usize, 0x200usize, 0x6000_0020u32),
            (b".data", DATA_RVA, DATA_RAW, DATA_LEN, 0xc000_0040u32),
        ]
        .into_iter()
        .enumerate()
        {
            let section = OPTIONAL + 240 + 40 * index;
            put(&mut pe, section, name);
            put32(&mut pe, section + 8, len as u32);
            put32(&mut pe, section + 12, rva);
            put32(&mut pe, section + 16, len as u32);
            put32(&mut pe, section + 20, raw as u32);
            put32(&mut pe, section + 36, flags);
        }
        write_exports(&mut pe, exports);
        pe
    }

    fn parsed_exports(file_name: &str, bytes: &[u8]) -> ExportTable {
        let package = [PackageModule { file_name, bytes }];
        let graph = ModuleGraph::build(&package).unwrap();
        assert!(graph.inspection_is_complete());
        graph.modules()[0].exports.clone().unwrap()
    }

    fn call_service(
        registry: &ImportRegistry,
        memory: &mut GuestMemory,
        symbol: &str,
        rcx: u64,
        rdx: u64,
        r8: u64,
    ) -> u64 {
        let mut cpu = CpuState::default();
        cpu.set(Register::Rcx, rcx);
        cpu.set(Register::Rdx, rdx);
        cpu.set(Register::R8, r8);
        if matches!(symbol, "LoadLibraryExA" | "LoadLibraryExW") {
            return match registry
                .start_callback_task(
                    LOADER_API,
                    &ImportName::Name(symbol.to_owned()),
                    &Win64Args::new(&cpu),
                    cpu.gs_base,
                    memory,
                    0x10F00,
                )
                .unwrap()
            {
                CallbackStart::Return(value) => value,
                CallbackStart::Call { .. } => panic!("expected an immediate fixture result"),
            };
        }
        let service = registry
            .resolve(LOADER_API, &ImportName::Name(symbol.to_owned()))
            .unwrap();
        (service.handler)(&Win64Args::new(&cpu), &mut cpu, memory).unwrap()
    }

    // `FreeLibrary` is a callback task now: its start closure answers every
    // path these tests exercise immediately, because none of them unloads a
    // module that registered detach initializers.
    fn free_library_service(
        registry: &ImportRegistry,
        memory: &mut GuestMemory,
        handle: u64,
    ) -> u64 {
        let mut cpu = CpuState::default();
        cpu.set(Register::Rcx, handle);
        match registry
            .start_callback_task(
                LOADER_API,
                &ImportName::Name("FreeLibrary".to_owned()),
                &Win64Args::new(&cpu),
                cpu.gs_base,
                memory,
                0x10F00,
            )
            .unwrap()
        {
            crate::imports::CallbackStart::Return(value) => value,
            crate::imports::CallbackStart::Call { .. } => {
                panic!("test modules never register detach initializers")
            }
        }
    }

    fn call_rtl_service(
        registry: &ImportRegistry,
        memory: &mut GuestMemory,
        symbol: &str,
        rcx: u64,
        rdx: u64,
    ) -> u64 {
        let mut cpu = CpuState::default();
        cpu.set(Register::Rcx, rcx);
        cpu.set(Register::Rdx, rdx);
        let service = registry
            .resolve(RTL_SUPPORT_APIS[0], &ImportName::Name(symbol.to_owned()))
            .unwrap();
        (service.handler)(&Win64Args::new(&cpu), &mut cpu, memory).unwrap()
    }

    #[test]
    fn registered_guest_modules_use_image_handles_and_exports() {
        const PROVIDER_BASE: u64 = 0x1_8000_0000;
        const FORWARDER_BASE: u64 = 0x1_8001_0000;
        const IMAGE_SIZE: u32 = 0x6000;

        let provider_slots = [slot(Target::Export, &["Value"]), slot(Target::Export, &[])];
        let provider_spec = ExportSpec {
            module_name: "Provider.dll",
            slots: &provider_slots,
        };
        let provider_image = build_exports_image(&provider_spec);
        let provider_exports = parsed_exports("Provider.dll", &provider_image);

        let forwarder_slots = [
            slot(Target::Forward("provider.Value"), &["ForwardedValue"]),
            slot(
                Target::Forward("kernel32.GetLastError"),
                &["ForwardedService"],
            ),
            slot(
                Target::Forward("forwarder.ForwardedValue"),
                &["ChainedValue"],
            ),
            slot(Target::Forward("provider.#2"), &["ForwardedOrdinal"]),
        ];
        let forwarder_spec = ExportSpec {
            module_name: "Forwarder.dll",
            slots: &forwarder_slots,
        };
        let forwarder_image = build_exports_image(&forwarder_spec);
        let forwarder_exports = parsed_exports("Forwarder.dll", &forwarder_image);

        let mut registry = ImportRegistry::new();
        let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
        register_standard_services(&mut registry, Arc::clone(&state));
        assert_eq!(
            register_dynamic_module(
                &registry,
                DynamicModuleRegistration {
                    name: "Provider.dll".to_owned(),
                    base: PROVIDER_BASE,
                    size: IMAGE_SIZE,
                    exports: Some(provider_exports),

                    detach: None,
                },
            )
            .unwrap(),
            PROVIDER_BASE
        );
        assert_eq!(
            register_dynamic_module(
                &registry,
                DynamicModuleRegistration {
                    name: "Forwarder.dll".to_owned(),
                    base: FORWARDER_BASE,
                    size: IMAGE_SIZE,
                    exports: Some(forwarder_exports),

                    detach: None,
                },
            )
            .unwrap(),
            FORWARDER_BASE
        );

        let mut memory = GuestMemory::new();
        memory
            .map_region(0x30000, 0x10000, MemoryPermissions::READ_WRITE)
            .unwrap();
        memory.write_bytes(0x30000, b"pRoViDeR\0").unwrap();
        memory.write_bytes(0x30040, b"Value\0").unwrap();
        memory.write_bytes(0x30080, b"ForwardedValue\0").unwrap();
        memory.write_bytes(0x300c0, b"ForwardedService\0").unwrap();
        memory.write_bytes(0x30100, b"ChainedValue\0").unwrap();
        memory.write_bytes(0x30120, b"ForwardedOrdinal\0").unwrap();
        memory.write_bytes(0x30140, b"kernel32\0").unwrap();
        memory.write_bytes(0x30180, b"GetLastError\0").unwrap();
        memory.write_bytes(0x30200, b"Provider.\0").unwrap();
        memory.write_bytes(0x30240, b"value\0").unwrap();

        let provider = call_service(&registry, &mut memory, "GetModuleHandleA", 0x30000, 0, 0);
        assert_eq!(provider, PROVIDER_BASE);
        // A trailing dot means exactly that extensionless name; it does not
        // become another spelling of Provider.dll.
        assert_eq!(
            call_service(&registry, &mut memory, "GetModuleHandleA", 0x30200, 0, 0),
            0
        );
        let forwarder = FORWARDER_BASE;

        // FROM_ADDRESS uses the registered image range, not just the base.
        let output = 0x30800;
        assert_eq!(
            call_service(
                &registry,
                &mut memory,
                "GetModuleHandleExA",
                u64::from(FROM_ADDRESS | UNCHANGED_REFCOUNT),
                PROVIDER_BASE + 0x1000,
                output,
            ),
            1
        );
        assert_eq!(memory.read_u64(output).unwrap(), PROVIDER_BASE);
        assert_eq!(
            call_service(
                &registry,
                &mut memory,
                "GetModuleHandleExA",
                u64::from(FROM_ADDRESS | UNCHANGED_REFCOUNT),
                PROVIDER_BASE + u64::from(IMAGE_SIZE),
                output,
            ),
            0
        );
        assert_eq!(memory.read_u64(output).unwrap(), 0);

        // RtlPcToFileHeader searches image ranges, not built-in identities.
        assert_eq!(
            call_rtl_service(
                &registry,
                &mut memory,
                "RtlPcToFileHeader",
                PROVIDER_BASE + 0x1000,
                output,
            ),
            PROVIDER_BASE
        );
        assert_eq!(memory.read_u64(output).unwrap(), PROVIDER_BASE);
        assert_eq!(
            call_rtl_service(
                &registry,
                &mut memory,
                "RtlPcToFileHeader",
                FORWARDER_BASE + u64::from(IMAGE_SIZE) - 1,
                output,
            ),
            FORWARDER_BASE
        );
        assert_eq!(memory.read_u64(output).unwrap(), FORWARDER_BASE);
        assert_eq!(
            call_rtl_service(
                &registry,
                &mut memory,
                "RtlPcToFileHeader",
                PROVIDER_BASE + u64::from(IMAGE_SIZE),
                output,
            ),
            0
        );
        assert_eq!(memory.read_u64(output).unwrap(), 0);
        assert_eq!(
            call_rtl_service(
                &registry,
                &mut memory,
                "RtlPcToFileHeader",
                MODULE_BASE,
                output,
            ),
            0
        );
        assert_eq!(memory.read_u64(output).unwrap(), 0);

        // Direct guest exports return image addresses, never service trampolines.
        let direct = call_service(
            &registry,
            &mut memory,
            "GetProcAddress",
            provider,
            0x30040,
            0,
        );
        assert_eq!(direct, PROVIDER_BASE + u64::from(CODE_RVA));
        assert!(!registry.is_service_trampoline(direct));
        assert_eq!(
            call_service(
                &registry,
                &mut memory,
                "GetProcAddress",
                provider,
                0x30240,
                0
            ),
            0
        );
        let ordinal = call_service(&registry, &mut memory, "GetProcAddress", provider, 2, 0);
        assert_eq!(ordinal, PROVIDER_BASE + u64::from(CODE_RVA + 4));
        assert!(!registry.is_service_trampoline(ordinal));

        // Forwarders may terminate in another guest module, including through
        // a bounded guest-to-guest chain.
        let forwarded = call_service(
            &registry,
            &mut memory,
            "GetProcAddress",
            forwarder,
            0x30080,
            0,
        );
        assert_eq!(forwarded, direct);
        let chained = call_service(
            &registry,
            &mut memory,
            "GetProcAddress",
            forwarder,
            0x30100,
            0,
        );
        assert_eq!(chained, direct);
        let forwarded_ordinal = call_service(
            &registry,
            &mut memory,
            "GetProcAddress",
            forwarder,
            0x30120,
            0,
        );
        assert_eq!(forwarded_ordinal, ordinal);

        // A forwarder that terminates in kernel32 uses the captured built-in
        // export map and exposes the service trampoline instead.
        let service = call_service(
            &registry,
            &mut memory,
            "GetProcAddress",
            forwarder,
            0x300c0,
            0,
        );
        assert!(registry.is_service_trampoline(service));
        let kernel32 = call_service(&registry, &mut memory, "GetModuleHandleA", 0x30140, 0, 0);
        let direct_service = call_service(
            &registry,
            &mut memory,
            "GetProcAddress",
            kernel32,
            0x30180,
            0,
        );
        assert_eq!(service, direct_service);

        // A dynamic module file name is its closed-world logical name, not a
        // host path. The original ASCII casing is preserved in the answer.
        let length = call_service(
            &registry,
            &mut memory,
            "GetModuleFileNameA",
            provider,
            0x30900,
            64,
        );
        assert_eq!(length, 12);
        let mut name = [0; 13];
        memory.read_bytes(0x30900, &mut name).unwrap();
        assert_eq!(&name[..12], b"Provider.dll");
        assert_eq!(name[12], 0);

        // Xenora has no unloading yet: freeing the loader-owned reference does
        // not make the pinned process-resident image disappear.
        assert_eq!(free_library_service(&registry, &mut memory, provider), 1);
        assert_eq!(
            call_service(&registry, &mut memory, "GetModuleHandleA", 0x30000, 0, 0),
            PROVIDER_BASE
        );
        assert_eq!(free_library_service(&registry, &mut memory, provider), 0);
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
}
