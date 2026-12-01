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
//! Data imports from services are honestly refused rather than bound: their
//! providers are host closures inside the registry that this layer cannot
//! reach. Runtime-loaded modules importing service data cells fail before
//! mutation with an explicit error.

use std::collections::{BTreeSet, HashMap, VecDeque};
use std::fmt;

use crate::cpu::ExitReason;
use crate::import_table::ImportName;
use crate::imports::{CallbackStep, DynamicTrampolines, ImportRegistry, ServiceStatus};
use crate::memory::GuestMemory;
use crate::module_binding::{ModuleBindingError, ModuleBindingPlan};
use crate::module_exceptions::{ModuleExceptionError, register_module_exception_directories};
use crate::module_graph::{DependencyComponent, ModuleGraph, ModuleGraphError, PackageModule};
use crate::module_iat::{ModuleIatError, bind_module_iat};
use crate::module_init::{
    ModuleInitializationComponent, ModuleInitializationEntry, ModuleInitializationError,
    plan_module_initialization,
};
use crate::module_layout::{
    AddressInterval, ImageLayoutFailure, ImageLayoutOutcome, ModuleImageDescriptor,
    ModuleLayoutArena, ModuleLayoutError, ModuleLayoutPlan,
};
use crate::module_memory::{
    ExplicitModuleImage, ModuleMemoryError, ModuleRelocationError, map_module_batch,
    relocate_module_batch,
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

/// Service resolution keys captured while the registry is still outside the
/// engine. Binding at runtime writes dynamic trampolines through the shared
/// `Arc` handle; exposure of one service index is idempotent, so repeated
/// loads importing the same service never consume extra trampoline state.
pub(crate) struct RuntimeServiceKeys {
    keys: HashMap<(String, ImportName), (usize, ServiceStatus, bool)>,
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
            trampolines: registry.dynamic_trampolines(),
        }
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
    CircularDependency {
        modules: Vec<String>,
    },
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
    Memory(crate::memory::MemoryError),
}

impl fmt::Display for RuntimeLoadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnknownModule { name } => {
                write!(f, "no provisioned module is named {name:?}")
            }
            Self::Graph(error) => write!(f, "module graph rejected: {error}"),
            Self::CircularDependency { modules } => {
                write!(f, "circular module dependency: {}", modules.join(", "))
            }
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
    /// `(file name, base, size_of_image, parsed export table)` for every
    /// newly mapped module, in graph order.
    pub registrations: Vec<(String, u64, u32, Option<crate::export_table::ExportTable>)>,
    /// Canonical file names of every newly mapped module, for the already
    /// loaded-overlap check the caller performs before preparation.
    pub initializers: Vec<InitializerCall>,
    /// Static TLS replication templates of every newly mapped module, owned
    /// by image base so an unload can withdraw them from the process-wide
    /// replication list. Publish them with the catalog registration.
    pub tls_templates: Vec<crate::module_tls::StaticTlsTemplate>,
}

/// Canonical names of the transitive in-store dependency closure of one root,
/// including the root itself. The module services use this to refuse a load
/// whose dependency is already resident: re-loading a resident dependency is
/// not yet supported, and the honest failure happens before any mutation.
pub(crate) fn runtime_dependency_names(
    store: &ProvisionedModuleStore,
    root: &str,
) -> Result<Vec<String>, RuntimeLoadError> {
    let all_modules: Vec<_> = store.modules().collect();
    let all_package: Vec<PackageModule<'_>> = all_modules
        .iter()
        .map(|module| PackageModule {
            file_name: module.name(),
            bytes: module.bytes(),
        })
        .collect();
    let all_graph = ModuleGraph::build(&all_package).map_err(RuntimeLoadError::Graph)?;
    let canonical = root.to_ascii_lowercase();
    let root_index = store
        .get(&canonical)
        .and_then(|module| {
            all_graph
                .modules()
                .iter()
                .position(|node| node.canonical_file_name == module.canonical_name())
        })
        .ok_or_else(|| RuntimeLoadError::UnknownModule {
            name: root.to_owned(),
        })?;
    let mut selected = BTreeSet::from([root_index]);
    let mut queue = VecDeque::from([root_index]);
    while let Some(consumer) = queue.pop_front() {
        for edge in all_graph
            .dependency_edges()
            .iter()
            .filter(|edge| edge.consumer == consumer)
        {
            if selected.insert(edge.provider) {
                queue.push_back(edge.provider);
            }
        }
    }
    Ok(selected
        .iter()
        .map(|&index| all_modules[index].canonical_name().to_owned())
        .collect())
}

