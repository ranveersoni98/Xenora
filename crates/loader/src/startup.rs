// SPDX-License-Identifier: GPL-3.0-or-later

//! Process startup for trusted, original PE32+ fixtures.

use std::ops::Range;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use crate::dbt::DbtMetrics;
use crate::tls::{TlsError, setup_tls_avoiding};
use crate::{
    CpuState, DbtEngine, ExecutionResult, ExitReason, ImportRegistry, LoadedImage, MemoryError,
    MemoryPermissions, ParsedPe, PeError, RelocationReport, apply_relocations,
    execute_tls_callbacks, parse_tls_directory,
};

/// Minimum startup stack and the fixed stack used by explicit packages.
pub(crate) const STACK_SIZE: usize = 64 * 1024;
const STACK_ALLOCATION_GRANULARITY: u64 = 64 * 1024;
const MAX_HOSTED_STACK_RESERVE: u64 = 8 * 1024 * 1024;
const RETURN_SENTINEL_PAGE_SIZE: usize = 0x1000;
/// The TEB is placed this far above the TLS base and spans two 4 KiB pages.
const TEB_OFFSET: u64 = 0x10000;
const TEB_SIZE: usize = 0x2000;
// Win64 TEB fields (NT_TIB prefix plus the TLS slot) written by the harness.
const TEB_STACK_BASE: u64 = 0x08;
const TEB_STACK_LIMIT: u64 = 0x10;
const TEB_SELF: u64 = 0x30;
pub(crate) const TEB_TLS_POINTER: u64 = 0x58;

/// Guest addresses reserved by the fixture harness.
pub struct StartupLayout {
    pub image_base: u64,
    /// End of the fixture stack. Must be 16-byte aligned. Single-executable
    /// startup maps the PE reserve eagerly, with a 64 KiB minimum and an
    /// 8 MiB limit. The runtime does not grow the stack through guard pages.
    pub stack_top: u64,
    pub tls_base: u64,
}

impl StartupLayout {
    /// Derive the initial stack bounds without mapping guest memory.
    ///
    /// Pass the executable bytes for single-image startup, which uses the PE
    /// stack reserve. Pass `None` for an explicit package's fixed stack.
    pub fn stack_range(&self, executable: Option<&[u8]>) -> std::io::Result<Range<u64>> {
        let stack_size = if let Some(bytes) = executable {
            let (_, stack_sizes) = ParsedPe::parse_with_stack_sizes(bytes)
                .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?;
            hosted_stack_size(stack_sizes)?
        } else {
            STACK_SIZE
        };
        thread_stack_range(self.stack_top, stack_size).ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "the guest stack underflows address zero",
            )
        })
    }

    /// Return the thread-local storage array bounds if they fit.
    pub fn tls_array_range(&self) -> Option<Range<u64>> {
        Some(
            self.tls_base
                ..self
                    .tls_base
                    .checked_add(crate::tls::TLS_ARRAY_SIZE as u64)?,
        )
    }

    /// Return the Win64 thread environment block bounds if they fit.
    pub fn teb_range(&self) -> Option<Range<u64>> {
        thread_teb_range(self.tls_base)
    }
}

pub struct StartupResult {
    pub image: LoadedImage,
    pub relocations: RelocationReport,
    pub bound_imports: usize,
    pub tls_callbacks: usize,
    pub execution: ExecutionResult,
    pub dbt_metrics: DbtMetrics,
}

/// Completed startup phases and the transition to the guest entry.
pub enum StartupEvent {
    Parsed {
        sections: usize,
        entry_rva: u32,
    },
    Mapped {
        entry_va: u64,
    },
    Relocated {
        applied_dir64: usize,
    },
    ImportsBound {
        count: usize,
    },
    TlsCompleted {
        callbacks: usize,
        native_steps: usize,
    },
    Entering {
        step_limit: usize,
    },
}

/// Map, rebase and bind a trusted synthetic fixture, then run its TLS callbacks
/// and entry point. Candidate inspection uses the static probe separately.
pub fn run_synthetic_startup(
    bytes: &[u8],
    layout: StartupLayout,
    imports: ImportRegistry,
    entry_budget: usize,
) -> Result<StartupResult, Box<dyn std::error::Error>> {
    run_synthetic_startup_with_observer(bytes, layout, imports, entry_budget, |_| {})
}

/// Run a trusted synthetic fixture and report milestones in execution order.
pub fn run_synthetic_startup_with_observer(
    bytes: &[u8],
    layout: StartupLayout,
    imports: ImportRegistry,
    entry_budget: usize,
    observe: impl FnMut(StartupEvent),
) -> Result<StartupResult, Box<dyn std::error::Error>> {
    run_startup_with(
        bytes,
        layout,
        imports,
        entry_budget,
        crate::pe::DEFAULT_MAPPED_IMAGE_BUDGET,
        None,
        observe,
        #[cfg(test)]
        |_| {},
        DbtEngine::run,
    )
}

/// Run a trusted synthetic fixture with the entry point driven by the
/// deterministic cooperative scheduler.
///
/// The scheduler runs one guest thread at a time, so a guest that creates a
/// thread with `CreateThread` runs to completion with every thread taking
/// turns. The entry point and the threads it creates share one instruction
/// budget.
///
/// The state must be the one the import registry was built with: the
/// scheduler finds the guest's threads through it.
pub fn run_synthetic_startup_scheduled(
    bytes: &[u8],
    layout: StartupLayout,
    imports: ImportRegistry,
    state: std::sync::Arc<crate::services::ServicesState>,
    entry_budget: usize,
    quantum: usize,
    observe: impl FnMut(StartupEvent),
) -> Result<StartupResult, Box<dyn std::error::Error>> {
    run_synthetic_startup_scheduled_with_budget(
        bytes,
        layout,
        imports,
        state,
        entry_budget,
        quantum,
        crate::pe::DEFAULT_MAPPED_IMAGE_BUDGET,
        observe,
    )
}

