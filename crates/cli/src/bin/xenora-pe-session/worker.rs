// SPDX-License-Identifier: GPL-3.0-or-later

use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use sha2::{Digest, Sha256};
use xenora::frame_profile::{FrameProfiler, MetalRenderProfile, session_profile_line};
use xenora::guest_file_export::{GuestExport, from_inherited, stage_copy};
use xenora::hosted_graphics::{Backend, PresentationConfig, install_metal_with_archive_session};
use xenora::persistent_session::{
    MAX_FRAMES, MODULE, REPLAY_TICKS_PER_INPUT, SessionHost, SessionProtocol,
    SessionProtocolConfig, SessionRequest, check_open_handles, new_replay_clock,
};
use xenora_loader::graphics::FramePresentation;
use xenora_loader::memory_ledger::{self, MemoryLedgerScope};
use xenora_loader::module_graph::PackageModule;
use xenora_loader::module_layout::ModuleLayoutArena;
use xenora_loader::module_store::ProvisionedModuleStore;
use xenora_loader::package::{
    InitializationOutcome, InitializationPhase, PackageEntryEvent, PackageStartupLayout,
    StartupDiagnostics, run_package_startup_with_entry_observer,
};
use xenora_loader::pe::{DEFAULT_MAPPED_IMAGE_BUDGET, ParsedPe};
use xenora_loader::services::gaming_runtime::select_runtime_backend;
use xenora_loader::startup::{StartupEvent, StartupLayout, run_synthetic_startup_scheduled};
use xenora_loader::{
    Clock, ExitReason, ImportRegistry, ScaledClock, ServicesState, SystemClock,
    register_standard_services,
};

use super::Options;
use super::input;
use super::wire::{Reply, Request, read_request, write_reply};

const MAX_INPUT_BYTES: u64 = 64 * 1024 * 1024;
const QUANTUM: usize = 64;
const LAYOUT: StartupLayout = StartupLayout {
    image_base: 0x150000000,
    stack_top: 0x200010000,
    tls_base: 0x300000000,
};
// Scheduled startup maps the main TEB 64 KiB above its TLS pointer array.
const MAIN_TEB: u64 = LAYOUT.tls_base + 0x10000;