/// Prepare one provisioned module and its transitive in-store dependencies as
/// one memory transaction. On any error the address space is unchanged.
///
/// The caller must have already rejected modules that are already loaded;
/// this function always maps the full transitive closure freshly.
pub(crate) fn prepare_runtime_module_load(
    store: &ProvisionedModuleStore,
    root: &str,
    services: &RuntimeServiceKeys,
    catalog: &crate::services::modules::Modules,
    thread_tls_base: u64,
    other_tls_bases: &[u64],
    memory: &mut GuestMemory,
) -> Result<RuntimeLoadPreparation, RuntimeLoadError> {
    let all_modules: Vec<_> = store.modules().collect();
    let all_package: Vec<PackageModule<'_>> = all_modules
        .iter()
        .map(|module| PackageModule {
            file_name: module.name(),
            bytes: module.bytes(),
        })
        .collect();
    let all_graph = ModuleGraph::build(&all_package).map_err(RuntimeLoadError::Graph)?;

    let canonical = root.to_ascii_lowercase();
    let root_index = store
        .get(&canonical)
        .and_then(|module| {
            all_graph
                .modules()
                .iter()
                .position(|node| node.canonical_file_name == module.canonical_name())
        })
        .ok_or_else(|| RuntimeLoadError::UnknownModule {
            name: root.to_owned(),
        })?;
    let mut selected = BTreeSet::from([root_index]);
    let mut queue = VecDeque::from([root_index]);
    while let Some(consumer) = queue.pop_front() {
        for edge in all_graph
            .dependency_edges()
            .iter()
            .filter(|edge| edge.consumer == consumer)
        {
            if selected.insert(edge.provider) {
                queue.push_back(edge.provider);
            }
        }
    }

    let selected_package: Vec<PackageModule<'_>> = selected
        .iter()
        .map(|&index| PackageModule {
            file_name: all_modules[index].name(),
            bytes: all_modules[index].bytes(),
        })
        .collect();
    let graph = ModuleGraph::build(&selected_package).map_err(RuntimeLoadError::Graph)?;
    for component in graph.dependency_order() {
        if let DependencyComponent::Circular(indexes) = component {
            return Err(RuntimeLoadError::CircularDependency {
                modules: indexes
                    .iter()
                    .map(|&index| graph.modules()[index].file_name.clone())
                    .collect(),
            });
        }
    }

    let parsed: Vec<ParsedPe> = selected_package
        .iter()
        .map(|module| ParsedPe::parse(module.bytes))
        .collect::<Result<_, _>>()
        .map_err(RuntimeLoadError::Pe)?;
    let images: Vec<ExplicitModuleImage<'_>> = parsed
        .iter()
        .zip(selected_package.iter())
        .map(|(pe, module)| ExplicitModuleImage {
            pe,
            bytes: module.bytes,
        })
        .collect();
    let descriptors: Vec<ModuleImageDescriptor> = parsed
        .iter()
        .map(ModuleImageDescriptor::from_parsed_pe)
        .collect();
    let occupied: Vec<AddressInterval> = memory
        .occupied_intervals()
        .into_iter()
        .map(|(start, end)| AddressInterval::new(start, end))
        .collect();
    let plan = ModuleLayoutPlan::build(RUNTIME_MODULE_ARENA, &occupied, &descriptors)
        .map_err(RuntimeLoadError::Layout)?;
    for image in plan.images() {
        if let ImageLayoutOutcome::Failed(reason) = image.outcome {
            return Err(RuntimeLoadError::ImageNotPlaced {
                image_index: image.index,
                reason,
            });
        }
    }
    let bases = plan
        .base_addresses()
        .ok_or(RuntimeLoadError::ArithmeticOverflow)?;
    let binding_plan =
        ModuleBindingPlan::build(&graph, &bases).map_err(RuntimeLoadError::BindingPlan)?;

    // Resolve every import before mutation. Service fallback applies exactly
    // to slots the graph could not resolve inside the package; structural
    // outcomes the planner rejected — overlapping slots, arithmetic overflow
    // — refuse the load before mutation rather than being overwritten.
    // Candidates mirror the startup path: the terminal forwarder target
    // first, then the graph-normalized module spelling.
    let mut service_slots = Vec::new();
    for resolution in binding_plan.slots() {
        use crate::module_binding::{BindingOutcome, UnresolvedBindingReason};
        match &resolution.outcome {
            BindingOutcome::Resolved(_) => continue,
            BindingOutcome::Unresolved(UnresolvedBindingReason::Import(_)) => {}
            BindingOutcome::Unresolved(reason) => {
                return Err(RuntimeLoadError::StructuralSlot {
                    module: resolution.requested_module.clone(),
                    symbol: resolution.requested_symbol.to_string(),
                    detail: format!("{reason:?}"),
                });
            }
        }
        let slot_address = bases[resolution.consumer.index]
            .checked_add(u64::from(resolution.slot_rva))
            .ok_or(RuntimeLoadError::ArithmeticOverflow)?;
        let mut candidates: Vec<(String, ImportName)> = Vec::new();
        if let Some(step) = resolution.forwarder_chain.last() {
            candidates.push((
                step.target_module.clone(),
                crate::package::export_key_to_import_name(&step.target_export),
            ));
        }
        candidates.push((
            resolution.normalized_module.clone(),
            resolution.requested_symbol.clone(),
        ));
        for (module, name) in candidates {
            let Some((index, status, data)) = services.lookup(&module, &name) else {
                continue;
            };
            if status == ServiceStatus::Stub {
                return Err(RuntimeLoadError::StubService {
                    module: module.clone(),
                    symbol: name.to_string(),
                });
            }
            if data {
                return Err(RuntimeLoadError::UnsupportedDataImport {
                    module: module.clone(),
                    symbol: name.to_string(),
                });
            }
            service_slots.push((index, slot_address));
            break;
        }
    }

    // Validate every catalog registration before the memory transaction, so
    // a registration failure can never strand prepared memory or a partially
    // published batch. Execution is single-threaded and cooperative, so the
    // validation stays exact through the registration itself.
    let registration_metadata: Vec<_> = graph
        .modules()
        .iter()
        .enumerate()
        .map(
            |(index, node)| crate::services::modules::DynamicModuleRegistration {
                name: node.file_name.clone(),
                base: bases[index],
                size: parsed[index].size_of_image,
                exports: node.exports.clone(),
                // Validation-only metadata: the registration closure captures
                // the real detach initializers from the attach sequence.
                detach: None,
                batch_members: Vec::new(),
            },
        )
        .collect();
    if let Err(error) = catalog.validate_dynamic_batch(&registration_metadata) {
        return Err(RuntimeLoadError::Registration {
            detail: error.to_string(),
        });
    }

    let before = memory.clone();
    let prepared = (|| {
        let reservations =
            map_module_batch(&images, &plan, memory).map_err(RuntimeLoadError::Map)?;
        relocate_module_batch(&images, &reservations, memory)
            .map_err(RuntimeLoadError::Relocate)?;
        register_module_exception_directories(&images, &reservations, memory)
            .map_err(RuntimeLoadError::Exceptions)?;
        let iat_report = bind_module_iat(&images, &reservations, &graph, &binding_plan, memory)
            .map_err(RuntimeLoadError::Bind)?;
        let tls = prepare_module_tls_across_threads(
            &images,
            &reservations,
            memory,
            thread_tls_base,
            other_tls_bases,
        )
        .map_err(RuntimeLoadError::Tls)?;
        let templates = crate::module_tls::static_tls_templates_with_owners(&tls, &bases);
        for report in &tls {
            if let Some(prepared) = &report.prepared {
                memory.record_runtime_tls_slot(
                    bases[report.image_index],
                    thread_tls_base,
                    prepared.tls_index,
                    prepared.storage.map(|storage| storage.base),
                );
            }
        }
        for &array in other_tls_bases {
            // All entries are runtime-owned; their allocations are tracked
            // by image and array, not by the thread's fixed-region list.
            crate::module_tls::initialize_worker_static_tls(
                memory,
                array,
                &templates,
                &mut Vec::new(),
            )
            .map_err(RuntimeLoadError::Memory)?;
        }
        for &(index, slot_address) in &service_slots {
            // Trampoline exposure is deliberately outside the memory
            // transaction: it is deterministic and idempotent per service
            // index, and the exposed trampolines are host service dispatch
            // entries the guest could already reach through any static import
            // of the same service. A rolled-back preparation therefore leaves
            // no exploitable guest-visible state behind — nothing in guest
            // memory references the trampoline.
            let trampoline = services.trampolines.expose(index);
            memory
                .write_u64_bypass(slot_address, trampoline)
                .map_err(RuntimeLoadError::Memory)?;
        }
        let written = iat_report.written_slot_count() + service_slots.len();
        if written != binding_plan.slots().len() {
            return Err(RuntimeLoadError::UnwrittenSlots {
                written,
                total: binding_plan.slots().len(),
            });
        }
        // Initialization planning stays inside the rollback closure: the
        // contract is that any preparation error leaves the address space
        // unchanged.
        let init_plan = plan_module_initialization(
            &selected_package,
            &images,
            &graph,
            &reservations,
            Some(&tls),
        )
        .map_err(RuntimeLoadError::InitializationPlan)?;
        Ok((init_plan, tls))
    })();
    let (init_plan, tls) = match prepared {
        Ok(done) => done,
        Err(error) => {
            *memory = before;
            return Err(error);
        }
    };

    let mut initializers = Vec::new();
    for component in &init_plan.components {
        let ModuleInitializationComponent::Acyclic(metadata) = component else {
            // The graph-level circular check above rejects these first, so a
            // circular component here means the plan disagrees with the graph.
            return Err(RuntimeLoadError::CircularDependency { modules: vec![] });
        };
        let base = bases[metadata.image_index];
        for &callback in &metadata.tls_callbacks {
            initializers.push(InitializerCall {
                entry: callback,
                args: [base, 1, 0, 0],
                dll_main: false,
            });
        }
        if let ModuleInitializationEntry::DllMain { address } = metadata.entry {
            initializers.push(InitializerCall {
                entry: address,
                args: [base, 1, 0, 0],
                dll_main: true,
            });
        }
    }

    let registrations = registration_metadata
        .into_iter()
        .map(|registration| {
            (
                registration.name,
                registration.base,
                registration.size,
                registration.exports,
            )
        })
        .collect();
    let root_position = graph
        .modules()
        .iter()
        .position(|node| node.canonical_file_name == canonical)
        .expect("root is in the selected graph");
    Ok(RuntimeLoadPreparation {
        root_handle: bases[root_position],
        registrations,
        initializers,
        tls_templates: crate::module_tls::static_tls_templates_with_owners(&tls, &bases),
    })
}

