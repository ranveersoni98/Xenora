// SPDX-License-Identifier: GPL-3.0-or-later

//! Launching an original application through XTRE, shared by V2, V3, V4, V7
//! and V8.

use std::sync::Arc;

use xenora_loader::ServicesState;
use xenora_xtre::{ApplicationConfig, FirstFailure, RuntimeSession, StartupReport};

/// One launch: what XTRE reported and the session's service state, which keeps
/// the guest's files and handle table after the run.
pub struct Launch {
    pub result: Result<StartupReport, FirstFailure>,
    pub state: Option<Arc<ServicesState>>,
}

impl Launch {
    /// A guest file as text, or `None` when the guest never created it.
    pub fn text(&self, path: &str) -> Option<String> {
        let bytes = self.state.as_ref()?.file_contents(path)?;
        Some(String::from_utf8_lossy(&bytes).into_owned())
    }

    pub fn open_handles(&self) -> usize {
        self.state
            .as_ref()
            .map_or(0, |state| state.open_handle_count())
    }

    /// The outcome in one line, for evidence records.
    pub fn summary(&self) -> String {
        match &self.result {
            Ok(report) => format!(
                "exit {:?} after {} instructions, {} bound imports",
                report.exit_status, report.instructions_executed, report.bound_imports
            ),
            Err(failure) => format!(
                "refused in {:?}/{}: {}",
                failure.phase, failure.code, failure.message
            ),
        }
    }
}

/// Prepare a session, let `prepare` seed its state, then launch it.
pub fn launch(config: ApplicationConfig, prepare: impl FnOnce(&ServicesState)) -> Launch {
    match RuntimeSession::new(config) {
        Ok(session) => {
            let state = session.state();
            prepare(&state);
            Launch {
                result: session.launch(),
                state: Some(state),
            }
        }
        Err(failure) => Launch {
            result: Err(failure),
            state: None,
        },
    }
}
