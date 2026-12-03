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
    map_module_batch, relocate_module_batch,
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

    fn owns_module(&self, module: &str) -> bool {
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
    BindingFailures { failures: Vec<String>, code: u32 },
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
                write!(f, "{} import binding failures:\n{}", failures.len(), failures.join("\n"))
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

/// One consumer owns every provisioned module its observed import traverses.
/// Forwarder graph edges describe initialization order, but a new importer of
/// a resident forwarder must itself retain the terminal target of its IAT.
fn import_dependency_edges(graph: &ModuleGraph) -> BTreeSet<(usize, usize)> {
    let names: BTreeMap<_, _> = graph
        .modules()
        .iter()
        .enumerate()
        .map(|(index, node)| (node.canonical_file_name.as_str(), index))
        .collect();
    let mut edges = BTreeSet::new();
    for resolution in graph.import_resolutions() {
        let consumer = resolution.consumer.index;
        if let Some(&provider) = names.get(resolution.normalized_module.as_str())
            && graph
                .dependency_edges()
                .contains(&crate::module_graph::DependencyEdge { consumer, provider })
        {
            edges.insert((consumer, provider));
        }
        for step in &resolution.forwarder_chain {
            edges.insert((consumer, step.provider.index));
            if let Some(&provider) = names.get(step.target_module.as_str()) {
                edges.insert((consumer, provider));
            }
        }
        if let crate::module_graph::ImportOutcome::Resolved { provider, .. } = &resolution.outcome {
            edges.insert((consumer, provider.index));
        }
    }
    edges
}

/// Prepare the fresh members of a provisioned dependency closure as one
/// transaction. Resident providers keep their established image bases and
/// existing import slots, TLS and initialization state.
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
    let all_edges = import_dependency_edges(&all_graph);
    let mut selected = BTreeSet::from([root_index]);
    let mut queue = VecDeque::from([root_index]);
    while let Some(consumer) = queue.pop_front() {
        for &(_, provider) in all_edges.iter().filter(|(source, _)| *source == consumer) {
            if selected.insert(provider) {
                queue.push_back(provider);
            }
        }
    }

    // Admission and execution may use different registry instances.
    // Every module must retain exactly one authoritative owner.
    for &index in &selected {
        let module = all_modules[index];

        if services.owns_module(module.canonical_name())
            && !store.is_runtime_image(module.canonical_name())
        {
            return Err(RuntimeLoadError::Registration {
                detail: format!(
                    "module identity {:?} belongs to the active service registry",
                    module.canonical_name()
                ),
            });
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
    let image_names: BTreeSet<_> = graph
        .modules()
        .iter()
        .map(|module| module.canonical_file_name.as_str())
        .collect();
    let cyclic_batch = graph
        .dependency_order()
        .iter()
        .any(|component| matches!(component, DependencyComponent::Circular(_)));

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
    let resident_bases: Vec<_> = graph
        .modules()
        .iter()
        .map(|node| catalog.handle_for_normalized(&node.canonical_file_name))
        .collect();
    for (index, base) in resident_bases.iter().enumerate() {
        if let Some(base) = base {
            if cyclic_batch || catalog.is_cycle_batch_member(*base) {
                return Err(RuntimeLoadError::SharedCycle {
                    name: graph.modules()[index].file_name.clone(),
                });
            }
            if !catalog.can_acquire_dynamic_reference(*base) {
                return Err(RuntimeLoadError::TransitioningProvider {
                    name: graph.modules()[index].file_name.clone(),
                });
            }
        }
    }
    let fresh: BTreeSet<_> = resident_bases
        .iter()
        .enumerate()
        .filter_map(|(index, base)| base.is_none().then_some(index))
        .collect();
    let fresh_images: Vec<_> = fresh.iter().map(|&index| images[index]).collect();
    let descriptors: Vec<ModuleImageDescriptor> = fresh
        .iter()
        .map(|&index| ModuleImageDescriptor::from_parsed_pe(&parsed[index]))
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
    let fresh_bases = plan
        .base_addresses()
        .ok_or(RuntimeLoadError::ArithmeticOverflow)?;
    let mut planned = fresh_bases.iter().copied();
    let bases: Vec<_> = resident_bases
        .iter()
        .map(|base| {
            base.unwrap_or_else(|| {
                planned
                    .next()
                    .expect("one planned base for each fresh image")
            })
        })
        .collect();
    let root_position = graph
        .modules()
        .iter()
        .position(|node| node.canonical_file_name == canonical)
        .expect("root is in the selected graph");
    let mut incoming: BTreeMap<u64, usize> = BTreeMap::from([(bases[root_position], 1)]);
    let mut dependencies = BTreeMap::<u64, Vec<u64>>::new();
    let mut resident_refs = Vec::new();
    if cyclic_batch {
        // Preserve the bounded fresh-only cyclic batch contract. The root
        // owns one reference per other member; cyclic edges themselves must
        // never be counted as independent owners.
        let members = bases
            .iter()
            .copied()
            .filter(|base| *base != bases[root_position])
            .collect();
        dependencies.insert(bases[root_position], members);
    } else {
        for (consumer, provider_index) in import_dependency_edges(&graph) {
            if fresh.contains(&consumer) {
                let provider = bases[provider_index];
                dependencies
                    .entry(bases[consumer])
                    .or_default()
                    .push(provider);
                if fresh.contains(&provider_index) {
                    *incoming.entry(provider).or_default() += 1;
                } else {
                    resident_refs.push(provider);
                }
            }
        }
    }
    if !catalog.can_add_resident_references(&resident_refs) {
        return Err(RuntimeLoadError::Registration {
            detail: "resident dependency reference limit".into(),
        });
    }
    let additional_refs: Vec<_> = incoming
        .into_iter()
        .flat_map(|(base, count)| std::iter::repeat_n(base, count - 1))
        .collect();
    let binding_plan =
        ModuleBindingPlan::build(&graph, &bases).map_err(RuntimeLoadError::BindingPlan)?;

    // Resolve every import before mutation. Service fallback applies exactly
    // to slots the graph could not resolve inside the package; structural
    // outcomes the planner rejected — overlapping slots, arithmetic overflow
    // — refuse the load before mutation rather than being overwritten.
    // Candidates mirror the startup path: the terminal forwarder target
    // first, then the graph-normalized module spelling.
    let mut service_slots = Vec::new();
    let mut failures = Vec::new();
    let mut failure_code = 1114;
    for resolution in binding_plan.slots() {
        if !fresh.contains(&resolution.consumer.index) {
            continue;
        }
        use crate::module_binding::{BindingOutcome, UnresolvedBindingReason};
        match &resolution.outcome {
            BindingOutcome::Resolved(_) => continue,
            BindingOutcome::Unresolved(UnresolvedBindingReason::Import(_)) => {}
            BindingOutcome::Unresolved(reason) => {
                failures.push(RuntimeLoadError::StructuralSlot {
                    module: resolution.requested_module.clone(),
                    symbol: resolution.requested_symbol.to_string(),
                    detail: format!("{reason:?}"),
                }.to_string());
                continue;
            }
        }
        let slot_address = bases[resolution.consumer.index]
            .checked_add(u64::from(resolution.slot_rva))
            .ok_or(RuntimeLoadError::ArithmeticOverflow)?;
        let (module, name) = if let Some(step) = resolution.forwarder_chain.last() {
            (
                step.target_module.clone(),
                crate::package::export_key_to_import_name(&step.target_export),
            )
        } else {
            (
                resolution.normalized_module.clone(),
                resolution.requested_symbol.clone(),
            )
        };
        // A selected image is the authoritative owner of its own exports.
        // Service fallback for a missing symbol would manufacture a hybrid
        // provider with an image handle and service-owned code.
        if image_names.contains(module.to_ascii_lowercase().as_str()) {
            failure_code = 127;
            failures.push(RuntimeLoadError::MissingImageExport {
                module,
                symbol: name.to_string(),
            }.to_string());
            continue;
        }
        let Some((index, status, data)) = services.lookup(&module, &name) else {
            failures.push(format!("consumer={} slot={:#x} requested={}!{} unresolved={:?}", resolution.consumer.file_name, resolution.slot_rva, module, name, resolution.outcome));
            continue;
        };
        if status == ServiceStatus::Stub {
            failure_code = 50;
            failures.push(RuntimeLoadError::StubService {
                module: module.clone(),
                symbol: name.to_string(),
            }.to_string());
            continue;
        }
        if data && !services.data_providers.contains_key(&index) {
            failure_code = 50;
            failures.push(RuntimeLoadError::UnsupportedDataImport {
                module: module.clone(),
                symbol: name.to_string(),
            }.to_string());
            continue;
        }
        service_slots.push((index, slot_address));
    }

    if !failures.is_empty() {
        return Err(RuntimeLoadError::BindingFailures { failures, code: failure_code });
    }

    // Validate every catalog registration before the memory transaction, so
    // a registration failure can never strand prepared memory or a partially
    // published batch. Execution is single-threaded and cooperative, so the
    // validation stays exact through the registration itself.
    let registration_metadata: Vec<_> = graph
        .modules()
        .iter()
        .enumerate()
        .filter(|(index, _)| fresh.contains(index))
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
        let fresh_reservations =
            map_module_batch(&fresh_images, &plan, memory).map_err(RuntimeLoadError::Map)?;
        relocate_module_batch(&fresh_images, &fresh_reservations, memory)
            .map_err(RuntimeLoadError::Relocate)?;
        register_module_exception_directories(&fresh_images, &fresh_reservations, memory)
            .map_err(RuntimeLoadError::Exceptions)?;
        let mut fresh_records = fresh_reservations.iter();
        let reservations: Vec<_> = parsed
            .iter()
            .enumerate()
            .map(|(index, pe)| {
                if fresh.contains(&index) {
                    let mut reservation = *fresh_records.next().expect("mapped fresh image");
                    reservation.image_index = index;
                    reservation
                } else {
                    let base = bases[index];
                    ModuleReservation {
                        image_index: index,
                        base,
                        end: base + u64::from(pe.size_of_image),
                        used_preferred_base: base == pe.image_base,
                        entry_point: (pe.entry_point_rva != 0)
                            .then_some(base + u64::from(pe.entry_point_rva)),
                    }
                }
            })
            .collect();
        let iat_report = bind_module_iat_selected(
            &images,
            &reservations,
            &graph,
            &binding_plan,
            memory,
            Some(&fresh),
        )
        .map_err(RuntimeLoadError::Bind)?;
        let fresh_tls = prepare_module_tls_across_threads(
            &fresh_images,
            &fresh_reservations,
            memory,
            thread_tls_base,
            other_tls_bases,
        )
        .map_err(RuntimeLoadError::Tls)?;
        let mut fresh_reports = fresh_tls.into_iter();
        let tls: Vec<_> = (0..images.len())
            .map(|index| {
                if fresh.contains(&index) {
                    let mut report = fresh_reports.next().expect("prepared fresh image");
                    report.image_index = index;
                    report
                } else {
                    crate::module_tls::ModuleTlsReport {
                        image_index: index,
                        prepared: None,
                    }
                }
            })
            .collect();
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
            // Data imports point to actual writable guest cells, never code.
            // Their providers are memory-local and participate in rollback.
            let address = if let Some(provider) = services.data_providers.get(&index) {
                provider(memory).map_err(RuntimeLoadError::Memory)?
            } else {
                services.trampolines.expose(index)
            };
            memory
                .write_u64_bypass(slot_address, address)
                .map_err(RuntimeLoadError::Memory)?;
        }
        let written = iat_report.written_slot_count() + service_slots.len();
        let total = binding_plan
            .slots()
            .iter()
            .filter(|slot| fresh.contains(&slot.consumer.index))
            .count();
        if written != total {
            return Err(RuntimeLoadError::UnwrittenSlots { written, total });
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
        // Circular strongly connected components initialize in package-index
        // member order, deterministic per batch. Import binding completes
        // for the whole batch before any of these initializers runs. The
        // chosen member order is a Xenora policy.
        let members: Vec<&crate::module_init::ModuleInitializationMetadata> = match component {
            ModuleInitializationComponent::Acyclic(metadata) => vec![metadata],
            ModuleInitializationComponent::Circular(members) => members.iter().collect(),
        };
        for metadata in members {
            if !fresh.contains(&metadata.image_index) {
                continue;
            }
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
    Ok(RuntimeLoadPreparation {
        root_handle: bases[root_position],
        cyclic_batch,
        registrations,
        initializers,
        tls_templates: crate::module_tls::static_tls_templates_with_owners(&tls, &bases),
        dependencies,
        additional_refs,
        resident_refs,
    })
}

/// Callback task driving the initializer sequence of one runtime load. Each
/// step runs one TLS callback or `DllMain`; the first zero `DllMain` result
/// fails the load, detaches the fresh initialized modules and releases
/// their references before returning null.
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
    /// References acquired on resident providers while preparing this load.
    pub resident_refs: Vec<u64>,
    /// A resident provider can reach zero during refusal if its earlier
    /// owner was released by a nested initializer call.
    pub failure_unload: Option<RuntimeUnloadTask>,
    /// Bases whose attach sequence already completed successfully, in
    /// initialization order. A refused attach detaches the refusing module
    /// and then these prior modules in reverse order.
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
        if std::env::var_os("XENORA_MODULE_TRACE").is_some() {
            eprintln!(
                "[module-init] handle={:#x} in_flight={:#x} result={:#x} dll_main={} unwinding={}",
                self.handle, self.in_flight, result,
                self.pending_dll_main, self.unwinding
            );
        }
        if let Some(task) = &mut self.failure_unload {
            match task.resume(result, _teb, memory)? {
                CallbackStep::Call { entry, args } => {
                    return Ok(CallbackStep::Call { entry, args });
                }
                CallbackStep::Return(_) => self.failure_unload = None,
            }
            return self.release_resident_references(_teb, memory);
        }
        if !self.pending_dll_main
            && !self.unwinding
            && self
                .calls
                .front()
                .is_none_or(|call| call.args[0] != self.in_flight)
        {
            self.mark_initialized();
        }
        if self.pending_dll_main {
            self.pending_dll_main = false;
            // DllMain returns a 32-bit BOOL; upper RAX bits are unspecified.
            if result as u32 == 0 {
                self.calls.clear();
                self.state.set_last_error(_teb, ERROR_DLL_INIT_FAILED);
                self.unwinding = true;
                // DllMain returning FALSE still receives PROCESS_DETACH
                // before unload (Microsoft's DllMain contract). The failing
                // module's attach callbacks have already finished. Detach it
                // first, then all previously attached fresh modules in
                // reverse initialization order.
                if let Some(modules) = self.catalog.get() {
                    modules.set_dynamic_phase(
                        self.in_flight,
                        crate::services::modules::ModulePhase::Unloading,
                    );
                }
                let mut detaches = detach_calls(&self.catalog, self.in_flight);
                for &base in self.initialized.iter().rev() {
                    detaches.extend(detach_calls(&self.catalog, base));
                }
                self.calls = detaches;
            } else {
                self.mark_initialized();
            }
        }
        match self.calls.pop_front() {
            Some(call) => {
                if self.unwinding
                    && let Some(modules) = self.catalog.get()
                {
                    modules.set_dynamic_phase(
                        call.args[0],
                        crate::services::modules::ModulePhase::Unloading,
                    );
                }
                if call.dll_main {
                    // Detach results are ignored, so a `DllMain` inside the
                    // unwind never re-enters the refusal path.
                    self.pending_dll_main = !self.unwinding;
                }
                self.in_flight = call.args[0];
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
                    return self.release_resident_references(_teb, memory);
                }
                if let Some(modules) = self.catalog.get() {
                    for &base in &self.initialized {
                        modules
                            .set_dynamic_phase(base, crate::services::modules::ModulePhase::Ready);
                    }
                    for &base in self
                        .bases
                        .iter()
                        .filter(|base| !self.initialized.contains(base))
                    {
                        modules
                            .set_dynamic_phase(base, crate::services::modules::ModulePhase::Ready);
                    }
                }
                Ok(CallbackStep::Return(self.handle))
            }
        }
    }
}

