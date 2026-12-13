// SPDX-License-Identifier: GPL-3.0-or-later

//! Runtime loading of provisioned closed-world modules.
//!
//! This layer adapts the non-executing preparation pipeline of
//! `module_store.rs` to the constraints of a running guest: the import
//! registry lives inside the engine, so service resolution uses a snapshot of
//! resolution keys captured at registration time and dynamic service
//! trampolines instead of `ImportRegistry` access. Initialization execution
//! is deliberately not performed here either; the returned initializer
//! sequence is consumed by the callback-task layer in the module services.
//!
//! Explicitly opted-in memory-local data providers are captured alongside
//! function keys and resolved inside the memory preparation transaction.
//! All other service data providers remain unsupported at runtime.

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::fmt;

use crate::cpu::ExitReason;
use crate::import_table::ImportName;
use crate::imports::{
    CallbackStep, CallbackTask, DynamicTrampolines, ImportRegistry, ServiceStatus,
};
use crate::memory::{GuestMemory, MemoryError};
use crate::module_binding::{ModuleBindingError, ModuleBindingPlan};
use crate::module_exceptions::{ModuleExceptionError, register_module_exception_directories};
use crate::module_graph::{DependencyComponent, ModuleGraph, ModuleGraphError, PackageModule};
use crate::module_iat::{ModuleIatError, bind_module_iat_selected};
use crate::module_init::{
    ModuleInitializationComponent, ModuleInitializationEntry, ModuleInitializationError,
    plan_module_initialization,
};
use crate::module_layout::{
    AddressInterval, ImageLayoutFailure, ImageLayoutOutcome, ModuleImageDescriptor,
    ModuleLayoutArena, ModuleLayoutError, ModuleLayoutPlan,
};
use crate::module_memory::{
    ExplicitModuleImage, ModuleMemoryError, ModuleRelocationError, ModuleReservation,
    map_module_batch_without_snapshot, relocate_module_batch_without_snapshot,
};
use crate::module_store::ProvisionedModuleStore;
use crate::module_tls::{ModuleTlsError, prepare_module_tls_across_threads};
use crate::pe::{ParsedPe, PeError};

/// Runtime placement arena for dynamically loaded modules. The startup arena
/// holds the main image and startup companions; runtime loads use a disjoint
/// high range so the two policies never compete for the same slots. This is a
/// Xenora policy choice, not a Windows compatibility claim.
/// `ERROR_DLL_INIT_FAILED`: a `DllMain` answered FALSE for process attach.
const ERROR_DLL_INIT_FAILED: u32 = 1114;

pub(crate) const RUNTIME_MODULE_ARENA: ModuleLayoutArena = ModuleLayoutArena {
    base: 0x0000_0180_0000_0000,
    size: 0x4_0000_0000,
};

/// Map an immutable provisioned snapshot without executing or binding it.
pub(crate) fn map_module_data(
    bytes: &[u8],
    image_layout: bool,
    memory: &mut GuestMemory,
) -> Result<u64, PeError> {
    if !image_layout {
        return memory
            .map_module_data(bytes)
            .map_err(PeError::SectionMappingError);
    }
    let pe = ParsedPe::parse(bytes)?;
    pe.validate_mapping_at(bytes, 0)?;
    let size = pe.size_of_image as usize;
    if size as u64 > crate::memory::DYNAMIC_BUDGET {
        return Err(PeError::SectionMappingError(MemoryError::AllocationFailed));
    }
    let mut image = Vec::new();
    image
        .try_reserve_exact(size)
        .map_err(|_| PeError::SectionMappingError(MemoryError::AllocationFailed))?;
    image.resize(size, 0);
    let header_size = pe.size_of_headers as usize;
    image[..header_size].copy_from_slice(&bytes[..header_size]);
    for section in &pe.sections {
        if section.raw_data_ptr == 0 || section.raw_data_size == 0 {
            continue;
        }
        let raw = section.raw_data_ptr as usize;
        let len = section.raw_data_size as usize;
        let rva = section.virtual_address as usize;
        image[rva..rva + len].copy_from_slice(&bytes[raw..raw + len]);
    }
    memory
        .map_module_data(&image)
        .map_err(PeError::SectionMappingError)
}

