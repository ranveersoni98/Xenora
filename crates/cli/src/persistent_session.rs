// SPDX-License-Identifier: GPL-3.0-or-later

//! Reusable authored persistent-session ABI.
//!
//! `xenora-pe-session` and `xenora-xtre` both drive the same original guest
//! fixture. The fixture imports `XenoraSessionNextInput`,
//! `XenoraSessionPresent` and `XenoraSessionFinish` from
//! `xenora-session-v1.dll`. This module owns that contract once; callers
//! provide only the host transport (pipes for the CLI, an in-memory queue for
//! XTRE). Neither caller defines a second session protocol.

use std::sync::{Arc, Mutex};

use xenora_loader::ExitReason;
use xenora_loader::graphics::{FramePresentation, GraphicsBackendId};
use xenora_loader::imports::ImportRegistry;
use xenora_loader::runtime::OutPtr;
use xenora_loader::services::{MockClock, ServicesState};

pub mod replay;

/// The guest-visible module name reserved for the session ABI.
pub const MODULE: &str = "xenora-session-v1.dll";
/// The largest number of inputs one persistent session accepts.
pub const MAX_FRAMES: u64 = 64;
/// Replay advances the guest by 16 ms per accepted input, in 100 ns ticks.
pub const REPLAY_TICKS_PER_INPUT: u64 = 160_000;
const UNIX_EPOCH_FILETIME: u64 = 116_444_736_000_000_000;
const MAX_DIMENSION: u32 = 256;

/// Create a fresh session replay clock at 1970-01-01 00:00:00 UTC.
pub fn new_replay_clock() -> Arc<MockClock> {
    Arc::new(MockClock::new(UNIX_EPOCH_FILETIME))
}

/// One request from the host to the guest.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SessionRequest {
    /// Deliver one 32-bit input to the guest.
    Input(u32),
    /// Ask the guest to close its resources and finish.
    Stop,
}

/// The host side of one persistent session.
///
/// The CLI adapter converts these operations to bounded worker-pipe frames.
/// XTRE converts them to an in-memory queue and captured frame records.
pub trait SessionHost: Send + Sync + 'static {
    /// The guest has reached its input boundary and is waiting for a request.
    fn ready(&self) -> Result<(), String>;
    /// The guest presented exactly one new frame for the last input.
    fn frame(&self, frame: &FramePresentation) -> Result<(), String>;
    /// Block until the host supplies the next request.
    fn request(&self) -> Result<SessionRequest, String>;
}

/// Stable properties the host checks at every presentation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SessionProtocolConfig {
    /// Backend the host installed before the guest started.
    pub backend: GraphicsBackendId,
    /// Human-readable backend name used in diagnostics.
    pub backend_name: &'static str,
    /// Largest number of input-and-presentation pairs accepted.
    pub max_frames: u64,
    /// Optional deterministic-clock advance per accepted input, in 100 ns ticks.
    pub ticks_per_input: Option<u64>,
}

/// One guest-side session protocol bound to a host transport.
pub struct SessionProtocol<H: SessionHost> {
    state: Arc<Mutex<State>>,
    presentation: Arc<Mutex<FramePresentation>>,
    services: Arc<ServicesState>,
    clock: Option<Arc<MockClock>>,
    config: SessionProtocolConfig,
    host: Arc<H>,
}

impl<H: SessionHost> SessionProtocol<H> {
    /// Bind the protocol to the presentation the guest will update and the
    /// service state whose handles must be closed before `XenoraSessionFinish`.
    pub fn new(
        presentation: Arc<Mutex<FramePresentation>>,
        services: Arc<ServicesState>,
        host: H,
        config: SessionProtocolConfig,
    ) -> Self {
        Self {
            state: Arc::new(Mutex::new(State::default())),
            presentation,
            services,
            clock: None,
            config,
            host: Arc::new(host),
        }
    }

    /// Use the same deterministic clock the CLI can replay.
    pub fn with_replay_clock(mut self, clock: Arc<MockClock>) -> Self {
        self.clock = Some(clock);
        self
    }

