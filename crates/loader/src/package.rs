// SPDX-License-Identifier: GPL-3.0-or-later

//! End-to-end startup for an explicit, independently supplied PE32+ package.
//!
//! This layer composes the existing module primitives; it does not replace
//! them. One call parses the package dependency graph, plans and maps every
//! image, applies base relocations, registers exception directories, binds
//! both in-package and host-service imports, prepares TLS, and runs module
//! initialization in dependency order before the entry point.
//!
//! The package is explicit: every supplied image is loaded. Module references
//! are never turned into host paths, and no host library is loaded. An import
//! that neither the package graph nor the service registry can resolve is a
//! startup failure; it is never skipped or bound to a fake address.
//!
//! Initialization follows the static provider-before-consumer order. Circular
//! components and incomplete import/export inspection are refused because
//! neither gives a defensible initialization order. TLS callbacks and
//! `DllMain(DLL_PROCESS_ATTACH)` run per module, then the entry image's process
//! entry. After the process ends, `DLL_PROCESS_DETACH` and detach TLS callbacks
//! run in reverse order and are reported separately from the process outcome.

use std::collections::BTreeSet;
use std::fmt;
use std::sync::Arc;

use crate::cpu::{CpuState, ExecutionResult, ExitReason, Register};
use crate::dbt::{DbtEngine, DbtMetrics};
use crate::import_table::ImportName;
use crate::imports::{ImportRegistry, ServiceDescriptor, ServiceStatus};
use crate::memory::{GuestMemory, MemoryError, MemoryPermissions};
use crate::module_binding::{BindingOutcome, ModuleBindingPlan, UnresolvedBindingReason};
use crate::module_exceptions::{
    ModuleExceptionError, ModuleExceptionReport, register_module_exception_directories,
};
use crate::module_graph::{
    ExportKey, ForwarderStep, ModuleGraph, ModuleGraphError, PackageModule, UnresolvedImportReason,
};
use crate::module_iat::{ModuleIatError, ModuleIatReport, bind_module_iat};
use crate::module_init::{
    ModuleInitializationComponent, ModuleInitializationEntry, ModuleInitializationError,
    ModuleInitializationMetadata, ModuleInitializationPlan, plan_module_initialization,
};
use crate::module_layout::{
    AddressInterval, ImageLayoutFailure, ModuleImageDescriptor, ModuleLayoutArena,
    ModuleLayoutError, ModuleLayoutPlan,
};
use crate::module_memory::{
    ExplicitModuleImage, ModuleMemoryError, ModuleRelocationError, ModuleReservation,
    map_module_batch_without_snapshot, relocate_module_batch_without_snapshot,
};
use crate::module_tls::{ModuleTlsError, ModuleTlsReport, prepare_module_tls};
use crate::pe::{ParsedPe, PeError};
use crate::reloc::RelocationReport;
use crate::services::ServicesState;
use crate::startup::{STACK_SIZE, layout_regions, map_teb};
use crate::tls::{TlsError, execute_tls_callbacks_with_reason};

/// Bytes reserved below the initial stack pointer for the return address and
/// the 32-byte Win64 home area.
const CALL_FRAME: u64 = 40;
/// Guest page that holds the loader's return sentinels.
const RETURN_SENTINEL_PAGE_SIZE: usize = 0x1000;
/// Per-module initialization work is bounded so a hostile `DllMain` cannot run
/// forever. The entry point keeps the caller's own budget.
const INITIALIZATION_STEP_BUDGET: usize = 1_000_000;
/// Most initialization steps run between budget checks.
const INITIALIZATION_SLICE: usize = 100_000;
/// `DLL_PROCESS_ATTACH`.
const DLL_PROCESS_ATTACH: u64 = 1;
/// `DLL_PROCESS_DETACH`.
const DLL_PROCESS_DETACH: u64 = 0;

/// Whether a `DllMain` result is FALSE. `DllMain` returns a 32-bit BOOL and
/// the upper RAX bits are unspecified, so only the low 32 bits decide: a
/// FALSE in EAX with garbage above it is still a refused attach, and a
/// TRUE in EAX with garbage above it is still a successful one. Mirrors
/// the runtime-load path (`module_runtime_parts::load_task`).
fn dllmain_returned_false(returned: u64) -> bool {
    returned as u32 == 0
}

/// Guest address ranges reserved by the package harness.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PackageStartupLayout {
    /// Address range in which the loader may place images.
    pub arena: ModuleLayoutArena,
    /// End of the initial thread stack. Must be 16-byte aligned.
    pub stack_top: u64,
    /// Base of the thread's TLS slot array. The TEB is placed above it.
    pub thread_tls_base: u64,
}

/// Boundary of the root executable's entry attempt in a package run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PackageEntryEvent {
    /// Initialization succeeded and the loader is about to enter the root EXE.
    Entering {
        image_index: usize,
        address: u64,
        main_teb: u64,
    },
    /// The attempt ended. Package detach callbacks have yet to run.
    Leaving,
}

/// What happened to one imported symbol.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ImportDisposition {
    /// An export of another image in this explicit package.
    Package {
        provider_index: usize,
        provider: String,
        export: ExportKey,
        target_address: u64,
    },
    /// A host service registered in the import registry.
    Service {
        module: String,
        symbol: String,
        status: ServiceStatus,
        data: bool,
        address: u64,
    },
    /// No honest binding exists. Startup refuses the package.
    Unresolved(ImportFailure),
}

/// Why an import has no binding.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ImportFailure {
    /// No package image and no service module has this identity.
    MissingModule { module: String },
    /// The module is known, but it exports no such name or ordinal.
    MissingExport { module: String, symbol: String },
    /// The reference is an API-set contract with no registered alias.
    ApiSetUnresolved { contract: String },
    /// The reference or its export data uses a feature this loader refuses.
    UnsupportedAbi { detail: String },
    /// The dependency graph is cyclic, too deep, or otherwise invalid.
    InvalidDependencyGraph { detail: String },
    /// Import or export inspection did not complete.
    InspectionIncomplete { detail: String },
    /// The only binding is an explicit stub.
    StubService { module: String, symbol: String },
}

impl fmt::Display for ImportFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingModule { module } => write!(f, "module {module:?} is not present"),
            Self::MissingExport { module, symbol } => {
                write!(f, "module {module:?} has no export {symbol:?}")
            }
            Self::ApiSetUnresolved { contract } => {
                write!(f, "API-set contract {contract:?} has no registered alias")
            }
            Self::UnsupportedAbi { detail } => write!(f, "unsupported ABI: {detail}"),
            Self::InvalidDependencyGraph { detail } => {
                write!(f, "invalid dependency graph: {detail}")
            }
            Self::InspectionIncomplete { detail } => {
                write!(f, "import inspection incomplete: {detail}")
            }
            Self::StubService { module, symbol } => {
                write!(f, "service {module}!{symbol} is an explicit stub")
            }
        }
    }
}

/// One imported symbol and its disposition.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImportDiagnostic {
    pub image_index: usize,
    pub file_name: String,
    pub requested_module: String,
    pub symbol: ImportName,
    pub iat_rva: u32,
    pub disposition: ImportDisposition,
}

impl ImportDiagnostic {
    /// Whether the import was bound to a real package export or service.
    pub fn is_resolved(&self) -> bool {
        !matches!(self.disposition, ImportDisposition::Unresolved(_))
    }
}

/// Static and runtime facts about one package image.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModuleDiagnostic {
    pub index: usize,
    pub file_name: String,
    pub base: u64,
    pub size_of_image: u32,
    pub is_dll: bool,
    pub entry: ModuleInitializationEntry,
    pub tls_index: Option<u32>,
    pub dependencies: Vec<usize>,
    pub imports: usize,
    pub resolved_imports: usize,
}

/// One executed initialization or shutdown callback.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InitializationPhase {
    TlsCallback { callback_index: usize },
    DllMain,
    ProcessEntry,
    DllDetach,
    TlsDetach { callback_index: usize },
}

/// How one callback ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InitializationOutcome {
    /// The callback returned; the value is its RAX.
    Returned(u64),
    /// The callback completed and its return value is not meaningful here.
    Completed,
    /// `DllMain` returned zero, which is a failed attach.
    ReturnedZero,
    /// The guest ended its process during the callback.
    ProcessExit(u32),
    /// The callback stopped for a reason the loader cannot continue through.
    Fault(ExitReason),
}

/// One initialization record, in execution order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InitializationRecord {
    pub image_index: usize,
    pub file_name: String,
    pub phase: InitializationPhase,
    pub address: u64,
    pub steps: usize,
    pub outcome: InitializationOutcome,
}

/// Structured startup evidence. It is present on success and on every
/// diagnostic startup failure, so a caller can report more than the first bad
/// import.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct StartupDiagnostics {
    pub modules: Vec<ModuleDiagnostic>,
    pub imports: Vec<ImportDiagnostic>,
    pub initialization: Vec<InitializationRecord>,
    pub shutdown: Vec<InitializationRecord>,
}