pub(super) fn run(options: &Options) -> Result<(), String> {
    let memory_ledger = MemoryLedgerScope::from_environment();
    let session_started = options.frame_profile.then(Instant::now);
    let guest_export = if let Some(GuestExport::Worker {
        guest_path,
        descriptor,
    }) = &options.export
    {
        // SAFETY: the fresh worker owns this inherited non-stdio descriptor.
        // It has not adopted any other inherited descriptors.
        let file = unsafe { from_inherited(*descriptor) }
            .map_err(|error| format!("cannot open guest file export channel: {error}"))?;
        Some((guest_path.as_str(), file))
    } else {
        None
    };
    let steps = options.steps;
    let image_name = file_name(&options.executable.path)?;
    let packaged = !options.companions.is_empty();
    if packaged && image_name.eq_ignore_ascii_case(MODULE) {
        return Err(format!(
            "package image name {image_name:?} is reserved for the session ABI"
        ));
    }
    let bytes = snapshot(
        &options.executable.path,
        options.executable.digest,
        MAX_INPUT_BYTES,
    )?;
    let executable = ParsedPe::parse(&bytes).map_err(|error| {
        if packaged {
            format!("package executable {image_name:?}: {error}")
        } else {
            format!("guest startup: {error}")
        }
    })?;
    if executable.is_dll() {
        return Err(format!(
            "session root {image_name:?} must be a PE executable"
        ));
    }
    let mut remaining = MAX_INPUT_BYTES - bytes.len() as u64;
    let mut companions = Vec::with_capacity(options.companions.len());
    for companion in &options.companions {
        let name = file_name(&companion.path)?;
        if name.eq_ignore_ascii_case(MODULE) {
            return Err(format!(
                "companion DLL name {name:?} is reserved for the session ABI"
            ));
        }
        let bytes = snapshot(&companion.path, companion.digest, remaining)?;
        let pe =
            ParsedPe::parse(&bytes).map_err(|error| format!("companion DLL {name:?}: {error}"))?;
        if !pe.is_dll() {
            return Err(format!("companion {name:?} must be a PE DLL"));
        }
        remaining -= bytes.len() as u64;
        companions.push((name, bytes));
    }

    let replay_clock = options.deterministic_clock.then(new_replay_clock);
    let clock: Arc<dyn Clock> = match &replay_clock {
        Some(clock) => clock.clone(),
        None => Arc::new(ScaledClock::system_from_env()),
    };
    let services = Arc::new(ServicesState::new(clock));
    let report_graphics_memory = memory_ledger::is_active();
    if report_graphics_memory {
        let graphics_owner = Arc::downgrade(&services.graphics);
        memory_ledger::register_graphics_payload(move || {
            let graphics_owner = graphics_owner.upgrade()?;
            let context = graphics_owner.try_lock().ok()?;
            Some(context.total_allocated_resource_bytes() as u64)
        });
    }
    options.environment.install(&services)?;
    let arguments: Vec<_> = std::iter::once(image_name)
        .chain(options.arguments.iter().map(String::as_str))
        .collect();
    services
        .set_program_arguments(&arguments)
        .map_err(|error| format!("could not set guest program arguments: {error}"))?;
    if let Some(path) = &options.standard_input {
        services.set_standard_input(&input::read_startup_input(path)?);
    }
    options.startup_files.install(&services)?;
    let metal_profile = (options.frame_profile && matches!(options.backend, Backend::Metal))
        .then(|| Arc::new(MetalRenderProfile::default()));
    let mut binary_archive_session = None;
    if matches!(options.backend, Backend::Metal) {
        binary_archive_session = install_metal_with_archive_session(
            &services,
            metal_profile.clone(),
            None,
            PresentationConfig::default(),
            None,
        )
        .map_err(|error| format!("could not start Metal: {error}"))?;
    }
    let presentation = services
        .graphics
        .lock()
        .map_err(|_| "the graphics context is poisoned")?
        .last_presentation
        .clone();
    let mut protocol = SessionProtocol::new(
        presentation,
        Arc::clone(&services),
        WorkerHost {
            report_graphics_memory,
            profiler: options
                .frame_profile
                .then(|| Mutex::new(FrameProfiler::new(metal_profile))),
        },
        SessionProtocolConfig {
            backend: options.backend.id(),
            backend_name: options.backend.name(),
            max_frames: MAX_FRAMES,
            ticks_per_input: replay_clock.as_ref().map(|_| REPLAY_TICKS_PER_INPUT),
        },
    );
    if let Some(clock) = replay_clock {
        protocol = protocol.with_replay_clock(clock);
    }
    let mut imports = ImportRegistry::new();
    select_runtime_backend(
        &mut imports,
        Arc::clone(&services),
        &ProvisionedModuleStore::new(),
        options.gdk_runtime,
    )?;
    register_standard_services(&mut imports, Arc::clone(&services));
    protocol.register(&mut imports);

    let result = if companions.is_empty() {
        run_synthetic_startup_scheduled(
            &bytes,
            LAYOUT,
            imports,
            Arc::clone(&services),
            steps,
            QUANTUM,
            |event| {
                if matches!(event, StartupEvent::Entering { .. }) {
                    protocol.set_entry_teb(Some(MAIN_TEB));
                }
            },
        )
        .map(|result| (result.execution, result.dbt_metrics, None))
        .map_err(|error| format!("guest startup: {error}"))
    } else {
        let package: Vec<_> = std::iter::once(PackageModule {
            file_name: image_name,
            bytes: &bytes,
        })
        .chain(companions.iter().map(|(name, bytes)| PackageModule {
            file_name: name,
            bytes,
        }))
        .collect();
        run_package_startup_with_entry_observer(
            &package,
            PackageStartupLayout {
                arena: ModuleLayoutArena {
                    base: LAYOUT.image_base,
                    size: DEFAULT_MAPPED_IMAGE_BUDGET,
                },
                stack_top: LAYOUT.stack_top,
                thread_tls_base: LAYOUT.tls_base,
            },
            0,
            imports,
            steps,
            Some((Arc::clone(&services), QUANTUM)),
            |event| {
                protocol.set_entry_teb(match event {
                    PackageEntryEvent::Entering { main_teb, .. } => Some(main_teb),
                    PackageEntryEvent::Leaving => None,
                });
            },
        )
        .map(|result| {
            (
                result.execution,
                result.dbt_metrics,
                Some(result.diagnostics),
            )
        })
        .map_err(|error| format!("guest package startup: {error}"))
    };

    if let Some(error) = protocol.failure() {
        return Err(error);
    }
    let (execution, metrics, diagnostics) = result?;
    match execution.exit_reason {
        ExitReason::ProcessExit(0) if services.exit_status() == Some(0) => {}
        ExitReason::ProcessExit(status) => {
            return Err(format!("guest exited with status {status}"));
        }
        ExitReason::StepLimitExceeded => {
            return Err(format!(
                "guest instruction budget exhausted ({steps} steps)"
            ));
        }
        reason => return Err(format!("guest execution stopped: {reason:?}")),
    }
    protocol.expect_finished()?;
    if let Some(diagnostics) = diagnostics {
        check_package_shutdown(&diagnostics)?;
    }
    check_open_handles(&services)?;
    if let Some(binary_archive_session) = &binary_archive_session {
        binary_archive_session.finish();
    }
    protocol.check_frame_index()?;
    if let Some((guest_path, file)) = guest_export {
        stage_copy(file, &services, guest_path)
            .map_err(|error| format!("cannot stage guest file export: {error}"))?;
    }
    if let Some(started) = session_started {
        profile_line(&session_profile_line(
            execution.instructions_executed,
            metrics,
            started.elapsed(),
        ))?;
    }
    drop(memory_ledger);
    send(&Reply::Done)
}