    /// Record the main guest thread after startup. Other threads may not call
    /// the session ABI. `None` means the package entry is leaving.
    pub fn set_entry_teb(&self, teb: Option<u64>) {
        let mut state = self.state.lock().expect("guest session state");
        state.entry_teb = teb;
    }

    /// Install the three session imports into a guest registry.
    pub fn register(&self, imports: &mut ImportRegistry) {
        let config = self.config;

        let next = Arc::clone(&self.state);
        let presentation = Arc::clone(&self.presentation);
        let host = Arc::clone(&self.host);
        let clock = self.clock.clone();
        imports.register(
            MODULE,
            "XenoraSessionNextInput",
            move |args, cpu, memory| {
                invoke(&next, cpu.gs_base, |session| {
                    session.expect(
                        Phase::Input,
                        "XenoraSessionNextInput called out of sequence",
                    )?;
                    session.check_frame_index(&presentation)?;
                    let output = OutPtr::<4>(args.rcx);
                    if args.rcx == 0 {
                        return Err("invalid NextInput output address: null pointer".to_owned());
                    }
                    output
                        .check_write(memory)
                        .map_err(|error| format!("invalid NextInput output address: {error}"))?;
                    host.ready()?;
                    match host.request()? {
                        SessionRequest::Input(input) => {
                            if session.frames >= config.max_frames {
                                return Err(format!(
                                    "session exceeds the limit of {} inputs",
                                    config.max_frames
                                ));
                            }
                            output.store(memory, input.to_le_bytes()).map_err(|error| {
                                format!("invalid NextInput output address: {error}")
                            })?;
                            if let (Some(clock), Some(ticks)) = (&clock, config.ticks_per_input) {
                                clock.advance(ticks);
                            }
                            session.phase = Phase::Present;
                            Ok(1)
                        }
                        SessionRequest::Stop => {
                            session.phase = Phase::Stopped;
                            Ok(0)
                        }
                    }
                })
            },
        );

        let presented = Arc::clone(&self.state);
        let presentation = Arc::clone(&self.presentation);
        let host = Arc::clone(&self.host);
        imports.register(MODULE, "XenoraSessionPresent", move |_, cpu, _| {
            invoke(&presented, cpu.gs_base, |session| {
                session.expect(
                    Phase::Present,
                    "XenoraSessionPresent called without a pending input",
                )?;
                {
                    let frame = presentation
                        .lock()
                        .map_err(|_| "the presentation is poisoned".to_owned())?;
                    if frame.frame_index != session.frames + 1
                        || frame.backend != Some(config.backend)
                    {
                        return Err(format!(
                            "each input requires exactly one new {} presentation",
                            config.backend_name
                        ));
                    }
                    let width = u32::try_from(frame.width)
                        .map_err(|_| "frame width is out of range".to_owned())?;
                    let height = u32::try_from(frame.height)
                        .map_err(|_| "frame height is out of range".to_owned())?;
                    let size = frame_len(width, height)?;
                    if frame.pixels.len() != size {
                        return Err("frame does not have the expected RGBA byte count".to_owned());
                    }
                    host.frame(&frame)?;
                }
                session.frames += 1;
                session.phase = Phase::Input;
                Ok(1)
            })
        });

        let finish = Arc::clone(&self.state);
        let presentation = Arc::clone(&self.presentation);
        let services = Arc::clone(&self.services);
        imports.register(MODULE, "XenoraSessionFinish", move |_, cpu, _| {
            invoke(&finish, cpu.gs_base, |session| {
                session.expect(
                    Phase::Stopped,
                    "XenoraSessionFinish requires a Stop request",
                )?;
                session.check_frame_index(&presentation)?;
                check_open_handles(&services)?;
                session.phase = Phase::Finished;
                Ok(1)
            })
        });
    }

    /// The first ABI violation recorded by a guest import, if one occurred.
    pub fn failure(&self) -> Option<String> {
        self.state
            .lock()
            .expect("guest session state")
            .failure
            .clone()
    }