impl RuntimeLoadTask {
    fn mark_initialized(&mut self) {
        self.initialized.push(self.in_flight);
        if let Some(modules) = self.catalog.get() {
            modules.record_initialization(self.in_flight);
        }
    }

    fn release_resident_references(
        &mut self,
        teb: u64,
        memory: &mut GuestMemory,
    ) -> Result<CallbackStep, ExitReason> {
        while let Some(base) = self.resident_refs.pop() {
            if !self
                .catalog
                .get()
                .is_some_and(|modules| modules.release_dependency_reference(base))
            {
                continue;
            }
            let mut task = RuntimeUnloadTask::new(base, self.catalog.clone(), self.state.clone());
            match task.resume(0, teb, memory)? {
                CallbackStep::Return(_) => continue,
                CallbackStep::Call { entry, args } => {
                    self.failure_unload = Some(task);
                    return Ok(CallbackStep::Call { entry, args });
                }
            }
        }
        self.state.set_last_error(teb, ERROR_DLL_INIT_FAILED);
        Ok(CallbackStep::Return(0))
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
    pub state: std::sync::Arc<crate::services::ServicesState>,
    /// Pending direct references released by unloaded consumers. Every edge
    /// is dropped once, and a provider releases its own edges only after its
    /// final reference has gone and its detach sequence is complete.
    pub cascade: Vec<u64>,
}

impl RuntimeUnloadTask {
    pub(crate) fn new(
        base: u64,
        catalog: crate::services::modules::ModuleCatalog,
        state: std::sync::Arc<crate::services::ServicesState>,
    ) -> Self {
        if let Some(modules) = catalog.get() {
            modules.set_dynamic_phase(base, crate::services::modules::ModulePhase::Unloading);
        }
        let calls = detach_calls(&catalog, base);
        let cascade = catalog
            .get()
            .map(|modules| modules.batch_members(base))
            .unwrap_or_default();
        Self {
            calls,
            base,
            catalog,
            state,
            cascade,
        }
    }
}

fn detach_calls(
    catalog: &crate::services::modules::ModuleCatalog,
    base: u64,
) -> VecDeque<InitializerCall> {
    detach_calls_with_reserved(catalog, base, 0)
}

fn detach_calls_with_reserved(
    catalog: &crate::services::modules::ModuleCatalog,
    base: u64,
    dll_main_reserved: u64,
) -> VecDeque<InitializerCall> {
    catalog
        .get()
        .and_then(|modules| modules.detach_init(base))
        .map(|init| notification_calls_with_reserved(base, 0, &init, dll_main_reserved))
        .unwrap_or_default()
}

pub(crate) fn notification_calls(
    base: u64,
    reason: u64,
    init: &crate::services::modules::DetachInit,
) -> VecDeque<InitializerCall> {
    notification_calls_with_reserved(base, reason, init, 0)
}

fn notification_calls_with_reserved(
    base: u64,
    reason: u64,
    init: &crate::services::modules::DetachInit,
    dll_main_reserved: u64,
) -> VecDeque<InitializerCall> {
    let mut calls = VecDeque::new();
    for &entry in &init.tls_callbacks {
        calls.push_back(InitializerCall {
            entry,
            args: [base, reason, 0, 0],
            dll_main: false,
        });
    }
    if init.dll_main != 0 {
        calls.push_back(InitializerCall {
            entry: init.dll_main,
            args: [base, reason, dll_main_reserved, 0],
            dll_main: true,
        });
    }
    calls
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
            self.state.remove_static_tls_templates_for(self.base);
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
                let Some(modules) = self.catalog.get() else {
                    continue;
                };
                if !modules.release_dependency_reference(member) {
                    continue;
                }
                self.base = member;
                modules.set_dynamic_phase(member, crate::services::modules::ModulePhase::Unloading);
                self.calls = detach_calls(&self.catalog, member);
                // The member now owns the active detach. Only after it
                // finishes will its own outgoing references be released.
                self.cascade.extend(modules.batch_members(member));
                break;
            }
        }
    }
}

