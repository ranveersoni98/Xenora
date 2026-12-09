// SPDX-License-Identifier: GPL-3.0-or-later

//! Bounded persistent application sessions.
//!
//! This module reuses the authored persistent-session ABI from
//! `xenora::persistent_session`; it does not define another guest protocol.
//! The host supplies inputs in memory, captures each validated presentation
//! and requires the original guest to close every runtime handle before it
//! calls `XenoraSessionFinish`.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

pub use xenora::persistent_session::SessionRequest;
use xenora::persistent_session::replay::parse_plan;
use xenora::persistent_session::{
    MAX_FRAMES, REPLAY_TICKS_PER_INPUT, SessionHost, SessionProtocol, SessionProtocolConfig,
    check_open_handles, new_replay_clock,
};
use xenora_loader::graphics::{FramePresentation, GraphicsBackendId};
use xenora_loader::services::{MockClock, ServicesState};

use crate::config::{ApplicationConfig, GraphicsBackend, StartupInputs};
use crate::diagnostics::{FailurePhase, FirstFailure, LaunchDiagnostics, StartupReport};
use crate::session::{LaunchHook, RuntimeSession};

/// A bounded input plan for a persistent session.
///
/// Cloning copies the queued requests for independent replay. Append up to
/// `MAX_FRAMES` inputs and one terminal `stop`. Session construction reports
/// the first order or size violation recorded by the builder.
///
/// The stop request triggers orderly shutdown. The
/// guest observes a zero return from `XenoraSessionNextInput`, closes its
/// resources and calls `XenoraSessionFinish`.
#[derive(Clone, Debug, Default)]
pub struct PersistentInputs {
    requests: VecDeque<SessionRequest>,
    failure: Option<FirstFailure>,
}

impl PersistentInputs {
    /// Create an empty queue. A session with no stop request cannot finish.
    pub fn new() -> Self {
        Self::default()
    }

    /// Append one guest input value.
    pub fn input(mut self, value: u32) -> Self {
        self.push(SessionRequest::Input(value));
        self
    }

    /// Append values in order, stopping at the first rejected input.
    pub fn inputs(mut self, values: impl IntoIterator<Item = u32>) -> Self {
        if self.failure.is_some() {
            return self;
        }
        for value in values {
            self.push(SessionRequest::Input(value));
            if self.failure.is_some() {
                break;
            }
        }
        self
    }

    /// Append the orderly stop request.
    pub fn stop(mut self) -> Self {
        self.push(SessionRequest::Stop);
        self
    }

    fn push(&mut self, request: SessionRequest) {
        if self.failure.is_some() {
            return;
        }
        let message = match (self.requests.back(), request) {
            (Some(SessionRequest::Stop), _) => {
                "a persistent input plan cannot contain a request after Stop".to_owned()
            }
            (_, SessionRequest::Input(_)) if self.requests.len() as u64 >= MAX_FRAMES => {
                format!("session exceeds the limit of {MAX_FRAMES} inputs")
            }
            _ => {
                self.requests.push_back(request);
                return;
            }
        };
        self.failure = Some(FirstFailure::new(
            FailurePhase::Config,
            "persistent-inputs",
            message,
        ));
    }

    fn into_source(self) -> Result<InputSource, FirstFailure> {
        match self.failure {
            Some(failure) => Err(failure),
            None => Ok(InputSource::Queue(self.requests)),
        }
    }
}

/// One presentation captured at a persistent session's input boundary.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PersistentFrame {
    /// One-based frame sequence reported by the guest graphics context.
    pub sequence: u64,
    /// Frame width in pixels.
    pub width: u32,
    /// Frame height in pixels.
    pub height: u32,
    /// RGBA bytes in row-major order.
    pub rgba: Vec<u8>,
    /// Backend that executed the presentation.
    pub backend: Option<GraphicsBackendId>,
    /// Number of command-list draws in the last presentation.
    pub draw_count: usize,
}

/// The observable result of one persistent session.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PersistentReport {
    /// Ordinary startup and shutdown report for the guest process.
    pub startup: StartupReport,
    /// Frames presented between inputs, in guest order.
    pub frames: Vec<PersistentFrame>,
}

impl PersistentReport {
    /// Number of completed input-and-presentation pairs.
    pub fn frame_count(&self) -> u64 {
        self.frames.len() as u64
    }
}

/// One persistent session bound to an application configuration and inputs.
pub struct PersistentSession {
    inner: RuntimeSession,
    protocol: SessionProtocol<MemoryHost>,
    frames: Arc<Mutex<Vec<PersistentFrame>>>,
}

enum SessionClock {
    Deterministic,
    System,
    Replay(Arc<MockClock>),
}

impl PersistentSession {
    /// The service state owned by this session, for journal and handle checks.
    pub fn state(&self) -> Arc<ServicesState> {
        self.inner.state()
    }

