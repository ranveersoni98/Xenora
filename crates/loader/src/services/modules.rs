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
//! Xenora's choice. No host system library is ever searched for; the one
//! bounded filesystem fallback is a flat file beside the main executable
//! for a name absent from the provisioned store and not host-provided
//! (see `ProvisionedModuleStore::admit_beside_exe`).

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

impl Modules {
    /// Whether the host already owns `canonical_name`: a built-in catalog
    /// identity, any name in the captured runtime service keys, or the
    /// main image's own normalized name. A beside-executable title file is
    /// never admitted over such a name, so host-provided/HLE modules keep
    /// resolving to their host implementations.
    ///
    /// Package-preferred names are the one exception: Xenora registers
    /// `bink2scarlett.dll` only as a fallback playback fixture, so the
    /// captured runtime keys holding that name do not make it host-owned.
    /// A real title image of that name beside the executable (admitted by
    /// `ProvisionedModuleStore::admit_beside_exe` for a direct
    /// `LoadLibrary` or as a transitive dependency) wins over the fixture,
    /// exactly as a package image wins at startup; the fixture serves only
    /// runs with no such image present. An already-resident real image
    /// needs no admission: the `LoadLibrary` resident path returns its
    /// handle first, and load preparation reuses its base rather than
    /// mapping the admitted snapshot again.
    fn host_owned_module(&self, canonical_name: &str, state: &ServicesState) -> bool {
        let main = state.spawn_image_name();
        if !main.is_empty()
            && normalize_module_reference(&main).eq_ignore_ascii_case(canonical_name)
        {
            return true;
        }
        if crate::module_store::is_package_preferred_module(canonical_name) {
            return false;
        }
        if self.handle_for_normalized(canonical_name).is_some() {
            return true;
        }
        self.runtime_keys
            .as_ref()
            .is_some_and(|keys| keys.owns_module(canonical_name))
    }
}

/// The host directory beside the main executable, derived from the first
/// program argument (argv[0] as the runner invoked it: the full program
/// path). Both separators are honored because a synthetic guest path may
/// use `\`. A bare file name has no directory and yields `None`, keeping
/// the closed-world store exact for hosts that never record a path.
fn beside_exe_directory(state: &ServicesState) -> Option<std::path::PathBuf> {
    let argv0 = state
        .crt_arguments()
        .for_command_line()
        .into_iter()
        .next()?;
    let split = argv0.rfind(['/', '\\'])?;
    let dir = &argv0[..split];
    if dir.is_empty() {
        return None;
    }
    Some(std::path::PathBuf::from(dir.replace('\\', "/")))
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

    /// Track a package-owned image for thread notifications without taking
    /// ownership of its process detach or image mapping.
    pub(crate) fn register_package_module(
        &self,
        registration: DynamicModuleRegistration,
    ) -> Result<u64, DynamicModuleRegistrationError> {
        let modules = self
            .get()
            .ok_or(DynamicModuleRegistrationError::CatalogUnavailable)?;
        modules.register_with_owner(registration, true)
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
    /// Number of thread callback sequences in flight. Loader transitions stay
    /// excluded while this is non-zero. Normally one: the scheduler refuses a
    /// second notification and retries later. After its bounded retry expires
    /// it starts an overlapping attach instead, so the count must be able to
    /// represent more than one owner (each sequence ends exactly once).
    notifying: usize,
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
    package_owned: bool,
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

pub(crate) fn register_package_module(
    registry: &ImportRegistry,
    registration: DynamicModuleRegistration,
) -> Result<u64, DynamicModuleRegistrationError> {
    registry
        .module_catalog
        .register_package_module(registration)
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

include!("modules_parts/impl_lookup.rs");
include!("modules_parts/impl_dynamic_registration.rs");
include!("modules_parts/impl_dynamic_lifecycle.rs");
include!("modules_parts/impl_procedure.rs");

include!("modules_parts/service_handle_file.rs");
include!("modules_parts/service_info_proc.rs");
include!("modules_parts/service_register.rs");
include!("modules_parts/service_finalize.rs");

#[cfg(test)]
mod tests {
    include!("modules_parts/tests_first.rs");
    include!("modules_parts/tests_second.rs");
}
include!("modules_parts/phoenix_delay.rs");
include!("modules_parts/trailing_tests.rs");