fn check_package_shutdown(diagnostics: &StartupDiagnostics) -> Result<(), String> {
    let mut pending = BTreeMap::new();
    for record in &diagnostics.initialization {
        let callback = match record.phase {
            InitializationPhase::DllMain => None,
            InitializationPhase::TlsCallback { callback_index } => Some(callback_index),
            _ => continue,
        };
        pending.insert((record.image_index, callback), &record.file_name);
    }
    for record in &diagnostics.shutdown {
        let callback = match (record.phase, record.outcome) {
            (InitializationPhase::DllDetach, InitializationOutcome::Returned(_)) => None,
            (
                InitializationPhase::TlsDetach { callback_index },
                InitializationOutcome::Completed,
            ) => Some(callback_index),
            _ => {
                return Err(format!(
                    "guest package shutdown: {} {:?} stopped: {:?}",
                    record.file_name, record.phase, record.outcome
                ));
            }
        };
        pending.remove(&(record.image_index, callback));
    }
    if let Some(((_, callback), name)) = pending.first_key_value() {
        let phase = match callback {
            Some(index) => format!("TLS callback {index}"),
            None => "DllMain".to_owned(),
        };
        return Err(format!(
            "guest package shutdown: {name} {phase} did not detach"
        ));
    }
    Ok(())
}

fn file_name(path: &Path) -> Result<&str, String> {
    path.file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| format!("guest PE file name must be UTF-8: {}", path.display()))
}

fn snapshot(path: &Path, digest: Option<[u8; 32]>, remaining: u64) -> Result<Vec<u8>, String> {
    let read_error = |error| format!("could not read guest PE {}: {error}", path.display());
    let size_error = || {
        format!(
            "guest PE inputs exceed the combined 64 MiB limit at {}",
            path.display()
        )
    };
    if !fs::metadata(path).map_err(read_error)?.is_file() {
        return Err("the guest PE must be a regular file".to_owned());
    }
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(target_os = "macos")]
    {
        use std::os::unix::fs::OpenOptionsExt;

        // If the path changed into a FIFO after stat, open must not wait for
        // a writer before the opened descriptor can be checked.
        const O_NONBLOCK: i32 = 0x00000004;
        options.custom_flags(O_NONBLOCK);
    }
    let file = options.open(path).map_err(read_error)?;
    let metadata = file.metadata().map_err(read_error)?;
    if !metadata.is_file() {
        return Err("the guest PE must be a regular file".to_owned());
    }
    if metadata.len() > remaining {
        return Err(size_error());
    }
    let mut bytes = Vec::new();
    file.take(remaining + 1)
        .read_to_end(&mut bytes)
        .map_err(read_error)?;
    if bytes.len() as u64 > remaining {
        return Err(size_error());
    }

    if let Some(expected) = digest {
        let actual: [u8; 32] = Sha256::digest(&bytes).into();
        if actual != expected {
            return Err(format!(
                "guest PE SHA-256 does not match: {}",
                path.display()
            ));
        }
    }
    Ok(bytes)
}

fn send(reply: &Reply<&[u8]>) -> Result<(), String> {
    write_reply(io::stdout().lock(), reply)
        .map_err(|error| format!("could not send session reply: {error}"))
}

fn profile_line(line: &str) -> Result<(), String> {
    writeln!(io::stderr().lock(), "{line}")
        .map_err(|error| format!("could not report session profile: {error}"))
}

struct WorkerHost {
    report_graphics_memory: bool,
    profiler: Option<Mutex<FrameProfiler>>,
}

impl SessionHost for WorkerHost {
    fn ready(&self) -> Result<(), String> {
        send(&Reply::Ready)
    }

    fn frame(&self, frame: &FramePresentation) -> Result<(), String> {
        let width =
            u32::try_from(frame.width).map_err(|_| "frame width is out of range".to_owned())?;
        let height =
            u32::try_from(frame.height).map_err(|_| "frame height is out of range".to_owned())?;
        // SessionProtocol has already validated the frame. Record its arrival
        // before writing the worker's transport reply.
        let timing = if let Some(profiler) = &self.profiler {
            let presented = Instant::now();
            Some(
                profiler
                    .lock()
                    .map_err(|_| "the frame profiler is poisoned")?
                    .present(frame.frame_index, presented)?,
            )
        } else {
            None
        };
        if self.report_graphics_memory {
            memory_ledger::sample_first_completed_frame();
        }
        send(&Reply::Frame {
            width,
            height,
            rgba: frame.pixels.as_slice(),
        })?;
        if let Some(timing) = timing {
            profile_line(&timing.report_line())?;
        }
        Ok(())
    }

    fn request(&self) -> Result<SessionRequest, String> {
        match read_request(io::stdin().lock())
            .map_err(|error| format!("could not read session request: {error}"))?
        {
            Request::Input(input) => {
                if let Some(profiler) = &self.profiler {
                    let received = Instant::now();
                    profiler
                        .lock()
                        .map_err(|_| "the frame profiler is poisoned")?
                        .begin_input(received)?;
                }
                Ok(SessionRequest::Input(input))
            }
            Request::Stop => Ok(SessionRequest::Stop),
        }
    }
}