    /// The number of completed input-and-presentation pairs.
    pub fn frames(&self) -> u64 {
        self.state.lock().expect("guest session state").frames
    }

    /// Check that the guest called `XenoraSessionFinish`.
    pub fn expect_finished(&self) -> Result<(), String> {
        self.state
            .lock()
            .expect("guest session state")
            .expect(Phase::Finished, "guest exited before XenoraSessionFinish")
    }

    /// Check that the guest rendered only within input-and-presentation pairs.
    pub fn check_frame_index(&self) -> Result<(), String> {
        let state = self.state.lock().expect("guest session state");
        session_state_check_frame_index(&state, &self.presentation)
    }

    /// Check both completion conditions.
    pub fn verify_finished(&self) -> Result<(), String> {
        self.expect_finished()?;
        self.check_frame_index()
    }
}

/// Reject live runtime handles or graphics devices before reporting completion.
pub fn check_open_handles(services: &ServicesState) -> Result<(), String> {
    let open_handles = services.open_handle_count();
    if open_handles != 0 {
        return Err(format!(
            "guest retained {open_handles} open runtime handles"
        ));
    }
    let live_devices = services
        .graphics
        .lock()
        .map_err(|_| "the graphics context is poisoned".to_owned())?
        .live_device_count();
    if live_devices != 0 {
        return Err(format!(
            "guest retained {live_devices} live graphics device(s)"
        ));
    }
    Ok(())
}

