// SPDX-License-Identifier: GPL-3.0-or-later

//! One isolated application startup session.

use std::sync::Arc;

use xenora::startup_environment::install_startup_environment;
use xenora_loader::imports::ImportRegistry;
use xenora_loader::module_graph::PackageModule;
use xenora_loader::module_layout::ModuleLayoutArena;
use xenora_loader::package::{
    ImportDisposition, InitializationOutcome, InitializationPhase, PackageEntryEvent,
    PackageStartupError, PackageStartupLayout, StartupDiagnostics,
    run_package_startup_with_entry_observer,
};
use xenora_loader::pe::DEFAULT_MAPPED_IMAGE_BUDGET;
use xenora_loader::services::gaming_runtime::register_synthetic_lifecycle;
use xenora_loader::services::{
    MAX_PROGRAM_ARGUMENT_BYTES, MockClock, ProgramArgumentsError, ServicesState,
    register_standard_services,
};
use xenora_loader::startup::{StartupEvent, run_synthetic_startup_scheduled_with_budget};
use xenora_loader::{Clock, ExitReason, ScaledClock, SystemClock};

use crate::config::{
    ApplicationConfig, GraphicsBackend, MAX_STANDARD_INPUT_BYTES, STORAGE_SCOPE_ENV, StartupInputs,
};
use crate::diagnostics::{FailurePhase, FirstFailure, LaunchDiagnostics, Milestone, StartupReport};

/// Optional guest-ABI behaviour layered onto one launch.
///
/// The ordinary startup path uses `()`, which leaves the registry and exit
/// checks unchanged. A persistent session uses the shared
/// `xenora::persistent_session::SessionProtocol` through this trait, so both
/// launch paths use the same loader, scheduler and service composition.
pub(crate) trait LaunchHook {
    fn register(&self, _imports: &mut ImportRegistry) {}
    fn entering(&self, _teb: Option<u64>) {}
    fn failure(&self) -> Option<String> {
        None
    }
    fn verify(&self, _state: &ServicesState) -> Result<(), String> {
        Ok(())
    }
}

impl LaunchHook for () {}

pub(crate) struct LaunchOutcome {
    application: String,
    modules: usize,
    gaming_runtime: bool,
    storage_scope: Option<String>,
    graphics_backend: GraphicsBackend,
    milestones: Vec<Milestone>,
    bound_imports: usize,
    tls_callbacks: usize,
    diagnostics: LaunchDiagnostics,
    exit_reason: ExitReason,
    exit_status: Option<u32>,
    open_handles: usize,
    standard_output: Vec<u8>,
    standard_error: Vec<u8>,
}

impl LaunchOutcome {
    pub(crate) fn into_report(self) -> (StartupReport, LaunchDiagnostics) {
        let report = StartupReport {
            application: self.application,
            modules: self.modules,
            gaming_runtime: self.gaming_runtime,
            storage_scope: self.storage_scope,
            graphics_backend: self.graphics_backend,
            milestones: self.milestones,
            bound_imports: self.bound_imports,
            tls_callbacks: self.tls_callbacks,
            instructions_executed: self.diagnostics.entry_guest_steps,
            exit_reason: self.exit_reason,
            exit_status: self.exit_status,
            open_handles: self.open_handles,
            standard_output: self.standard_output,
            standard_error: self.standard_error,
        };
        (report, self.diagnostics)
    }
}

/// An isolated set of guest services and the configuration they will run.
///
/// Each session owns its own `ServicesState`. A second session cannot observe
/// the first session's handles, queues, command line or Gaming Runtime state.
pub struct RuntimeSession {
    config: ApplicationConfig,
    state: Arc<ServicesState>,
}

impl RuntimeSession {
    /// Validate the configuration and prepare isolated standard services.
    pub fn new(config: ApplicationConfig) -> Result<Self, FirstFailure> {
        Self::new_with_clock(config, Arc::new(MockClock::new(0)))
    }

    /// Prepare an isolated application with the host's monotonic clock and UTC time.
    /// Use [`Self::new`] for deterministic execution.
    pub fn new_with_system_clock(config: ApplicationConfig) -> Result<Self, FirstFailure> {
        Self::new_with_clock(config, Arc::new(ScaledClock::system_from_env()))
    }