    /// Validate the configuration and bind the host input queue.
    pub fn new(config: ApplicationConfig, inputs: PersistentInputs) -> Result<Self, FirstFailure> {
        Self::prepare(config, inputs.into_source(), SessionClock::Deterministic)
    }

    /// Bind the host input queue and use the host's monotonic clock and UTC time.
    /// Use the deterministic replay constructors to reproduce a recorded plan.
    pub fn new_with_system_clock(
        config: ApplicationConfig,
        inputs: PersistentInputs,
    ) -> Result<Self, FirstFailure> {
        Self::prepare(config, inputs.into_source(), SessionClock::System)
    }

    /// Use the CLI's deterministic replay clock for this session. Guest time
    /// starts at the Unix epoch, advances by 16 ms per input, and also
    /// advances when the guest sleeps.
    pub fn new_with_replay_clock(
        config: ApplicationConfig,
        inputs: PersistentInputs,
    ) -> Result<Self, FirstFailure> {
        Self::prepare(
            config,
            inputs.into_source(),
            SessionClock::Replay(new_replay_clock()),
        )
    }

    /// Validate a saved app or CLI replay plan before constructing a session.
    ///
    /// Records are unsigned decimal inputs ending in LF or CRLF. The plan
    /// accepts up to 64 inputs and an empty plan stops immediately. A valid plan
    /// uses the deterministic replay clock and requests Stop after its last
    /// input. An invalid plan returns a configuration failure with a diagnostic.
    pub fn new_with_replay_plan(
        config: ApplicationConfig,
        bytes: &[u8],
    ) -> Result<Self, FirstFailure> {
        let values = parse_plan(bytes).map_err(|message| {
            FirstFailure::new(FailurePhase::Config, "persistent-replay-plan", message)
        })?;
        Self::new_with_replay_clock(config, PersistentInputs::new().inputs(values).stop())
    }

    /// Choose the next request at each validated guest input boundary.
    ///
    /// The first call receives `None`. Each later call borrows the last
    /// captured frame. Return `Stop` to let the guest finish, or an error to
    /// end the launch with a diagnostic. The usual 64-input limit applies.
    ///
    /// The callback runs synchronously during `launch`. It should return
    /// promptly because the guest instruction budget does not bound host code.
    pub fn new_with_input_callback(
        config: ApplicationConfig,
        callback: impl FnMut(Option<&PersistentFrame>) -> Result<SessionRequest, String>
        + Send
        + 'static,
    ) -> Result<Self, FirstFailure> {
        Self::prepare(
            config,
            Ok(InputSource::Callback(Box::new(callback))),
            SessionClock::Deterministic,
        )
    }

    /// Choose requests from captured frames while using the deterministic
    /// replay clock. The clock advances only for accepted inputs and guest waits.
    pub fn new_with_replay_input_callback(
        config: ApplicationConfig,
        callback: impl FnMut(Option<&PersistentFrame>) -> Result<SessionRequest, String>
        + Send
        + 'static,
    ) -> Result<Self, FirstFailure> {
        Self::prepare(
            config,
            Ok(InputSource::Callback(Box::new(callback))),
            SessionClock::Replay(new_replay_clock()),
        )
    }

    fn prepare(
        config: ApplicationConfig,
        source: Result<InputSource, FirstFailure>,
        clock: SessionClock,
    ) -> Result<Self, FirstFailure> {
        if !config.graphics.is_configured() {
            return Err(FirstFailure::new(
                FailurePhase::Config,
                "graphics-backend",
                "a persistent session requires the reference or metal graphics backend",
            ));
        }
        let source = source?;
        let (backend, backend_name) = match config.graphics {
            GraphicsBackend::Reference => (GraphicsBackendId::SoftwareReference, "reference"),
            GraphicsBackend::Metal => (GraphicsBackendId::MetalNative, "metal"),
            GraphicsBackend::None => unreachable!("validated above"),
        };
        let (inner, replay_clock) = match clock {
            SessionClock::Deterministic => (RuntimeSession::new(config)?, None),
            SessionClock::System => (RuntimeSession::new_with_system_clock(config)?, None),
            SessionClock::Replay(clock) => (
                RuntimeSession::new_with_clock(config, clock.clone())?,
                Some(clock),
            ),
        };
        let state = inner.state();
        let presentation = state
            .graphics
            .lock()
            .map_err(|_| {
                FirstFailure::new(
                    FailurePhase::Services,
                    "graphics-context",
                    "the graphics context is poisoned",
                )
            })?
            .last_presentation
            .clone();
        let frames = Arc::new(Mutex::new(Vec::new()));
        let host = MemoryHost {
            source: Mutex::new(source),
            frames: Arc::clone(&frames),
        };
        let mut protocol = SessionProtocol::new(
            presentation,
            Arc::clone(&state),
            host,
            SessionProtocolConfig {
                backend,
                backend_name,
                max_frames: MAX_FRAMES,
                ticks_per_input: replay_clock.as_ref().map(|_| REPLAY_TICKS_PER_INPUT),
            },
        );
        if let Some(clock) = replay_clock {
            protocol = protocol.with_replay_clock(clock);
        }
        Ok(Self {
            inner,
            protocol,
            frames,
        })
    }