/// Service resolution keys captured while the registry is still outside the
/// engine. Binding at runtime writes dynamic trampolines through the shared
/// `Arc` handle; exposure of one service index is idempotent, so repeated
/// loads importing the same service never consume extra trampoline state.
pub(crate) struct RuntimeServiceKeys {
    keys: HashMap<(String, ImportName), (usize, ServiceStatus, bool)>,
    data_providers: HashMap<usize, crate::imports::RuntimeDataProvider>,
    trampolines: DynamicTrampolines,
}

impl RuntimeServiceKeys {
    pub(crate) fn capture(registry: &ImportRegistry) -> Self {
        let mut keys = HashMap::new();
        for (module, name, descriptor) in registry.iter_resolution_keys() {
            if let Some(index) = registry.resolution_index(module, name) {
                keys.insert(
                    (module.to_ascii_lowercase(), name.clone()),
                    (index, descriptor.status, descriptor.data_import),
                );
            }
        }
        Self {
            keys,
            data_providers: registry.runtime_data_providers(),
            trampolines: registry.dynamic_trampolines(),
        }
    }

    pub(crate) fn owns_module(&self, module: &str) -> bool {
        self.keys
            .keys()
            .any(|(registered, _)| registered.eq_ignore_ascii_case(module))
    }

    fn lookup(&self, module: &str, name: &ImportName) -> Option<(usize, ServiceStatus, bool)> {
        self.keys
            .get(&(module.to_ascii_lowercase(), name.clone()))
            .copied()
    }
}

/// Why a runtime load could not be prepared.
#[derive(Debug)]
pub(crate) enum RuntimeLoadError {
    UnknownModule {
        name: String,
    },
    Graph(ModuleGraphError),
    Pe(PeError),
    Layout(ModuleLayoutError),
    ImageNotPlaced {
        image_index: usize,
        reason: ImageLayoutFailure,
    },
    BindingPlan(ModuleBindingError),
    Map(ModuleMemoryError),
    Relocate(ModuleRelocationError),
    Exceptions(ModuleExceptionError),
    Bind(ModuleIatError),
    Tls(ModuleTlsError),
    InitializationPlan(ModuleInitializationError),
    ArithmeticOverflow,
    StubService {
        module: String,
        symbol: String,
    },
    UnsupportedDataImport {
        module: String,
        symbol: String,
    },
    MissingImageExport {
        module: String,
        symbol: String,
    },
    BindingFailures {
        failures: Vec<String>,
        code: u32,
    },
    UnwrittenSlots {
        written: usize,
        total: usize,
    },
    StructuralSlot {
        module: String,
        symbol: String,
        detail: String,
    },
    Registration {
        detail: String,
    },
    TransitioningProvider {
        name: String,
    },
    SharedCycle {
        name: String,
    },
    Memory(crate::memory::MemoryError),
}