    pub(crate) fn new_with_clock(
        config: ApplicationConfig,
        clock: Arc<dyn Clock>,
    ) -> Result<Self, FirstFailure> {
        config.validate().map_err(|error| {
            FirstFailure::new(FailurePhase::Config, "invalid-field", error.to_string())
        })?;
        let state = Arc::new(ServicesState::new(clock));
        state
            .set_program_arguments(&[config.name.as_str()])
            .map_err(|error| {
                FirstFailure::new(
                    FailurePhase::Services,
                    "program-arguments",
                    format!("could not set the guest command line: {error}"),
                )
            })?;
        if let Some(scope) = &config.storage_scope {
            state.set_environment_variable(STORAGE_SCOPE_ENV, Some(scope));
        }
        if config.graphics == GraphicsBackend::Metal {
            xenora::hosted_graphics::install_metal(&state).map_err(|error| {
                FirstFailure::new(
                    FailurePhase::Services,
                    "graphics-backend",
                    format!("could not start native Metal: {error}"),
                )
            })?;
        }
        // The existing self-launch service starts a child from one root PE.
        if config.modules.is_empty() {
            state.set_spawn_image(&config.name, &config.image);
        }
        Ok(Self { config, state })
    }

    /// The service state owned by this session, for host integrations that
    /// must pin or inspect the same machine the guest will run on.
    pub fn state(&self) -> Arc<ServicesState> {
        Arc::clone(&self.state)
    }

    /// Supply startup arguments and stdin before launching the guest. The
    /// logical executable name stays first and the same validation applies
    /// to single-image and package startup.
    pub fn with_startup_inputs(self, inputs: &StartupInputs) -> Result<Self, FirstFailure> {
        if inputs.standard_input.len() > MAX_STANDARD_INPUT_BYTES {
            return Err(FirstFailure::new(
                FailurePhase::Config,
                "standard-input",
                format!("standard input exceeds the {MAX_STANDARD_INPUT_BYTES} byte limit"),
            ));
        }

        let invalid_arguments = |error: ProgramArgumentsError| {
            FirstFailure::new(FailurePhase::Config, "program-arguments", error.to_string())
        };
        // Each argument uses at least one byte for its terminator, including argv[0].
        if inputs.arguments.len() >= MAX_PROGRAM_ARGUMENT_BYTES {
            return Err(invalid_arguments(ProgramArgumentsError::TooLong));
        }
        let arguments: Vec<_> = std::iter::once(self.config.name.as_str())
            .chain(inputs.arguments.iter().map(String::as_str))
            .collect();
        self.state
            .set_program_arguments(&arguments)
            .map_err(invalid_arguments)?;
        self.state.set_standard_input(&inputs.standard_input);
        Ok(self)
    }

    /// Add explicit variables to the isolated Win32 environment before launch.
    /// Names compare ASCII case-insensitively, and the last value for a name
    /// wins. Empty values are retained. A configured storage scope is supplied
    /// separately through `ApplicationConfig`.
    ///
    /// The full batch is validated before any variable is installed. A batch
    /// and the resulting environment can each contain at most 256 entries.
    /// Each name and value may be at most 32,767 UTF-16 units, and the encoded
    /// environment block, including separators and terminators, at most 1 MiB.
    pub fn with_startup_environment(
        self,
        variables: &[(&str, &str)],
    ) -> Result<Self, FirstFailure> {
        install_startup_environment(&self.state, variables, Some(STORAGE_SCOPE_ENV)).map_err(
            |message| FirstFailure::new(FailurePhase::Config, "startup-environment", message),
        )?;
        Ok(self)
    }

    /// Install owned file snapshots in this session's synthetic C: drive.
    /// The drive validates the whole batch before making any file visible.
    pub fn with_startup_files(self, files: Vec<(String, Vec<u8>)>) -> Result<Self, FirstFailure> {
        self.state
            .install_startup_files(files)
            .map_err(|message| FirstFailure::new(FailurePhase::Config, "startup-files", message))?;
        Ok(self)
    }