/// Callback task driving the initializer sequence of one runtime load. Each
/// step runs one TLS callback or `DllMain`; the first zero `DllMain` result
/// fails the load with the documented process-resident deviation: the images
/// stay mapped and registered, no reference is published, and `LoadLibrary`
/// returns null.
pub(crate) struct RuntimeLoadTask {
    pub calls: VecDeque<InitializerCall>,
    pub handle: u64,
    pub pending_dll_main: bool,
    /// Host service state, for the `ERROR_DLL_INIT_FAILED` last-error of a
    /// zero `DllMain` result.
    pub state: std::sync::Arc<crate::services::ServicesState>,
    /// Module catalog the batch registered in, so a refused attach unwinds
    /// every registration.
    pub catalog: crate::services::modules::ModuleCatalog,
    /// Bases of every module in the batch, unwound together when one
    /// `DllMain` refuses the attach: each leaves the catalog and its image
    /// memory releases, exactly as the `FreeLibrary` unload path.
    pub bases: Vec<u64>,
    /// Bases whose `DllMain` attach already completed successfully, in
    /// initialization order. A refused attach runs their detach sequences
    /// in reverse before the teardown, matching the failed-attach unwind on
    /// Windows — the failing module itself never initialized, so it is not
    /// detached.
    pub initialized: Vec<u64>,
    /// Base of the `DllMain` currently in flight, recorded when it is
    /// entered so a nonzero result completes its module's initialization.
    pub in_flight: u64,
    /// Set once a refusal starts the unwind: detach results are ignored and
    /// the sequence end tears the batch down instead of answering a handle.
    pub unwinding: bool,
    /// Shared static TLS replication list, so a failed attach withdraws the
    /// batch's templates: workers created afterwards must not replicate
    /// storage for a module whose initialization was refused.
    pub tls_templates: std::sync::Arc<std::sync::Mutex<Vec<crate::module_tls::StaticTlsTemplate>>>,
}