/// Validate the RGBA byte count of one bounded synthetic frame.
pub fn frame_len(width: u32, height: u32) -> Result<usize, String> {
    if !(1..=MAX_DIMENSION).contains(&width) || !(1..=MAX_DIMENSION).contains(&height) {
        return Err("frame dimensions must be between 1 and 256".to_owned());
    }
    let pixels = (width as usize)
        .checked_mul(height as usize)
        .and_then(|value| value.checked_mul(4))
        .ok_or_else(|| "frame size overflows".to_owned())?;
    Ok(pixels)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
enum Phase {
    #[default]
    Input,
    Present,
    Stopped,
    Finished,
}

#[derive(Default)]
struct State {
    entry_teb: Option<u64>,
    phase: Phase,
    frames: u64,
    failure: Option<String>,
}

impl State {
    fn expect(&self, expected: Phase, message: &str) -> Result<(), String> {
        if self.phase == expected {
            Ok(())
        } else {
            Err(message.to_owned())
        }
    }

    fn check_frame_index(&self, presentation: &Mutex<FramePresentation>) -> Result<(), String> {
        session_state_check_frame_index(self, presentation)
    }
}

fn session_state_check_frame_index(
    state: &State,
    presentation: &Mutex<FramePresentation>,
) -> Result<(), String> {
    let frame = presentation
        .lock()
        .map_err(|_| "the presentation is poisoned".to_owned())?;
    if frame.frame_index != state.frames {
        return Err("guest rendered outside an input and its presentation".to_owned());
    }
    Ok(())
}

fn invoke(
    session: &Mutex<State>,
    teb: u64,
    operation: impl FnOnce(&mut State) -> Result<u64, String>,
) -> Result<u64, ExitReason> {
    let mut session = session
        .lock()
        .map_err(|_| ExitReason::ServiceAbiViolation)?;
    let result = if session.entry_teb == Some(teb) {
        operation(&mut session)
    } else {
        Err("session imports require the main guest thread after startup".to_owned())
    };
    result.map_err(|message| {
        session.failure.get_or_insert(message);
        ExitReason::ServiceAbiViolation
    })
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use xenora_loader::{
        CpuState, ExitReason, GuestMemory, ImportRegistry, MemoryPermissions, Register, Win64Args,
        graphics::{FramePresentation, GraphicsBackendId},
        import_table::ImportName,
        services::MockClock,
    };

    use super::{
        MODULE, ServicesState, SessionHost, SessionProtocol, SessionProtocolConfig, SessionRequest,
    };

    const TEB: u64 = 0x2000_0000;
    const OUTPUT: u64 = 0x1000;

    struct CountingHost {
        ready: Arc<AtomicUsize>,
        requests: Arc<AtomicUsize>,
    }

    impl SessionHost for CountingHost {
        fn ready(&self) -> Result<(), String> {
            self.ready.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }

        fn frame(&self, _: &FramePresentation) -> Result<(), String> {
            Ok(())
        }

        fn request(&self) -> Result<SessionRequest, String> {
            self.requests.fetch_add(1, Ordering::SeqCst);
            Ok(SessionRequest::Input(7))
        }
    }

    fn bound_protocol(
        ready: Arc<AtomicUsize>,
        requests: Arc<AtomicUsize>,
    ) -> SessionProtocol<CountingHost> {
        let protocol = SessionProtocol::new(
            Arc::new(Mutex::new(FramePresentation::default())),
            Arc::new(ServicesState::new(Arc::new(MockClock::new(0)))),
            CountingHost { ready, requests },
            SessionProtocolConfig {
                backend: GraphicsBackendId::SoftwareReference,
                backend_name: "reference",
                max_frames: 1,
                ticks_per_input: None,
            },
        );
        protocol.set_entry_teb(Some(TEB));
        protocol
    }

    fn call_next_input(
        protocol: &SessionProtocol<CountingHost>,
        memory: &mut GuestMemory,
        address: u64,
    ) -> Result<u64, ExitReason> {
        let mut imports = ImportRegistry::new();
        protocol.register(&mut imports);
        let descriptor = imports
            .resolve(
                MODULE,
                &ImportName::Name("XenoraSessionNextInput".to_owned()),
            )
            .expect("the NextInput service");
        let mut cpu = CpuState {
            gs_base: TEB,
            ..Default::default()
        };
        cpu.set(Register::Rcx, address);
        (descriptor.handler)(&Win64Args::new(&cpu), &mut cpu, memory)
    }

    #[test]
    fn invalid_next_input_destinations_fail_before_the_host_boundary() {
        for (address, region, expected) in [
            (0, None, "null pointer"),
            (
                OUTPUT + 0xffe,
                Some((OUTPUT, 0x1000, MemoryPermissions::READ_WRITE)),
                "unmapped guest address",
            ),
            (
                OUTPUT,
                Some((OUTPUT, 0x1000, MemoryPermissions::READ_ONLY)),
                "permission violation",
            ),
        ] {
            let ready = Arc::new(AtomicUsize::new(0));
            let requests = Arc::new(AtomicUsize::new(0));
            let protocol = bound_protocol(Arc::clone(&ready), Arc::clone(&requests));
            let mut memory = GuestMemory::new();
            if let Some((base, size, permissions)) = region {
                memory
                    .map_region(base, size, permissions)
                    .expect("map the guest output span");
            }

            assert_eq!(
                call_next_input(&protocol, &mut memory, address),
                Err(ExitReason::ServiceAbiViolation)
            );
            let failure = protocol.failure().expect("the first ABI failure");
            assert!(
                failure.contains("invalid NextInput output address"),
                "{failure}"
            );
            assert!(failure.contains(expected), "{failure}");
            assert_eq!(ready.load(Ordering::SeqCst), 0);
            assert_eq!(requests.load(Ordering::SeqCst), 0);
        }
    }

    #[test]
    fn a_valid_next_input_destination_reaches_the_request_boundary() {
        let ready = Arc::new(AtomicUsize::new(0));
        let requests = Arc::new(AtomicUsize::new(0));
        let protocol = bound_protocol(Arc::clone(&ready), Arc::clone(&requests));
        let mut memory = GuestMemory::new();
        memory
            .map_region(OUTPUT, 0x1000, MemoryPermissions::READ_WRITE)
            .expect("map the guest output span");

        assert_eq!(call_next_input(&protocol, &mut memory, OUTPUT), Ok(1));
        assert_eq!(ready.load(Ordering::SeqCst), 1);
        assert_eq!(requests.load(Ordering::SeqCst), 1);
        assert_eq!(memory.read_u32(OUTPUT), Ok(7));
        assert!(protocol.failure().is_none());
    }
}
