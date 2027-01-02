// SPDX-License-Identifier: GPL-3.0-or-later

//! Xenora Loader crate.
//!
//! Provides PE32+ parsing, isolated guest virtual memory, bounded x86-64 CPU
//! execution bootstrap, and read-only binary triage.

pub mod arm64;
pub(crate) mod bvh_reference;
pub mod cci;
pub mod com_rpc;
pub mod com_wire;
pub mod compat_report;
pub(crate) mod console_profile;
pub mod cpu;
pub mod dbt;
pub mod dbt_cache;
mod dbt_pressure;
pub mod engagement;
pub(crate) mod exceptions;
pub mod export_table;
pub mod frame_budget;
pub mod graphics;
pub mod graphics_pipeline;
pub(crate) mod guest_word_watch;
mod host_memory;
pub use host_memory::{HostMemorySnapshot, log_phase_footprint, log_phase_footprint_first_storage};
mod host_threads;
pub mod import_table;
pub mod imports;
pub mod jit;
pub mod memory;
pub mod memory_ledger;
pub mod module_binding;
pub mod module_exceptions;
pub mod module_graph;
pub mod module_iat;
pub mod module_init;
pub mod module_layout;
pub mod module_memory;
pub mod module_runtime;
pub mod module_store;
pub mod module_tls;
pub mod output_path;
pub mod package;
pub mod pe;
pub mod pipeline_stream;
pub mod probe;
pub mod reloc;
pub(crate) mod root_signature_codec;
pub mod runtime;
mod stack_walk;
mod tso;
#[cfg(feature = "native-xsd")]
pub mod xml_schema;
#[rustfmt::skip]
pub mod runtime_table;
pub mod scheduler;
pub mod services;
pub mod session_report;
pub mod softfloat;
pub mod startup;
pub mod tasks;
pub mod title_watchdog;
pub mod tls;
pub mod triage;
pub mod x86_avx;
pub mod x86_decode;
pub mod x86_exec;
pub mod x86_float;
pub mod x86_mmx;
pub mod x86_simd;
pub mod x86_strings;
#[rustfmt::skip]
pub mod x86_table;
pub mod zlib;

pub use arm64::Arm64Assembler;
pub use compat_report::{
    COMPAT_REPORT_SCHEMA_VERSION, compat_report_error_json, compat_report_json,
    render_compat_report,
};
pub use cpu::{CpuState, ExecutionResult, ExitReason, Interpreter, RFlags, Register};
pub use dbt::{DbtEngine, DbtMetrics};
pub use graphics::{
    BackendRenderer, CommandListType, ExecutionOutcome, FramePresentation, GraphicsBackendId,
    GraphicsCommand, GraphicsCommandAllocator, GraphicsCommandList, GraphicsCommandQueue,
    GraphicsContext, GraphicsError, GraphicsHandle, GraphicsResource, ResourceDesc,
    ResourceDimension, ResourceStates,
};
pub use imports::{
    ImportDiagnosticLog, ImportDiagnosticStatus, ImportError, ImportRegistry, ServiceDescriptor,
    ServiceHandler, ServiceStatus, Win64Args,
};
pub use jit::{JitError, JitMemory};
pub use memory::{GuestMemory, MemoryError, MemoryPermissions};
pub use module_exceptions::{
    ModuleExceptionError, ModuleExceptionReport, register_module_exception_directories,
};
pub use module_init::{
    ModuleInitializationComponent, ModuleInitializationEntry, ModuleInitializationError,
    ModuleInitializationMetadata, ModuleInitializationPlan, ModuleInspectionUncertainty,
    plan_module_initialization,
};
pub use module_memory::{
    ExplicitModuleImage, ModuleMemoryError, ModuleRelocationError, ModuleReservation,
    ModuleReservationError, map_module_batch, relocate_module_batch,
};
pub use module_store::{
    MAX_PROVISIONED_MODULES, MAX_PROVISIONED_TOTAL_BYTES, ModuleStoreError, PreparedModuleLoad,
    ProvisionedModule, ProvisionedModuleStore, RuntimeLoadPreparationError, prepare_runtime_load,
};
pub use module_tls::{
    ModuleTlsError, ModuleTlsReport, ModuleTlsStorage, ModuleTlsValidationError, PreparedModuleTls,
    prepare_module_tls,
};
pub use package::{
    ImportDiagnostic, ImportDisposition, ImportFailure, InitializationOutcome, InitializationPhase,
    InitializationRecord, ModuleDiagnostic, PackageStartupError, PackageStartupLayout,
    PackageStartupResult, StartupDiagnostics, run_package_startup,
};
pub use pe::{LoadedImage, ParsedPe, PeError, PeSection};
pub use probe::{
    ImportedSymbol, InstructionRecord, ProbeConfig, ProbeReport, RelocationCensus, TlsCensus,
    probe_pe_bytes, run_probe_and_export,
};
pub use reloc::{
    IMAGE_REL_BASED_ABSOLUTE, IMAGE_REL_BASED_DIR64, RelocationError, RelocationReport,
    apply_relocations,
};
pub use services::{
    Clock, MockClock, ScaledClock, ServicesState, SystemClock, register_standard_services,
};
pub use session_report::{
    SESSION_COMPAT_REPORT_SCHEMA_VERSION, SESSION_STAGE_CATEGORIES, SessionCompatibilityInput,
    SessionOutcome, SessionOutcomeKind, SessionStage, SessionStageState,
    session_compat_report_json,
};
pub use tls::{TlsDirectory, TlsError, execute_tls_callbacks, parse_tls_directory, setup_tls};
pub use triage::{TriageReport, triage_bytes, triage_file};