impl crate::imports::CallbackTask for RuntimeLoadTask {
    fn resume(
        &mut self,
        result: u64,
        _teb: u64,
        memory: &mut GuestMemory,
    ) -> Result<CallbackStep, ExitReason> {
        if self.pending_dll_main {
            self.pending_dll_main = false;
            if result == 0 {
                self.calls.clear();
                self.state.set_last_error(_teb, ERROR_DLL_INIT_FAILED);
                self.unwinding = true;
                // The failed attach unwinds completely. Modules whose own
                // attach already completed receive their detach sequences
                // first, in reverse initialization order — Windows delivers
                // DLL_PROCESS_DETACH for a failure-to-load unload, and the
                // failing module itself is not among them because it never
                // initialized. When the detach queue is empty the batch
                // tears down below.
                if let Some(modules) = self.catalog.get() {
                    let mut detaches = VecDeque::new();
                    for &base in self.initialized.iter().rev() {
                        if let Some(init) = modules.detach_init(base) {
                            for callback in init.tls_callbacks {
                                detaches.push_back(InitializerCall {
                                    entry: callback,
                                    args: [base, 0, 0, 0],
                                    dll_main: false,
                                });
                            }
                            if init.dll_main != 0 {
                                detaches.push_back(InitializerCall {
                                    entry: init.dll_main,
                                    args: [base, 0, 0, 0],
                                    dll_main: true,
                                });
                            }
                        }
                    }
                    self.calls = detaches;
                }
            } else {
                self.initialized.push(self.in_flight);
            }
        }
        match self.calls.pop_front() {
            Some(call) => {
                if call.dll_main {
                    // Detach results are ignored, so a `DllMain` inside the
                    // unwind never re-enters the refusal path.
                    self.pending_dll_main = !self.unwinding;
                    self.in_flight = call.args[0];
                }
                Ok(CallbackStep::Call {
                    entry: call.entry,
                    args: call.args,
                })
            }
            None => {
                if self.unwinding {
                    // Teardown after the last detach: withdraw the batch's
                    // static TLS templates, remove every batch module from the
                    // catalog, and release its image memory.
                    self.tls_templates
                        .lock()
                        .expect("static TLS templates")
                        .retain(|template| !self.bases.contains(&template.owner_base));
                    if let Some(modules) = self.catalog.get() {
                        for &base in &self.bases {
                            modules.clean_references(base);
                            let _name = modules.remove_dynamic(base);
                            memory.release_module_image(base);
                        }
                    }
                    return Ok(CallbackStep::Return(0));
                }
                Ok(CallbackStep::Return(self.handle))
            }
        }
    }
}

