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
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::fmt;
use std::sync::{Arc, Mutex, OnceLock};

use crate::imports::CallbackStart;

/// `ERROR_DLL_INIT_FAILED`: initialization of a dynamically loaded module failed.
const ERROR_DLL_INIT_FAILED: u32 = 1114;

const KERNELBASE: &str = "kernelbase.dll";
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
/// API sets listed for `RtlPcToFileHeader` on its Microsoft Learn page.
#[cfg(test)]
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
const PHOENIX_SHELL32_HANDLE: u64 = MODULE_BASE + 0x30000;
const SYNTHETIC_GDK_HANDLE: u64 = MODULE_BASE + 0x40000;

fn private_runtime_export(name: &ImportName) -> bool {
    matches!(name, ImportName::Name(symbol) if matches!(symbol.as_str(),
        "QueryApiImpl" | "InitializeApiImpl" | "InitializeApiImplEx" |
        "InitializeApiImplEx2" | "XErrorReport" | "UninitializeApiImpl"))
}

/// `GET_MODULE_HANDLE_EX_FLAG_*`.
const PIN: u32 = 1;
const UNCHANGED_REFCOUNT: u32 = 2;
const FROM_ADDRESS: u32 = 4;

// Public LoadLibraryEx flags. Other flags, including DONT_RESOLVE_DLL_REFERENCES
// and flags that alter authorization or trust checks, are outside this model.
const AS_DATAFILE: u32 = 0x0002;
const AS_IMAGE_RESOURCE: u32 = 0x0020;
const AS_DATAFILE_EXCLUSIVE: u32 = 0x0040;
const SEARCH_APPLICATION_DIR: u32 = 0x0200;
const SEARCH_SYSTEM32: u32 = 0x0800;
const SEARCH_DEFAULT_DIRS: u32 = 0x1000;
const DATA_FLAGS: u32 = AS_DATAFILE | AS_IMAGE_RESOURCE | AS_DATAFILE_EXCLUSIVE;
const SEARCH_FLAGS: u32 = SEARCH_APPLICATION_DIR | SEARCH_SYSTEM32 | SEARCH_DEFAULT_DIRS;

fn matches_search(location: crate::module_store::ProvisionedModuleLocation, flags: u32) -> bool {
    use crate::module_store::ProvisionedModuleLocation::{Application, System};
    let search = flags & SEARCH_FLAGS;
    search == 0
        || search & SEARCH_DEFAULT_DIRS != 0
        || match location {
            Application => search & SEARCH_APPLICATION_DIR != 0,
            System => search & SEARCH_SYSTEM32 != 0,
        }
}

// Handles are synthetic opaque identities, distinct from executable bases.
// A released mapping's handle is never reassigned.
const MAX_DATA_MAPPINGS: usize = 1024;
const DATA_HANDLE_BASE: u64 = 0x0000_7ff0_0000_0000;
const DATA_HANDLE_END: u64 = DATA_HANDLE_BASE + (u32::MAX as u64) * 4 + 3;
const ERROR_BAD_EXE_FORMAT: u32 = 193;

#[derive(Default)]
struct DataModules {
    serial: u32,
    mappings: BTreeMap<u64, u64>,
}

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
    data: Mutex<DataModules>,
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
    /// Bases of the direct dependencies this module owns a reference to.
    /// The dependency's own edges remain live while any reference keeps it
    /// resident.
    pub batch_members: Vec<u64>,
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
    /// Monotonic publication counter: suspended pre-existing threads never
    /// receive attach for later loads, even when a base is reused.
    ready_epoch: u64,
    /// Held from callback selection until all thread callbacks complete.
    notifying: bool,
    initialization_order: Vec<u64>,
    // Non-root members of batches with a circular component. Their only
    // reference belongs to the batch; individual reference changes are refused.
    cycle_batch_members: BTreeSet<u64>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ModulePhase {
    Initializing,
    Ready,
    Unloading,
}

