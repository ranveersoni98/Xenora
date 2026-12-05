// SPDX-License-Identifier: GPL-3.0-or-later

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, SyncSender, TryRecvError};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};

use xenora_loader::graphics::{FramePresentation, GraphicsBackendId, GraphicsError};
use xenora_loader::services::{MockClock, ServicesState, register_standard_services};
use xenora_loader::startup::{StartupLayout, run_synthetic_startup};
use xenora_loader::{ExitReason, ImportRegistry};
use xenora_metal::NativeCompute;
use xenora_metal::frame::MetalFrameBackend;
use xenora_shader::{Architecture, PIXEL_ENTRY_POINT, VERTEX_ENTRY_POINT, compile_graphics};

#[cfg(test)]
mod tests;
mod threaded;

const VERTEX_SHADER: &[u8] = include_bytes!("../../../../../fixtures/rdna2/x9-constant-vs.bin");
const PIXEL_SHADER: &[u8] = include_bytes!("../../../../../fixtures/rdna2/x9-constant-ps.bin");
const JOURNAL: &str = "C:\\xenora-session.log";
const MODULE: &str = "xenora_session.dll";
const GUEST_LAYOUT: StartupLayout = StartupLayout {
    image_base: 0x1_4000_0000,
    stack_top: 0x2_0001_0000,
    tls_base: 0x3_0000_0000,
};
pub(super) const WIDTH: usize = 4;
pub(super) const HEIGHT: usize = 3;
pub(super) const MAX_EVENTS: usize = 32;
pub(super) const MAX_STEPS: usize = 1_000_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Workload {
    Persistent,
    Reopen,
    Threaded,
}