/// Run scheduled startup with a caller-selected budget for mapped PE bytes.
#[allow(clippy::too_many_arguments)]
pub fn run_synthetic_startup_scheduled_with_budget(
    bytes: &[u8],
    layout: StartupLayout,
    imports: ImportRegistry,
    state: std::sync::Arc<crate::services::ServicesState>,
    entry_budget: usize,
    quantum: usize,
    mapped_image_budget: u64,
    observe: impl FnMut(StartupEvent),
) -> Result<StartupResult, Box<dyn std::error::Error>> {
    run_startup_with(
        bytes,
        layout,
        imports,
        entry_budget,
        mapped_image_budget,
        Some(&state),
        observe,
        #[cfg(test)]
        |_| {},
        |engine, entry_cpu, memory, budget| {
            // Diagnostic engine A/B switch: `XENORA_ENGINE=interpreter`
            // runs the scheduled entry point on the interpreter instead
            // of DBT slices (identical budgets/scheduler), to isolate
            // DBT translation divergences from scheduler behaviour.
            eprintln!(
                "[engine-switch] XENORA_ENGINE={:?}",
                std::env::var_os("XENORA_ENGINE")
            );
            if std::env::var_os("XENORA_ENGINE").is_some_and(|v| v == "interpreter") {
                eprintln!(
                    "[engine-switch] XENORA_ENGINE=interpreter: scheduled entry on interpreter"
                );
                let registry = engine
                    .import_registry
                    .as_ref()
                    .expect("startup engine import registry");
                return match crate::scheduler::Scheduler::new(
                    std::sync::Arc::clone(&state),
                    quantum,
                )
                .run_interpreter(registry, memory, entry_cpu, budget)
                {
                    Ok(report) => ExecutionResult {
                        instructions_executed: report.instructions,
                        final_state: report.main,
                        exit_reason: scheduled_exit_reason(report.outcome),
                    },
                    Err(reason) => ExecutionResult {
                        instructions_executed: 0,
                        final_state: entry_cpu.clone(),
                        exit_reason: reason,
                    },
                };
            }
            match crate::scheduler::Scheduler::new(std::sync::Arc::clone(&state), quantum)
                .run(engine, memory, entry_cpu, budget)
            {
                Ok(report) => ExecutionResult {
                    instructions_executed: report.instructions,
                    final_state: report.main,
                    exit_reason: scheduled_exit_reason(report.outcome),
                },
                Err(reason) => ExecutionResult {
                    instructions_executed: 0,
                    final_state: entry_cpu.clone(),
                    exit_reason: reason,
                },
            }
        },
    )
}

/// Run scheduled startup with the guest entry point interpreted instead of
/// translated. TLS callbacks, when a fixture has them, still use the hosted
/// DBT engine because TLS setup predates scheduler ownership; the XGameSave
/// fixtures have no TLS callbacks, so their entry-point service path is fully
/// interpreted. This helper exists so service witnesses can cover both CPU
/// engines without duplicating PE startup code.
#[allow(clippy::too_many_arguments)]
pub fn run_synthetic_startup_interpreted_scheduled(
    bytes: &[u8],
    layout: StartupLayout,
    imports: ImportRegistry,
    state: std::sync::Arc<crate::services::ServicesState>,
    entry_budget: usize,
    quantum: usize,
    observe: impl FnMut(StartupEvent),
) -> Result<StartupResult, Box<dyn std::error::Error>> {
    run_startup_with(
        bytes,
        layout,
        imports,
        entry_budget,
        crate::pe::DEFAULT_MAPPED_IMAGE_BUDGET,
        Some(&state),
        observe,
        #[cfg(test)]
        |_| {},
        |engine, entry_cpu, memory, budget| {
            let registry = engine
                .import_registry
                .as_ref()
                .expect("startup engine import registry");
            match crate::scheduler::Scheduler::new(std::sync::Arc::clone(&state), quantum)
                .run_interpreter(registry, memory, entry_cpu, budget)
            {
                Ok(report) => ExecutionResult {
                    instructions_executed: report.instructions,
                    final_state: report.main,
                    exit_reason: scheduled_exit_reason(report.outcome),
                },
                Err(reason) => ExecutionResult {
                    instructions_executed: 0,
                    final_state: entry_cpu.clone(),
                    exit_reason: reason,
                },
            }
        },
    )
}

/// The guest's exit reason from the scheduler's report of how the run ended.
fn scheduled_exit_reason(outcome: crate::scheduler::Outcome) -> ExitReason {
    use crate::scheduler::Outcome;
    match outcome {
        Outcome::Halted => ExitReason::Halt,
        Outcome::AllThreadsExited => ExitReason::Halt,
        Outcome::BudgetExhausted => ExitReason::StepLimitExceeded,
        Outcome::Deadlock { .. } => ExitReason::GuestBlocked,
        Outcome::Fault { reason, .. } => reason,
    }
}

#[cfg(test)]
#[derive(Clone, Copy)]
enum StartupStage {
    ValidateLayout,
    Parse,
    Map,
    Relocate,
    RegisterExceptions,
    BindImports,
    SetupTls,
    SetupExecution,
    RunTls,
    RunEntry,
}

/// Apple `QOS_CLASS_USER_INITIATED` raw value (`<sys/qos.h>`), mirroring
/// the transcription in `storage_batch_workers.rs`: local because
/// `tasks.rs` exports only BACKGROUND/UTILITY, and setting goes through
/// `apply_host_qos`, which already honors `XENORA_HOST_QOS=0`.
const QOS_CLASS_USER_INITIATED: u32 = 0x19;
/// Apple `QOS_CLASS_DEFAULT` raw value (`<sys/qos.h>`), used only as the
/// restore fallback for an UNSPECIFIED previous class (see
/// [`guest_qos_restore`]).
const QOS_CLASS_DEFAULT: u32 = 0x15;
/// Apple `QOS_CLASS_USER_INTERACTIVE` raw value (`<sys/qos.h>`): the one
/// known class above USER_INITIATED, never downgraded by promotion.
const QOS_CLASS_USER_INTERACTIVE: u32 = 0x21;
/// Apple `QOS_CLASS_UNSPECIFIED` raw value (`<sys/qos.h>`).
const QOS_CLASS_UNSPECIFIED: u32 = 0x00;

/// Whether host QoS mutation is opted out via `XENORA_HOST_QOS=0`
/// (read once), mirroring `tasks.rs::host_qos_disabled` (private
/// there). Off macOS ARM64 this returns false; the get helper is a
/// no-op there and `apply_host_qos` is a no-op too.
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
fn guest_host_qos_disabled() -> bool {
    static DISABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *DISABLED.get_or_init(|| std::env::var("XENORA_HOST_QOS").is_ok_and(|value| value == "0"))
}