/// Release the complete runtime ownership set without consulting individual
/// reference counts. A process cannot retain a DLL through a pin after exit.
pub(crate) fn release_process_modules(
    catalog: &crate::services::modules::ModuleCatalog,
    state: &crate::services::ServicesState,
    memory: &mut GuestMemory,
) {
    // No callback from the terminated process can ever resume. Drop saved
    // tasks as well as their image ownership, including a nested load task.
    memory.callback_frames.clear();
    if let Some(modules) = catalog.get() {
        modules.release_process_data_mappings(memory);
        for base in modules.runtime_bases() {
            state.remove_static_tls_templates_for(base);
            modules.clean_references(base);
            modules.remove_dynamic(base);
            memory.release_module_image(base);
        }
    }
}

/// A normal process exit performs every completed runtime module's detach
/// sequence before closing service state. All images remain mapped for the
/// duration because detach code may still call another initialized module.
pub(crate) struct RuntimeProcessExitTask {
    calls: VecDeque<InitializerCall>,
    catalog: crate::services::modules::ModuleCatalog,
    state: std::sync::Arc<crate::services::ServicesState>,
    status: u32,
}

impl RuntimeProcessExitTask {
    pub(crate) fn new(
        catalog: crate::services::modules::ModuleCatalog,
        state: std::sync::Arc<crate::services::ServicesState>,
        status: u32,
    ) -> Self {
        let mut calls = VecDeque::new();
        if let Some(modules) = catalog.get() {
            for base in modules.process_detach_order() {
                // DllMain's reserved pointer is nonnull for process
                // termination. It is an opaque token, never dereferenced.
                calls.extend(detach_calls_with_reserved(&catalog, base, 1));
            }
        }
        Self {
            calls,
            catalog,
            state,
            status,
        }
    }
}