impl StartupDiagnostics {
    /// Imports with no honest binding.
    pub fn unresolved_imports(&self) -> impl Iterator<Item = &ImportDiagnostic> {
        self.imports.iter().filter(|import| !import.is_resolved())
    }

    /// Count of imports by failure category, for a compact report.
    pub fn failure_counts(&self) -> Vec<(&'static str, usize)> {
        let mut missing_modules = 0;
        let mut missing_exports = 0;
        let mut api_sets = 0;
        let mut unsupported = 0;
        let mut graphs = 0;
        let mut incomplete = 0;
        let mut stubs = 0;
        for import in self.unresolved_imports() {
            match import.disposition {
                ImportDisposition::Unresolved(ImportFailure::MissingModule { .. }) => {
                    missing_modules += 1
                }
                ImportDisposition::Unresolved(ImportFailure::MissingExport { .. }) => {
                    missing_exports += 1
                }
                ImportDisposition::Unresolved(ImportFailure::ApiSetUnresolved { .. }) => {
                    api_sets += 1
                }
                ImportDisposition::Unresolved(ImportFailure::UnsupportedAbi { .. }) => {
                    unsupported += 1
                }
                ImportDisposition::Unresolved(ImportFailure::InvalidDependencyGraph { .. }) => {
                    graphs += 1
                }
                ImportDisposition::Unresolved(ImportFailure::InspectionIncomplete { .. }) => {
                    incomplete += 1
                }
                ImportDisposition::Unresolved(ImportFailure::StubService { .. }) => stubs += 1,
                ImportDisposition::Package { .. } | ImportDisposition::Service { .. } => {}
            }
        }
        vec![
            ("missing-module", missing_modules),
            ("missing-export", missing_exports),
            ("api-set", api_sets),
            ("unsupported-abi", unsupported),
            ("invalid-graph", graphs),
            ("inspection-incomplete", incomplete),
            ("stub", stubs),
        ]
    }
}

/// Successful package startup.
#[derive(Debug)]
pub struct PackageStartupResult {
    pub graph: ModuleGraph,
    pub reservations: Vec<ModuleReservation>,
    pub relocations: Vec<RelocationReport>,
    pub exceptions: Vec<ModuleExceptionReport>,
    pub tls: Vec<ModuleTlsReport>,
    pub imports: ModuleIatReport,
    pub diagnostics: StartupDiagnostics,
    pub execution: ExecutionResult,
    pub dbt_metrics: DbtMetrics,
}

/// Why package startup stopped.
#[derive(Debug)]
pub enum PackageStartupError {
    InvalidLayout(String),
    Graph(ModuleGraphError),
    Pe(PeError),
    Layout(ModuleLayoutError),
    ImageNotPlaced {
        image_index: usize,
        reason: ImageLayoutFailure,
    },
    Map(ModuleMemoryError),
    Relocate(ModuleRelocationError),
    Exceptions(ModuleExceptionError),
    Bind(ModuleIatError),
    Tls(ModuleTlsError),
    InitializationPlan(ModuleInitializationError),
    InvalidDependencyGraph(String),
    /// Every import was inspected. At least one has no binding.
    UnresolvedImports(Box<StartupDiagnostics>),
    ImportBinding {
        detail: String,
        diagnostics: Box<StartupDiagnostics>,
    },
    Initialization {
        detail: String,
        diagnostics: Box<StartupDiagnostics>,
    },
    Entry(String),
    Jit(crate::jit::JitError),
    Memory(MemoryError),
}

impl fmt::Display for PackageStartupError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidLayout(detail) => write!(f, "invalid package layout: {detail}"),
            Self::Graph(error) => write!(f, "module graph rejected: {error}"),
            Self::Pe(error) => write!(f, "image parse failed: {error}"),
            Self::Layout(error) => write!(f, "module layout rejected: {error}"),
            Self::ImageNotPlaced {
                image_index,
                reason,
            } => write!(f, "image {image_index} was not placed: {reason}"),
            Self::Map(error) => write!(f, "module mapping failed: {error}"),
            Self::Relocate(error) => write!(f, "module relocation failed: {error}"),
            Self::Exceptions(error) => write!(f, "exception registration failed: {error}"),
            Self::Bind(error) => write!(f, "import binding failed: {error}"),
            Self::Tls(error) => write!(f, "TLS preparation failed: {error}"),
            Self::InitializationPlan(error) => {
                write!(f, "initialization planning failed: {error}")
            }
            Self::InvalidDependencyGraph(detail) => {
                write!(f, "package cannot be initialized: {detail}")
            }
            Self::UnresolvedImports(diagnostics) => {
                let counts = diagnostics
                    .failure_counts()
                    .into_iter()
                    .filter(|(_, count)| *count != 0)
                    .map(|(name, count)| format!("{name}={count}"))
                    .collect::<Vec<_>>()
                    .join(", ");
                write!(
                    f,
                    "{} required imports are unresolved ({counts})",
                    diagnostics.unresolved_imports().count()
                )?;
                for import in diagnostics.unresolved_imports().take(64) {
                    let failure = match &import.disposition {
                        ImportDisposition::Unresolved(failure) => failure.to_string(),
                        _ => String::new(),
                    };
                    write!(
                        f,
                        "\n  {} imports {}!{}: {failure}",
                        import.file_name, import.requested_module, import.symbol
                    )?;
                }
                Ok(())
            }
            Self::ImportBinding { detail, .. } => write!(f, "import binding failed: {detail}"),
            Self::Initialization { detail, .. } => {
                write!(f, "module initialization failed: {detail}")
            }
            Self::Entry(detail) => write!(f, "entry point failed: {detail}"),
            Self::Jit(error) => write!(f, "JIT allocation failed: {error}"),
            Self::Memory(error) => write!(f, "guest memory error: {error}"),
        }
    }
}

impl std::error::Error for PackageStartupError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Graph(source) => Some(source),
            Self::Pe(source) => Some(source),
            Self::Layout(source) => Some(source),
            Self::ImageNotPlaced { reason, .. } => Some(reason),
            Self::Map(source) => Some(source),
            Self::Relocate(source) => Some(source),
            Self::Exceptions(source) => Some(source),
            Self::Bind(source) => Some(source),
            Self::Tls(source) => Some(source),
            Self::InitializationPlan(source) => Some(source),
            Self::Jit(source) => Some(source),
            Self::Memory(source) => Some(source),
            _ => None,
        }
    }
}

impl PackageStartupError {
    /// Structured evidence when the failure happened after import inspection.
    pub fn diagnostics(&self) -> Option<&StartupDiagnostics> {
        match self {
            Self::UnresolvedImports(diagnostics)
            | Self::ImportBinding { diagnostics, .. }
            | Self::Initialization { diagnostics, .. } => Some(diagnostics),
            _ => None,
        }
    }
}