struct DynamicModule {
    thread_notifications_disabled: bool,
    phase: ModulePhase,
    ready_epoch: u64,
    /// Logical closed-world file name, with its original ASCII casing.
    name: String,
    base: u64,
    size: u32,
    exports: Option<ExportTable>,
    detach: Option<DetachInit>,
    batch_members: Vec<u64>,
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

impl Modules {
    /// Handle of a module a normalized closed-world reference names. Built-in
    /// identities are checked first because provisioned stores refuse a module
    /// identity already owned by the service registry.
    pub(crate) fn handle_for_normalized(&self, normalized: &str) -> Option<u64> {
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
        if (DATA_HANDLE_BASE..=DATA_HANDLE_END).contains(&base)
            || self.names.values().any(|&handle| handle == base)
        {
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
        dynamic.ready_epoch += 1;
        let ready_epoch = dynamic.ready_epoch;
        dynamic.modules.push(DynamicModule {
            thread_notifications_disabled: false,
            phase: ModulePhase::Ready,
            ready_epoch,
            name: registration.name,
            base,
            size,
            exports: registration.exports,
            detach: registration.detach,
            batch_members: registration.batch_members,
        });
        // One count is the batch's own reference, matching Windows per-load
        // counting; batch modules are no longer pinned process-resident.
        references.counts.insert(base, 1);
        dynamic.initialization_order.push(base);
        Ok(base)
    }

    /// Whether a base belongs to the dynamic catalog.
    pub(crate) fn is_dynamic_module(&self, base: u64) -> bool {
        self.dynamic
            .lock()
            .expect("dynamic module catalog")
            .by_base
            .contains_key(&base)
    }

    fn is_runtime_image(&self, base: u64) -> bool {
        let dynamic = self.dynamic.lock().expect("dynamic module catalog");
        dynamic.by_base.get(&base).is_some_and(|&index| {
            dynamic.modules[index].name.eq_ignore_ascii_case("xgameruntime.dll")
        })
    }

    /// Transitioning modules remain visible to their own callbacks, but may
    /// not acquire a new owning reference from a nested load or pin.
    pub(crate) fn can_acquire_dynamic_reference(&self, base: u64) -> bool {
        let dynamic = self.dynamic.lock().expect("dynamic module catalog");
        !dynamic.cycle_batch_members.contains(&base)
            && dynamic
                .by_base
                .get(&base)
                .is_none_or(|&index| dynamic.modules[index].phase == ModulePhase::Ready)
    }

    pub(crate) fn set_dynamic_phase(&self, base: u64, phase: ModulePhase) {
        let mut dynamic = self.dynamic.lock().expect("dynamic module catalog");
        if let Some(&index) = dynamic.by_base.get(&base) {
            if phase == ModulePhase::Ready && dynamic.modules[index].phase != ModulePhase::Ready {
                dynamic.ready_epoch += 1;
                dynamic.modules[index].ready_epoch = dynamic.ready_epoch;
            }
            dynamic.modules[index].phase = phase;
            if phase == ModulePhase::Initializing {
                dynamic
                    .initialization_order
                    .retain(|&initialized| initialized != base);
            }
        }
    }

    pub(crate) fn ready_epoch(&self) -> u64 {
        self.dynamic
            .lock()
            .expect("dynamic module catalog")
            .ready_epoch
    }

    pub(crate) fn notifying(&self) -> bool {
        self.dynamic
            .lock()
            .expect("dynamic module catalog")
            .notifying
    }

    /// Snapshot callbacks in completed initialization order. For attach,
    /// consider only modules ready when the worker was created; a clean
    /// detach considers every module still ready when the thread exits.
    pub(crate) fn begin_thread_notification(
        &self,
        attach_cutoff: Option<u64>,
    ) -> Result<VecDeque<crate::module_runtime::InitializerCall>, ExitReason> {
        let mut dynamic = self.dynamic.lock().expect("dynamic module catalog");
        if dynamic.notifying
            || dynamic
                .modules
                .iter()
                .any(|m| m.phase != ModulePhase::Ready)
        {
            return Err(ExitReason::ServiceAbiViolation);
        }
        let mut modules: Vec<_> = dynamic
            .modules
            .iter()
            .filter(|module| attach_cutoff.is_none_or(|cutoff| module.ready_epoch <= cutoff))
            .collect();
        modules.sort_by_key(|module| module.ready_epoch);
        if attach_cutoff.is_none() {
            modules.reverse();
        }
        let reason = if attach_cutoff.is_some() { 2 } else { 3 };
        let mut calls = VecDeque::new();
        for module in modules {
            if module.thread_notifications_disabled {
                continue;
            }
            if let Some(init) = &module.detach {
                calls.extend(crate::module_runtime::notification_calls(
                    module.base,
                    reason,
                    init,
                ));
            }
        }
        dynamic.notifying = !calls.is_empty();
        Ok(calls)
    }

    pub(crate) fn end_thread_notification(&self) {
        self.dynamic
            .lock()
            .expect("dynamic module catalog")
            .notifying = false;
    }

    /// Record completed initialization when the final attach callback of a module returns.
    pub(crate) fn record_initialization(&self, base: u64) {
        let mut dynamic = self.dynamic.lock().expect("dynamic module catalog");
        if dynamic.by_base.contains_key(&base) && !dynamic.initialization_order.contains(&base) {
            dynamic.initialization_order.push(base);
        }
    }

    /// Every runtime image whose own attach completed, in reverse completion
    /// order. An unfinished attach has no record; a completed dependency may
    /// still belong to an initializing batch. Images already unloading are
    /// excluded to avoid a duplicate detach.
    pub(crate) fn process_detach_order(&self) -> Vec<u64> {
        let dynamic = self.dynamic.lock().expect("dynamic module catalog");
        dynamic
            .initialization_order
            .iter()
            .rev()
            .copied()
            .filter(|base| {
                dynamic
                    .by_base
                    .get(base)
                    .is_some_and(|&index| dynamic.modules[index].phase != ModulePhase::Unloading)
            })
            .collect()
    }

    /// Reclaim nonexecuting module views as part of the same process lifetime.
    pub(crate) fn release_process_data_mappings(&self, memory: &mut GuestMemory) {
        let mut data = self.data.lock().expect("data module mappings");
        for (_, base) in std::mem::take(&mut data.mappings) {
            assert!(
                memory.release_module_data(base),
                "retained data mapping must be owned"
            );
        }
    }

    /// All runtime-owned images, including those partway through initialization
    /// or unloading when the process exits.
    pub(crate) fn runtime_bases(&self) -> Vec<u64> {
        let dynamic = self.dynamic.lock().expect("dynamic module catalog");
        dynamic.modules.iter().map(|module| module.base).collect()
    }

    fn restrict_cycle_batch_members(&self, bases: &[u64], root: u64) {
        self.dynamic
            .lock()
            .expect("dynamic module catalog")
            .cycle_batch_members
            .extend(bases.iter().copied().filter(|base| *base != root));
    }

    pub(crate) fn is_cycle_batch_member(&self, base: u64) -> bool {
        self.dynamic
            .lock()
            .expect("dynamic module catalog")
            .cycle_batch_members
            .contains(&base)
    }

    /// Direct dependency references owned by a module, or the root-owned
    /// member references of a fresh circular batch.
    pub(crate) fn batch_members(&self, base: u64) -> Vec<u64> {
        let dynamic = self.dynamic.lock().expect("dynamic module catalog");
        dynamic
            .by_base
            .get(&base)
            .and_then(|index| dynamic.modules.get(*index))
            .map(|module| module.batch_members.clone())
            .unwrap_or_default()
    }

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

    /// Add one reference of a live module, mirroring what an already loaded
    /// `LoadLibrary` does. Crate-internal: the cascade test uses it to model
    /// a dependency the guest separately loaded.
    #[allow(dead_code)] // Test-only modeling seam until resident sharing loads count.
    pub(crate) fn increment_count(&self, base: u64) -> bool {
        let mut references = self.references.lock().expect("module references");
        references.add(base)
    }

    /// Preflight all reference increases before mapping or publishing a
    /// fresh batch. A shared provider may have more than one incoming edge.
    pub(crate) fn can_add_resident_references(&self, bases: &[u64]) -> bool {
        let references = self.references.lock().expect("module references");
        let mut counts = BTreeMap::<u64, u32>::new();
        for &base in bases {
            let current = counts
                .entry(base)
                .or_insert_with(|| references.counts.get(&base).copied().unwrap_or(0));
            let Some(next) = current.checked_add(1) else {
                return false;
            };
            *current = next;
        }
        true
    }

    /// Drop the reference owned by one dependency edge. Return true when
    /// the module reaches zero and is not pinned.
    pub(crate) fn release_dependency_reference(&self, base: u64) -> bool {
        let mut references = self.references.lock().expect("module references");
        let Some(count) = references.counts.get_mut(&base) else {
            return false;
        };
        *count -= 1;
        if *count != 0 {
            return false;
        }
        references.counts.remove(&base);
        !references.pinned.contains(&base)
    }

    /// Remove one dynamic module from the catalog, returning its logical
    /// name. The name becomes available for a fresh load again. The caller
    /// releases the image memory in the same service invocation, so no guest
    /// observation can separate the two.
    pub(crate) fn remove_dynamic(&self, base: u64) -> Option<String> {
        let mut dynamic = self.dynamic.lock().expect("dynamic module catalog");
        let index = dynamic.by_base.get(&base).copied()?;
        let removed = dynamic.modules.remove(index);
        dynamic
            .initialization_order
            .retain(|&initialized| initialized != base);
        dynamic.cycle_batch_members.remove(&base);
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


    /// Resolve a direct export from an initialized, explicitly selected guest
    /// DLL and keep the module resident until process teardown. No forwarders,
    /// service trampolines, implicit loading, or registry discovery.
    pub(super) fn pin_com_server_export(&self, memory: &GuestMemory, name: &str) -> Option<u64> {
        let dynamic = self.dynamic.lock().expect("dynamic module catalog");
        if dynamic.notifying { return None; }
        let index = *dynamic.by_name.get(name)?;
        let module = &dynamic.modules[index];
        if module.phase != ModulePhase::Ready || dynamic.cycle_batch_members.contains(&module.base) {
            return None;
        }
        let target = export_target(module.exports.as_ref()?, &ExportKey::Name("DllGetClassObject".into()))?;
        let ExportTarget::ExportRva(rva) = target else { return None; };
        if rva >= module.size { return None; }
        let entry = module.base.checked_add(u64::from(rva))?;
        memory.fetch_instruction_byte(entry).ok()?;
        let mut references = self.references.lock().expect("module references");
        if !references.is_loaded(memory, module.base) { return None; }
        references.pinned.insert(module.base);
        Some(entry)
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
            if dynamic.notifying || dynamic.modules[index].phase == ModulePhase::Unloading {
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
                let Some(snapshot) = store
                    .get(&canonical)
                    .filter(|module| matches_search(module.location(), flags))
                else {
                    if diagnostic {
                        let reason = if store.get(&canonical).is_some() {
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
                let selected_store = store.selected(|module| {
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
        registry.register_with_status("shell32.dll", "ShellExecuteW", ServiceStatus::Partial,
            move |_, cpu, _| shell_state.fail(cpu.gs_base, 5, 5u64));
    }
    register_phoenix_delay(registry, state, &modules);
}

/// Finalize the built-in catalog only after every standard service and alias
/// has been registered. The runtime binder must see the same completed table
/// as the static binder, including late-registered data providers and status.
pub(super) fn finalize_catalog214(registry: &ImportRegistry) {
    let modules = registry.module_catalog.clone();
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
    // Use an actual registry export, not an image or executable address
    // invented for the handle. An explicit runtime image remains authoritative.
    let shell_exports: HashMap<ImportName, usize> = registry.canonical_exports("shell32.dll")
        .filter(|(name, _)| matches!(name, ImportName::Name(n) if n == "ShellExecuteW"))
        .map(|(name, index)| (name.clone(), index)).collect();
    if !shell_exports.is_empty() {
        built_in.names.insert("shell32.dll".to_owned(), PHOENIX_SHELL32_HANDLE);
        built_in.exports.insert(PHOENIX_SHELL32_HANDLE, shell_exports);
    }
    // The opt-in fixture lifecycle is a discoverable built-in only when its
    // initialization export was registered before catalog finalization.
    if registry.has_binding("xgameruntime.dll", "XGameRuntimeInitialize") {
        built_in.names.insert("xgameruntime.dll".to_owned(), SYNTHETIC_GDK_HANDLE);
        built_in.exports.insert(
            SYNTHETIC_GDK_HANDLE,
            registry.canonical_exports("xgameruntime.dll")
                .map(|(name, index)| (name.clone(), index))
                .collect(),
        );
        built_in.references.get_mut().expect("module references")
            .counts.insert(SYNTHETIC_GDK_HANDLE, 1);
    }
    // PHOENIX_PUBLIC_RTL_DISOWN: preserve the existing synthetic ntdll
    // identity (which may share a handle with another built-in provider).
    // Publish this specific real registry binding to dynamic lookup too.
    if let (Some(&handle), Some(index)) = (
        built_in.names.get("ntdll.dll"),
        registry.service_index("ntdll.dll", "RtlDisownModuleHeapAllocation"),
    ) {
        built_in.exports.entry(handle).or_default().insert(
            ImportName::Name("RtlDisownModuleHeapAllocation".to_owned()),
            index,
        );
    }
    built_in.runtime_keys = Some(crate::module_runtime::RuntimeServiceKeys::capture(registry));
    assert!(modules.inner.set(built_in).is_ok());
}

#[cfg(test)]
mod tests {

    #[test]
    fn phoenix_public_rtl_disown_is_nonmutating_and_discoverable() {
        let mut registry = ImportRegistry::new();
        let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
        register_standard_services(&mut registry, Arc::clone(&state));
        let mut memory = GuestMemory::new();
        memory.map_region(0x10000, 4096, MemoryPermissions::READ_WRITE).unwrap();
        memory.write_bytes(0x10000, b"ntdll.dll\0").unwrap();
        memory.write_bytes(0x10100, b"RtlDisownModuleHeapAllocation\0").unwrap();
        memory.write_u64(0x10200, 0x1122334455667788).unwrap();
        let handle = call_service(&registry, &mut memory, "GetModuleHandleA", 0x10000, 0, 0);
        assert_ne!(handle, 0, "existing ntdll identity must be discoverable");
        let address = call_service(&registry, &mut memory, "GetProcAddress", handle, 0x10100, 0);
        assert_ne!(address, 0, "documented API must resolve dynamically");
        let mut cpu = CpuState::default();
        cpu.set(Register::Rcx, 0);
        cpu.set(Register::Rdx, 0x10200);
        let service = registry.resolve("ntdll.dll", &ImportName::Name("RtlDisownModuleHeapAllocation".to_owned())).unwrap();
        assert_eq!((service.handler)(&Win64Args::new(&cpu), &mut cpu, &mut memory), Ok(0));
        assert_eq!(memory.read_u64(0x10200), Ok(0x1122334455667788));
    }

    #[test]
    fn runtime_tls_templates_enter_and_leave_the_replication_list() {
        let state = crate::services::ServicesState::new(Arc::new(MockClock::new(0)));
        let package_template = crate::module_tls::StaticTlsTemplate {
            tls_index: 0,
            template_start: 0x1800,
            template_len: 4,
            total_size: 8,
            owner_base: 0,
        };
        state.set_static_tls_templates(vec![package_template]);
        let runtime_template = crate::module_tls::StaticTlsTemplate {
            tls_index: 1,
            template_start: 0x2800,
            template_len: 4,
            total_size: 8,
            owner_base: 0x180_0000_0000,
        };
        state.append_static_tls_templates(vec![runtime_template]);
        // Both templates replicate: a worker created now initializes the
        // runtime module's static TLS as well as the package's.
        let templates = state.static_tls_templates();
        assert_eq!(templates.len(), 2);
        assert!(templates.iter().any(|t| t.owner_base == 0x180_0000_0000));
        // Unloading the module withdraws exactly its own templates; the
        // initial package template (owner zero) is process-permanent.
        state.remove_static_tls_templates_for(0x180_0000_0000);
        let templates = state.static_tls_templates();
        assert_eq!(templates.len(), 1);
        assert!(templates.iter().all(|t| t.owner_base == 0));
        // Removing a zero owner is a no-op by construction.
        state.remove_static_tls_templates_for(0);
        assert_eq!(state.static_tls_templates().len(), 1);
    }

    use super::*;
    use crate::cpu::{CpuState, Register};
    use crate::imports::Win64Args;
    use crate::memory::MemoryPermissions;
    use crate::module_graph::{ModuleGraph, PackageModule};
    use crate::services::{MockClock, register_standard_services};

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
    fn phoenix214_dynamic_load_binds_late_service() {
        let mut registry = ImportRegistry::new();
        let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
        register_standard_services(&mut registry, Arc::clone(&state));
        let module = "api-ms-win-core-com-l1-1-0.dll";
        let symbol = "CoGetCallContext";
        let index = registry.service_index(module, symbol).expect("late standard service");
        let mut bytes = build_exports_image(&ExportSpec {
            module_name: "phoenix214_fixture.dll",
            slots: &[slot(Target::Export, &["Example"])],
        });
        let preferred = crate::module_runtime::RUNTIME_MODULE_ARENA.base;
        put(&mut bytes, OPTIONAL + 24, &preferred.to_le_bytes());
        // Original PE32+ import descriptor and one named 64-bit thunk.
        // Keep them outside the export directory; no initializer is needed.
        const DESC: u32 = 0x3200;
        const DLL: u32 = 0x3240;
        const LOOKUP: u32 = 0x3280;
        const IAT: u32 = 0x32a0;
        const NAME: u32 = 0x32c0;
        put32(&mut bytes, OPTIONAL + 120, DESC);
        put32(&mut bytes, OPTIONAL + 124, 40);
        put32_rva(&mut bytes, DESC, LOOKUP);
        put32_rva(&mut bytes, DESC + 12, DLL);
        put32_rva(&mut bytes, DESC + 16, IAT);
        put(&mut bytes, data_offset(DLL), module.as_bytes());
        put(&mut bytes, data_offset(NAME) + 2, symbol.as_bytes());
        put(&mut bytes, data_offset(LOOKUP), &u64::from(NAME).to_le_bytes());
        put(&mut bytes, data_offset(IAT), &u64::from(NAME).to_le_bytes());
        let mut store = crate::module_store::ProvisionedModuleStore::new();
        store.insert("phoenix214_fixture.dll", bytes, &registry).unwrap();
        state.set_provisioned_modules(store);
        let mut memory = GuestMemory::new();
        memory.map_region(0, 0x1000, MemoryPermissions::READ_WRITE).unwrap();
        memory.map_region(0x10000, 0x3000, MemoryPermissions::READ_WRITE).unwrap();
        memory.write_u64(crate::startup::TEB_TLS_POINTER, 0x12000).unwrap();
        memory.write_bytes(0x10000, b"phoenix214_fixture.dll\0").unwrap();
        let mut cpu = CpuState::default();
        cpu.set(Register::Rcx, 0x10000);
        let result = registry.start_callback_task(
            LOADER_API,
            &ImportName::Name("LoadLibraryExA".to_owned()),
            &Win64Args::new(&cpu),
            cpu.gs_base,
            &mut memory,
            0x10f00,
        ).unwrap();
        let CallbackStart::Return(base) = result else {
            panic!("fixture has no initializer");
        };
        assert_ne!(base, 0, "dynamic load failed: {}", state.last_error(0));
        let bound = memory.read_u64(base + u64::from(IAT)).unwrap();
        assert_eq!(bound, registry.dynamic_trampolines().expose(index));
        assert_eq!(registry.module_catalog.get().unwrap()
            .handle_for_normalized("phoenix214_fixture.dll"), Some(base));
    }

    #[test]
    fn repeated_registration_keeps_catalogs_and_trampolines_independent() {
        let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
        let mut first = ImportRegistry::new();
        let mut second = ImportRegistry::new();
        // Different registration order must yield different service indices.
        second.register("synthetic.dll", "Extra", |_, _, _| Ok(0));
        register_standard_services(&mut first, Arc::clone(&state));
        register_standard_services(&mut second, state);
        let module_base = 0x1_8000_0000;
        register_dynamic_module(
            &first,
            DynamicModuleRegistration {
                name: "OnlyFirst.dll".into(),
                base: module_base,
                size: 0x1000,
                exports: None,
                detach: None,
                batch_members: Vec::new(),
            },
        )
        .unwrap();
        let mut memory = GuestMemory::new();
        memory
            .map_region(0x30000, 0x1000, MemoryPermissions::READ_WRITE)
            .unwrap();
        memory.write_bytes(0x30000, b"OnlyFirst.dll\0").unwrap();
        memory.write_bytes(0x30020, b"kernel32.dll\0").unwrap();
        memory.write_bytes(0x30040, b"GetLastError\0").unwrap();
        assert_eq!(
            call_service(&first, &mut memory, "GetModuleHandleA", 0x30000, 0, 0),
            module_base
        );
        assert_eq!(
            call_service(&second, &mut memory, "GetModuleHandleA", 0x30000, 0, 0),
            0
        );
        let first_module = call_service(&first, &mut memory, "GetModuleHandleA", 0x30020, 0, 0);
        let second_module = call_service(&second, &mut memory, "GetModuleHandleA", 0x30020, 0, 0);
        assert_eq!(first_module, MODULE_BASE);
        assert_eq!(second_module, MODULE_BASE);
        let first_proc = call_service(
            &first,
            &mut memory,
            "GetProcAddress",
            first_module,
            0x30040,
            0,
        );
        let second_proc = call_service(
            &second,
            &mut memory,
            "GetProcAddress",
            second_module,
            0x30040,
            0,
        );
        assert_ne!(first_proc, second_proc);
        assert!(first.is_service_trampoline(first_proc));
        assert!(second.is_service_trampoline(second_proc));
        assert!(!first.is_service_trampoline(second_proc));
        assert!(!second.is_service_trampoline(first_proc));
    }


    #[test]
    fn phoenix_xxi_loaded_com_server_executes_guest_callbacks() {
        use crate::cpu::Interpreter;
        use crate::services::com_provider::{GuestInprocModule, register_guest_inproc_modules};
        const BASE: u64 = 0x1_8000_0000;
        const CODE: u64 = BASE + CODE_RVA as u64;
        const CLSID: [u8;16] = [0x71;16];
        const FACTORY: u64 = 0x10200;
        const OBJECT: u64 = 0x10210;
        const OUT: u64 = 0x10100;
        const RELEASED: u64 = 0x10400;
        const SP: u64 = 0x10f08;
        const END: u64 = 0xdead;
        let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
        let mut registry = ImportRegistry::new();
        register_standard_services(&mut registry, state.clone());
        let spec = [GuestInprocModule { clsid: CLSID, module: "AuthoredServer.dll".into() }];
        assert!(register_guest_inproc_modules(&mut registry, &state, &spec));
        assert!(!register_guest_inproc_modules(&mut registry, &state, &spec));
        let mut m = GuestMemory::new();
        m.map_region(0x10000,4096,MemoryPermissions::READ_WRITE).unwrap();
        // Original Win64 callbacks: DllGetClassObject and CreateInstance write
        // their output pointer, while Release records its actual this pointer.
        let mut code = vec![0xcc; 256];
        let put_result = |buf: &mut [u8], value: u64, destination: u8| {
            let mut bytes = vec![0x48,0xb8]; // mov rax, imm64
            bytes.extend(value.to_le_bytes());
            bytes.extend([0x49,0x89,destination,0x31,0xc0,0xc3]);
            buf[..bytes.len()].copy_from_slice(&bytes);
        };
        put_result(&mut code[0..], FACTORY, 0x00); // [r8]
        put_result(&mut code[0x40..], OBJECT, 0x01); // [r9]
        let mut release = vec![0x48,0xb8];
        release.extend(RELEASED.to_le_bytes());
        release.extend([0x48,0x89,0x08,0x31,0xc0,0xc3]); // [rax] = rcx; return 0
        code[0x80..0x80+release.len()].copy_from_slice(&release);
        m.map_region_with_data(CODE,code.len(),MemoryPermissions::READ_EXECUTE,&code).unwrap();
        m.write_bytes(0x10000,&CLSID).unwrap();
        m.write_bytes(0x10020,&[0x72;16]).unwrap();
        m.write_u64(FACTORY,0x10300).unwrap();
        m.write_u64(OBJECT,0x10340).unwrap();
        for i in 0..5u64 { m.write_u64(0x10300+i*8, if i==3 { CODE+0x40 } else { CODE+0x80 }).unwrap(); }
        for i in 0..3u64 { m.write_u64(0x10340+i*8,CODE+0x80).unwrap(); }
        let mut ctx = ServiceContext { state: &state, teb: 1, memory: &mut m };
        assert_eq!(super::super::com::co_initialize_ex(&mut ctx,0,2),Ok(0));
        let slots = [slot(Target::Export,&["DllGetClassObject"])];
        let spec = ExportSpec { module_name: "AuthoredServer.dll", slots: &slots };
        let image = build_exports_image(&spec);
        let exports = parsed_exports("AuthoredServer.dll",&image);
        registry.module_catalog.register_dynamic_module(DynamicModuleRegistration {
            name: "AuthoredServer.dll".into(),base: BASE,size: 0x6000,
            exports: Some(exports),detach: None,batch_members: Vec::new(),
        }).unwrap();
        let trampoline = registry.bind_slot("combase.dll",&ImportName::Name("CoCreateInstance".into()),0x10500,&mut m).unwrap().address();
        let run = |m: &mut GuestMemory| {
            m.write_u64(SP,END).unwrap();
            m.write_u64(SP+40,OUT).unwrap();
            let mut cpu = CpuState::new(trampoline,SP);
            cpu.gs_base=1;
            cpu.set(Register::Rcx,0x10000); cpu.set(Register::Rdx,0);
            cpu.set(Register::R8,1); cpu.set(Register::R9,0x10020);
            let mut vm = Interpreter::new(cpu,m,128);
            for _ in 0..128 {
                let rip=vm.cpu.rip;
                if rip==END { return vm.cpu.get(Register::Rax); }
                if registry.is_service_trampoline(rip) {
                    registry.dispatch(rip,&mut vm.cpu,vm.memory).unwrap();
                } else { assert_eq!(vm.step().unwrap(),None); }
            }
            panic!("COM callback execution exceeded instruction budget");
        };
        let modules=registry.module_catalog.get().unwrap();
        modules.set_dynamic_phase(BASE,ModulePhase::Initializing);
        assert_eq!(run(&mut m),super::super::com::REGDB_E_CLASSNOTREG as u32 as u64);
        assert_eq!(m.read_u64(OUT),Ok(0));
        assert!(!modules.references.lock().unwrap().pinned.contains(&BASE));
        modules.set_dynamic_phase(BASE,ModulePhase::Ready);
        assert_eq!(run(&mut m),0);
        assert_eq!(m.read_u64(OUT),Ok(OBJECT));
        assert_eq!(m.read_u64(RELEASED),Ok(FACTORY));
        assert!(modules.references.lock().unwrap().pinned.contains(&BASE));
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

                    batch_members: Vec::new(),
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

                    batch_members: Vec::new(),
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

        // A dynamic application module reports a synthetic absolute path,
        // never its host path. The original ASCII casing is preserved.
        let length = call_service(
            &registry,
            &mut memory,
            "GetModuleFileNameA",
            provider,
            0x30900,
            64,
        );
        let expected = b"c:\\Provider.dll\0";
        assert_eq!(length, (expected.len() - 1) as u64);
        let mut name = [0; 16];
        memory.read_bytes(0x30900, &mut name).unwrap();
        assert_eq!(&name[..expected.len()], expected);

        // Dynamic batch modules are no longer pinned: the registration count
        // is the batch's own reference, so freeing it reaches zero and the
        // module unloads — GetModuleHandle then fails, and a second free is
        // an invalid handle.
        assert_eq!(free_library_service(&registry, &mut memory, provider), 1);
        assert_eq!(
            call_service(&registry, &mut memory, "GetModuleHandleA", 0x30000, 0, 0),
            0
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
        let CallbackStart::Return(handle) = start(&mut memory, "LoadLibraryExA", 0x10000, 0x2)
        else {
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
        let narrow = call_service(&registry, &mut memory, "GetModuleFileNameA", executable, 0x10100, 64);
        assert_eq!(narrow, path.len() as u64);
        let mut actual = vec![0u8; path.len() + 1];
        memory.read_bytes(0x10100, &mut actual).unwrap();
        assert_eq!(&actual[..path.len()], path.as_bytes());
        assert_eq!(actual[path.len()], 0);
        let wide = call_service(&registry, &mut memory, "GetModuleFileNameW", executable, 0x10200, 64);
        assert_eq!(wide, path.len() as u64);
        for (i, ch) in path.encode_utf16().chain(std::iter::once(0)).enumerate() {
            assert_eq!(memory.read_u16(0x10200 + (i as u64)*2).unwrap(), ch);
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
        assert!(store.insert_runtime_image("wrong.dll".to_owned(), bytes.clone(), &registry).is_err());
        assert!(store.get("wrong.dll").is_none());
        assert!(!store.is_runtime_image("wrong.dll"));
        store.insert_runtime_image("scope.dll".to_owned(), bytes, &registry).unwrap();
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
        let wide: Vec<u8> = "scope.dll\0".encode_utf16().flat_map(u16::to_le_bytes).collect();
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
        modules.register_dynamic(DynamicModuleRegistration {
            name: "notifications.dll".into(), base, size: 0x1000, exports: None,
            detach: Some(DetachInit { tls_callbacks: Vec::new(), dll_main: base + 0x100 }),
            batch_members: Vec::new(),
        }).unwrap();
        let mut memory = GuestMemory::new();
        assert_eq!(modules.begin_thread_notification(Some(u64::MAX)).unwrap().len(), 1);
        modules.end_thread_notification();
        assert_eq!(call_service(&registry, &mut memory, "DisableThreadLibraryCalls", base, 0, 0), 1);
        assert!(modules.begin_thread_notification(Some(u64::MAX)).unwrap().is_empty());
        assert!(modules.begin_thread_notification(None).unwrap().is_empty());
        assert_eq!(modules.detach_init(base).unwrap().dll_main, base + 0x100);
        memory.record_runtime_tls_slot(base, 0x30000, 0, None);
        assert_eq!(call_service(&registry, &mut memory, "DisableThreadLibraryCalls", base, 0, 0), 0);
        assert_eq!(call_service(&registry, &mut memory, "DisableThreadLibraryCalls", 0, 0, 0), 0);
    }

}


// Bounded delay resolution for already resident modules. This does not
// implicitly load a new image or bypass any normal admission/attach checks.
fn phoenix_image_span(modules:&Modules, memory:&GuestMemory, base:u64, at:u64, len:u64)->bool {
    len != 0 && modules.image_containing(memory,at)==Some(base)
        && at.checked_add(len-1).is_some_and(|end|modules.image_containing(memory,end)==Some(base))
}
fn phoenix_delay_reject(reason:&str,base:u64,desc:u64,thunk:u64)->Result<Option<u64>,ExitReason>{
    if std::env::var_os("XENORA_MODULE_TRACE").is_some(){
        eprintln!("[delay-load] rejected={reason} parent={base:#x} descriptor={desc:#x} thunk={thunk:#x}");
    }
    Ok(None)
}
fn phoenix_delay_resolve(
    modules:&Modules, trampolines:&DynamicTrampolines, memory:&mut GuestMemory,
    base:u64, desc:u64, thunk:u64,
)->Result<Option<u64>,ExitReason>{
    let fault=ExitReason::MemoryFault;
    let span=|m:&GuestMemory,p:u64,n:u64|phoenix_image_span(modules,m,base,p,n);
    if !span(memory,desc,32)||!span(memory,thunk,8)||thunk%8!=0 {return phoenix_delay_reject("descriptor/thunk outside parent or unaligned",base,desc,thunk);}
    let mut bytes=[0u8;32];memory.read_bytes(desc,&mut bytes).map_err(fault)?;
    let word=|off:usize|u32::from_le_bytes(bytes[off..off+4].try_into().expect("descriptor word"));
    if word(0)!=1 || [4,8,12,16].into_iter().any(|off|word(off)==0) {return phoenix_delay_reject("unsupported descriptor attributes or zero field",base,desc,thunk);}
    // Only RVA-based descriptors, with an actual name/ordinal table.
    let rva=|off:usize|base.checked_add(u64::from(word(off))).ok_or(ExitReason::MemoryFault(MemoryError::Overflow));
    let name=rva(4)?;let hmod=rva(8)?;let iat=rva(12)?;let names=rva(16)?;
    if hmod%8!=0||iat%8!=0||names%8!=0||!span(memory,hmod,8)||!span(memory,iat,8)||!span(memory,names,8){return phoenix_delay_reject("invalid descriptor cell addresses",base,desc,thunk);}
    let Some(delta)=thunk.checked_sub(iat) else{return phoenix_delay_reject("thunk precedes IAT",base,desc,thunk);};
    if delta%8!=0||delta/8>=65536{return phoenix_delay_reject("invalid thunk index",base,desc,thunk);}
    // Walk the lookup table through this index to reject an index beyond its terminator.
    let mut raw=0;
    for off in (0..=delta).step_by(8){
        let p=names.checked_add(off).ok_or(ExitReason::MemoryFault(MemoryError::Overflow))?;
        if !span(memory,p,8){return phoenix_delay_reject("lookup slot outside image",base,desc,thunk);}
        raw=memory.read_u64(p).map_err(fault)?;if raw==0{return phoenix_delay_reject("lookup terminator reached",base,desc,thunk);}
    }
    let Some(dll)=read_name(memory,name,false).map_err(fault)? else{return phoenix_delay_reject("unreadable DLL name",base,desc,thunk);};
    if dll.is_empty()||!span(memory,name,dll.len() as u64+1){return phoenix_delay_reject("invalid DLL name span",base,desc,thunk);}
    let export=if raw>>63!=0 {
        if raw&0x7fff_ffff_ffff_0000!=0{return phoenix_delay_reject("invalid ordinal encoding",base,desc,thunk);}
        ImportName::Ordinal(raw as u16)
    } else {
        if raw>u32::MAX as u64{return phoenix_delay_reject("invalid name RVA",base,desc,thunk);}
        let p=base.checked_add(raw).and_then(|p|p.checked_add(2)).ok_or(ExitReason::MemoryFault(MemoryError::Overflow))?;
        if !span(memory,p-2,3){return phoenix_delay_reject("invalid name hint span",base,desc,thunk);}
        let Some(symbol)=read_name(memory,p,false).map_err(fault)? else{return phoenix_delay_reject("unreadable export name",base,desc,thunk);};
        if symbol.is_empty()||!span(memory,p,symbol.len() as u64+1){return phoenix_delay_reject("invalid export name span",base,desc,thunk);}
        ImportName::Name(symbol)
    };
    if std::env::var_os("XENORA_MODULE_TRACE").is_some() {
        eprintln!("[delay-load] dll={dll:?} export={export:?} parent={base:#x} descriptor={desc:#x} thunk={thunk:#x} named={:?}",modules.named(memory,name,false));
    }
    // Cold resolution is restricted to the registered shell provider.
    // Do not implicitly load guest images or accept unregistered exports.
    // The existing reference-count increment happens only after the IAT
    // preflight and actual export lookup have succeeded.
    let loaded=modules.loaded(memory,name,false).map_err(fault)?;
    let cold=if loaded.is_none() && dll.eq_ignore_ascii_case("shell32.dll") {
        modules.named(memory,name,false).map_err(fault)?
            .filter(|&h| h==PHOENIX_SHELL32_HANDLE && modules.exports.get(&h)
                .is_some_and(|exports|exports.contains_key(&export)))
    } else {None};
    let Some(handle)=loaded.or(cold) else{return phoenix_delay_reject("provider not resident or unknown",base,desc,thunk);};
    if cold.is_some() && memory.read_u64(hmod).map_err(fault)?!=0 {
        return phoenix_delay_reject("cold provider with stale cached handle",base,desc,thunk);
    }
    let existing=memory.read_u64(hmod).map_err(fault)?;
    if existing!=0&&existing!=handle{return phoenix_delay_reject("cached module handle mismatch",base,desc,thunk);}
    // Preflight both writes. Reject overlapping cells and descriptor mutation.
    let overlap=|a:u64,n:u64,b:u64,k:u64|a<b.saturating_add(k)&&b<a.saturating_add(n);
    if overlap(hmod,8,thunk,8)||overlap(hmod,8,desc,32)||overlap(thunk,8,desc,32)
        ||overlap(hmod,8,names,delta+8)||overlap(thunk,8,names,delta+8){return phoenix_delay_reject("overlapping descriptor or cells",base,desc,thunk);}
    memory.check_write(thunk,8).map_err(fault)?;
    memory.check_write(hmod,8).map_err(fault)?;
    if modules.is_dynamic_module(handle)&&!modules.can_acquire_dynamic_reference(handle){return phoenix_delay_reject("dynamic provider not ready",base,desc,thunk);}
    let Some(target)=modules.procedure_address(memory,handle,&export,trampolines) else{return phoenix_delay_reject("export absent from provider catalog",base,desc,thunk);};
    if existing==0&&!modules.increment_count(handle){return phoenix_delay_reject("reference count overflow",base,desc,thunk);}
    memory.write_u64(hmod,handle).map_err(fault)?;
    memory.write_u64(thunk,target).map_err(fault)?;
    Ok(Some(target))
}
fn register_phoenix_delay(registry:&mut ImportRegistry,state:&Arc<ServicesState>,catalog:&ModuleCatalog){
    let cat=catalog.clone();let trampolines=registry.dynamic_trampolines();let st=Arc::clone(state);
    registry.register_with_status(KERNEL32,"ResolveDelayLoadedAPI",ServiceStatus::Partial,move |a,c,m|{
        let thunk=a.get(4,m).map_err(ExitReason::MemoryFault)?;
        let flags=a.get(5,m).map_err(ExitReason::MemoryFault)?;
        if std::env::var_os("XENORA_MODULE_TRACE").is_some(){
            eprintln!("[delay-load] parent={:#x} descriptor={:#x} dll_hook={:#x} system_hook={:#x} thunk={thunk:#x} flags={flags:#x}",a.rcx,a.rdx,a.r8,a.r9);
        }
        if flags!=0{return st.fail(c.gs_base,87,0);}
        let modules=cat.get().expect("module catalog");
        match phoenix_delay_resolve(modules,&trampolines,m,a.rcx,a.rdx,thunk)?{
            Some(target)=>Ok(target),
            // Full DLL failure callbacks and new-image loading are explicit
            // boundaries, never a fake target or null pointer success.
            None=>Err(ExitReason::IllegalInstruction(0xfe)),
        }
    });
    registry.alias("api-ms-win-core-delayload-l1-1-1.dll",KERNEL32,"ResolveDelayLoadedAPI");
    let st=Arc::clone(state);
    registry.register_with_status(KERNEL32,"DelayLoadFailureHook",ServiceStatus::Partial,move |a,_,m|{
        let Some(dll)=read_name(m,a.rcx,false).map_err(ExitReason::MemoryFault)? else{return Err(ExitReason::IllegalInstruction(0xfe));};
        let proc=if a.rdx<=u16::MAX as u64 {format!("#{}",a.rdx)}else{
            let Some(p)=read_name(m,a.rdx,false).map_err(ExitReason::MemoryFault)? else{return Err(ExitReason::IllegalInstruction(0xfe));};p
        };
        let Some(entry)=st.phoenix_delay_hook(&dll,&proc) else{return Err(ExitReason::IllegalInstruction(0xfe));};
        m.fetch_instruction_byte(entry).map_err(ExitReason::MemoryFault)?;
        Ok(entry)
    });
    registry.alias("api-ms-win-core-delayload-l1-1-0.dll",KERNEL32,"DelayLoadFailureHook");
}

#[cfg(test)]
mod phoenix_delay_tests {
    use super::*;
    use crate::memory::MemoryPermissions;
    use crate::services::MockClock;
    #[test]
    fn resident_delay_thunk_resolves_without_rewriting_lookup_table() {
        let mut registry=ImportRegistry::new();
        let state=Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
        super::super::register_standard_services(&mut registry,state);
        let base=0x150000000;
        let mut m=GuestMemory::new();
        m.map_region(base,4096,MemoryPermissions::READ_WRITE).unwrap();
        m.main_image=Some(MainImage{base,size:4096,entry_point:base});
        let desc=base+0x100;
        for (i,word) in [1u32,0x200,0x300,0x320,0x340,0,0,0].into_iter().enumerate(){
            m.write_u32(desc+i as u64*4,word).unwrap();
        }
        m.write_bytes(base+0x200,b"kernel32.dll\0").unwrap();
        m.write_bytes(base+0x382,b"GetCurrentProcessId\0").unwrap();
        m.write_u64(base+0x340,0x380).unwrap();
        let catalog=registry.module_catalog.get().unwrap();
        let trampolines=registry.dynamic_trampolines();
        let target=phoenix_delay_resolve(catalog,&trampolines,&mut m,base,desc,base+0x320).unwrap().unwrap();
        assert_ne!(target,0);
        assert_eq!(m.read_u64(base+0x300).unwrap(),MODULE_BASE);
        assert_eq!(m.read_u64(base+0x320).unwrap(),target);
        assert_eq!(m.read_u64(base+0x340).unwrap(),0x380);
        assert_eq!(phoenix_delay_resolve(catalog,&trampolines,&mut m,base,desc,base+0x328).unwrap(),None);
    }
}


#[cfg(test)]
mod phoenix_shell_delay_tests {
    use super::*;
    use crate::memory::MemoryPermissions;
    use crate::services::MockClock;

    #[test]
    fn cold_shell_export_binds_and_missing_export_does_not_publish() {
        let mut registry=ImportRegistry::new();
        let state=Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
        super::super::register_standard_services(&mut registry,state);
        let base=0x150000000;
        let mut m=GuestMemory::new();
        m.map_region(base,4096,MemoryPermissions::READ_WRITE).unwrap();
        m.main_image=Some(MainImage{base,size:4096,entry_point:base});
        let desc=base+0x100;
        for (i,word) in [1u32,0x200,0x300,0x320,0x340,0,0,0].into_iter().enumerate(){
            m.write_u32(desc+i as u64*4,word).unwrap();
        }
        m.write_bytes(base+0x200,b"SHELL32.dll\0").unwrap();
        m.write_bytes(base+0x382,b"NonexistentExport\0").unwrap();
        m.write_u64(base+0x340,0x380).unwrap();
        m.write_u64(base+0x320,0x1234).unwrap();
        let catalog=registry.module_catalog.get().unwrap();
        let trampolines=registry.dynamic_trampolines();
        assert_eq!(catalog.loaded(&m,base+0x200,false).unwrap(),None);
        assert_eq!(phoenix_delay_resolve(catalog,&trampolines,&mut m,base,desc,base+0x320).unwrap(),None);
        assert_eq!(m.read_u64(base+0x300).unwrap(),0);
        assert_eq!(m.read_u64(base+0x320).unwrap(),0x1234);
        assert_eq!(catalog.loaded(&m,base+0x200,false).unwrap(),None);
        m.write_bytes(base+0x382,b"ShellExecuteW\0").unwrap();
        let target=phoenix_delay_resolve(catalog,&trampolines,&mut m,base,desc,base+0x320).unwrap().unwrap();
        assert_eq!(catalog.loaded(&m,base+0x200,false).unwrap(),Some(PHOENIX_SHELL32_HANDLE));
        assert_eq!(m.read_u64(base+0x300).unwrap(),PHOENIX_SHELL32_HANDLE);
        assert_eq!(m.read_u64(base+0x320).unwrap(),target);
        assert_eq!(m.read_u64(base+0x340).unwrap(),0x380);
        assert_eq!(phoenix_delay_resolve(catalog,&trampolines,&mut m,base,desc,base+0x320).unwrap(),Some(target));
        assert_eq!(catalog.references.lock().unwrap().counts.get(&PHOENIX_SHELL32_HANDLE),Some(&1));
    }
}

#[cfg(test)]
mod phoenix_xvii_batch02_module_tests {
    use super::*;
    use crate::memory::MemoryPermissions;
    use crate::services::MockClock;

    #[test]
    fn phoenix_xvii_batch02_module_name_fault_does_not_write_prefix() {
        let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
        state.set_program_arguments(&["c:\\probe.exe"]).unwrap();
        let mut registry = ImportRegistry::new();
        super::super::register_standard_services(&mut registry, state.clone());
        let modules = ModuleServiceContext::new(&registry);
        let mut memory = GuestMemory::new();
        memory.map_region(0x10000, 4096, MemoryPermissions::READ_WRITE).unwrap();
        memory.write_bytes(0x10ffc, &[0x5a; 4]).unwrap();
        let mut ctx = ServiceContext { state: &state, teb: 1, memory: &mut memory };
        assert_eq!(module_file_name(&mut ctx, &modules, 0, 0x10ffc, 64, false), Ok(0));
        let mut bytes = [0; 4];
        ctx.memory.read_bytes(0x10ffc, &mut bytes).unwrap();
        assert_eq!(bytes, [0x5a; 4]);
    }
}


#[cfg(test)]
mod phoenix_xvii_batch06_tests {
    use super::*;
    use crate::memory::MemoryPermissions;
    use crate::services::MockClock;

    fn setup() -> (Arc<ServicesState>, ImportRegistry, GuestMemory) {
        let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
        let mut registry = ImportRegistry::new();
        super::super::register_standard_services(&mut registry, state.clone());
        let mut memory = GuestMemory::new();
        memory.map_region(0x10000, 4096, MemoryPermissions::READ_WRITE).unwrap();
        memory.map_region(0x20000, 4096, MemoryPermissions::READ_WRITE).unwrap();
        registry.module_catalog.register_dynamic_module(DynamicModuleRegistration {
            name: "metadata-probe.dll".to_owned(), base: 0x20000, size: 4096,
            exports: None, detach: None, batch_members: Vec::new(),
        }).unwrap();
        memory.write_u16(0x20000, 0x5a4d).unwrap();
        memory.write_u32(0x2003c, 0x80).unwrap();
        memory.write_u32(0x20080, 0x0000_4550).unwrap();
        memory.write_u16(0x20084, 0x8664).unwrap();
        memory.write_u16(0x20094, 0xf0).unwrap();
        memory.write_u16(0x20098, 0x20b).unwrap();
        memory.write_u32(0x200a8, 0x300).unwrap();
        memory.write_u32(0x200d0, 4096).unwrap();
        (state, registry, memory)
    }

    #[test]
    fn phoenix_xvii_batch06_dynamic_module_metadata() {
        let (state, registry, mut memory) = setup();
        let modules = ModuleServiceContext::new(&registry);
        let mut ctx = ServiceContext { state: &state, teb: 1, memory: &mut memory };
        assert_eq!(module_information(&mut ctx, &modules, CURRENT_PROCESS, 0x20000, 0x10000, 24), Ok(true));
        assert_eq!(ctx.memory.read_u64(0x10000), Ok(0x20000));
        assert_eq!(ctx.memory.read_u32(0x10008), Ok(4096));
        assert_eq!(ctx.memory.read_u64(0x10010), Ok(0x20300));
        ctx.memory.write_u32(0x200a8, 0).unwrap();
        assert_eq!(module_information(&mut ctx, &modules, CURRENT_PROCESS, 0x20000, 0x10000, 24), Ok(true));
        assert_eq!(ctx.memory.read_u64(0x10010), Ok(0));
    }

    #[test]
    fn phoenix_xvii_batch06_rejects_invalid_metadata_without_output() {
        let (state, registry, mut memory) = setup();
        let modules = ModuleServiceContext::new(&registry);
        memory.write_bytes(0x10000, &[0x5a;24]).unwrap();
        let mut ctx = ServiceContext { state: &state, teb: 1, memory: &mut memory };
        assert_eq!(module_information(&mut ctx, &modules, CURRENT_PROCESS, 0x21000, 0x10000, 24), Ok(false));
        assert_eq!(module_information(&mut ctx, &modules, CURRENT_PROCESS, 0x20000, 0x10000, 23), Ok(false));
        ctx.memory.write_u32(0x200a8, 4096).unwrap();
        assert_eq!(module_information(&mut ctx, &modules, CURRENT_PROCESS, 0x20000, 0x10000, 24), Ok(false));
        ctx.memory.write_u32(0x200a8, 0x300).unwrap();
        ctx.memory.write_u32(0x200d0, 8192).unwrap();
        assert_eq!(module_information(&mut ctx, &modules, CURRENT_PROCESS, 0x20000, 0x10000, 24), Ok(false));
        let mut bytes = [0;24];
        ctx.memory.read_bytes(0x10000, &mut bytes).unwrap();
        assert_eq!(bytes, [0x5a;24]);
    }
}