impl CallbackTask for RuntimeProcessExitTask {
    fn resume(
        &mut self,
        _result: u64,
        teb: u64,
        memory: &mut GuestMemory,
    ) -> Result<CallbackStep, ExitReason> {
        if let Some(call) = self.calls.pop_front() {
            return Ok(CallbackStep::Call {
                entry: call.entry,
                args: call.args,
            });
        }
        release_process_modules(&self.catalog, &self.state, memory);
        self.state.signal_process_shutdown_caller(teb, self.status);
        Err(ExitReason::ProcessExit(
            self.state.exit_process(self.status),
        ))
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn wave79_standard_services_provider_selection() {
        let name = "xenora_fixture.dll";

        for image_selected in [false, true] {
            let mut registry = if image_selected {
                ImportRegistry::with_image_providers(&[name]).unwrap()
            } else {
                ImportRegistry::new()
            };

            register_standard_services(
                &mut registry,
                Arc::new(ServicesState::new(Arc::new(MockClock::new(0)))),
            );

            for symbol in [
                "CreateGraphicsDevice",
                "SubmitGuestDraw",
                "SubmitFixtureTask",
                "OpenFixturePlatform",
                "GetFixtureApplicationId",
            ] {
                assert_eq!(
                    registry.has_binding(name, symbol),
                    !image_selected,
                    "unexpected provider for {symbol}"
                );
            }

            // Essential system services remain unaffected.
            for symbol in [
                "LoadLibraryExW",
                "GetProcAddress",
                "FreeLibrary",
                "ExitProcess",
                "GetCurrentThreadId",
            ] {
                assert!(
                    registry.has_binding("kernel32.dll", symbol),
                    "lost essential service {symbol}"
                );
            }

            let keys = RuntimeServiceKeys::capture(&registry);

            assert_eq!(keys.owns_module(name), !image_selected);

            let mut store = ProvisionedModuleStore::new();

            let admission =
                store.insert_system_fixture(name, fixture_bytes("xenora_loadlib.dll"), &registry);

            if !image_selected {
                assert!(admission.is_err());
                assert!(store.is_empty());
                continue;
            }

            admission.expect("selected image admission");

            assert!(store.is_system_fixture(name));
            assert_eq!(store.len(), 1);

            let catalog = registry.module_catalog.clone();
            let modules = catalog.get().unwrap();

            let mut memory = GuestMemory::new();

            memory
                .map_region(0x30000, 0x1000, MemoryPermissions::READ_WRITE)
                .unwrap();

            let prepared = prepare_runtime_module_load(
                &store,
                name,
                &keys,
                modules,
                0x30000,
                &[],
                &mut memory,
            )
            .expect("selected image preparation");

            assert_ne!(prepared.root_handle, 0);
        }
    }

    #[test]
    fn wave79_provider_selection_is_registry_local() {
        let name = "xenora_fixture.dll";

        let mut image_registry = ImportRegistry::with_image_providers(&[name]).unwrap();

        let mut host_registry = ImportRegistry::new();

        register_standard_services(
            &mut image_registry,
            Arc::new(ServicesState::new(Arc::new(MockClock::new(0)))),
        );

        register_standard_services(
            &mut host_registry,
            Arc::new(ServicesState::new(Arc::new(MockClock::new(0)))),
        );

        assert!(!image_registry.has_binding(name, "OpenFixturePlatform"));

        assert!(host_registry.has_binding(name, "OpenFixturePlatform"));
    }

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
    fn process_detach_keeps_images_until_the_last_callback_then_reclaims_tls() {
        let (catalog, state, mut memory, root, dep) = unload_fixture();
        let modules = catalog.get().unwrap();
        let array = memory
            .map_thread_region(0x30000, 4096, MemoryPermissions::READ_WRITE)
            .unwrap();
        let storage = memory
            .map_thread_region(0x40000, 8, MemoryPermissions::READ_WRITE)
            .unwrap();
        memory.write_u64(array + 8, storage).unwrap();
        memory.record_runtime_tls_slot(dep, array, 1, Some(storage));
        let template = crate::module_tls::StaticTlsTemplate {
            tls_index: 1,
            template_start: dep,
            template_len: 4,
            total_size: 8,
            owner_base: dep,
        };
        state.append_static_tls_templates(vec![template]);
        let unrelated_template = crate::module_tls::StaticTlsTemplate {
            owner_base: 0,
            tls_index: 0,
            ..template
        };
        state.append_static_tls_templates(vec![unrelated_template]);
        assert!(modules.increment_count(dep));
        assert_eq!(state.reserve_process_shutdown(41), (41, true));
        let mut task = RuntimeProcessExitTask::new(catalog.clone(), state.clone(), 41);
        for base in [root, dep] {
            match task.resume(0, 0, &mut memory).unwrap() {
                CallbackStep::Call { entry, args } => {
                    assert_eq!(entry, base + 0x100);
                    assert_eq!(args, [base, 0, 1, 0]);
                }
                CallbackStep::Return(_) => panic!("normal exit returned"),
            }
            assert_eq!(memory.read_u64(root), Ok(0));
            assert_eq!(memory.read_u64(dep), Ok(0));
            assert_eq!(memory.read_u64(array + 8), Ok(storage));
            assert_eq!(state.exit_status(), None);
        }
        assert!(matches!(
            task.resume(0, 0, &mut memory),
            Err(ExitReason::ProcessExit(41))
        ));
        assert_eq!(state.exit_process(42), 41);
        assert!(modules.runtime_bases().is_empty());
        assert!(memory.read_u64(root).is_err());
        assert!(memory.read_u64(dep).is_err());
        assert!(memory.read_u64(storage).is_err());
        assert_eq!(memory.read_u64(array + 8), Ok(0));
        assert!(!memory.runtime_tls_index_in_use(1));
        assert_eq!(state.static_tls_templates(), vec![unrelated_template]);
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
            state: state.clone(),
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
            state: state.clone(),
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

    #[test]
    fn retained_intermediate_module_keeps_its_own_dependency() {
        use crate::services::modules::{DetachInit, DynamicModuleRegistration};
        let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
        let mut registry = ImportRegistry::new();
        register_standard_services(&mut registry, state.clone());
        let catalog = registry.module_catalog.clone();
        let modules = catalog.get().unwrap();
        let mut memory = GuestMemory::new();
        let leaf = 0x180_0000_0000;
        let middle = leaf + 0x10000;
        let root = middle + 0x10000;
        for (name, base, dependencies) in [
            ("leaf.dll", leaf, vec![]),
            ("middle.dll", middle, vec![leaf]),
            ("root.dll", root, vec![middle]),
        ] {
            memory
                .map_region(base, 0x1000, MemoryPermissions::READ_WRITE)
                .unwrap();
            memory
                .reserve_module_image_span(base, base + 0x1000)
                .unwrap();
            catalog
                .register_dynamic_module(DynamicModuleRegistration {
                    name: name.into(),
                    base,
                    size: 0x1000,
                    exports: None,
                    detach: Some(DetachInit {
                        tls_callbacks: vec![],
                        dll_main: base + 0x100,
                    }),
                    batch_members: dependencies,
                })
                .unwrap();
        }
        // The middle module also has an explicit LoadLibrary reference.
        assert!(modules.increment_count(middle));
        let mut task = RuntimeUnloadTask::new(root, catalog.clone(), state.clone());
        assert_eq!(drive_unload(&mut task, &mut memory), 1);
        assert!(!modules.is_dynamic_module(root));
        assert!(modules.is_dynamic_module(middle));
        assert!(modules.is_dynamic_module(leaf));
        assert!(memory.read_u64(leaf).is_ok());
        assert!(modules.release_dependency_reference(middle));
        let mut task = RuntimeUnloadTask::new(middle, catalog.clone(), state);
        assert_eq!(drive_unload(&mut task, &mut memory), 1);
        assert!(!modules.is_dynamic_module(middle));
        assert!(!modules.is_dynamic_module(leaf));
        assert!(memory.read_u64(leaf).is_err());
    }

    #[test]
    fn cyclic_load_with_resident_member_refuses_before_mapping() {
        use crate::services::modules::DynamicModuleRegistration;
        let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
        let mut registry = ImportRegistry::new();
        register_standard_services(&mut registry, state);
        let mut store = ProvisionedModuleStore::new();
        let directory =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/pe/cycle");
        for name in ["xenora_cycle_a.dll", "xenora_cycle_b.dll"] {
            store
                .insert(
                    name,
                    std::fs::read(directory.join(name)).unwrap(),
                    &registry,
                )
                .unwrap();
        }
        let keys = RuntimeServiceKeys::capture(&registry);
        let catalog = registry.module_catalog.clone();
        let modules = catalog.get().unwrap();
        let mut memory = GuestMemory::new();
        memory
            .map_region(0x30000, 0x1000, MemoryPermissions::READ_WRITE)
            .unwrap();
        let base = 0x180_0000_0000;
        memory
            .map_region(base, 0x1000, MemoryPermissions::READ_WRITE)
            .unwrap();
        memory.write_u64(base, 0x1234).unwrap();
        catalog
            .register_dynamic_module(DynamicModuleRegistration {
                name: "xenora_cycle_b.dll".into(),
                base,
                size: 0x1000,
                exports: None,
                detach: None,
                batch_members: Vec::new(),
            })
            .unwrap();
        let before = memory.occupied_intervals();
        assert!(matches!(
            prepare_runtime_module_load(&store, "xenora_cycle_a.dll", &keys, modules, 0x30000, &[], &mut memory),
            Err(RuntimeLoadError::SharedCycle { name }) if name == "xenora_cycle_b.dll"
        ));
        assert_eq!(memory.occupied_intervals(), before);
        assert_eq!(memory.read_u64(base).unwrap(), 0x1234);
        assert!(
            modules
                .handle_for_normalized("xenora_cycle_a.dll")
                .is_none()
        );
        assert_eq!(
            modules.handle_for_normalized("xenora_cycle_b.dll"),
            Some(base)
        );
        assert!(
            modules.release_dependency_reference(base),
            "the refusal acquired no reference"
        );
    }

    /// Two modules prepared into one address space while both stay loaded:
    /// the second layout must plan around the first module's retained span
    /// even though its committed headers and sections lie inside it.

    #[test]
    fn wave78_selected_image_prepares_without_host_collision() {
        let name = "xenora_provider_test.dll";

        let mut registry = ImportRegistry::with_image_providers(&[name]).unwrap();

        register_standard_services(
            &mut registry,
            Arc::new(ServicesState::new(Arc::new(MockClock::new(0)))),
        );

        let mut store = ProvisionedModuleStore::new();

        store
            .insert_system_fixture(name, fixture_bytes("xenora_loadlib.dll"), &registry)
            .unwrap();

        let keys = RuntimeServiceKeys::capture(&registry);
        assert!(!keys.owns_module(name));

        let catalog = registry.module_catalog.clone();
        let modules = catalog.get().unwrap();

        let mut memory = GuestMemory::new();

        memory
            .map_region(0x30000, 0x1000, MemoryPermissions::READ_WRITE)
            .unwrap();

        let result =
            prepare_runtime_module_load(&store, name, &keys, modules, 0x30000, &[], &mut memory)
                .expect("selected image must prepare");

        assert_ne!(result.root_handle, 0);
    }

    #[test]
    fn wave77_active_registry_owns_module() {
        let mut registry = ImportRegistry::new();

        registry.register("xenora_owner_test.dll", "OwnerProbe", |_, _, _| Ok(77));

        let keys = RuntimeServiceKeys::capture(&registry);

        assert!(keys.owns_module("xenora_owner_test.dll"));
        assert!(keys.owns_module("XENORA_OWNER_TEST.DLL"));
        assert!(!keys.owns_module("different.dll"));
    }

    #[test]
    fn wave77_collision_rejected_before_memory_mutation() {
        // Admit the fixture using a registry that does not own its name.
        let admission = ImportRegistry::new();
        let mut store = ProvisionedModuleStore::new();

        store
            .insert_system_fixture(
                "xenora_owner_test.dll",
                fixture_bytes("xenora_loadlib.dll"),
                &admission,
            )
            .unwrap();

        // Execute using a different registry that owns the same identity.
        let mut registry = ImportRegistry::new();

        registry.register("xenora_owner_test.dll", "OwnerProbe", |_, _, _| Ok(77));

        register_standard_services(
            &mut registry,
            Arc::new(ServicesState::new(Arc::new(MockClock::new(0)))),
        );

        let keys = RuntimeServiceKeys::capture(&registry);
        let catalog = registry.module_catalog.clone();
        let modules = catalog.get().unwrap();

        let mut memory = GuestMemory::new();

        memory
            .map_region(0x30000, 0x1000, MemoryPermissions::READ_WRITE)
            .unwrap();

        memory.write_u64(0x30000, 0x123456789abcdef0).unwrap();

        let before = memory.occupied_intervals();

        let result = prepare_runtime_module_load(
            &store,
            "XENORA_OWNER_TEST.DLL",
            &keys,
            modules,
            0x30000,
            &[],
            &mut memory,
        );

        assert!(matches!(result, Err(RuntimeLoadError::Registration { .. })));

        assert_eq!(memory.occupied_intervals(), before);

        assert_eq!(memory.read_u64(0x30000).unwrap(), 0x123456789abcdef0,);
    }

    #[test]
    fn wave77_distinct_module_remains_admissible() {
        let mut registry = ImportRegistry::new();

        register_standard_services(
            &mut registry,
            Arc::new(ServicesState::new(Arc::new(MockClock::new(0)))),
        );

        let mut store = ProvisionedModuleStore::new();

        store
            .insert_system_fixture(
                "xenora_distinct_test.dll",
                fixture_bytes("xenora_loadlib.dll"),
                &registry,
            )
            .unwrap();

        let keys = RuntimeServiceKeys::capture(&registry);
        let catalog = registry.module_catalog.clone();
        let modules = catalog.get().unwrap();

        let mut memory = GuestMemory::new();

        memory
            .map_region(0x30000, 0x1000, MemoryPermissions::READ_WRITE)
            .unwrap();

        let prepared = prepare_runtime_module_load(
            &store,
            "xenora_distinct_test.dll",
            &keys,
            modules,
            0x30000,
            &[],
            &mut memory,
        )
        .expect("distinct fixture must prepare");

        assert_ne!(prepared.root_handle, 0);
    }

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
        check_refused_attach(0);
    }

    #[test]
    fn phoenix_xvii_batch04_attach_false_ignores_upper_rax_bits() {
        check_refused_attach(1u64 << 32);
    }

    fn check_refused_attach(initial_result: u64) {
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
            resident_refs: Vec::new(),
            failure_unload: None,
            initialized: vec![dep, mid],
            in_flight: root,
            unwinding: false,
            tls_templates,
        };
        // The refusing module receives PROCESS_DETACH, then its previously
        // initialized dependencies detach in reverse order.
        use crate::imports::CallbackTask;

        let mut sequence = Vec::new();
        let mut result = initial_result;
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
            vec![
                root + 0x100,
                root + 0x200,
                mid + 0x100,
                mid + 0x200,
                dep + 0x100,
                dep + 0x200,
            ],
            "refusing root detaches first; mid detaches fully before dep"
        );
        // The teardown unwound everything: no catalog entry resolves, the
        // image memory is gone, and reference traces left nothing behind.
        for base in [dep, mid, root] {
            assert!(modules.detach_init(base).is_none(), "catalog {base:x}");
            assert!(memory.read_u64(base).is_err(), "memory {base:x}");
        }
    }
}

#[cfg(test)]
mod phoenix_runtime_data_rollback {
    use crate::memory::GuestMemory;
    #[test]
    fn snapshot_rollback_restores_locale_cell_allocation_state() {
        let mut memory=GuestMemory::new();
        let before=memory.clone();
        let first=memory.phoenix_locale_id_cell(0).unwrap();
        memory.write_u64(first,99).unwrap();
        memory=before;
        assert!(memory.read_u64(first).is_err());
        let new=memory.phoenix_locale_id_cell(0).unwrap();
        assert_eq!(memory.read_u64(new).unwrap(),0);
        assert_eq!(memory.phoenix_locale_id_cell(0).unwrap(),new);
        assert_ne!(memory.phoenix_locale_id_cell(1).unwrap(),new);
    }
}