/// Load and start an explicit package, then run `entry_image`'s entry point.
///
/// `scheduler` optionally attaches the deterministic cooperative scheduler to
/// the entry point. TLS callbacks and `DllMain` always run on the initial
/// thread before the scheduler attaches.
#[allow(clippy::too_many_arguments)]
pub fn run_package_startup(
    package: &[PackageModule<'_>],
    layout: PackageStartupLayout,
    entry_image: usize,
    imports: ImportRegistry,
    entry_budget: usize,
    scheduler: Option<(Arc<ServicesState>, usize)>,
) -> Result<PackageStartupResult, PackageStartupError> {
    run_package_startup_with_entry_observer(
        package,
        layout,
        entry_image,
        imports,
        entry_budget,
        scheduler,
        |_| {},
    )
}

/// Run a package while observing only the root executable's entry phase.
///
/// TLS callbacks and DLL attach complete before `Entering`. Refusal or exit
/// during initialization produces no entry events. Every entry attempt emits
/// `Leaving`, including a scheduler refusal, before any normal detach
/// callbacks. The actual main TEB is available in `Entering` because package
/// initializers and detach callbacks can use the same TEB as the executable.
pub fn run_package_startup_with_entry_observer(
    package: &[PackageModule<'_>],
    layout: PackageStartupLayout,
    entry_image: usize,
    mut imports: ImportRegistry,
    entry_budget: usize,
    scheduler: Option<(Arc<ServicesState>, usize)>,
    mut observe: impl FnMut(PackageEntryEvent),
) -> Result<PackageStartupResult, PackageStartupError> {
    if package.is_empty() {
        return Err(PackageStartupError::InvalidLayout(
            "the package has no images".to_owned(),
        ));
    }
    if entry_image >= package.len() {
        return Err(PackageStartupError::InvalidLayout(format!(
            "entry image index {entry_image} is outside the {}-image package",
            package.len()
        )));
    }
    if !layout.stack_top.is_multiple_of(16) {
        return Err(PackageStartupError::InvalidLayout(
            "the initial stack top must be 16-byte aligned".to_owned(),
        ));
    }
    let (stack_base, teb_base) = layout_regions(layout.stack_top, layout.thread_tls_base)
        .map_err(|error| PackageStartupError::InvalidLayout(error.to_string()))?;
    let stack_size = layout
        .stack_top
        .checked_sub(stack_base)
        .ok_or_else(|| PackageStartupError::InvalidLayout("stack underflow".to_owned()))?;
    if stack_size != STACK_SIZE as u64 {
        return Err(PackageStartupError::InvalidLayout(
            "stack size changed unexpectedly".to_owned(),
        ));
    }
    let teb_end = teb_base
        .checked_add(0x2000)
        .ok_or_else(|| PackageStartupError::InvalidLayout("TEB end overflow".to_owned()))?;
    let tls_array_end = layout
        .thread_tls_base
        .checked_add(crate::tls::TLS_ARRAY_SIZE as u64)
        .ok_or_else(|| PackageStartupError::InvalidLayout("TLS array end overflow".to_owned()))?;

    // Parse and connect the package before any address is planned.
    let graph = ModuleGraph::build(package).map_err(PackageStartupError::Graph)?;
    let parsed: Vec<ParsedPe> = package
        .iter()
        .map(|module| ParsedPe::parse(module.bytes))
        .collect::<Result<_, PeError>>()
        .map_err(PackageStartupError::Pe)?;
    let images: Vec<ExplicitModuleImage<'_>> = parsed
        .iter()
        .zip(package)
        .map(|(pe, module)| ExplicitModuleImage {
            pe,
            bytes: module.bytes,
        })
        .collect();

    let descriptors: Vec<ModuleImageDescriptor> = parsed
        .iter()
        .map(ModuleImageDescriptor::from_parsed_pe)
        .collect();
    let occupied = [
        AddressInterval::new(stack_base, layout.stack_top),
        AddressInterval::new(teb_base, teb_end),
        AddressInterval::new(layout.thread_tls_base, tls_array_end),
    ];
    let plan = ModuleLayoutPlan::build(layout.arena, &occupied, &descriptors)
        .map_err(PackageStartupError::Layout)?;
    for image in plan.images() {
        if let crate::module_layout::ImageLayoutOutcome::Failed(reason) = image.outcome {
            return Err(PackageStartupError::ImageNotPlaced {
                image_index: image.index,
                reason,
            });
        }
    }
    let bases = plan
        .base_addresses()
        .ok_or_else(|| PackageStartupError::InvalidLayout("a planned image has no base".into()))?;
    let module_trace = std::env::var_os("XENORA_MODULE_TRACE").is_some_and(|v| v == "1");
    if module_trace {
        eprintln!(
            "[module-layout] bases={bases:x?} arena={:#x}+{:#x} stack={stack_base:#x}..{stack_top:#x} teb={teb_base:#x}..{teb_end:#x} tls={:#x}..{tls_array_end:#x}",
            layout.arena.base,
            layout.arena.size,
            layout.thread_tls_base,
            stack_top = layout.stack_top
        );
    }

    // Inspect every import before any guest byte is written.
    let binding_plan = ModuleBindingPlan::build(&graph, &bases).map_err(|error| {
        PackageStartupError::InvalidLayout(format!("binding plan rejected: {error:?}"))
    })?;
    let known_service_modules: BTreeSet<String> = imports
        .iter_resolution_keys()
        .map(|(module, _, _)| module.to_ascii_lowercase())
        .collect();
    let mut diagnostics = StartupDiagnostics::default();
    diagnostics.imports.reserve(binding_plan.slots().len());
    // Each service binding remembers its slot position, which is also its
    // index in `diagnostics.imports` (one diagnostic per slot, in order), so
    // the later address fix-up is a direct index instead of a linear search.
    let mut service_bindings: Vec<(usize, ServiceBinding)> = Vec::new();
    let mut unresolved = 0usize;
    for (position, resolution) in binding_plan.slots().iter().enumerate() {
        let image_index = resolution.consumer.index;
        let slot_address = bases[image_index]
            .checked_add(u64::from(resolution.slot_rva))
            .ok_or_else(|| {
                PackageStartupError::InvalidLayout("IAT slot address overflow".to_owned())
            })?;
        let disposition = match &resolution.outcome {
            BindingOutcome::Resolved(resolved) => ImportDisposition::Package {
                provider_index: resolved.provider.index,
                provider: resolved.provider.file_name.clone(),
                export: resolved.export.clone(),
                target_address: resolved.target_address,
            },
            BindingOutcome::Unresolved(reason) => {
                // A package image that is present but lacks the export is a
                // packaging error, not a reason to bind a same-named host
                // service. Only a reference the package cannot provide at all
                // may fall back to the registry.
                let fallback = may_fall_back_to_service(reason);
                let resolved_service = if fallback {
                    resolve_service(
                        &imports,
                        resolution.requested_module.as_str(),
                        &resolution.requested_symbol,
                        &resolution.forwarder_chain,
                        slot_address,
                        resolution.slot_rva,
                    )
                } else {
                    Ok(None)
                };
                match resolved_service {
                    Ok(Some(mut service)) => {
                        service.image_index = image_index;
                        service_bindings.push((position, service.clone()));
                        ImportDisposition::Service {
                            module: service.module.clone(),
                            symbol: service.symbol.clone(),
                            status: service.status,
                            data: service.data,
                            address: 0,
                        }
                    }
                    Ok(None) => {
                        unresolved += 1;
                        ImportDisposition::Unresolved(classify_unresolved(
                            &graph,
                            image_index,
                            &resolution.requested_module,
                            &resolution.requested_symbol,
                            reason,
                            &known_service_modules,
                        ))
                    }
                    Err(failure) => {
                        unresolved += 1;
                        ImportDisposition::Unresolved(failure)
                    }
                }
            }
        };
        diagnostics.imports.push(ImportDiagnostic {
            image_index,
            file_name: graph.modules()[image_index].file_name.clone(),
            requested_module: resolution.requested_module.clone(),
            symbol: resolution.requested_symbol.clone(),
            iat_rva: resolution.slot_rva,
            disposition,
        });
    }

    if unresolved != 0 {
        diagnostics.modules =
            module_diagnostics(&graph, &bases, &plan, &diagnostics.imports, None, None);
        return Err(PackageStartupError::UnresolvedImports(Box::new(
            diagnostics,
        )));
    }

    let mut memory = GuestMemory::new();
    let reservations = map_module_batch_without_snapshot(&images, &plan, &mut memory)
        .map_err(PackageStartupError::Map)?;

    // The synthetic startup path records the main image for
    // GetModuleHandle(NULL)/FROM_ADDRESS lookups; the package path must do
    // the same from the entry reservation, or guest code that parses its
    // own PE header through a null handle dereferences zero.
    memory.main_image = Some(crate::memory::MainImage {
        base: reservations[entry_image].base,
        size: images[entry_image].pe.size_of_image,
        entry_point: reservations[entry_image].entry_point.unwrap_or(0),
    });
    if let Some((state, _)) = &scheduler {
        state.set_build_hash(crate::engagement::build_hash_hex(images[entry_image].bytes));
    }

    // Reserve the harness regions before any later step allocates guest
    // memory (relocation writes only, but service data bindings allocate
    // Virtual regions from the dynamic allocator, and TLS preparation
    // allocates module storage): stack, TEB, TLS array and the
    // return-sentinel page must already own their ranges, exactly as the
    // synthetic startup path reserves them before binding imports.
    if module_trace {
        eprintln!(
            "[module-layout] pre-harness teb_overlap={:?} tls_overlap={:?} regions={:?} reservations={reservations:?}",
            memory.first_region_overlap(teb_base, teb_end),
            memory.first_region_overlap(
                layout.thread_tls_base,
                layout.thread_tls_base + crate::tls::TLS_ARRAY_SIZE as u64
            ),
            memory.overlapping_region_summaries(layout.thread_tls_base, teb_end)
        );
    }
    // Windows commits stack guard pages on touch: guest _chkstk probes
    // read the TEB StackLimit and write down through the reserve below
    // it. Map a 16 MiB reserve under the 64 KiB committed stack and point
    // StackLimit at its base so probe writes land in mapped memory.
    const MAIN_STACK_RESERVE: u64 = 0x100_0000;
    let stack_reserve_base = stack_base - MAIN_STACK_RESERVE;
    memory
        .map_region(
            stack_reserve_base,
            (STACK_SIZE as u64 + MAIN_STACK_RESERVE) as usize,
            MemoryPermissions::READ_WRITE,
        )
        .map_err(PackageStartupError::Memory)?;
    memory
        .map_region(
            crate::imports::RETURN_SENTINEL_PAGE,
            RETURN_SENTINEL_PAGE_SIZE,
            MemoryPermissions::NO_ACCESS,
        )
        .map_err(PackageStartupError::Memory)?;
    map_teb(
        &mut memory,
        teb_base,
        layout.stack_top,
        layout.thread_tls_base,
        stack_reserve_base,
    )
    .map_err(PackageStartupError::Memory)?;
    memory
        .map_region(
            layout.thread_tls_base,
            crate::tls::TLS_ARRAY_SIZE,
            MemoryPermissions::READ_WRITE,
        )
        .map_err(PackageStartupError::Memory)?;
    let relocations = relocate_module_batch_without_snapshot(&images, &reservations, &mut memory)
        .map_err(PackageStartupError::Relocate)?;
    // Register real `BinkOpen` entry RIPs at the actual mapped base, not
    // only at the preferred base used at admission: the layout planner
    // may have fallen back to another base in the arena. The wider watched
    // set (per-frame exports plus the DLL entry point, RVAs derived from
    // this image's own table/header) registers in the DBT set only.
    for (index, node) in graph.modules().iter().enumerate() {
        if node
            .canonical_file_name
            .eq_ignore_ascii_case(crate::module_store::BINK_REAL_MODULE)
        {
            let (bink_exports, bink_open_rvas) =
                crate::module_store::bink_open_scan(node.exports.as_ref());
            crate::module_store::register_bink_open_watch_rips(
                reservations[index].base,
                &bink_open_rvas,
            );
            let watched_rvas = crate::module_store::bink_watch_rvas(
                node.exports.as_ref(),
                images[index].pe.entry_point_rva,
            );
            crate::module_store::register_bink_watch_rips(reservations[index].base, &watched_rvas);
            crate::module_store::log_bink_real_placed_once(
                reservations[index].base,
                &bink_exports,
                watched_rvas.len(),
            );
        }
    }
    let exceptions = register_module_exception_directories(&images, &reservations, &mut memory)
        .map_err(PackageStartupError::Exceptions)?;

    // Package slots and service slots share the image. The address space is
    // local to this call, so a failure drops every partial write.
    let iat = match bind_module_iat(&images, &reservations, &graph, &binding_plan, &mut memory) {
        Ok(report) => report,
        Err(error) => return Err(PackageStartupError::Bind(error)),
    };
    for (position, service) in &service_bindings {
        match imports.bind_slot(
            &service.module,
            &service.import_name,
            service.slot_address,
            &mut memory,
        ) {
            Ok(binding) => {
                if let Some(import) = diagnostics.imports.get_mut(*position)
                    && let ImportDisposition::Service { address, .. } = &mut import.disposition
                {
                    *address = binding.address();
                }
            }
            Err(error) => {
                // The address space is local to this call, so returning drops
                // every partial write with it.
                return Err(PackageStartupError::ImportBinding {
                    detail: error.to_string(),
                    diagnostics: Box::new(diagnostics),
                });
            }
        }
    }
    // Every plan slot must now be written exactly once, either by the package
    // binder or by a service binding.
    let written = iat.written_slot_count() + service_bindings.len();
    if written != binding_plan.slots().len() {
        return Err(PackageStartupError::ImportBinding {
            detail: format!(
                "{written} of {} import slots were written",
                binding_plan.slots().len()
            ),
            diagnostics: Box::new(diagnostics),
        });
    }

    let tls = prepare_module_tls(&images, &reservations, &mut memory, layout.thread_tls_base)
        .map_err(PackageStartupError::Tls)?;
    let mut package_cleanup = PackageCatalogCleanup {
        catalog: imports.module_catalog.clone(),
        state: scheduler.as_ref().map(|(state, _)| Arc::clone(state)),
        tls_bases: Vec::new(),
        registered_bases: Vec::new(),
        lease_owned: false,
    };
    if let Some((state, _)) = &scheduler {
        let owners: Vec<u64> = tls
            .iter()
            .map(|report| reservations[report.image_index].base)
            .collect();
        if !state.try_set_package_tls_templates(
            crate::module_tls::static_tls_templates_with_owners(&tls, &owners),
        ) {
            return Err(PackageStartupError::Entry(
                "package TLS state is already in use".into(),
            ));
        }
        package_cleanup.lease_owned = true;
        package_cleanup.tls_bases = owners;
    }
    diagnostics.modules = module_diagnostics(
        &graph,
        &bases,
        &plan,
        &diagnostics.imports,
        Some(&reservations),
        Some(&tls),
    );

    let init_plan = plan_module_initialization(package, &images, &graph, &reservations, Some(&tls))
        .map_err(PackageStartupError::InitializationPlan)?;
    let order = initialization_order(&init_plan)?;

    let mut engine = DbtEngine::new_hosted().map_err(PackageStartupError::Jit)?;
    engine.set_import_registry(imports);
    let mut cpu = CpuState::new(0, layout.stack_top);
    cpu.gs_base = teb_base;

    let mut process_exit = None;
    let mut attached: Vec<usize> = Vec::new();
    'initialize: for (order_index, metadata) in order.iter().enumerate() {
        if process_exit.is_some() {
            break;
        }
        let base = metadata_base(metadata, &reservations);
        // Publish the image in the module catalog before its TLS callbacks
        // and DllMain run, matching the runtime-load path: on Windows a
        // module is in the loader list while its initializers execute, so
        // self-lookups (GetModuleHandle by name, GetProcAddress on its own
        // base, GetModuleHandleEx FROM_ADDRESS) succeed inside DllMain.
        // Registering only after a successful attach made Bink2Scarlett's
        // own DllMain invisible to those lookups. The registration carries
        // the Initializing phase until attach completes, and the package
        // cleanup drop retires it on every error return below.
        if let Err(detail) = register_initial_image(
            &engine,
            metadata,
            &reservations,
            graph
                .modules()
                .get(metadata.package_index)
                .and_then(|node| node.exports.clone()),
        ) {
            let rollback = run_detach(
                &mut engine,
                &mut memory,
                &order,
                &attached,
                &reservations,
                layout.stack_top,
                teb_base,
                0,
                &mut diagnostics.shutdown,
            );
            let detail = match rollback {
                Ok(()) => detail,
                Err(error) => format!("{detail}; package rollback failed: {error}"),
            };
            return Err(PackageStartupError::Initialization {
                detail,
                diagnostics: Box::new(diagnostics),
            });
        }
        package_cleanup.registered_bases.push(base);
        if let Some(modules) = engine
            .import_registry
            .as_ref()
            .and_then(|registry| registry.module_catalog.get())
        {
            modules.set_dynamic_phase(base, crate::services::modules::ModulePhase::Initializing);
        }
        for (callback_index, &address) in metadata.tls_callbacks.iter().enumerate() {
            // Report each callback before the next can fault or exit. The
            // prepared address is already rebased, so the bases agree.
            let outcome = match execute_tls_callbacks_with_reason(
                std::slice::from_ref(&address),
                base,
                base,
                layout.stack_top,
                DLL_PROCESS_ATTACH,
                &mut cpu,
                &mut memory,
                &mut engine,
            ) {
                Ok(_) => InitializationOutcome::Completed,
                Err(TlsError::CallbackExecutionFault(ExitReason::ProcessExit(status))) => {
                    InitializationOutcome::ProcessExit(status)
                }
                Err(TlsError::CallbackExecutionFault(reason)) => {
                    InitializationOutcome::Fault(reason)
                }
                Err(error) => {
                    return Err(PackageStartupError::Initialization {
                        detail: format!("TLS callback for {} failed: {error}", metadata.file_name),
                        diagnostics: Box::new(diagnostics),
                    });
                }
            };
            diagnostics.initialization.push(InitializationRecord {
                image_index: metadata.package_index,
                file_name: metadata.file_name.clone(),
                phase: InitializationPhase::TlsCallback { callback_index },
                address,
                steps: 0,
                outcome,
            });
            match outcome {
                InitializationOutcome::ProcessExit(status) => {
                    process_exit = Some(status);
                    break 'initialize;
                }
                InitializationOutcome::Fault(reason) => {
                    return Err(PackageStartupError::Initialization {
                        detail: format!(
                            "TLS callback for {} stopped: {reason:?}",
                            metadata.file_name
                        ),
                        diagnostics: Box::new(diagnostics),
                    });
                }
                _ => {}
            }
        }

        let ModuleInitializationEntry::DllMain { address } = metadata.entry else {
            // The entry image has a process entry, not a DllMain. Its attach
            // phase is the process entry itself and it never detaches.
            attached.push(order_index);
            if let Some(modules) = engine
                .import_registry
                .as_ref()
                .and_then(|registry| registry.module_catalog.get())
            {
                modules.set_dynamic_phase(base, crate::services::modules::ModulePhase::Ready);
            }
            continue;
        };
        let call = call_guest_callback(
            &mut engine,
            &mut memory,
            address,
            layout.stack_top,
            teb_base,
            [base, DLL_PROCESS_ATTACH, 0],
            &mut cpu,
            INITIALIZATION_STEP_BUDGET,
        );
        match call {
            Ok(CallbackResult {
                steps,
                outcome: CallbackOutcome::Returned(value),
            }) => {
                diagnostics.initialization.push(InitializationRecord {
                    image_index: metadata.package_index,
                    file_name: metadata.file_name.clone(),
                    phase: InitializationPhase::DllMain,
                    address,
                    steps,
                    outcome: if dllmain_returned_false(value) {
                        InitializationOutcome::ReturnedZero
                    } else {
                        InitializationOutcome::Returned(value)
                    },
                });
                if metadata
                    .file_name
                    .eq_ignore_ascii_case(crate::module_store::BINK_REAL_MODULE)
                {
                    eprintln!(
                        "[bink-dllmain] process-attach base={base:#x} returned={value} \
                         low32={:#x} steps={steps}",
                        value as u32
                    );
                }
                if dllmain_returned_false(value) {
                    // A refused attach is not a silent startup failure: the
                    // refusing module still receives DLL_PROCESS_DETACH
                    // (Microsoft's DllMain contract; the runtime-load path
                    // does the same), then every previously attached module
                    // detaches in reverse order, exactly as the
                    // registration-failure rollback above. The detach
                    // reserved argument is 0 here — the process is not
                    // terminating, the load is being refused.
                    eprintln!(
                        "[dllmain] {} process-attach returned FALSE (rax={value:#x} \
                         steps={steps}); sending PROCESS_DETACH and rolling back \
                         attached modules",
                        metadata.file_name
                    );
                    let mut rollback_attached = attached.clone();
                    rollback_attached.push(order_index);
                    let rollback = run_detach(
                        &mut engine,
                        &mut memory,
                        &order,
                        &rollback_attached,
                        &reservations,
                        layout.stack_top,
                        teb_base,
                        0,
                        &mut diagnostics.shutdown,
                    );
                    let detail = match rollback {
                        Ok(()) => format!("DllMain of {} returned FALSE", metadata.file_name),
                        Err(error) => format!(
                            "DllMain of {} returned FALSE; package rollback failed: {error}",
                            metadata.file_name
                        ),
                    };
                    return Err(PackageStartupError::Initialization {
                        detail,
                        diagnostics: Box::new(diagnostics),
                    });
                }
                attached.push(order_index);
                if let Some(modules) = engine
                    .import_registry
                    .as_ref()
                    .and_then(|registry| registry.module_catalog.get())
                {
                    modules.set_dynamic_phase(base, crate::services::modules::ModulePhase::Ready);
                }
            }
            Ok(CallbackResult {
                steps,
                outcome: CallbackOutcome::ProcessExit(status),
            }) => {
                diagnostics.initialization.push(InitializationRecord {
                    image_index: metadata.package_index,
                    file_name: metadata.file_name.clone(),
                    phase: InitializationPhase::DllMain,
                    address,
                    steps,
                    outcome: InitializationOutcome::ProcessExit(status),
                });
                process_exit = Some(status);
            }
            Ok(CallbackResult {
                steps,
                outcome: CallbackOutcome::Fault(reason),
            }) => {
                diagnostics.initialization.push(InitializationRecord {
                    image_index: metadata.package_index,
                    file_name: metadata.file_name.clone(),
                    phase: InitializationPhase::DllMain,
                    address,
                    steps,
                    outcome: InitializationOutcome::Fault(reason),
                });
                return Err(PackageStartupError::Initialization {
                    detail: format!("DllMain of {} stopped: {reason:?}", metadata.file_name),
                    diagnostics: Box::new(diagnostics),
                });
            }
            Err(error) => {
                return Err(PackageStartupError::Initialization {
                    detail: format!("DllMain of {} could not run: {error}", metadata.file_name),
                    diagnostics: Box::new(diagnostics),
                });
            }
        }
    }

    let execution = if let Some(status) = process_exit {
        ExecutionResult {
            instructions_executed: 0,
            final_state: cpu.clone(),
            exit_reason: ExitReason::ProcessExit(status),
        }
    } else {
        let entry = order
            .iter()
            .find(|metadata| metadata.package_index == entry_image)
            .copied()
            .ok_or_else(|| {
                PackageStartupError::InvalidLayout(
                    "the entry image is absent from the initialization plan".to_owned(),
                )
            })?;
        let ModuleInitializationEntry::ProcessEntry { address } = entry.entry else {
            return Err(PackageStartupError::InvalidLayout(format!(
                "entry image {} is a DLL or has no entry point",
                entry.file_name
            )));
        };
        memory
            .write_u64_bypass(layout.stack_top - CALL_FRAME, crate::imports::ENTRY_RETURN)
            .map_err(PackageStartupError::Memory)?;
        let mut entry_cpu = CpuState::new(address, layout.stack_top - CALL_FRAME);
        entry_cpu.gs_base = teb_base;
        observe(PackageEntryEvent::Entering {
            image_index: entry.package_index,
            address,
            main_teb: entry_cpu.gs_base,
        });
        let result = if let Some((state, quantum)) = scheduler {
            // Diagnostic engine A/B switch (see startup.rs): with
            // `XENORA_ENGINE=interpreter` the packaged entry runs on
            // the interpreter instead of DBT slices.
            eprintln!(
                "[engine-switch] package-path XENORA_ENGINE={:?}",
                std::env::var_os("XENORA_ENGINE")
            );
            if std::env::var_os("XENORA_ENGINE").is_some_and(|v| v == "interpreter") {
                eprintln!("[engine-switch] package-path interpreter engaged");
                let registry = engine
                    .import_registry
                    .as_ref()
                    .expect("package engine import registry");
                crate::scheduler::Scheduler::new(state, quantum)
                    .run_interpreter(registry, &mut memory, &entry_cpu, entry_budget)
                    .map(|report| ExecutionResult {
                        instructions_executed: report.instructions,
                        final_state: report.main,
                        exit_reason: scheduler_exit_reason(report.outcome),
                    })
                    .map_err(|reason| PackageStartupError::Entry(format!("{reason:?}")))
            } else {
                crate::scheduler::Scheduler::new(state, quantum)
                    .run(&mut engine, &mut memory, &entry_cpu, entry_budget)
                    .map(|report| ExecutionResult {
                        instructions_executed: report.instructions,
                        final_state: report.main,
                        exit_reason: scheduler_exit_reason(report.outcome),
                    })
                    .map_err(|reason| PackageStartupError::Entry(format!("{reason:?}")))
            }
        } else {
            Ok(engine.run(&mut entry_cpu, &mut memory, entry_budget))
        };
        observe(PackageEntryEvent::Leaving);
        let result = result?;
        diagnostics.initialization.push(InitializationRecord {
            image_index: entry.package_index,
            file_name: entry.file_name.clone(),
            phase: InitializationPhase::ProcessEntry,
            address,
            steps: result.instructions_executed,
            outcome: match result.exit_reason {
                ExitReason::ProcessExit(status) => InitializationOutcome::ProcessExit(status),
                ExitReason::Halt => InitializationOutcome::Returned(0),
                other => InitializationOutcome::Fault(other),
            },
        });
        result
    };

    // The process outcome remains in the entry record. Cleanup records
    // callback outcomes or reports an executor setup failure with the diagnostics.
    if let Err(detail) = run_detach(
        &mut engine,
        &mut memory,
        &order,
        &attached,
        &reservations,
        layout.stack_top,
        teb_base,
        1,
        &mut diagnostics.shutdown,
    ) {
        return Err(PackageStartupError::Initialization {
            detail,
            diagnostics: Box::new(diagnostics),
        });
    }

    Ok(PackageStartupResult {
        graph,
        reservations,
        relocations,
        exceptions,
        tls,
        imports: iat,
        diagnostics,
        execution,
        dbt_metrics: engine.metrics,
    })
}

fn scheduler_exit_reason(outcome: crate::scheduler::Outcome) -> ExitReason {
    use crate::scheduler::Outcome;
    match outcome {
        Outcome::Halted | Outcome::AllThreadsExited => ExitReason::Halt,
        Outcome::BudgetExhausted => ExitReason::StepLimitExceeded,
        Outcome::Deadlock { .. } => ExitReason::GuestBlocked,
        Outcome::Fault { reason, .. } => reason,
    }
}

#[derive(Clone, Debug)]
pub(crate) struct ServiceBinding {
    pub(crate) image_index: usize,
    pub(crate) module: String,
    pub(crate) symbol: String,
    pub(crate) import_name: ImportName,
    pub(crate) status: ServiceStatus,
    pub(crate) data: bool,
    pub(crate) slot_address: u64,
    pub(crate) slot_rva: u32,
}

/// Resolve an import that the package graph could not bind to a registered
/// service. The last forwarder target is tried before the direct key so a
/// package DLL that forwards to a host module works.
pub(crate) fn resolve_service(
    imports: &ImportRegistry,
    requested_module: &str,
    requested_name: &ImportName,
    forwarders: &[ForwarderStep],
    slot_address: u64,
    slot_rva: u32,
) -> Result<Option<ServiceBinding>, ImportFailure> {
    // Try the last forwarder target before the direct key. Each candidate is
    // built only when its lookup hits, so a miss allocates nothing.
    if let Some(step) = forwarders.last() {
        let name = export_key_to_import_name(&step.target_export);
        if let Some(descriptor) = imports.binding_key(&step.target_module, &name) {
            return service_binding(
                descriptor,
                step.target_module.clone(),
                name,
                slot_address,
                slot_rva,
            );
        }
    }
    if let Some(descriptor) = imports.binding_key(requested_module, requested_name) {
        return service_binding(
            descriptor,
            requested_module.to_owned(),
            requested_name.clone(),
            slot_address,
            slot_rva,
        );
    }
    Ok(None)
}

fn service_binding(
    descriptor: &ServiceDescriptor,
    module: String,
    name: ImportName,
    slot_address: u64,
    slot_rva: u32,
) -> Result<Option<ServiceBinding>, ImportFailure> {
    if descriptor.status == ServiceStatus::Stub {
        return Err(ImportFailure::StubService {
            module: descriptor.module.clone(),
            symbol: descriptor.symbol.clone(),
        });
    }
    Ok(Some(ServiceBinding {
        image_index: 0,
        module,
        symbol: name.to_string(),
        import_name: name,
        status: descriptor.status,
        data: descriptor.data_import,
        slot_address,
        slot_rva,
    }))
}

pub(crate) fn classify_unresolved(
    graph: &ModuleGraph,
    image_index: usize,
    requested_module: &str,
    requested_name: &ImportName,
    reason: &UnresolvedBindingReason,
    known_service_modules: &BTreeSet<String>,
) -> ImportFailure {
    let node = &graph.modules()[image_index];
    if node.import_error.is_some() || node.export_error.is_some() {
        return ImportFailure::InspectionIncomplete {
            detail: format!("{} has a malformed import or export table", node.file_name),
        };
    }
    match reason {
        UnresolvedBindingReason::OverlappingIatSlot { .. } => ImportFailure::UnsupportedAbi {
            detail: format!(
                "{}!{} shares an overlapping IAT slot with another import",
                requested_module, requested_name
            ),
        },
        UnresolvedBindingReason::SlotAddressOverflow { .. }
        | UnresolvedBindingReason::TargetAddressOverflow { .. } => ImportFailure::UnsupportedAbi {
            detail: format!(
                "{}!{} needs an address outside the 64-bit guest space",
                requested_module, requested_name
            ),
        },
        UnresolvedBindingReason::Import(reason) => match reason {
            UnresolvedImportReason::MissingModule { module } => {
                if known_service_modules.contains(&module.to_ascii_lowercase()) {
                    ImportFailure::MissingExport {
                        module: module.clone(),
                        symbol: requested_name.to_string(),
                    }
                } else {
                    ImportFailure::MissingModule {
                        module: module.clone(),
                    }
                }
            }
            UnresolvedImportReason::UnsupportedModulePath { module } => {
                ImportFailure::UnsupportedAbi {
                    detail: format!("module reference {module:?} is a path, not a bare name"),
                }
            }
            UnresolvedImportReason::ApiSetContract { contract } => {
                ImportFailure::ApiSetUnresolved {
                    contract: contract.clone(),
                }
            }
            UnresolvedImportReason::ForwarderApiSetContract { step } => {
                ImportFailure::ApiSetUnresolved {
                    contract: step.target.clone(),
                }
            }
            UnresolvedImportReason::ForwarderMissingModule { step } => {
                ImportFailure::MissingModule {
                    module: step.target_module.clone(),
                }
            }
            UnresolvedImportReason::ProviderExportsMalformed { provider } => {
                ImportFailure::UnsupportedAbi {
                    detail: format!(
                        "provider {} has a malformed export table",
                        provider.file_name
                    ),
                }
            }
            UnresolvedImportReason::MissingExport { provider, export } => {
                ImportFailure::MissingExport {
                    module: provider.file_name.clone(),
                    symbol: export.to_string(),
                }
            }
            UnresolvedImportReason::EmptyExportSlot {
                provider,
                export,
                ordinal,
            } => ImportFailure::MissingExport {
                module: provider.file_name.clone(),
                symbol: format!("{export} (empty slot at ordinal {ordinal})"),
            },
            UnresolvedImportReason::MalformedForwarder {
                provider,
                export,
                target,
                error,
            } => ImportFailure::UnsupportedAbi {
                detail: format!(
                    "{}!{export} forwards to {target:?}: {error}",
                    provider.file_name
                ),
            },
            UnresolvedImportReason::ForwarderCycle { step } => {
                ImportFailure::InvalidDependencyGraph {
                    detail: format!(
                        "forwarder cycle at {}!{}",
                        step.provider.file_name, step.export
                    ),
                }
            }
            UnresolvedImportReason::ForwarderHopLimit { step } => {
                ImportFailure::InvalidDependencyGraph {
                    detail: format!(
                        "forwarder hop limit at {}!{}",
                        step.provider.file_name, step.export
                    ),
                }
            }
        },
    }
}

/// Whether an unresolved package binding may be satisfied by a host service.
///
/// The package is authoritative for a module it contains. A missing export or
/// a malformed provider is therefore a package error, while an absent module,
/// an API-set contract, or a forwarder whose target is outside the package can
/// legitimately name a registered service. Shared with the runtime-load
/// preparation in `module_store`, which binds by the same priority: package
/// exports first, host services only for slots the graph could not resolve.
pub(crate) fn may_fall_back_to_service(reason: &UnresolvedBindingReason) -> bool {
    match reason {
        UnresolvedBindingReason::Import(reason) => matches!(
            reason,
            UnresolvedImportReason::MissingModule { .. }
                | UnresolvedImportReason::ApiSetContract { .. }
                | UnresolvedImportReason::ForwarderApiSetContract { .. }
                | UnresolvedImportReason::ForwarderMissingModule { .. }
        ),
        UnresolvedBindingReason::OverlappingIatSlot { .. }
        | UnresolvedBindingReason::SlotAddressOverflow { .. }
        | UnresolvedBindingReason::TargetAddressOverflow { .. } => false,
    }
}

pub(crate) fn export_key_to_import_name(key: &ExportKey) -> ImportName {
    match key {
        ExportKey::Name(name) => ImportName::Name(name.clone()),
        ExportKey::Ordinal(ordinal) => match u16::try_from(*ordinal) {
            Ok(ordinal) => ImportName::Ordinal(ordinal),
            // Export ordinals above the import ordinal range cannot be named
            // by an import; the registry lookup will simply miss.
            Err(_) => ImportName::Name(format!("Ordinal#{ordinal}")),
        },
    }
}

pub(crate) fn module_diagnostics(
    graph: &ModuleGraph,
    bases: &[u64],
    plan: &ModuleLayoutPlan,
    imports: &[ImportDiagnostic],
    reservations: Option<&[ModuleReservation]>,
    tls: Option<&[ModuleTlsReport]>,
) -> Vec<ModuleDiagnostic> {
    let module_count = graph.modules().len();
    // Accumulate the per-module counters once instead of rescanning every
    // import, dependency edge and TLS report for each module.
    let mut import_counts = vec![(0usize, 0usize); module_count];
    for import in imports {
        if let Some(counts) = import_counts.get_mut(import.image_index) {
            counts.0 += 1;
            if import.is_resolved() {
                counts.1 += 1;
            }
        }
    }
    let mut dependencies: Vec<Vec<usize>> = vec![Vec::new(); module_count];
    for edge in graph.dependency_edges() {
        if let Some(list) = dependencies.get_mut(edge.consumer) {
            list.push(edge.provider);
        }
    }
    // First report for an image wins, as the previous linear search did;
    // filling in reverse leaves the earliest report in place.
    let mut tls_indexes = vec![None; module_count];
    if let Some(reports) = tls {
        for report in reports.iter().rev() {
            if let Some(slot) = tls_indexes.get_mut(report.image_index) {
                *slot = report.prepared.as_ref().map(|prepared| prepared.tls_index);
            }
        }
    }

    let mut result = Vec::with_capacity(module_count);
    for (index, node) in graph.modules().iter().enumerate() {
        let entry = match reservations
            .and_then(|reservations| reservations.get(index))
            .and_then(|reservation| reservation.entry_point)
        {
            None => ModuleInitializationEntry::NoEntryPoint,
            Some(address) if node.is_dll => ModuleInitializationEntry::DllMain { address },
            Some(address) => ModuleInitializationEntry::ProcessEntry { address },
        };
        let (import_count, resolved) = import_counts[index];
        result.push(ModuleDiagnostic {
            index,
            file_name: node.file_name.clone(),
            base: bases[index],
            size_of_image: plan.images()[index].descriptor.size_of_image,
            is_dll: node.is_dll,
            entry,
            tls_index: tls_indexes[index],
            dependencies: std::mem::take(&mut dependencies[index]),
            imports: import_count,
            resolved_imports: resolved,
        });
    }
    result
}

fn initialization_order(
    plan: &ModuleInitializationPlan,
) -> Result<Vec<&ModuleInitializationMetadata>, PackageStartupError> {
    // Incomplete import or export inspection still blocks execution: hidden
    // dependencies could change the correct initialization order. Circular
    // components initialize in deterministic package-index member order,
    // with import binding complete batch-wide before any initializer runs.
    if !plan.inspection_incomplete.is_empty() {
        return Err(PackageStartupError::InvalidDependencyGraph(format!(
            "{} modules have incomplete import or export inspection",
            plan.inspection_incomplete.len()
        )));
    }
    Ok(plan
        .components
        .iter()
        .flat_map(|component| match component {
            ModuleInitializationComponent::Acyclic(metadata) => std::slice::from_ref(metadata),
            ModuleInitializationComponent::Circular(members) => members.as_slice(),
        })
        .collect())
}

fn metadata_base(
    metadata: &ModuleInitializationMetadata,
    reservations: &[ModuleReservation],
) -> u64 {
    reservations[metadata.image_index].base
}

/// Retire this run's published package state on success or failure.
struct PackageCatalogCleanup {
    catalog: crate::services::modules::ModuleCatalog,
    state: Option<Arc<ServicesState>>,
    tls_bases: Vec<u64>,
    registered_bases: Vec<u64>,
    lease_owned: bool,
}

impl Drop for PackageCatalogCleanup {
    fn drop(&mut self) {
        if let Some(modules) = self.catalog.get() {
            for &base in &self.registered_bases {
                modules.retire_package_image(base);
            }
        }
        if let Some(state) = &self.state {
            for &base in &self.tls_bases {
                state.remove_static_tls_templates_for(base);
            }
            if self.lease_owned {
                state.release_package_session();
            }
        }
    }
}

/// Register an attached package image for worker thread notifications.
/// Registration failure is propagated and attached images are detached.
fn register_initial_image(
    engine: &DbtEngine,
    metadata: &ModuleInitializationMetadata,
    reservations: &[ModuleReservation],
    exports: Option<crate::export_table::ExportTable>,
) -> Result<(), String> {
    let Some(registry) = engine.import_registry.as_ref() else {
        return Err("package image registration has no import registry".into());
    };
    let reservation = &reservations[metadata.image_index];
    let size = u32::try_from(reservation.end - reservation.base).unwrap_or(u32::MAX);
    let dll_main = match metadata.entry {
        ModuleInitializationEntry::DllMain { address } => address,
        ModuleInitializationEntry::ProcessEntry { .. }
        | ModuleInitializationEntry::NoEntryPoint => 0,
    };
    let registration = crate::services::modules::DynamicModuleRegistration {
        name: metadata.file_name.clone(),
        base: reservation.base,
        size,
        exports,
        detach: Some(crate::services::modules::DetachInit {
            tls_callbacks: metadata.tls_callbacks.clone(),
            dll_main,
        }),
        batch_members: Vec::new(),
    };
    match crate::services::modules::register_package_module(registry, registration) {
        Ok(_) => {
            if std::env::var_os("XENORA_TLS_ATTACH_TRACE").is_some() {
                eprintln!(
                    "[tls-attach] registered initial image {} base={:#x} tls_callbacks={} dll_main={:#x}",
                    metadata.file_name,
                    reservation.base,
                    metadata.tls_callbacks.len(),
                    dll_main
                );
            }
            Ok(())
        }
        Err(e) => Err(format!(
            "initial image {} registration failed: {e:?}",
            metadata.file_name
        )),
    }
}

struct CallbackResult {
    steps: usize,
    outcome: CallbackOutcome,
}

enum CallbackOutcome {
    Returned(u64),
    ProcessExit(u32),
    Fault(ExitReason),
}

#[allow(clippy::too_many_arguments)]
fn call_guest_callback(
    engine: &mut DbtEngine,
    memory: &mut GuestMemory,
    address: u64,
    stack_top: u64,
    teb_base: u64,
    args: [u64; 3],
    cpu: &mut CpuState,
    budget: usize,
) -> Result<CallbackResult, String> {
    memory
        .fetch_instruction_byte(address)
        .map_err(|error| format!("callback address {address:#x} is not executable: {error}"))?;
    let rsp = stack_top
        .checked_sub(CALL_FRAME)
        .ok_or_else(|| "callback stack underflow".to_owned())?;
    memory
        .write_u64_bypass(rsp, crate::tls::TLS_CALLBACK_RETURN)
        .map_err(|error| error.to_string())?;
    *cpu = CpuState::new(address, rsp);
    cpu.gs_base = teb_base;
    cpu.set(Register::Rcx, args[0]);
    cpu.set(Register::Rdx, args[1]);
    cpu.set(Register::R8, args[2]);
    let mut steps = 0usize;
    while steps < budget {
        let slice = (budget - steps).min(INITIALIZATION_SLICE);
        let result = engine.run(cpu, memory, slice);
        steps += result.instructions_executed;
        if result.exit_reason == ExitReason::CallbackReturned
            && cpu.rip == crate::tls::TLS_CALLBACK_RETURN
        {
            return Ok(CallbackResult {
                steps,
                outcome: CallbackOutcome::Returned(cpu.get(Register::Rax)),
            });
        }
        match result.exit_reason {
            ExitReason::ProcessExit(status) => {
                return Ok(CallbackResult {
                    steps,
                    outcome: CallbackOutcome::ProcessExit(status),
                });
            }
            ExitReason::StepLimitExceeded if result.instructions_executed != 0 => {}
            other => {
                return Ok(CallbackResult {
                    steps,
                    outcome: CallbackOutcome::Fault(other),
                });
            }
        }
    }
    Ok(CallbackResult {
        steps,
        outcome: CallbackOutcome::Fault(ExitReason::StepLimitExceeded),
    })
}

#[allow(clippy::too_many_arguments)]
fn run_detach(
    engine: &mut DbtEngine,
    memory: &mut GuestMemory,
    order: &[&ModuleInitializationMetadata],
    attached: &[usize],
    reservations: &[ModuleReservation],
    stack_top: u64,
    teb_base: u64,
    dll_main_reserved: u64,
    records: &mut Vec<InitializationRecord>,
) -> Result<(), String> {
    // Detach runs after the guest requested process exit, which latches the
    // engine. A fresh engine continues cleanup with the same registry and
    // address space.
    let registry = engine
        .take_import_registry()
        .ok_or_else(|| "package cleanup has no import registry".to_owned())?;
    let mut cleanup = DbtEngine::new(1024 * 1024)
        .map_err(|error| format!("could not create the package cleanup executor: {error}"))?;
    cleanup.set_shared_import_registry(registry);
    let mut cpu = CpuState::new(0, stack_top);
    cpu.gs_base = teb_base;
    for &order_index in attached.iter().rev() {
        let metadata = order[order_index];
        let base = metadata_base(metadata, reservations);
        for (callback_index, &address) in metadata.tls_callbacks.iter().enumerate() {
            let outcome = match execute_tls_callbacks_with_reason(
                std::slice::from_ref(&address),
                base,
                base,
                stack_top,
                DLL_PROCESS_DETACH,
                &mut cpu,
                memory,
                &mut cleanup,
            ) {
                Ok(_) => InitializationOutcome::Completed,
                Err(TlsError::CallbackExecutionFault(ExitReason::ProcessExit(status))) => {
                    InitializationOutcome::ProcessExit(status)
                }
                Err(TlsError::CallbackExecutionFault(reason)) => {
                    InitializationOutcome::Fault(reason)
                }
                Err(error) => {
                    return Err(format!(
                        "TLS detach callback {callback_index} for {} failed to start: {error}",
                        metadata.file_name
                    ));
                }
            };
            records.push(InitializationRecord {
                image_index: metadata.package_index,
                file_name: metadata.file_name.clone(),
                phase: InitializationPhase::TlsDetach { callback_index },
                address,
                steps: 0,
                outcome,
            });
            if outcome != InitializationOutcome::Completed {
                break;
            }
        }
        if let ModuleInitializationEntry::DllMain { address } = metadata.entry {
            let result = call_guest_callback(
                &mut cleanup,
                memory,
                address,
                stack_top,
                teb_base,
                [base, DLL_PROCESS_DETACH, dll_main_reserved],
                &mut cpu,
                INITIALIZATION_STEP_BUDGET,
            );
            let (steps, outcome) = match result {
                Ok(CallbackResult { steps, outcome }) => (
                    steps,
                    match outcome {
                        CallbackOutcome::Returned(value) => InitializationOutcome::Returned(value),
                        CallbackOutcome::ProcessExit(status) => {
                            InitializationOutcome::ProcessExit(status)
                        }
                        CallbackOutcome::Fault(reason) => InitializationOutcome::Fault(reason),
                    },
                ),
                Err(_) => (
                    0,
                    InitializationOutcome::Fault(ExitReason::MemoryFault(
                        MemoryError::UnmappedAddress(address),
                    )),
                ),
            };
            records.push(InitializationRecord {
                image_index: metadata.package_index,
                file_name: metadata.file_name.clone(),
                phase: InitializationPhase::DllDetach,
                address,
                steps,
                outcome,
            });
        }
    }
    Ok(())
}

#[cfg(test)]
mod package_catalog_cleanup_tests {
    use super::*;
    use crate::services::modules::{
        DynamicModuleRegistration, register_dynamic_module, register_package_module,
    };
    use crate::services::{MockClock, register_standard_services};

    /// A `DllMain` BOOL is decided by its low 32 bits only: FALSE in EAX
    /// with garbage above it still refuses the attach, and TRUE in EAX
    /// with garbage above it still succeeds. Testing the full RAX (the old
    /// package-path check) misread both shapes.
    #[test]
    fn dllmain_attach_bool_is_low_32_bits_only() {
        assert!(dllmain_returned_false(0));
        assert!(dllmain_returned_false(0xdead_beef_0000_0000));
        assert!(!dllmain_returned_false(1));
        assert!(!dllmain_returned_false(0xdead_beef_0000_0001));
        assert!(!dllmain_returned_false(u64::MAX));
    }

    #[test]
    fn cleanup_retires_only_owned_images_and_tls_on_all_return_paths() {
        for fail in [false, true] {
            let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
            let mut registry = ImportRegistry::new();
            register_standard_services(&mut registry, Arc::clone(&state));
            let catalog = registry.module_catalog.clone();
            let registration = |name: &str, base| DynamicModuleRegistration {
                name: name.into(),
                base,
                size: 0x1000,
                exports: None,
                detach: None,
                batch_members: Vec::new(),
            };
            const PACKAGE: u64 = 0x1800_0000;
            const RUNTIME: u64 = 0x1801_0000;
            register_package_module(&registry, registration("package.dll", PACKAGE)).unwrap();
            register_dynamic_module(&registry, registration("runtime.dll", RUNTIME)).unwrap();
            let template = |owner_base| crate::module_tls::StaticTlsTemplate {
                tls_index: 0,
                template_start: owner_base,
                template_len: 1,
                total_size: 1,
                owner_base,
            };
            state.set_static_tls_templates(vec![template(PACKAGE), template(RUNTIME)]);
            let outcome: Result<(), ()> = (|| {
                let _cleanup = PackageCatalogCleanup {
                    catalog: catalog.clone(),
                    state: Some(Arc::clone(&state)),
                    tls_bases: vec![PACKAGE],
                    registered_bases: vec![PACKAGE],
                    lease_owned: false,
                };
                if fail {
                    return Err(());
                }
                Ok(())
            })();
            assert_eq!(outcome.is_err(), fail);
            let modules = catalog.get().unwrap();
            assert!(!modules.is_dynamic_module(PACKAGE));
            assert!(modules.is_dynamic_module(RUNTIME));
            assert_eq!(state.static_tls_templates(), vec![template(RUNTIME)]);
            // Name and address must be reusable after the package scope ends.
            register_package_module(&registry, registration("package.dll", PACKAGE)).unwrap();
        }
    }

    #[test]
    fn scheduler_package_keeps_foreign_tls_and_cleans_published_state() {
        let package = [
            PackageModule {
                file_name: "multidll-consumer.exe",
                bytes: include_bytes!("../../../fixtures/pe/multidll/multidll-consumer.exe"),
            },
            PackageModule {
                file_name: "xenora_chain.dll",
                bytes: include_bytes!("../../../fixtures/pe/multidll/xenora_chain.dll"),
            },
            PackageModule {
                file_name: "xenora_math.dll",
                bytes: include_bytes!("../../../fixtures/pe/multidll/xenora_math.dll"),
            },
        ];
        let layout = PackageStartupLayout {
            arena: crate::module_layout::ModuleLayoutArena {
                base: 0x1_0000_0000,
                size: 0x1000_0000,
            },
            stack_top: 0x2_0001_0000,
            thread_tls_base: 0x3_0000_0000,
        };
        let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
        let foreign = crate::module_tls::StaticTlsTemplate {
            tls_index: 7,
            template_start: 0x1234,
            template_len: 1,
            total_size: 1,
            owner_base: 0x7777_0000,
        };
        state.set_static_tls_templates(vec![foreign]);
        let mut registry = ImportRegistry::new();
        register_standard_services(&mut registry, Arc::clone(&state));
        let catalog = registry.module_catalog.clone();
        assert!(!state.try_set_package_tls_templates(Vec::new()));
        let rejected = run_package_startup(
            &package,
            layout,
            0,
            registry,
            2_000_000,
            Some((Arc::clone(&state), 1000)),
        );
        assert!(matches!(rejected, Err(PackageStartupError::Entry(_))));
        assert_eq!(state.static_tls_templates(), vec![foreign]);
        state.set_static_tls_templates(Vec::new());
        let mut registry = ImportRegistry::new();
        register_standard_services(&mut registry, Arc::clone(&state));
        let active_catalog = registry.module_catalog.clone();
        let result = run_package_startup(
            &package,
            layout,
            0,
            registry,
            2_000_000,
            Some((Arc::clone(&state), 1000)),
        )
        .unwrap();
        assert_eq!(result.execution.exit_reason, ExitReason::ProcessExit(70));
        assert!(state.static_tls_templates().is_empty());
        for reservation in &result.reservations {
            assert!(
                !active_catalog
                    .get()
                    .unwrap()
                    .is_dynamic_module(reservation.base)
            );
            assert!(!catalog.get().unwrap().is_dynamic_module(reservation.base));
        }
    }

    #[test]
    fn initial_image_registration_collision_detaches_attached_image_and_releases_lease() {
        let package = [
            PackageModule {
                file_name: "multidll-consumer.exe",
                bytes: include_bytes!("../../../fixtures/pe/multidll/multidll-consumer.exe"),
            },
            PackageModule {
                file_name: "xenora_chain.dll",
                bytes: include_bytes!("../../../fixtures/pe/multidll/xenora_chain.dll"),
            },
            PackageModule {
                file_name: "xenora_math.dll",
                bytes: include_bytes!("../../../fixtures/pe/multidll/xenora_math.dll"),
            },
        ];
        let layout = PackageStartupLayout {
            arena: crate::module_layout::ModuleLayoutArena {
                base: 0x1_0000_0000,
                size: 0x1000_0000,
            },
            stack_top: 0x2_0001_0000,
            thread_tls_base: 0x3_0000_0000,
        };
        let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
        let mut registry = ImportRegistry::new();
        register_standard_services(&mut registry, Arc::clone(&state));
        let catalog = registry.module_catalog.clone();
        // The collision is staged on the second initializer, not the first:
        // initial images now register *before* their attach runs (so a
        // DllMain can find its own module), which means a collision on the
        // first image leaves nothing attached to roll back. Colliding on
        // the second keeps the rollback's detach of the first image, which
        // is what this test proves.
        register_dynamic_module(
            &registry,
            DynamicModuleRegistration {
                name: "xenora_chain.dll".into(),
                base: 0x7_0000_0000,
                size: 0x1000,
                exports: None,
                detach: None,
                batch_members: Vec::new(),
            },
        )
        .unwrap();
        let result = run_package_startup(
            &package,
            layout,
            0,
            registry,
            2_000_000,
            Some((Arc::clone(&state), 1000)),
        );
        let Err(PackageStartupError::Initialization {
            detail,
            diagnostics,
        }) = result
        else {
            panic!("expected registration failure");
        };
        assert!(detail.contains("registration failed"));
        assert!(
            diagnostics
                .shutdown
                .iter()
                .any(|record| record.file_name == "xenora_math.dll"
                    && record.phase == InitializationPhase::DllDetach
                    && record.outcome == InitializationOutcome::Returned(1))
        );
        assert!(catalog.get().unwrap().is_dynamic_module(0x7_0000_0000));
        assert!(state.static_tls_templates().is_empty());
        assert!(state.try_set_package_tls_templates(Vec::new()));
        assert!(!state.try_set_package_tls_templates(Vec::new()));
        state.release_package_session();
        assert!(state.try_set_package_tls_templates(Vec::new()));
        state.release_package_session();
    }
}