    /// Compose the registry and run one application to its first observable
    /// exit. The session is consumed, so a later attempt needs a fresh one.
    pub fn launch(self) -> Result<StartupReport, FirstFailure> {
        let (report, _) = self.launch_with_diagnostics()?;
        Ok(report)
    }

    /// Launch the same isolated application and return its existing CPU counters.
    pub fn launch_with_diagnostics(
        self,
    ) -> Result<(StartupReport, LaunchDiagnostics), FirstFailure> {
        Ok(self.launch_with(&())?.into_report())
    }

    pub(crate) fn launch_with<H: LaunchHook>(
        self,
        hook: &H,
    ) -> Result<LaunchOutcome, FirstFailure> {
        let Self { config, state } = self;
        let storage_scope = config.storage_scope.clone();
        let mut milestones = vec![
            Milestone::ConfigValidated {
                modules: config.modules.len(),
            },
            Milestone::ServicesPrepared {
                gaming_runtime: config.gaming_runtime,
            },
        ];
        if let Some(scope) = &storage_scope {
            milestones.push(Milestone::StorageScopePrepared {
                scope: scope.clone(),
            });
        }
        if config.graphics.is_configured() {
            milestones.push(Milestone::GraphicsPrepared {
                backend: config.graphics.name(),
            });
        }

        let mut registry = ImportRegistry::new();
        register_standard_services(&mut registry, Arc::clone(&state));
        if config.gaming_runtime {
            register_synthetic_lifecycle(&mut registry, Arc::clone(&state));
        }
        hook.register(&mut registry);

        let quantum = config.scheduler_quantum.unwrap_or(64);
        let mut entry_state = None;
        let mut detach_failure = None;
        let (bound_imports, tls_callbacks, execution, dbt) = if config.modules.is_empty() {
            let result = run_synthetic_startup_scheduled_with_budget(
                &config.image,
                config.layout.into_loader(),
                registry,
                Arc::clone(&state),
                config.step_budget,
                quantum,
                DEFAULT_MAPPED_IMAGE_BUDGET,
                |event| {
                    if matches!(&event, StartupEvent::Entering { .. }) {
                        hook.entering(Some(config.layout.tls_base.saturating_add(0x10000)));
                    }
                    record_loader_event(&mut milestones, event);
                },
            )
            .map_err(|error| {
                FirstFailure::new(
                    FailurePhase::Package,
                    "single-image-startup",
                    error.to_string(),
                )
            })?;
            (
                result.bound_imports,
                result.tls_callbacks,
                result.execution,
                result.dbt_metrics,
            )
        } else {
            let names: Vec<&str> = std::iter::once(config.name.as_str())
                .chain(
                    config
                        .modules
                        .iter()
                        .map(|module| module.file_name.as_str()),
                )
                .collect();
            let images: Vec<&[u8]> = std::iter::once(config.image.as_slice())
                .chain(config.modules.iter().map(|module| module.bytes.as_slice()))
                .collect();
            let package: Vec<PackageModule<'_>> = names
                .into_iter()
                .zip(images)
                .map(|(file_name, bytes)| PackageModule { file_name, bytes })
                .collect();
            let result = run_package_startup_with_entry_observer(
                &package,
                PackageStartupLayout {
                    arena: ModuleLayoutArena {
                        base: config.layout.image_base,
                        size: DEFAULT_MAPPED_IMAGE_BUDGET,
                    },
                    stack_top: config.layout.stack_top,
                    thread_tls_base: config.layout.tls_base,
                },
                0,
                registry,
                config.step_budget,
                Some((Arc::clone(&state), quantum)),
                |event| match event {
                    PackageEntryEvent::Entering { main_teb, .. } => {
                        hook.entering(Some(main_teb));
                        let records = milestones
                            .iter()
                            .filter_map(|milestone| match milestone {
                                Milestone::PackageInitialized { records } => Some(*records),
                                _ => None,
                            })
                            .next_back()
                            .unwrap_or(0);
                        if records == 0 {
                            milestones.push(Milestone::PackageInitialized { records: 0 });
                        }
                    }
                    PackageEntryEvent::Leaving => {
                        entry_state = Some((state.exit_status(), hook.failure()));
                        hook.entering(None);
                    }
                },
            );
            let result = match result {
                Ok(result) => result,
                Err(PackageStartupError::Initialization {
                    detail,
                    diagnostics,
                }) if diagnostics
                    .initialization
                    .last()
                    .is_some_and(|record| record.phase == InitializationPhase::ProcessEntry) =>
                {
                    // Cleanup setup failed after the loader recorded the entry outcome.
                    let entry = diagnostics
                        .initialization
                        .last()
                        .expect("recorded process entry");
                    let exit_reason = match entry.outcome {
                        InitializationOutcome::ProcessExit(status) => {
                            ExitReason::ProcessExit(status)
                        }
                        InitializationOutcome::Fault(reason) => reason,
                        _ => ExitReason::Halt,
                    };
                    let (status, protocol_failure) =
                        entry_state.unwrap_or_else(|| (state.exit_status(), hook.failure()));
                    check_execution(&config, exit_reason, status, protocol_failure)?;
                    return Err(package_detach_fault(&diagnostics).unwrap_or_else(|| {
                        FirstFailure::new(FailurePhase::Shutdown, "module-detach", detail)
                    }));
                }
                Err(error) => return Err(package_failure(error)),
            };

            // The IAT report counts package-export slots. Host-service
            // bindings share the same IAT but are recorded only in the
            // disposition diagnostics, so both sets must be included.
            let service_imports = result
                .diagnostics
                .imports
                .iter()
                .filter(|import| matches!(import.disposition, ImportDisposition::Service { .. }))
                .count();
            let tls_callbacks = result
                .diagnostics
                .initialization
                .iter()
                .filter(|record| {
                    matches!(
                        record.phase,
                        xenora_loader::InitializationPhase::TlsCallback { .. }
                    )
                })
                .count();
            if let Some(milestone) = milestones.iter_mut().find_map(|milestone| match milestone {
                Milestone::PackageInitialized { records } => Some(records),
                _ => None,
            }) {
                *milestone = result.diagnostics.initialization.len();
            }
            milestones.push(Milestone::PackageShutdown {
                records: result.diagnostics.shutdown.len(),
            });
            detach_failure = package_detach_fault(&result.diagnostics);
            (
                result.imports.written_slot_count() + service_imports,
                tls_callbacks,
                result.execution,
                result.dbt_metrics,
            )
        };

        let (exit_status, protocol_failure) =
            entry_state.unwrap_or_else(|| (state.exit_status(), hook.failure()));
        check_execution(
            &config,
            execution.exit_reason,
            exit_status,
            protocol_failure,
        )?;
        if let Some(failure) = detach_failure {
            return Err(failure);
        }
        if let Some(error) = hook.failure() {
            return Err(FirstFailure::new(
                FailurePhase::Shutdown,
                "persistent-session",
                error,
            ));
        }

        milestones.push(Milestone::Exited {
            reason: execution.exit_reason.to_string(),
            instructions: execution.instructions_executed,
        });

        hook.verify(&state).map_err(|error| {
            FirstFailure::new(FailurePhase::Shutdown, "persistent-session", error)
        })?;

        let open_handles = state.open_handle_count();
        if open_handles != 0 {
            return Err(FirstFailure::new(
                FailurePhase::Shutdown,
                "open-handles",
                format!("{open_handles} guest handles remain after process exit"),
            ));
        }

        Ok(LaunchOutcome {
            application: config.name,
            modules: config.modules.len(),
            gaming_runtime: config.gaming_runtime,
            storage_scope,
            graphics_backend: config.graphics,
            milestones,
            bound_imports,
            tls_callbacks,
            diagnostics: LaunchDiagnostics {
                entry_guest_steps: execution.instructions_executed,
                dbt,
            },
            exit_reason: execution.exit_reason,
            exit_status,
            open_handles,
            standard_output: state.standard_output(),
            standard_error: state.standard_error(),
        })
    }
}