#[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
fn guest_host_qos_disabled() -> bool {
    false
}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
unsafe extern "C" {
    /// `pthread_get_qos_class_np(pthread_t, qos_class_t*, int*)` from
    /// libSystem (`<pthread/qos.h>`, macOS 10.10+).
    fn pthread_get_qos_class_np(
        thread: *mut std::ffi::c_void,
        qos_class: *mut u32,
        relative_priority: *mut i32,
    ) -> i32;
    /// `pthread_self()` from libSystem.
    fn pthread_self() -> *mut std::ffi::c_void;
}

/// Current thread's QoS class, or `None` when it cannot be read
/// (non-macOS ARM64 host, `XENORA_HOST_QOS=0`, or a get failure):
/// promotion is then skipped rather than guessed.
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
fn guest_current_host_qos() -> Option<u32> {
    if guest_host_qos_disabled() {
        return None;
    }
    let mut current = QOS_CLASS_UNSPECIFIED;
    // SAFETY: `pthread_self` returns the calling thread handle; the
    // output pointer refers to a live stack variable for the call.
    let error =
        unsafe { pthread_get_qos_class_np(pthread_self(), &mut current, std::ptr::null_mut()) };
    if error == 0 { Some(current) } else { None }
}

/// No-op counterpart of `guest_current_host_qos` off macOS ARM64.
#[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
fn guest_current_host_qos() -> Option<u32> {
    None
}

/// Promotion target for the host thread running guest code:
/// USER_INITIATED from UNSPECIFIED/BACKGROUND/UTILITY/DEFAULT only.
/// Guest threads are virtual (cooperative scheduler, one host
/// thread), so this thread is the one that must not sit at
/// default/utility QoS and risk efficiency-core placement under
/// load. USER_INITIATED itself, USER_INTERACTIVE and unknown
/// classes are left untouched (never downgrade), as is everything
/// under the `XENORA_HOST_QOS=0` opt-out.
fn guest_qos_promotion(current: u32, disabled: bool) -> Option<u32> {
    use crate::tasks::{QOS_CLASS_BACKGROUND, QOS_CLASS_UTILITY};
    if disabled {
        return None;
    }
    match current {
        QOS_CLASS_UNSPECIFIED | QOS_CLASS_BACKGROUND | QOS_CLASS_UTILITY | QOS_CLASS_DEFAULT => {
            Some(QOS_CLASS_USER_INITIATED)
        }
        _ => None,
    }
}

/// QoS class to restore after a promoted run: the saved previous
/// class when it is a known SDK class, else DEFAULT (the effective
/// class behind UNSPECIFIED, and the safe settable fallback).
fn guest_qos_restore(previous: u32) -> u32 {
    use crate::tasks::{QOS_CLASS_BACKGROUND, QOS_CLASS_UTILITY};
    match previous {
        QOS_CLASS_BACKGROUND
        | QOS_CLASS_UTILITY
        | QOS_CLASS_DEFAULT
        | QOS_CLASS_USER_INITIATED
        | QOS_CLASS_USER_INTERACTIVE => previous,
        _ => QOS_CLASS_DEFAULT,
    }
}

/// RAII guard raising the calling host thread to USER_INITIATED for
/// one guest startup and restoring its saved previous QoS on drop,
/// on every return path of `run_startup_with`. Without this the
/// thread running guest TLS/entry (and, via the cooperative
/// scheduler, every guest worker) stays at whatever class the
/// spawner gave it — typically DEFAULT or UTILITY — and can be
/// placed on efficiency cores under load. Background DS/pipeline
/// workers are separate threads and are deliberately not promoted:
/// they stay at UTILITY by design. No-op when the current class is
/// already at/above USER_INITIATED, when `XENORA_HOST_QOS=0`, or off
/// macOS ARM64.
struct GuestExecutionQosGuard {
    previous: Option<u32>,
}

impl GuestExecutionQosGuard {
    fn promote() -> Self {
        let Some(current) = guest_current_host_qos() else {
            return Self { previous: None };
        };
        match guest_qos_promotion(current, guest_host_qos_disabled()) {
            Some(target) => {
                crate::tasks::apply_host_qos(target);
                Self {
                    previous: Some(current),
                }
            }
            None => Self { previous: None },
        }
    }
}

impl Drop for GuestExecutionQosGuard {
    fn drop(&mut self) {
        if let Some(previous) = self.previous.take() {
            crate::tasks::apply_host_qos(guest_qos_restore(previous));
        }
    }
}

/// RAII startup-window elevation for the loader worker pools
/// (DirectStorage, PSO prewarm, task queues), complementing
/// [`GuestExecutionQosGuard`]'s promotion of this calling thread.
/// While a window is active, `tasks::apply_host_qos` floors
/// BACKGROUND/UTILITY pool requests at DEFAULT (see
/// `tasks::startup_qos_floor`), so guest `THREAD_PRIORITY_IDLE` work
/// and compile bursts do not starve at idle QoS during startup; the
/// guest-visible priority stays recorded verbatim and cooperative
/// scheduling is unchanged.
///
/// The window releases on the steady-world signal — 30 distinct
/// advancing presents with at least 100 milestone draws, or the
/// 3600-present fallback — sampled from the existing graphics
/// milestone counters by a watcher thread at a 50 ms cadence (no new
/// counters, no spinning; the scheduler's own milestone snapshots use
/// the same source). Drop stops the watcher, joins it, and ends the
/// window, so every return path of `run_startup_with` releases the
/// floor. Runs without scheduler state (unscheduled synthetic
/// startup) have no counters to sample: the window then falls back to
/// the guard's whole-run lifetime. Package startup (`package.rs`)
/// does not go through `run_startup_with` and does not begin a window
/// here.
struct StartupQosElevationGuard {
    generation: u64,
    stop: Arc<AtomicBool>,
    watcher: Option<std::thread::JoinHandle<()>>,
}

