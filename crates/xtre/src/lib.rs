// SPDX-License-Identifier: GPL-3.0-or-later

//! Unified application startup orchestration.
//!
//! `xenora-xtre` composes existing PE loading, service registration,
//! cooperative scheduling and the opt-in synthetic Gaming Runtime lifecycle
//! into one bounded startup path. It validates host-supplied configuration,
//! records ordered milestones and stops at the first observable failure.
//!
//! This is Windows-shaped synthetic execution on native Apple Silicon. It is
//! not Xbox startup, does not authenticate a title and does not imply game
//! compatibility or independent acceptance.

pub mod config;
pub mod diagnostics;
pub mod persistent;
pub mod session;

pub use config::{
    ApplicationConfig, ConfigError, GraphicsBackend, GuestLayout, MAX_STANDARD_INPUT_BYTES,
    MAX_STORAGE_SCOPE, ModuleImage, STORAGE_SCOPE_ENV, StartupInputs,
};
pub use diagnostics::{FailurePhase, FirstFailure, LaunchDiagnostics, Milestone, StartupReport};
pub use persistent::{
    PersistentFrame, PersistentInputs, PersistentReport, PersistentSession, SessionRequest,
};
pub use session::{RuntimeSession, run};
