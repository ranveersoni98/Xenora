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

use xenora::persistent_session::{
    MAX_FRAMES, SessionHost, SessionProtocol, SessionProtocolConfig, SessionRequest,
    check_open_handles,
};
use xenora_loader::graphics::{FramePresentation, GraphicsBackendId};
use xenora_loader::services::ServicesState;

use crate::config::{ApplicationConfig, GraphicsBackend};
use crate::diagnostics::{FailurePhase, FirstFailure, StartupReport};
use crate::session::{LaunchHook, RuntimeSession};

/// A bounded, host-owned input queue for one persistent session.
///
/// Inputs are queued in order. `stop` is the orderly shutdown request: the
/// guest observes a zero return from `XenoraSessionNextInput`, closes its
/// resources and calls `XenoraSessionFinish`.
#[derive(Clone, Debug, Default)]
pub struct PersistentInputs {
    requests: Arc<Mutex<VecDeque<SessionRequest>>>,
}

impl PersistentInputs {
    /// Create an empty queue. A session with no stop request cannot finish.
    pub fn new() -> Self {
        Self::default()
    }

    /// Append one guest input value.
    pub fn input(self, value: u32) -> Self {
        self.push(SessionRequest::Input(value))
    }

    /// Append several guest input values in order.
    pub fn inputs(self, values: impl IntoIterator<Item = u32>) -> Self {
        values.into_iter().fold(self, Self::input)
    }

    /// Append the orderly stop request.
    pub fn stop(self) -> Self {
        self.push(SessionRequest::Stop)
    }

    fn push(self, request: SessionRequest) -> Self {
        self.requests
            .lock()
            .expect("persistent input queue")
            .push_back(request);
        self
    }

    fn next(&self) -> Result<SessionRequest, String> {
        self.requests
            .lock()
            .map_err(|_| "the persistent input queue is poisoned".to_owned())?
            .pop_front()
            .ok_or_else(|| "the guest requested another input after the stop request".to_owned())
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

impl PersistentSession {
    /// The service state owned by this session, for journal and handle checks.
    pub fn state(&self) -> Arc<ServicesState> {
        self.inner.state()
    }

    /// Validate the configuration and bind the host input queue.
    pub fn new(config: ApplicationConfig, inputs: PersistentInputs) -> Result<Self, FirstFailure> {
        if !config.graphics.is_configured() {
            return Err(FirstFailure::new(
                FailurePhase::Config,
                "graphics-backend",
                "a persistent session requires the reference or metal graphics backend",
            ));
        }
        let (backend, backend_name) = match config.graphics {
            GraphicsBackend::Reference => (GraphicsBackendId::SoftwareReference, "reference"),
            GraphicsBackend::Metal => (GraphicsBackendId::MetalNative, "metal"),
            GraphicsBackend::None => unreachable!("validated above"),
        };
        let inner = RuntimeSession::new(config)?;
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
            requests: inputs,
            frames: Arc::clone(&frames),
        };
        let protocol = SessionProtocol::new(
            presentation,
            Arc::clone(&state),
            host,
            SessionProtocolConfig {
                backend,
                backend_name,
                max_frames: MAX_FRAMES,
                ticks_per_input: None,
            },
        );
        Ok(Self {
            inner,
            protocol,
            frames,
        })
    }

    /// Run the guest until it consumes the stop request, then check that it
    /// finished the protocol with no open runtime handles.
    pub fn launch(self) -> Result<PersistentReport, FirstFailure> {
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
        Ok(PersistentReport {
            startup: outcome.into_report(),
            frames,
        })
    }
}

/// Run one persistent application in a fresh session.
pub fn run(
    config: ApplicationConfig,
    inputs: PersistentInputs,
) -> Result<PersistentReport, FirstFailure> {
    PersistentSession::new(config, inputs)?.launch()
}

#[derive(Clone)]
struct MemoryHost {
    requests: PersistentInputs,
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
        self.requests.next()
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