impl StartupQosElevationGuard {
    fn begin(state: Option<&Arc<crate::services::ServicesState>>) -> Self {
        let generation = crate::tasks::begin_startup_qos_elevation();
        let stop = Arc::new(AtomicBool::new(false));
        let watcher = state.and_then(|state| {
            let state = Arc::clone(state);
            let stop = Arc::clone(&stop);
            std::thread::Builder::new()
                .name("xenora-startup-qos".into())
                .spawn(move || {
                    while !stop.load(Ordering::Relaxed) {
                        std::thread::sleep(Duration::from_millis(50));
                        if stop.load(Ordering::Relaxed) {
                            break;
                        }
                        let counters = match state.graphics.lock() {
                            Ok(graphics) => graphics.milestone_counters(),
                            Err(_) => continue,
                        };
                        if crate::tasks::note_startup_frame(generation, counters.0, counters.2) {
                            break;
                        }
                    }
                })
                .ok()
        });
        Self {
            generation,
            stop,
            watcher,
        }
    }
}

impl Drop for StartupQosElevationGuard {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(watcher) = self.watcher.take() {
            let _ = watcher.join();
        }
        crate::tasks::end_startup_qos_elevation(self.generation);
    }
}

/// The shared startup, with the entry point left to the caller to run.
#[allow(clippy::too_many_arguments)]
fn run_startup_with(
    bytes: &[u8],
    layout: StartupLayout,
    mut imports: ImportRegistry,
    entry_budget: usize,
    mapped_image_budget: u64,
    scheduler_state: Option<&Arc<crate::services::ServicesState>>,
    mut observe: impl FnMut(StartupEvent),
    #[cfg(test)] mut stage_finished: impl FnMut(StartupStage),
    run_entry: impl FnOnce(
        &mut DbtEngine,
        &mut CpuState,
        &mut crate::memory::GuestMemory,
        usize,
    ) -> ExecutionResult,
) -> Result<StartupResult, Box<dyn std::error::Error>> {
    // Guest execution runs on this host thread (guest workers are
    // virtual threads on the cooperative scheduler), so raise it to
    // USER_INITIATED for the run and restore on return; see
    // `GuestExecutionQosGuard`.
    let _guest_qos = GuestExecutionQosGuard::promote();
    // Elevate the loader worker pools for the startup window (see
    // `StartupQosElevationGuard`). Declared after `_guest_qos` so it
    // drops first: the guest-thread QoS restore below then runs with
    // the elevation floor already lifted and restores exactly.
    let _startup_elevation = StartupQosElevationGuard::begin(scheduler_state);
    if !layout.stack_top.is_multiple_of(16) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "fixture stack top must be 16-byte aligned",
        )
        .into());
    }
    // Reject an impossible minimum layout before parsing or mapping anything.
    layout_regions(layout.stack_top, layout.tls_base)?;
    #[cfg(test)]
    stage_finished(StartupStage::ValidateLayout);
    let (pe, stack_sizes) = ParsedPe::parse_with_stack_sizes(bytes)?;
    #[cfg(test)]
    stage_finished(StartupStage::Parse);
    observe(StartupEvent::Parsed {
        sections: pe.sections.len(),
        entry_rva: pe.entry_point_rva,
    });
    let stack_size = hosted_stack_size(stack_sizes)?;
    let (stack_base, teb_base) =
        layout_regions_with_stack_size(layout.stack_top, layout.tls_base, stack_size)?;
    let mut image = pe.load_at_base(bytes, layout.image_base, mapped_image_budget)?;
    let pe = &image.pe;
    let image_base_field = image.image_base_field;
    let memory = &mut image.memory;
    memory
        .fetch_instruction_byte(image.entry_point)
        .map_err(|_| PeError::InvalidEntryPoint)?;
    #[cfg(test)]
    stage_finished(StartupStage::Map);
    observe(StartupEvent::Mapped {
        entry_va: image.entry_point,
    });

    let relocations = apply_relocations(pe, bytes, layout.image_base, memory)?;
    // The mapped optional header names the base the image is loaded at. This
    // is written after the relocations so that an entry aimed at the field
    // itself cannot leave it holding anything else.
    memory
        .write_u64_bypass(image_base_field, layout.image_base)
        .map_err(PeError::SectionMappingError)?;
    #[cfg(test)]
    stage_finished(StartupStage::Relocate);
    observe(StartupEvent::Relocated {
        applied_dir64: relocations.applied_dir64,
    });
    memory.main_image = Some(crate::memory::MainImage {
        base: layout.image_base,
        size: pe.size_of_image,
        entry_point: image.entry_point,
    });
    if let Some(state) = scheduler_state {
        state.set_build_hash(crate::engagement::build_hash_hex(bytes));
    }
    crate::exceptions::register_exception_directory(
        bytes,
        layout.image_base,
        pe.size_of_image,
        memory,
    )
    .map_err(|why| std::io::Error::new(std::io::ErrorKind::InvalidData, why))?;
    #[cfg(test)]
    stage_finished(StartupStage::RegisterExceptions);
    // This runtime commits the bounded stack up front. Claim it before TLS
    // and import binding so their allocations cannot overlap its reserve.
    // Guest _chkstk probes write guard pages below the TEB StackLimit, so
    // map a reserve under the stack base and point StackLimit at it.
    const MAIN_STACK_RESERVE: u64 = 0x100_0000;
    let stack_reserve_base = stack_base - MAIN_STACK_RESERVE;
    memory.map_region(
        stack_reserve_base,
        stack_size + MAIN_STACK_RESERVE as usize,
        MemoryPermissions::READ_WRITE,
    )?;
    // The thread's TLS array, data block and environment block belong to
    // thread initialization, which Windows performs before the process heap
    // serves its first allocation. Binding imports allocates from the guest
    // heap for service state, and the dynamic allocator scans upward from
    // the same base the harness layout gives the TLS array, so the thread
    // complex is claimed first: a heap allocation landing where the array
    // belongs would otherwise fail the TLS setup of any image that uses
    // static TLS, and the TEB of any image at all. The array exists for
    // every thread, whether or not the image has a TLS directory.
    memory.map_region(
        layout.tls_base,
        crate::tls::TLS_ARRAY_SIZE,
        MemoryPermissions::READ_WRITE,
    )?;
    let tls = parse_tls_directory(bytes, pe)?;
    let static_template = if let Some(tls) = &tls {
        Some(setup_tls_avoiding(
            tls,
            layout.image_base,
            pe.image_base,
            memory,
            layout.tls_base,
            Some(teb_base..teb_base + TEB_SIZE as u64),
        )?)
    } else {
        None
    };
    map_teb(
        memory,
        teb_base,
        layout.stack_top,
        layout.tls_base,
        stack_reserve_base,
    )?;
    // Match explicit-package startup: publish the initial image's static TLS
    // template before executing callbacks or guest entry. The worker setup
    // path already allocates independent storage for every published slot.
    if let Some(state) = scheduler_state {
        state.set_static_tls_templates(static_template.into_iter().collect());
    }
    #[cfg(test)]
    stage_finished(StartupStage::SetupTls);
    let bound_imports = imports.bind_imports(pe, bytes, layout.image_base, memory)?;
    #[cfg(test)]
    stage_finished(StartupStage::BindImports);
    observe(StartupEvent::ImportsBound {
        count: bound_imports,
    });
    // Keep guest code and data out of the page that holds the return
    // addresses the engine intercepts. An image or layout that already covers
    // it is refused here, and a later guest allocation there fails.
    memory.map_region(
        crate::imports::RETURN_SENTINEL_PAGE,
        RETURN_SENTINEL_PAGE_SIZE,
        MemoryPermissions::NO_ACCESS,
    )?;

    let mut engine = DbtEngine::new_hosted()?;
    // Optional on-disk translation cache (`XENORA_DBT_CACHE_DIR`): every
    // boot otherwise retranslates the whole image. Identity covers the
    // translator revision and the guest image digest, and every restored
    // block is verified before publication, so a stale entry is rejected
    // rather than misused. Off unless the directory is named.
    if let Some(root) = std::env::var_os("XENORA_DBT_CACHE_DIR") {
        match crate::dbt_cache::PersistentTranslationCache::open(
            std::path::PathBuf::from(root),
            crate::dbt_cache::CacheLimits::default(),
        ) {
            Ok(cache) => {
                engine.attach_persistent_cache(cache, crate::dbt_cache::default_identity(bytes))
            }
            Err(error) => eprintln!("[dbt-cache] not attached: {error}"),
        }
    }
    engine.set_import_registry(imports);

    #[cfg(test)]
    stage_finished(StartupStage::SetupExecution);
    let mut tls_cpu = CpuState::new(image.entry_point, layout.stack_top);
    tls_cpu.gs_base = teb_base;
    let mut tls_callbacks = 0;
    let mut exited_in_tls = None;
    if let Some(tls) = &tls {
        // One callback at a time, so that a callback which ends the process
        // is seen as an exit and not as a fault, and the callbacks that
        // finished before it are counted.
        for callback in &tls.callbacks {
            match execute_tls_callbacks(
                std::slice::from_ref(callback),
                layout.image_base,
                pe.image_base,
                layout.stack_top,
                &mut tls_cpu,
                memory,
                &mut engine,
            ) {
                Ok(_) => tls_callbacks += 1,
                Err(TlsError::CallbackExecutionFault(ExitReason::ProcessExit(status))) => {
                    exited_in_tls = Some(status);
                    break;
                }
                Err(error) => return Err(error.into()),
            }
        }
    }

    #[cfg(test)]
    stage_finished(StartupStage::RunTls);
    observe(StartupEvent::TlsCompleted {
        callbacks: tls_callbacks,
        native_steps: engine.metrics.instructions_executed,
    });
    if let Some(status) = exited_in_tls {
        // The process ended before its entry point: the remaining callbacks
        // and the entry point do not run, and this is an ordinary outcome.
        return Ok(StartupResult {
            image,
            relocations,
            bound_imports,
            tls_callbacks,
            execution: ExecutionResult {
                instructions_executed: 0,
                final_state: tls_cpu,
                exit_reason: ExitReason::ProcessExit(status),
            },
            dbt_metrics: engine.metrics,
        });
    }
    // Register the main image in the dynamic module catalog so guest
    // worker threads receive THREAD_ATTACH TLS callbacks (the exe CRT
    // thread init sets each new thread's TLS index/flag; without this the
    // exe thread_local guard faults on workers — wave-35/36 int3).
    if let Some(registry) = engine.import_registry.as_ref() {
        let delta = (layout.image_base as i128) - (pe.image_base as i128);
        let callbacks: Vec<u64> = tls
            .as_ref()
            .map(|t| {
                t.callbacks
                    .iter()
                    .map(|cb| (*cb as i128 + delta) as u64)
                    .collect()
            })
            .unwrap_or_default();
        let registration = crate::services::modules::DynamicModuleRegistration {
            name: "main.exe".to_string(),
            base: layout.image_base,
            size: pe.size_of_image,
            exports: None,
            detach: Some(crate::services::modules::DetachInit {
                tls_callbacks: callbacks.clone(),
                dll_main: 0,
            }),
            batch_members: Vec::new(),
        };
        match crate::services::modules::register_dynamic_module(registry, registration) {
            Ok(_) => {
                if std::env::var_os("XENORA_TLS_ATTACH_TRACE").is_some() {
                    eprintln!(
                        "[tls-attach] registered main image base={:#x} tls_callbacks={}",
                        layout.image_base,
                        callbacks.len()
                    );
                }
            }
            Err(e) => {
                eprintln!("[tls-attach] main image registration failed: {e:?}");
            }
        }
    }

    observe(StartupEvent::Entering {
        step_limit: entry_budget,
    });

    // Model function entry with the Win64 32-byte home area and return slot.
    // An entry point may end with HLT, call ExitProcess, or return: the
    // return slot holds the address that ends the process with EAX.
    memory.write_u64_bypass(layout.stack_top - 40, crate::imports::ENTRY_RETURN)?;
    let mut entry_cpu = CpuState::new(image.entry_point, layout.stack_top - 40);
    entry_cpu.gs_base = teb_base;
    let execution = run_entry(&mut engine, &mut entry_cpu, memory, entry_budget);
    #[cfg(test)]
    stage_finished(StartupStage::RunEntry);
    Ok(StartupResult {
        image,
        relocations,
        bound_imports,
        tls_callbacks,
        execution,
        dbt_metrics: engine.metrics,
    })
}