/// Callback task driving the detach sequence of one dynamic module unload.
/// TLS callbacks run first, then `DllMain`, each with the detach reason; the
/// return values are ignored, matching Windows. When the sequence completes
/// the teardown runs — catalog removal, then image memory and reservation
/// release — and `FreeLibrary` answers success.
pub(crate) struct RuntimeUnloadTask {
    pub calls: VecDeque<InitializerCall>,
    /// Image base of the module currently running its detach sequence.
    pub base: u64,
    /// Module catalog the teardown removes the entry from.
    pub catalog: crate::services::modules::ModuleCatalog,
    /// Shared static TLS replication list: the teardown withdraws each
    /// unloaded module's templates so workers created afterwards never write
    /// into released image memory.
    pub tls_templates: std::sync::Arc<std::sync::Mutex<Vec<crate::module_tls::StaticTlsTemplate>>>,
    /// Remaining batch members to cascade through, in registration order;
    /// the cascade pops from the end, a valid reverse topological order
    /// because registration is dependency-first. Each member's batch
    /// reference drops once; a member reaching zero detaches and unloads in
    /// turn, while one the guest separately counted stays resident.
    pub cascade: Vec<u64>,
}

impl crate::imports::CallbackTask for RuntimeUnloadTask {
    fn resume(
        &mut self,
        _result: u64,
        _teb: u64,
        memory: &mut GuestMemory,
    ) -> Result<CallbackStep, ExitReason> {
        // Detach return values are ignored on Windows; only the sequence
        // matters. The first detach call was entered by the service start;
        // each resume either enters the next one, runs the active module's
        // teardown, or cascades to the next batch member whose batch
        // reference was its last.
        loop {
            if let Some(call) = self.calls.pop_front() {
                return Ok(CallbackStep::Call {
                    entry: call.entry,
                    args: call.args,
                });
            }
            // The active module's detach sequence is finished: tear it down
            // exactly once, then advance the cascade in an inner loop that
            // cannot re-enter this teardown. Without the separation, a
            // surviving member would loop back here and repeat the teardown
            // of the module just released — masked today only because both
            // removals are idempotent.
            self.tls_templates
                .lock()
                .expect("static TLS templates")
                .retain(|template| template.owner_base != self.base);
            if let Some(modules) = self.catalog.get() {
                let _name = modules.remove_dynamic(self.base);
            }
            memory.release_module_image(self.base);
            // Advance the cascade: drop the batch reference of the next
            // member in reverse topological order. A surviving count means
            // the guest separately loaded the member, so it stays resident
            // and the cascade moves on without touching it. A member
            // reaching zero takes over as the active module; one without
            // detach initializers queues nothing, so the outer loop tears
            // it down on the next pass.
            loop {
                let Some(member) = self.cascade.pop() else {
                    return Ok(CallbackStep::Return(1));
                };
                let cascade_zero = self
                    .catalog
                    .get()
                    .and_then(|modules| modules.decrement_count(member))
                    == Some(0);
                if !cascade_zero {
                    continue;
                }
                self.base = member;
                if let Some(init) = self.catalog.get().and_then(|m| m.detach_init(member)) {
                    for callback in init.tls_callbacks {
                        self.calls.push_back(InitializerCall {
                            entry: callback,
                            args: [member, 0, 0, 0],
                            dll_main: false,
                        });
                    }
                    if init.dll_main != 0 {
                        self.calls.push_back(InitializerCall {
                            entry: init.dll_main,
                            args: [member, 0, 0, 0],
                            dll_main: true,
                        });
                    }
                }
                break;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory::MemoryPermissions;
    use crate::services::MockClock;
    use crate::services::{ServicesState, register_standard_services};
    use std::sync::Arc;

    use crate::imports::CallbackTask;

    fn fixture_bytes(name: &str) -> Arc<[u8]> {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../..")
            .join("fixtures/pe/loadlib")
            .join(name);
        std::fs::read(path).expect("loadlib fixture bytes").into()
    }

    /// Drive one unload task to completion, answering zero for every guest
    /// callback the way a detached module is allowed to be ignored.
    fn drive_unload(task: &mut RuntimeUnloadTask, memory: &mut GuestMemory) -> u64 {
        let mut result = 0;
        loop {
            match task.resume(result, 0, memory).expect("unload task steps") {
                crate::imports::CallbackStep::Call { entry, .. } => {
                    assert_ne!(entry, 0, "detach entries are guest addresses");
                    result = 0;
                }
                crate::imports::CallbackStep::Return(value) => return value,
            }
        }
    }

    fn unload_fixture() -> (
        crate::services::modules::ModuleCatalog,
        Arc<ServicesState>,
        GuestMemory,
        u64,
        u64,
    ) {
        let mut registry = ImportRegistry::new();
        let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
        register_standard_services(&mut registry, Arc::clone(&state));
        let catalog = registry.module_catalog.clone();
        let mut memory = GuestMemory::new();
        let root = 0x180_0000_0000u64;
        let dep = 0x180_0001_0000u64;
        for (name, base) in [("dep.dll", dep), ("root.dll", root)] {
            memory
                .map_region(base, 0x1000, MemoryPermissions::READ_WRITE)
                .unwrap();
            memory
                .reserve_module_image_span(base, base + 0x1000)
                .unwrap();
            catalog
                .register_dynamic_module(crate::services::modules::DynamicModuleRegistration {
                    name: name.to_owned(),
                    base,
                    size: 0x1000,
                    exports: None,
                    detach: Some(crate::services::modules::DetachInit {
                        tls_callbacks: Vec::new(),
                        dll_main: base + 0x100,
                    }),
                    batch_members: if base == root { vec![dep] } else { Vec::new() },
                })
                .expect("fresh registration");
        }
        (catalog, state, memory, root, dep)
    }

    #[test]
    fn unload_cascades_through_the_batch_in_reverse_order() {
        let (catalog, state, mut memory, root, dep) = unload_fixture();
        // The cascade the service start computes: registration order, popped
        // from the end. Root teardown already happened in this direct drive,
        // so the task starts at the dependency with empty initial calls.
        let modules = catalog.get().expect("built-in module catalog");
        assert_eq!(modules.batch_members(root), vec![dep]);
        let mut task = RuntimeUnloadTask {
            calls: VecDeque::new(),
            base: root,
            catalog: catalog.clone(),
            tls_templates: state.static_tls_templates_shared(),
            cascade: vec![dep],
        };
        // The root teardown runs first inside the task; the dependency's
        // DllMain detach is then entered before its teardown.
        assert_eq!(drive_unload(&mut task, &mut memory), 1);
        let modules = catalog.get().expect("built-in module catalog");
        assert!(!modules.is_dynamic_module(root));
        assert!(!modules.is_dynamic_module(dep));
        assert!(memory.read_u64(root).is_err());
        assert!(memory.read_u64(dep).is_err());
    }

    #[test]
    fn separately_counted_member_survives_the_cascade() {
        let (catalog, state, mut memory, root, dep) = unload_fixture();
        // The guest loaded the dependency by name as well: one extra count.
        {
            let modules = catalog.get().expect("built-in module catalog");
            assert!(modules.increment_count(dep));
        }
        let mut task = RuntimeUnloadTask {
            calls: VecDeque::new(),
            base: root,
            catalog: catalog.clone(),
            tls_templates: state.static_tls_templates_shared(),
            cascade: vec![dep],
        };
        assert_eq!(drive_unload(&mut task, &mut memory), 1);
        let modules = catalog.get().expect("built-in module catalog");
        assert!(!modules.is_dynamic_module(root));
        assert!(
            modules.is_dynamic_module(dep),
            "the separately counted dependency stays resident"
        );
        assert!(memory.read_u64(root).is_err());
        assert!(memory.read_u64(dep).is_ok());
    }

    /// Two modules prepared into one address space while both stay loaded:
    /// the second layout must plan around the first module's retained span
    /// even though its committed headers and sections lie inside it.
    #[test]
    fn two_concurrent_runtime_loads_both_prepare() {
        let mut registry = ImportRegistry::new();
        register_standard_services(
            &mut registry,
            Arc::new(ServicesState::new(Arc::new(MockClock::new(0)))),
        );
        let mut store = ProvisionedModuleStore::new();
        store
            .insert("aaa.dll", fixture_bytes("xenora_loadlib.dll"), &registry)
            .expect("first provisioned module");
        store
            .insert(
                "bbb.dll",
                fixture_bytes("xenora_loadlib_missing.dll"),
                &registry,
            )
            .expect("second provisioned module");
        let keys = RuntimeServiceKeys::capture(&registry);
        let mut memory = GuestMemory::new();
        memory
            .map_region(0x30000, 0x1000, MemoryPermissions::READ_WRITE)
            .unwrap();
        let catalog = registry.module_catalog.clone();
        let modules = catalog.get().expect("built-in module catalog");
        let first = prepare_runtime_module_load(
            &store,
            "aaa.dll",
            &keys,
            modules,
            0x30000,
            &[],
            &mut memory,
        )
        .expect("first runtime load prepares");
        let second = prepare_runtime_module_load(
            &store,
            "bbb.dll",
            &keys,
            modules,
            0x30000,
            &[],
            &mut memory,
        )
        .expect("second concurrent runtime load prepares");
        assert_ne!(first.root_handle, second.root_handle);
        let intervals = memory.occupied_intervals();
        for pair in intervals.windows(2) {
            assert!(pair[0].1 <= pair[1].0, "overlapping emission: {pair:?}");
        }
    }

    /// A refused attach runs the detach sequences of the modules whose own
    /// attach already completed, in reverse initialization order, then tears
    /// the whole batch down exactly once: catalog entries, reference traces
    /// and image memory all leave.
    #[test]
    fn refused_attach_detaches_initialized_members_before_teardown() {
        use crate::services::modules::{DetachInit, DynamicModuleRegistration};

        let mut registry = ImportRegistry::new();
        register_standard_services(
            &mut registry,
            Arc::new(ServicesState::new(Arc::new(MockClock::new(0)))),
        );
        let catalog_handle = registry.module_catalog.clone();
        let mut memory = GuestMemory::new();
        let dep = 0x180_0000_0000u64;
        let mid = 0x180_0001_0000u64;
        let root = 0x180_0002_0000u64;
        for (name, base) in [("dep.dll", dep), ("mid.dll", mid), ("root.dll", root)] {
            memory
                .map_region(base, 0x1000, MemoryPermissions::READ_WRITE)
                .unwrap();
            memory
                .reserve_module_image_span(base, base + 0x1000)
                .unwrap();
            catalog_handle
                .register_dynamic_module(DynamicModuleRegistration {
                    name: name.to_owned(),
                    base,
                    size: 0x1000,
                    exports: None,
                    detach: Some(DetachInit {
                        tls_callbacks: vec![base + 0x100],
                        dll_main: base + 0x200,
                    }),
                    batch_members: Vec::new(),
                })
                .expect("registration");
        }
        let modules = catalog_handle.get().expect("module catalog");
        // Initialization in progress: dep and mid attached, root's DllMain
        // is in flight and about to refuse.
        let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
        let tls_templates = state.static_tls_templates_shared();
        let mut task = RuntimeLoadTask {
            calls: VecDeque::new(),
            handle: root,
            pending_dll_main: true,
            state,
            catalog: catalog_handle.clone(),
            bases: vec![dep, mid, root],
            initialized: vec![dep, mid],
            in_flight: root,
            unwinding: false,
            tls_templates,
        };
        // The refusal rebuilds the sequence: mid detaches before dep —
        // reverse initialization order — each TLS callback before its
        // DllMain, all with the detach reason zero.
        use crate::imports::CallbackTask;

        let mut sequence = Vec::new();
        let mut result = 0u64;
        loop {
            match task.resume(result, 0, &mut memory).expect("task steps") {
                crate::imports::CallbackStep::Call { entry, args } => {
                    sequence.push(entry);
                    assert_eq!(args[1], 0, "detach reason");
                    result = 0;
                }
                crate::imports::CallbackStep::Return(value) => {
                    assert_eq!(value, 0, "a refused attach answers null");
                    break;
                }
            }
        }
        assert_eq!(
            sequence,
            vec![mid + 0x100, mid + 0x200, dep + 0x100, dep + 0x200,],
            "mid detaches fully before dep, TLS before DllMain each"
        );
        // The teardown unwound everything: no catalog entry resolves, the
        // image memory is gone, and reference traces left nothing behind.
        for base in [dep, mid, root] {
            assert!(modules.detach_init(base).is_none(), "catalog {base:x}");
            assert!(memory.read_u64(base).is_err(), "memory {base:x}");
        }
    }
}