/// Run one application in a fresh session.
pub fn run(config: ApplicationConfig) -> Result<StartupReport, FirstFailure> {
    RuntimeSession::new(config)?.launch()
}

fn record_loader_event(milestones: &mut Vec<Milestone>, event: StartupEvent) {
    match event {
        StartupEvent::Parsed {
            sections,
            entry_rva,
        } => milestones.push(Milestone::Parsed {
            sections,
            entry_rva,
        }),
        StartupEvent::Mapped { entry_va } => milestones.push(Milestone::Mapped { entry_va }),
        StartupEvent::Relocated { applied_dir64 } => {
            milestones.push(Milestone::Relocated { applied_dir64 });
        }
        StartupEvent::ImportsBound { count } => {
            milestones.push(Milestone::ImportsBound { count });
        }
        StartupEvent::TlsCompleted {
            callbacks,
            native_steps,
        } => milestones.push(Milestone::TlsCompleted {
            callbacks,
            native_steps,
        }),
        StartupEvent::Entering { step_limit } => {
            milestones.push(Milestone::Entering { step_limit });
        }
    }
}

fn check_execution(
    config: &ApplicationConfig,
    exit_reason: ExitReason,
    status: Option<u32>,
    protocol_failure: Option<String>,
) -> Result<(), FirstFailure> {
    if let Some(error) = protocol_failure {
        return Err(FirstFailure::new(
            FailurePhase::Execution,
            "persistent-session-abi",
            error,
        ));
    }
    if exit_reason != ExitReason::ProcessExit(config.expected_exit_code) {
        return Err(FirstFailure::new(
            FailurePhase::Execution,
            "unexpected-exit",
            format!(
                "expected ProcessExit({}), observed {exit_reason}",
                config.expected_exit_code,
            ),
        ));
    }
    if status != Some(config.expected_exit_code) {
        return Err(FirstFailure::new(
            FailurePhase::Execution,
            "exit-status-mismatch",
            format!(
                "the guest service state reports {status:?}, expected {}",
                config.expected_exit_code,
            ),
        ));
    }
    Ok(())
}