/// Validate the harness layout and return `(stack_base, teb_base)`.
///
fn hosted_stack_size(sizes: crate::pe::PeStackSizes) -> std::io::Result<usize> {
    use std::io::{Error, ErrorKind};

    if sizes.reserve != 0 && sizes.commit > sizes.reserve {
        return Err(Error::new(
            ErrorKind::InvalidData,
            format!(
                "PE stack commit {:#x} exceeds its declared reserve {:#x}",
                sizes.commit, sizes.reserve
            ),
        ));
    }
    // Some original PE fixtures leave the reserve zero. Keep the historical
    // minimum for them and cover any declared commit as well.
    let reserve = sizes.reserve.max(sizes.commit).max(STACK_SIZE as u64);
    if reserve > MAX_HOSTED_STACK_RESERVE {
        return Err(Error::new(
            ErrorKind::InvalidData,
            format!(
                "PE stack reserve {reserve:#x} exceeds the hosted limit {MAX_HOSTED_STACK_RESERVE:#x}"
            ),
        ));
    }
    Ok((reserve.div_ceil(STACK_ALLOCATION_GRANULARITY) * STACK_ALLOCATION_GRANULARITY) as usize)
}

/// Calculate the fixed minimum stack and TEB layout used by packages.
pub(crate) fn layout_regions(stack_top: u64, tls_base: u64) -> Result<(u64, u64), MemoryError> {
    layout_regions_with_stack_size(stack_top, tls_base, STACK_SIZE)
}