impl Workload {
    fn guest(self) -> &'static [u8] {
        match self {
            Self::Persistent => include_bytes!("../../../../../fixtures/pe/persistent-guest.exe"),
            Self::Reopen => {
                include_bytes!("../../../../../fixtures/pe/persistent-reopen-guest.exe")
            }
            Self::Threaded => threaded::GUEST,
        }
    }

    fn retained_handles(self) -> usize {
        match self {
            // The original retains an open journal and an event. Reopen
            // closes each file handle before presenting and retains a latch.
            Self::Persistent => 2,
            Self::Reopen => 1,
            Self::Threaded => 4,
        }
    }

    pub(super) fn expected_exit_status(self) -> u32 {
        match self {
            Self::Persistent | Self::Reopen => 0,
            Self::Threaded => threaded::EXIT_STATUS,
        }
    }

    pub(super) fn expected_journal(
        self,
        directions: &[Direction],
    ) -> impl Iterator<Item = u8> + '_ {
        let mut column = 0;
        directions.iter().map(move |&direction| match self {
            Self::Persistent | Self::Reopen => direction.journal_byte(),
            Self::Threaded => {
                column = threaded::column_after(column, direction);
                b'0' + column as u8
            }
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Backend {
    Metal,
    Reference,
}

impl Backend {
    fn id(self) -> GraphicsBackendId {
        match self {
            Self::Metal => GraphicsBackendId::MetalNative,
            Self::Reference => GraphicsBackendId::SoftwareReference,
        }
    }

    fn expected_native_draws(self, frames: usize) -> usize {
        match self {
            Self::Metal => frames,
            Self::Reference => 0,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Direction {
    Left,
    Right,
}

impl Direction {
    fn guest_code(self) -> u64 {
        match self {
            Self::Left => 1,
            Self::Right => 2,
        }
    }

    fn journal_byte(self) -> u8 {
        match self {
            Self::Left => b'L',
            Self::Right => b'R',
        }
    }
}

#[derive(PartialEq, Eq)]
pub(super) struct Frame {
    pub(super) sequence: u32,
    pub(super) rgba: Vec<u8>,
}

pub(super) struct CompletedSession {
    pub(super) workload: Workload,
    pub(super) frames: Vec<Frame>,
    pub(super) journal: Vec<u8>,
    pub(super) exit_status: u32,
    pub(super) open_handles: usize,
    pub(super) native_draws: usize,
}

struct Finished {
    journal: Vec<u8>,
    exit_status: u32,
    open_handles: usize,
    native_draws: usize,
}

enum Report {
    Frame(Frame),
    Finished(Result<Finished, String>),
}

/// One running PE and its native DBT stay on the worker until the host closes
/// the command channel. Each host request can publish exactly one frame.
pub(super) struct RunningSession {
    commands: Option<SyncSender<Direction>>,
    reports: Receiver<Report>,
    worker: Option<JoinHandle<()>>,
}

impl RunningSession {
    fn start(workload: Workload, backend: Backend, steps: usize) -> Result<Self, String> {
        let (commands, pending) = mpsc::sync_channel(1);
        let (report, reports) = mpsc::channel();
        let worker = thread::Builder::new()
            .name("xenora-guest-application".to_owned())
            .spawn(move || {
                let outcome = execute_guest(workload, backend, steps, pending, report.clone());
                let _ = report.send(Report::Finished(outcome));
            })
            .map_err(|error| format!("start guest worker: {error}"))?;
        Ok(Self {
            commands: Some(commands),
            reports,
            worker: Some(worker),
        })
    }

    fn advance(&mut self, direction: Direction) -> Result<Frame, String> {
        let commands = self
            .commands
            .as_ref()
            .ok_or("guest command stream is closed")?;
        // Even if startup already failed and closed the receiver, the worker
        // can still have a precise failure waiting in its report stream.
        let _ = commands.send(direction);
        match self.receive()? {
            Report::Frame(frame) => Ok(frame),
            Report::Finished(result) => match result {
                Ok(_) => Err("guest exited before presenting the requested frame".to_owned()),
                Err(error) => Err(error),
            },
        }
    }

    fn finish(mut self) -> Result<Finished, String> {
        self.commands.take();
        match self.receive()? {
            Report::Finished(result) => result,
            Report::Frame(_) => {
                Err("guest presented an unrequested frame during shutdown".to_owned())
            }
        }
    }

    fn receive(&self) -> Result<Report, String> {
        self.reports
            .recv()
            .map_err(|_| "guest worker disconnected without a terminal report".to_owned())
    }

    pub(super) fn check_idle(&self) -> Result<(), String> {
        match self.reports.try_recv() {
            Err(TryRecvError::Empty) => Ok(()),
            Ok(Report::Finished(Err(error))) => Err(error),
            Ok(Report::Finished(Ok(_))) => {
                Err("guest exited before its command stream closed".to_owned())
            }
            Ok(Report::Frame(_)) => Err("guest presented an unrequested frame".to_owned()),
            Err(TryRecvError::Disconnected) => {
                Err("guest worker disconnected without a terminal report".to_owned())
            }
        }
    }
}

impl Drop for RunningSession {
    fn drop(&mut self) {
        // Closing this channel wakes a guest waiting for another event even
        // when the host abandons a session after a failed report.
        self.commands.take();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

pub(super) fn run(
    workload: Workload,
    backend: Backend,
    steps: usize,
    directions: &[Direction],
) -> Result<CompletedSession, String> {
    if directions.len() > MAX_EVENTS {
        return Err("session exceeds its instruction or input limits".to_owned());
    }
    let mut directions = directions.iter().copied();
    run_with_input(
        workload,
        backend,
        steps,
        |_| Ok(directions.next()),
        |_| Ok(()),
    )
}

pub(super) fn run_with_input(
    workload: Workload,
    backend: Backend,
    steps: usize,
    mut next: impl FnMut(&RunningSession) -> Result<Option<Direction>, String>,
    mut present: impl FnMut(&Frame) -> Result<(), String>,
) -> Result<CompletedSession, String> {
    if !(1..=MAX_STEPS).contains(&steps) {
        return Err("session exceeds its instruction or input limits".to_owned());
    }
    let mut session = RunningSession::start(workload, backend, steps)?;
    let mut directions = Vec::new();
    let mut frames = Vec::new();
    while let Some(direction) = next(&session)? {
        if directions.len() == MAX_EVENTS {
            return Err("session exceeds its input limit".to_owned());
        }
        let frame = session.advance(direction)?;
        present(&frame)?;
        directions.push(direction);
        frames.push(frame);
    }
    let finished = session.finish()?;
    if !finished
        .journal
        .iter()
        .copied()
        .eq(workload.expected_journal(&directions))
    {
        return Err("guest journal does not match the delivered events".to_owned());
    }
    Ok(CompletedSession {
        workload,
        frames,
        journal: finished.journal,
        exit_status: finished.exit_status,
        open_handles: finished.open_handles,
        native_draws: finished.native_draws,
    })
}

#[derive(Default)]
struct GuestProgress {
    presented: usize,
    pending: Option<Direction>,
    stopping: bool,
    finished: bool,
}

fn lock<T>(mutex: &Mutex<T>) -> Result<std::sync::MutexGuard<'_, T>, ExitReason> {
    mutex.lock().map_err(|_| ExitReason::ServiceAbiViolation)
}

struct GuestGraphics {
    backend: Backend,
    presentation: Arc<Mutex<FramePresentation>>,
    native_draws: Arc<AtomicUsize>,
}

impl GuestGraphics {
    fn capture(&self, sequence: usize, column: usize) -> Result<Frame, ExitReason> {
        let frame = lock(&self.presentation)?;
        if frame.frame_index != sequence as u64
            || frame.backend != Some(self.backend.id())
            || (frame.width, frame.height) != (WIDTH, HEIGHT)
            || frame.draw_count != 1
            || !matches_frame_column(column, &frame.pixels)
            || self.native_draws.load(Ordering::Relaxed)
                != self.backend.expected_native_draws(sequence)
        {
            return Err(ExitReason::ServiceAbiViolation);
        }

        Ok(Frame {
            sequence: sequence as u32,
            rgba: frame.pixels.clone(),
        })
    }
}

struct Guest {
    services: Arc<ServicesState>,
    graphics: Arc<GuestGraphics>,
}

impl Guest {
    fn new(backend: Backend) -> Result<Self, String> {
        let services = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
        let native_draws = Arc::new(AtomicUsize::new(0));
        if backend == Backend::Metal {
            install_metal(&services, Arc::clone(&native_draws))?;
        }
        let presentation = services
            .graphics
            .lock()
            .map_err(|_| "guest graphics state is poisoned")?
            .last_presentation
            .clone();
        Ok(Self {
            services,
            graphics: Arc::new(GuestGraphics {
                backend,
                presentation,
                native_draws,
            }),
        })
    }

    fn finish(
        &self,
        presented: usize,
        exit_status: u32,
        journal_path: &str,
    ) -> Result<Finished, String> {
        if self.services.exit_status() != Some(exit_status) {
            return Err("guest did not record its process exit status".to_owned());
        }
        let frame_index = self
            .graphics
            .presentation
            .lock()
            .map_err(|_| "guest graphics presentation is poisoned")?
            .frame_index;
        if frame_index != presented as u64 {
            return Err("guest drew a frame without presenting it".to_owned());
        }
        let open_handles = self.services.open_handle_count();
        if open_handles != 0 {
            return Err(format!(
                "guest retained {open_handles} open runtime handles"
            ));
        }
        let journal = self
            .services
            .file_contents(journal_path)
            .ok_or("guest did not create its journal")?;
        Ok(Finished {
            journal,
            exit_status,
            open_handles,
            native_draws: self.graphics.native_draws.load(Ordering::Relaxed),
        })
    }
}

fn install_exchange(
    registry: &mut ImportRegistry,
    commands: Receiver<Direction>,
    report: Sender<Report>,
    workload: Workload,
    guest: &Guest,
) -> Arc<Mutex<GuestProgress>> {
    let progress = Arc::new(Mutex::new(GuestProgress::default()));
    let next = Arc::clone(&progress);
    let commands = Mutex::new(commands);
    registry.register(MODULE, "XenoraNextEvent", move |_, _, _| {
        {
            let state = lock(&next)?;
            if state.pending.is_some() || state.stopping {
                return Err(ExitReason::ServiceAbiViolation);
            }
        }
        let event = lock(&commands)?.recv();
        let mut state = lock(&next)?;
        match event {
            Ok(direction) if state.presented < MAX_EVENTS => {
                state.pending = Some(direction);
                Ok(direction.guest_code())
            }
            Ok(_) => Err(ExitReason::ServiceAbiViolation),
            Err(_) => {
                state.stopping = true;
                Ok(0)
            }
        }
    });
    let current = Arc::clone(&progress);
    let frame_services = Arc::clone(&guest.services);
    let graphics = Arc::clone(&guest.graphics);
    registry.register(MODULE, "XenoraPresent", move |args, _, _| {
        let mut state = lock(&current)?;
        let direction = state.pending.ok_or(ExitReason::ServiceAbiViolation)?;
        let next = state.presented + 1;
        if args.rcx as u32 as usize != next
            || frame_services.open_handle_count() != workload.retained_handles()
        {
            return Err(ExitReason::ServiceAbiViolation);
        }
        let column = match direction {
            Direction::Left => 0,
            Direction::Right => WIDTH - 1,
        };
        let rendered = graphics.capture(next, column)?;
        report
            .send(Report::Frame(rendered))
            .map_err(|_| ExitReason::ServiceAbiViolation)?;
        state.presented = next;
        state.pending = None;
        Ok(1)
    });
    let final_progress = Arc::clone(&progress);
    let services = Arc::clone(&guest.services);
    registry.register(MODULE, "XenoraFinish", move |args, _, _| {
        let mut state = lock(&final_progress)?;
        if !state.stopping
            || state.pending.is_some()
            || state.finished
            || args.rcx as u32 as usize != state.presented
            || services.open_handle_count() != 0
        {
            return Err(ExitReason::ServiceAbiViolation);
        }
        state.finished = true;
        Ok(1)
    });
    progress
}

fn matches_frame_column(red_column: usize, rgba: &[u8]) -> bool {
    const RED: [u8; 4] = [255, 0, 0, 255];
    const CLEAR: [u8; 4] = [19, 43, 93, 251];
    let (pixels, _) = rgba.as_chunks::<4>();
    rgba.len() == WIDTH * HEIGHT * 4
        && pixels.iter().enumerate().all(|(index, &pixel)| {
            let expected = if index % WIDTH == red_column {
                RED
            } else {
                CLEAR
            };
            pixel == expected
        })
}

fn execute_guest(
    workload: Workload,
    backend: Backend,
    steps: usize,
    commands: Receiver<Direction>,
    report: Sender<Report>,
) -> Result<Finished, String> {
    let guest = Guest::new(backend)?;
    let mut imports = ImportRegistry::new();
    register_standard_services(&mut imports, Arc::clone(&guest.services));
    if workload == Workload::Threaded {
        return threaded::execute(&guest, imports, steps, commands, report);
    }

    let progress = install_exchange(&mut imports, commands, report, workload, &guest);
    let result = run_synthetic_startup(workload.guest(), GUEST_LAYOUT, imports, steps)
        .map_err(|error| format!("guest startup: {error}"))?;
    let exit_status = workload.expected_exit_status();
    require_guest_exit(result.execution.exit_reason, exit_status, steps)?;
    let state = progress
        .lock()
        .map_err(|_| "guest protocol state is poisoned")?;
    if state.pending.is_some() || !state.stopping || !state.finished {
        return Err("guest exited without completing its application protocol".to_owned());
    }
    guest.finish(state.presented, exit_status, JOURNAL)
}

fn require_guest_exit(reason: ExitReason, expected: u32, steps: usize) -> Result<(), String> {
    match reason {
        ExitReason::ProcessExit(status) if status == expected => Ok(()),
        ExitReason::ProcessExit(status) => {
            Err(format!("guest application exited with status {status}"))
        }
        ExitReason::StepLimitExceeded => Err(format!(
            "guest instruction budget exhausted ({steps} steps)"
        )),
        reason => Err(format!("guest execution stopped: {reason:?}")),
    }
}

fn install_metal(services: &ServicesState, native_draws: Arc<AtomicUsize>) -> Result<(), String> {
    let gpu = NativeCompute::new().map_err(|error| format!("native Metal device: {error}"))?;
    let msl = compile_graphics(Architecture::Gfx1030, VERTEX_SHADER, PIXEL_SHADER)
        .map_err(|error| format!("translate application graphics: {error}"))?
        .msl;
    let frame = MetalFrameBackend::new(&gpu).map_err(|error| format!("Metal frame: {error}"))?;
    let mut graphics = services
        .graphics
        .lock()
        .map_err(|_| "guest graphics state is poisoned")?;
    graphics
        .set_frame_backend(frame)
        .map_err(|error| format!("Metal frame: {error}"))?;
    let raytracing = if gpu.supports_raytracing() {
        Some(
            xenora_metal::raytracing::PersistentRaytracingBackend::new(&gpu)
                .map_err(|error| format!("Metal ray tracing: {error}"))?,
        )
    } else {
        None
    };
    graphics.set_metal_backend(move |vertices, (width, height), clear| {
        let pixels = gpu
            .render_rgba8(
                &msl,
                [VERTEX_ENTRY_POINT, PIXEL_ENTRY_POINT],
                vertices,
                &[[0.0; 4]; 3],
                [width, height],
                clear,
            )
            .map_err(|error| GraphicsError::BackendError(format!("Metal draw: {error}")))?;
        native_draws.fetch_add(1, Ordering::Relaxed);
        Ok(pixels)
    });
    if let Some(backend) = raytracing {
        graphics
            .set_raytracing_backend(backend)
            .map_err(|error| format!("Metal ray tracing: {error}"))?;
    }
    Ok(())
}