impl fmt::Display for RuntimeLoadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnknownModule { name } => {
                write!(f, "no provisioned module is named {name:?}")
            }
            Self::Graph(error) => write!(f, "module graph rejected: {error}"),
            Self::Pe(error) => write!(f, "image parse failed: {error}"),
            Self::Layout(error) => write!(f, "module layout rejected: {error}"),
            Self::ImageNotPlaced {
                image_index,
                reason,
            } => write!(f, "image {image_index} was not placed: {reason}"),
            Self::BindingPlan(error) => write!(f, "binding plan rejected: {error}"),
            Self::Map(error) => write!(f, "module mapping failed: {error}"),
            Self::Relocate(error) => write!(f, "module relocation failed: {error}"),
            Self::Exceptions(error) => write!(f, "exception registration failed: {error}"),
            Self::Bind(error) => write!(f, "import binding failed: {error}"),
            Self::Tls(error) => write!(f, "TLS preparation failed: {error}"),
            Self::InitializationPlan(error) => {
                write!(f, "initialization planning failed: {error}")
            }
            Self::ArithmeticOverflow => f.write_str("address arithmetic overflow"),
            Self::StubService { module, symbol } => {
                write!(f, "import {module}!{symbol} is a stub service")
            }
            Self::UnsupportedDataImport { module, symbol } => write!(
                f,
                "import {module}!{symbol} is a service data cell, unsupported at runtime"
            ),
            Self::MissingImageExport { module, symbol } => {
                write!(f, "provisioned image {module:?} does not export {symbol}")
            }
            Self::BindingFailures { failures, .. } => {
                write!(
                    f,
                    "{} import binding failures:\n{}",
                    failures.len(),
                    failures.join("\n")
                )
            }
            Self::UnwrittenSlots { written, total } => {
                write!(f, "{written} of {total} import slots were written")
            }
            Self::StructuralSlot {
                module,
                symbol,
                detail,
            } => write!(
                f,
                "import {module}!{symbol} is structurally unbindable: {detail}"
            ),
            Self::SharedCycle { name } => {
                write!(
                    f,
                    "module {name:?} belongs to a cyclic load closure that cannot be shared"
                )
            }
            Self::TransitioningProvider { name } => {
                write!(f, "module {name:?} is initializing or unloading")
            }
            Self::Registration { detail } => {
                write!(f, "catalog registration rejected before mutation: {detail}")
            }
            Self::Memory(error) => write!(f, "memory error: {error}"),
        }
    }
}

/// One initializer call in dependency order: TLS callbacks then the module's
/// potential `DllMain`, both with `DLL_PROCESS_ATTACH` and a null reserved
/// argument for the dynamic load.
#[derive(Clone, Copy, Debug)]
pub(crate) struct InitializerCall {
    pub entry: u64,
    pub args: [u64; 4],
    /// True when this call is a `DllMain` whose zero result fails the load.
    pub dll_main: bool,
}

/// A fully prepared runtime load. Memory preparation is complete; nothing has
/// executed. The initialization sequence must run before the reference count
/// is published.
pub(crate) struct RuntimeLoadPreparation {
    /// Handle of the requested root module: its image base.
    pub root_handle: u64,
    /// A circular component requires all non-root members to remain batch-owned.
    pub cyclic_batch: bool,
    /// `(file name, base, size_of_image, parsed export table)` for every
    /// newly mapped module, in graph order.
    pub registrations: Vec<(String, u64, u32, Option<crate::export_table::ExportTable>)>,
    /// Attach calls for the newly mapped modules in dependency order.
    pub initializers: Vec<InitializerCall>,
    /// Static TLS replication templates of every newly mapped module, owned
    /// by image base so an unload can withdraw them from the process-wide
    /// replication list. Publish them with the catalog registration.
    pub tls_templates: Vec<crate::module_tls::StaticTlsTemplate>,
    /// Direct dependencies owned by each freshly initialized module.
    pub dependencies: BTreeMap<u64, Vec<u64>>,
    /// Incoming references beyond the initial count of each fresh module.
    pub additional_refs: Vec<u64>,
    /// Existing module references acquired for fresh dependency edges.
    pub resident_refs: Vec<u64>,
}

include!("module_runtime_parts/prepare.rs");

include!("module_runtime_parts/load_task.rs");

include!("module_runtime_parts/unload_task.rs");

include!("module_runtime_parts/process_exit.rs");

include!("module_runtime_parts/tests.rs");

#[cfg(test)]
mod phoenix_runtime_data_rollback {
    use crate::memory::GuestMemory;
    #[test]
    fn snapshot_rollback_restores_locale_cell_allocation_state() {
        let mut memory = GuestMemory::new();
        let before = memory.clone();
        let first = memory.phoenix_locale_id_cell(0).unwrap();
        memory.write_u64(first, 99).unwrap();
        memory = before;
        assert!(memory.read_u64(first).is_err());
        let new = memory.phoenix_locale_id_cell(0).unwrap();
        assert_eq!(memory.read_u64(new).unwrap(), 0);
        assert_eq!(memory.phoenix_locale_id_cell(0).unwrap(), new);
        assert_ne!(memory.phoenix_locale_id_cell(1).unwrap(), new);
    }
}