    /// Supply the same startup inputs as an ordinary runtime session.
    pub fn with_startup_inputs(mut self, inputs: &StartupInputs) -> Result<Self, FirstFailure> {
        self.inner = self.inner.with_startup_inputs(inputs)?;
        Ok(self)
    }

    /// Supply the ordinary startup environment, including in replay mode.
    pub fn with_startup_environment(
        mut self,
        variables: &[(&str, &str)],
    ) -> Result<Self, FirstFailure> {
        self.inner = self.inner.with_startup_environment(variables)?;
        Ok(self)
    }

    /// Install the ordinary startup files, including in replay mode.
    pub fn with_startup_files(
        mut self,
        files: Vec<(String, Vec<u8>)>,
    ) -> Result<Self, FirstFailure> {
        self.inner = self.inner.with_startup_files(files)?;
        Ok(self)
    }

    /// Run the guest until it consumes the stop request, then check that it
    /// finished the protocol with no open runtime handles.
    pub fn launch(self) -> Result<PersistentReport, FirstFailure> {
        let (report, _) = self.launch_with_diagnostics()?;
        Ok(report)
    }

    /// Run the same persistent session and return its existing CPU counters.
    pub fn launch_with_diagnostics(
        self,
    ) -> Result<(PersistentReport, LaunchDiagnostics), FirstFailure> {
        let Self {
            inner,
            protocol,
            frames,
        } = self;
        let outcome = inner.launch_with(&protocol)?;
        let frames = frames
            .lock()
            .map_err(|_| {
                FirstFailure::new(
                    FailurePhase::Shutdown,
                    "frame-capture",
                    "the captured frame list is poisoned",
                )
            })?
            .clone();
        let (startup, diagnostics) = outcome.into_report();
        Ok((PersistentReport { startup, frames }, diagnostics))
    }
}

/// Run one persistent application in a fresh session.
pub fn run(
    config: ApplicationConfig,
    inputs: PersistentInputs,
) -> Result<PersistentReport, FirstFailure> {
    PersistentSession::new(config, inputs)?.launch()
}

type InputCallback = dyn FnMut(Option<&PersistentFrame>) -> Result<SessionRequest, String> + Send;

enum InputSource {
    Queue(VecDeque<SessionRequest>),
    Callback(Box<InputCallback>),
}

struct MemoryHost {
    source: Mutex<InputSource>,
    frames: Arc<Mutex<Vec<PersistentFrame>>>,
}

impl SessionHost for MemoryHost {
    fn ready(&self) -> Result<(), String> {
        Ok(())
    }

    fn frame(&self, frame: &FramePresentation) -> Result<(), String> {
        let record = PersistentFrame {
            sequence: frame.frame_index,
            width: u32::try_from(frame.width)
                .map_err(|_| "frame width is out of range".to_owned())?,
            height: u32::try_from(frame.height)
                .map_err(|_| "frame height is out of range".to_owned())?,
            rgba: frame.pixels.clone(),
            backend: frame.backend,
            draw_count: frame.draw_count,
        };
        let mut frames = self
            .frames
            .lock()
            .map_err(|_| "the captured frame list is poisoned".to_owned())?;
        if frames.len() as u64 >= MAX_FRAMES {
            return Err(format!("session exceeds the limit of {MAX_FRAMES} inputs"));
        }
        frames.push(record);
        Ok(())
    }

    fn request(&self) -> Result<SessionRequest, String> {
        let mut source = self
            .source
            .lock()
            .map_err(|_| "the persistent input source is poisoned".to_owned())?;
        match &mut *source {
            InputSource::Queue(requests) => requests.pop_front().ok_or_else(|| {
                "the guest requested another input after the stop request".to_owned()
            }),
            InputSource::Callback(callback) => {
                let frames = self
                    .frames
                    .lock()
                    .map_err(|_| "the captured frame list is poisoned".to_owned())?;
                callback(frames.last())
                    .map_err(|error| format!("host input callback failed: {error}"))
            }
        }
    }
}

impl<H: SessionHost> LaunchHook for SessionProtocol<H> {
    fn register(&self, imports: &mut xenora_loader::imports::ImportRegistry) {
        SessionProtocol::register(self, imports)
    }

    fn entering(&self, teb: Option<u64>) {
        self.set_entry_teb(teb)
    }

    fn failure(&self) -> Option<String> {
        SessionProtocol::failure(self)
    }

    fn verify(&self, state: &ServicesState) -> Result<(), String> {
        SessionProtocol::verify_finished(self)?;
        check_open_handles(state)
    }
}