/// The stack and TEB ranges must fit in the address space and be disjoint.
fn layout_regions_with_stack_size(
    stack_top: u64,
    tls_base: u64,
    stack_size: usize,
) -> Result<(u64, u64), MemoryError> {
    let stack = thread_stack_range(stack_top, stack_size).ok_or(MemoryError::Overflow)?;
    let teb = thread_teb_range(tls_base).ok_or(MemoryError::Overflow)?;
    if teb.start < stack.end && stack.start < teb.end {
        return Err(MemoryError::OverlappingRegion {
            base: teb.start,
            size: TEB_SIZE as u64,
        });
    }
    Ok((stack.start, teb.start))
}

fn thread_stack_range(stack_top: u64, stack_size: usize) -> Option<Range<u64>> {
    Some(stack_top.checked_sub(stack_size as u64)?..stack_top)
}

fn thread_teb_range(tls_base: u64) -> Option<Range<u64>> {
    let start = tls_base.checked_add(TEB_OFFSET)?;
    Some(start..start.checked_add(TEB_SIZE as u64)?)
}

/// Map the Win64 TEB and write the fields the harness provides.
pub(crate) fn map_teb(
    memory: &mut crate::GuestMemory,
    teb_base: u64,
    stack_top: u64,
    tls_base: u64,
    stack_base: u64,
) -> Result<(), MemoryError> {
    memory.map_region(teb_base, TEB_SIZE, MemoryPermissions::READ_WRITE)?;
    memory.write_u64_bypass(teb_base + TEB_STACK_BASE, stack_top)?;
    memory.write_u64_bypass(teb_base + TEB_STACK_LIMIT, stack_base)?;
    memory.write_u64_bypass(teb_base + TEB_SELF, teb_base)?;
    memory.write_u64_bypass(teb_base + TEB_TLS_POINTER, tls_base)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::GuestMemory;

    fn layout(stack_top: u64, tls_base: u64) -> StartupLayout {
        StartupLayout {
            image_base: 0x1_4000_0000,
            stack_top,
            tls_base,
        }
    }

    #[test]
    fn valid_layout_places_stack_and_teb() {
        let regions = layout_regions(0x2_0001_0000, 0x3_0000_0000);
        assert_eq!(regions, Ok((0x2_0000_0000, 0x3_0001_0000)));
    }

    #[test]
    fn stack_below_zero_is_rejected() {
        assert_eq!(
            layout_regions(0x8000, 0x3_0000_0000),
            Err(MemoryError::Overflow)
        );
    }

    #[test]
    fn teb_address_overflow_is_rejected_not_saturated() {
        for tls_base in [u64::MAX, u64::MAX - 0xFFFF, u64::MAX - TEB_OFFSET - 0x1FFF] {
            assert_eq!(
                layout_regions(0x2_0001_0000, tls_base),
                Err(MemoryError::Overflow),
                "tls_base {tls_base:#x}"
            );
        }
        // The highest TEB that fits ends at u64::MAX: an end of 2^64 is not
        // representable, and GuestMemory could not map that range either.
        let top = u64::MAX - TEB_OFFSET - TEB_SIZE as u64;
        assert!(layout_regions(0x2_0001_0000, top).is_ok());
    }

    #[test]
    fn teb_overlapping_stack_is_rejected() {
        // TEB at 0x2_0000_8000..0x2_0000_A000 lies inside the stack 0x2_0000_0000..0x2_0001_0000.
        let collide = layout(0x2_0001_0000, 0x1_FFFF_8000);
        assert!(matches!(
            layout_regions(collide.stack_top, collide.tls_base),
            Err(MemoryError::OverlappingRegion { .. })
        ));
        // Directly above the stack is fine.
        assert!(layout_regions(0x2_0001_0000, 0x2_0000_0000).is_ok());
    }

    #[test]
    fn invalid_layout_fails_before_parsing() {
        // Empty bytes would fail PE parsing; the layout error must come first.
        let err = run_synthetic_startup(
            &[],
            layout(0x2_0001_0000, u64::MAX),
            ImportRegistry::new(),
            1,
        )
        .err()
        .expect("startup must fail");
        assert_eq!(
            err.downcast_ref::<MemoryError>(),
            Some(&MemoryError::Overflow)
        );
    }

    #[test]
    fn teb_fields_are_at_win64_offsets() {
        let l = layout(0x2_0001_0000, 0x3_0000_0000);
        let (stack_base, teb) = layout_regions(l.stack_top, l.tls_base).unwrap();
        let mut memory = GuestMemory::new();
        map_teb(&mut memory, teb, l.stack_top, l.tls_base, stack_base).unwrap();
        assert_eq!(memory.read_u64(teb + 0x08), Ok(0x2_0001_0000));
        assert_eq!(memory.read_u64(teb + 0x10), Ok(0x2_0000_0000));
        assert_eq!(memory.read_u64(teb + 0x30), Ok(teb));
        assert_eq!(memory.read_u64(teb + 0x58), Ok(0x3_0000_0000));
        assert!(memory.read_u8(teb + TEB_SIZE as u64).is_err());
    }

    #[test]
    fn guest_qos_promotion_table_and_restore_targets() {
        use crate::tasks::{QOS_CLASS_BACKGROUND, QOS_CLASS_UTILITY};
        // SDK raw values (`<sys/qos.h>`), pinned so a transcription
        // slip fails here instead of setting a wrong class.
        // USER_INITIATED mirrors storage_batch_workers.rs's 0x19.
        assert_eq!(QOS_CLASS_USER_INITIATED, 0x19);
        assert_eq!(QOS_CLASS_DEFAULT, 0x15);
        assert_eq!(QOS_CLASS_USER_INTERACTIVE, 0x21);
        assert_eq!(QOS_CLASS_UNSPECIFIED, 0x00);
        assert_eq!(QOS_CLASS_BACKGROUND, 0x09);
        assert_eq!(QOS_CLASS_UTILITY, 0x11);
        for below in [
            QOS_CLASS_UNSPECIFIED,
            QOS_CLASS_BACKGROUND,
            QOS_CLASS_UTILITY,
            QOS_CLASS_DEFAULT,
        ] {
            assert_eq!(
                guest_qos_promotion(below, false),
                Some(QOS_CLASS_USER_INITIATED),
                "class {below:#x} must promote to USER_INITIATED for guest execution"
            );
            assert_eq!(
                guest_qos_promotion(below, true),
                None,
                "XENORA_HOST_QOS=0 opt-out must promote nothing"
            );
        }
        // Already at USER_INITIATED, above it, or unknown: never
        // touched, so a caller thread is never downgraded.
        for at_or_above in [QOS_CLASS_USER_INITIATED, QOS_CLASS_USER_INTERACTIVE, 0x99] {
            assert_eq!(
                guest_qos_promotion(at_or_above, false),
                None,
                "class {at_or_above:#x} must be left alone"
            );
        }
        // Restore: known previous classes round-trip; UNSPECIFIED or
        // unknown falls back to DEFAULT.
        for known in [
            QOS_CLASS_BACKGROUND,
            QOS_CLASS_UTILITY,
            QOS_CLASS_DEFAULT,
            QOS_CLASS_USER_INITIATED,
            QOS_CLASS_USER_INTERACTIVE,
        ] {
            assert_eq!(guest_qos_restore(known), known);
        }
        assert_eq!(guest_qos_restore(QOS_CLASS_UNSPECIFIED), QOS_CLASS_DEFAULT);
        assert_eq!(guest_qos_restore(0x99), QOS_CLASS_DEFAULT);
    }

    /// The promote/restore path executes for real on a spawned
    /// thread (no mock seam exists for `apply_host_qos`): baseline
    /// UTILITY, guard promotes to the pure decision's target, drop
    /// restores the previous class. Off macOS ARM64 or under
    /// `XENORA_HOST_QOS=0` the get helper returns `None` and only
    /// the no-error/restore halves are observable.
    #[test]
    fn guest_qos_guard_promotion_executes_and_restores_on_spawned_thread() {
        use crate::tasks::{QOS_CLASS_UTILITY, apply_host_qos};
        let (before, during, promoted, after) = std::thread::spawn(|| {
            apply_host_qos(QOS_CLASS_UTILITY);
            let before = guest_current_host_qos();
            let (during, promoted) = {
                let guard = GuestExecutionQosGuard::promote();
                let during = guest_current_host_qos();
                let promoted = guard.previous.is_some();
                (during, promoted)
            };
            let after = guest_current_host_qos();
            (before, during, promoted, after)
        })
        .join()
        .unwrap();
        assert_eq!(after, before, "drop must restore the previous QoS");
        if let Some(current) = before {
            match guest_qos_promotion(current, guest_host_qos_disabled()) {
                Some(target) => {
                    assert!(promoted, "class {current:#x} must have promoted");
                    assert_eq!(during, Some(target));
                }
                None => assert!(!promoted, "class {current:#x} must be left alone"),
            }
        }
    }

    /// The elevation guard begins a tasks.rs startup window and ends
    /// it on drop, including with no scheduler state to watch (the
    /// unscheduled synthetic path). The steady-world tracker itself is
    /// pinned in `tasks.rs`; this only pins the guard's begin/drop
    /// pairing on this thread.
    #[test]
    fn startup_qos_elevation_guard_begins_and_ends_window_on_drop() {
        let generation = {
            let guard = StartupQosElevationGuard::begin(None);
            assert!(crate::tasks::startup_qos_elevation_active());
            guard.generation
        };
        assert_ne!(generation, 0);
        // A fresh window after the drop gets a new generation.
        let next = crate::tasks::begin_startup_qos_elevation();
        assert_ne!(next, generation);
        crate::tasks::end_startup_qos_elevation(next);
    }

    #[test]
    fn lxxxiv_single_image_publishes_independent_worker_static_tls() {
        use crate::services::{MockClock, ServicesState, register_standard_services};
        use std::sync::Arc;

        let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
        let mut imports = ImportRegistry::new();
        register_standard_services(&mut imports, Arc::clone(&state));
        imports.register("xenora.dll", "fixture_draw", |_, _, _| Ok(0x42));
        let initial_array = 0x3_0000_0000;
        // The original runtime-services fixture has an empty raw TLS template.
        // Give an in-memory copy initialized bytes and a zero-fill tail.
        let mut fixture = include_bytes!("../../../fixtures/pe/runtime-services.exe").to_vec();
        let payload = [0x12u8, 0x34, 0x56, 0x78, 0x9a, 0xbc, 0xde, 0xf0];
        fixture[0x900..0x908].copy_from_slice(&payload);
        fixture[0x6a0..0x6a8].copy_from_slice(&0x140003100u64.to_le_bytes());
        fixture[0x6a8..0x6b0].copy_from_slice(&0x140003108u64.to_le_bytes());
        fixture[0x6c0..0x6c4].copy_from_slice(&16u32.to_le_bytes());
        let result = run_startup_with(
            &fixture,
            StartupLayout {
                image_base: 0x1_4000_0000,
                stack_top: 0x2_0001_0000,
                tls_base: initial_array,
            },
            imports,
            1_000,
            crate::pe::DEFAULT_MAPPED_IMAGE_BUDGET,
            Some(&state),
            |_| {},
            |_| {},
            |engine, cpu, memory, budget| {
                let templates = state.static_tls_templates();
                assert_eq!(templates.len(), 1);
                let template = templates[0];
                assert_eq!(template.tls_index, 0);
                assert_eq!(template.owner_base, 0);
                assert_eq!(template.template_start, 0x140003100);
                assert_eq!(template.template_len, 8);
                assert_eq!(template.total_size, 24);
                let initial = memory.read_u64(initial_array).unwrap();
                assert_ne!(initial, 0);
                let mut expected = vec![0; 24];
                expected[..8].copy_from_slice(&payload);
                let mut original = vec![0; template.total_size];
                memory.read_bytes(initial, &mut original).unwrap();
                assert_eq!(original, expected);
                // Alter only the initial thread's private copy. The worker
                // must still receive the original image's TLS template.
                memory.write_bytes(initial, &[expected[0] ^ 0xff]).unwrap();
                let mut allocations = Vec::new();
                let mut worker_blocks = Vec::new();
                for _ in 0..2 {
                    let array = memory
                        .map_thread_region(
                            0,
                            crate::tls::TLS_ARRAY_SIZE,
                            MemoryPermissions::READ_WRITE,
                        )
                        .unwrap();
                    allocations.push(array);
                    crate::module_tls::initialize_worker_static_tls(
                        memory,
                        array,
                        &templates,
                        &mut allocations,
                    )
                    .unwrap();
                    let block = memory.read_u64(array).unwrap();
                    assert_ne!(block, 0);
                    assert_ne!(block, initial);
                    assert!(!worker_blocks.contains(&block));
                    let mut actual = vec![0; template.total_size];
                    memory.read_bytes(block, &mut actual).unwrap();
                    assert_eq!(actual, expected);
                    worker_blocks.push(block);
                    memory.write_bytes(block, &[expected[0] ^ 0xff]).unwrap();
                }
                memory.write_bytes(initial, &original).unwrap();
                for address in allocations.into_iter().rev() {
                    memory.release_thread_region(address);
                }
                DbtEngine::run(engine, cpu, memory, budget)
            },
        )
        .unwrap();
        assert_eq!(result.tls_callbacks, 1);
        assert_eq!(result.execution.exit_reason, ExitReason::Halt);
    }

    #[test]
    #[ignore = "manual CPU startup profile; run in release mode on an idle host"]
    fn synthetic_startup_profile() {
        const TICKET_ADDRESS: u64 = 0x1_5000_3000;
        profile_startup(
            "runtime-services",
            include_bytes!("../../../fixtures/pe/runtime-services.exe"),
            0x1_5000_0000,
            |imports| {
                imports.register("xenora.dll", "fixture_draw", |args, _, memory| {
                    let ticket_address = args.get(0, memory).map_err(ExitReason::MemoryFault)?;
                    assert_eq!(ticket_address, TICKET_ADDRESS);
                    assert_eq!(memory.read_u64(ticket_address), Ok(23));
                    Ok(0x42)
                });
            },
            |result| {
                assert_eq!(result.bound_imports, 3);
                assert_eq!(result.tls_callbacks, 1);
                assert_eq!(result.relocations.applied_dir64, 4);
                assert_eq!(result.execution.final_state.get(crate::Register::Rax), 0x42);
            },
        );
        // Run the original two-section fixture at its preferred base. Its
        // CPU-only submission service ends the frame loop after three frames.
        profile_startup(
            "frame-loop",
            include_bytes!("../../../fixtures/pe/frame-loop.exe"),
            0x1_4000_0000,
            |imports| {
                imports.register("xenora.dll", "frame_submit", |args, _, _| {
                    assert!(args.rcx <= 2);
                    Ok(u64::from(args.rcx < 2))
                });
            },
            |result| {
                assert_eq!(result.bound_imports, 1);
                assert_eq!(result.tls_callbacks, 0);
                assert_eq!(result.relocations.applied_dir64, 0);
                assert_eq!(result.execution.final_state.get(crate::Register::Rbx), 3);
                assert_eq!(result.execution.final_state.get(crate::Register::Rax), 0);
            },
        );
    }

    fn profile_startup(
        fixture: &str,
        bytes: &[u8],
        image_base: u64,
        register_fixture: impl Fn(&mut ImportRegistry),
        check: impl Fn(&StartupResult),
    ) {
        use crate::services::{ServicesState, SystemClock, register_standard_services};
        use std::{hint::black_box, sync::Arc, time::Instant};

        const WARMUP: usize = 5;
        const SAMPLES: usize = 31;
        const BATCH: usize = 64;
        const STAGES: [&str; 10] = [
            "validate_layout",
            "parse",
            "map",
            "relocate",
            "register_exceptions",
            "bind_imports",
            "setup_tls",
            "setup_execution",
            "run_tls",
            "run_entry",
        ];
        let mut measurements: [Vec<f64>; STAGES.len()] =
            std::array::from_fn(|_| Vec::with_capacity(SAMPLES));
        for sample in 0..WARMUP + SAMPLES {
            let mut totals = [0.0; STAGES.len()];
            for _ in 0..BATCH {
                let mut imports = ImportRegistry::new();
                register_standard_services(
                    &mut imports,
                    Arc::new(ServicesState::new(Arc::new(SystemClock))),
                );
                register_fixture(&mut imports);
                let mut previous = Instant::now();
                let result = run_startup_with(
                    black_box(bytes),
                    StartupLayout {
                        image_base,
                        stack_top: 0x2_0001_0000,
                        tls_base: 0x3_0000_0000,
                    },
                    imports,
                    1_000,
                    crate::pe::DEFAULT_MAPPED_IMAGE_BUDGET,
                    None,
                    |_| {},
                    |stage| {
                        let now = Instant::now();
                        totals[stage as usize] += (now - previous).as_nanos() as f64;
                        previous = now;
                    },
                    DbtEngine::run,
                )
                .unwrap_or_else(|error| panic!("{fixture} synthetic startup: {error}"));
                check(&result);
                assert_eq!(result.execution.exit_reason, ExitReason::Halt);
                black_box(result);
            }
            if sample >= WARMUP {
                for (measurements, total) in measurements.iter_mut().zip(totals) {
                    measurements.push(total / BATCH as f64);
                }
            }
        }
        for (stage, measurements) in STAGES.into_iter().zip(measurements.iter_mut()) {
            measurements.sort_by(f64::total_cmp);
            let mean = measurements.iter().sum::<f64>() / SAMPLES as f64;
            let variance = measurements
                .iter()
                .map(|sample| (sample - mean).powi(2))
                .sum::<f64>()
                / (SAMPLES - 1) as f64;
            println!(
                "{fixture}/{stage}: n={SAMPLES} batch={BATCH} median_ns={:.1} sample_variance_ns2={variance:.1}",
                measurements[SAMPLES / 2],
            );
        }
    }
}