fn package_detach_fault(diagnostics: &StartupDiagnostics) -> Option<FirstFailure> {
    diagnostics
        .shutdown
        .iter()
        .find_map(|record| match (record.phase, record.outcome) {
            (InitializationPhase::DllDetach, InitializationOutcome::Returned(_))
            | (InitializationPhase::TlsDetach { .. }, InitializationOutcome::Completed) => None,
            _ => Some(FirstFailure::new(
                FailurePhase::Shutdown,
                "module-detach",
                format!(
                    "{} {:?} stopped with {:?}",
                    record.file_name, record.phase, record.outcome,
                ),
            )),
        })
}

fn package_failure(error: PackageStartupError) -> FirstFailure {
    use PackageStartupError as E;
    let (phase, code) = match &error {
        E::InvalidLayout(_) | E::Layout(_) | E::ImageNotPlaced { .. } => {
            (FailurePhase::Package, "invalid-layout")
        }
        E::Graph(_) | E::InvalidDependencyGraph(_) => (FailurePhase::Package, "module-graph"),
        E::Pe(_) => (FailurePhase::Package, "image-parse"),
        E::Map(_) | E::Memory(_) => (FailurePhase::Package, "guest-memory"),
        E::Relocate(_) => (FailurePhase::Package, "relocation"),
        E::Exceptions(_) => (FailurePhase::Package, "exception-registration"),
        E::Bind(_) => (FailurePhase::Imports, "import-binding"),
        E::Tls(_) => (FailurePhase::Initialization, "tls-preparation"),
        E::InitializationPlan(_) => (FailurePhase::Initialization, "initialization-plan"),
        E::UnresolvedImports(_) => (FailurePhase::Imports, "unresolved-imports"),
        E::ImportBinding { .. } => (FailurePhase::Imports, "import-write"),
        E::Initialization { .. } | E::Entry(_) => {
            (FailurePhase::Initialization, "guest-initialization")
        }
        E::Jit(_) => (FailurePhase::Execution, "jit-allocation"),
    };
    FirstFailure::new(phase, code, error.to_string())
}
