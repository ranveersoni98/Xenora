// SPDX-License-Identifier: GPL-3.0-or-later

//! Versioned, machine-readable session compatibility reports.
//!
//! A session report describes stages that Xenora actually observed while
//! starting or running a guest. It is built from an existing startup report or
//! an existing XTRE milestone list; it never inspects or executes a new file.
//! A stage that was not observed stays `not_observed`, and a missing graphics
//! or presentation path is reported as unsupported rather than as success.

use std::fmt::Write as _;

/// Current session compatibility report schema.
pub const SESSION_COMPAT_REPORT_SCHEMA_VERSION: u8 = 1;

/// Stable order used in every session report.
pub const SESSION_STAGE_CATEGORIES: [&str; 9] = [
    "runtime_initialization",
    "image_admission",
    "image_mapping",
    "relocation",
    "import_binding",
    "cpu_execution",
    "graphics_submission",
    "frame_presentation",
    "session_shutdown",
];

const INTERPRETATION: &str = "Stages are runtime observations from one Xenora session. A stage marked not_observed, unsupported or incomplete is not success; no Xbox hardware or commercial-title compatibility is claimed.";

/// How one canonical stage category ended during the session.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SessionStageState {
    ObservedCompleted,
    ObservedIncomplete,
    NotObserved,
    Unsupported,
}

impl SessionStageState {
    /// Stable machine-readable name.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ObservedCompleted => "observed_completed",
            Self::ObservedIncomplete => "observed_incomplete",
            Self::NotObserved => "not_observed",
            Self::Unsupported => "unsupported",
        }
    }
}

/// One observed or explicitly classified session stage.
#[derive(Clone, Copy, Debug)]
pub struct SessionStage<'a> {
    pub category: &'static str,
    pub state: SessionStageState,
    pub detail: Option<&'a str>,
}

impl<'a> SessionStage<'a> {
    /// A completed stage with no extra detail.
    pub fn completed(category: &'static str, detail: &'a str) -> Self {
        Self {
            category,
            state: SessionStageState::ObservedCompleted,
            detail: Some(detail),
        }
    }

    /// An incomplete stage with no extra detail.
    pub fn incomplete(category: &'static str, detail: &'a str) -> Self {
        Self {
            category,
            state: SessionStageState::ObservedIncomplete,
            detail: Some(detail),
        }
    }

    /// An explicitly unsupported capability.
    pub fn unsupported(category: &'static str, detail: &'a str) -> Self {
        Self {
            category,
            state: SessionStageState::Unsupported,
            detail: Some(detail),
        }
    }
}

/// Stable vocabulary shared by the CLI supervisor and XTRE.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SessionOutcomeKind {
    Verified,
    GuestExit,
    KnownFailure,
    WallTimeout,
    UnknownWorkerTermination,
    SupervisorError,
}

impl SessionOutcomeKind {
    /// Stable machine-readable name.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Verified => "verified",
            Self::GuestExit => "guest_exit",
            Self::KnownFailure => "known_failure",
            Self::WallTimeout => "wall_timeout",
            Self::UnknownWorkerTermination => "unknown_worker_termination",
            Self::SupervisorError => "supervisor_error",
        }
    }

    fn status(self) -> &'static str {
        match self {
            Self::Verified | Self::GuestExit => "completed",
            Self::KnownFailure | Self::SupervisorError => "failed",
            Self::WallTimeout | Self::UnknownWorkerTermination => "partial",
        }
    }
}

/// The result of the session being reported.
#[derive(Clone, Copy, Debug)]
pub struct SessionOutcome<'a> {
    pub kind: SessionOutcomeKind,
    pub guest_status: Option<u32>,
    pub phase: Option<&'a str>,
    pub message: Option<&'a str>,
    pub message_truncated: bool,
    pub worker_code: Option<i32>,
    pub worker_signal: Option<i32>,
    pub exit_reason: Option<&'a str>,
    pub exit_status: Option<u32>,
}

impl SessionOutcome<'_> {
    /// An outcome with no optional fields.
    pub fn new(kind: SessionOutcomeKind) -> Self {
        Self {
            kind,
            guest_status: None,
            phase: None,
            message: None,
            message_truncated: false,
            worker_code: None,
            worker_signal: None,
            exit_reason: None,
            exit_status: None,
        }
    }
}

/// Typed inputs for one session report.
#[derive(Clone, Copy, Debug)]
pub struct SessionCompatibilityInput<'a> {
    pub source: &'a str,
    pub protocol: &'a str,
    pub stages: &'a [SessionStage<'a>],
    pub unsupported_capabilities: &'a [&'a str],
    pub outcome: SessionOutcome<'a>,
    pub application: Option<&'a str>,
    pub graphics_backend: Option<&'a str>,
    pub open_handles: Option<usize>,
}

fn json_string(out: &mut String, value: &str) {
    out.push('"');
    for ch in value.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\u{0}'..='\u{1f}' => {
                let _ = write!(out, "\\u{:04x}", u32::from(ch));
            }
            _ => out.push(ch),
        }
    }
    out.push('"');
}

fn optional_string(out: &mut String, value: Option<&str>) {
    match value {
        Some(value) => json_string(out, value),
        None => out.push_str("null"),
    }
}

fn optional_usize(out: &mut String, value: Option<usize>) {
    match value {
        Some(value) => {
            let _ = write!(out, "{value}");
        }
        None => out.push_str("null"),
    }
}

fn optional_u32(out: &mut String, value: Option<u32>) {
    match value {
        Some(value) => {
            let _ = write!(out, "{value}");
        }
        None => out.push_str("null"),
    }
}

fn optional_i32(out: &mut String, value: Option<i32>) {
    match value {
        Some(value) => {
            let _ = write!(out, "{value}");
        }
        None => out.push_str("null"),
    }
}

/// Render one additive session report. Callers pass only values their own
/// startup path actually tracked.
pub fn session_compat_report_json(input: &SessionCompatibilityInput<'_>) -> String {
    let mut out = String::with_capacity(1024);
    let _ = write!(
        out,
        "{{\"schema_version\":{SESSION_COMPAT_REPORT_SCHEMA_VERSION},\"kind\":\"session_compatibility_report\",\
         \"status\":\"{}\",\"scope\":\"runtime_observed\",\"source\":",
        input.outcome.kind.status()
    );
    json_string(&mut out, input.source);
    let _ = write!(out, ",\"protocol\":");
    json_string(&mut out, input.protocol);
    let _ = write!(out, ",\"application\":");
    optional_string(&mut out, input.application);
    let _ = write!(out, ",\"graphics_backend\":");
    optional_string(&mut out, input.graphics_backend);
    out.push_str(",\"stages\":[");
    for (index, category) in SESSION_STAGE_CATEGORIES.iter().enumerate() {
        if index != 0 {
            out.push(',');
        }
        let observed = input
            .stages
            .iter()
            .find(|stage| stage.category == *category);
        let (state, detail) = match observed {
            Some(stage) => (stage.state, stage.detail),
            None => (SessionStageState::NotObserved, None),
        };
        out.push_str("{\"category\":");
        json_string(&mut out, category);
        let _ = write!(out, ",\"state\":\"{}\",\"detail\":", state.as_str());
        optional_string(&mut out, detail);
        out.push('}');
    }
    out.push_str("],\"unsupported_capabilities\":[");
    for (index, capability) in input.unsupported_capabilities.iter().enumerate() {
        if index != 0 {
            out.push(',');
        }
        json_string(&mut out, capability);
    }
    out.push_str("],\"outcome\":{\"kind\":");
    json_string(&mut out, input.outcome.kind.as_str());
    let _ = write!(out, ",\"guest_status\":");
    optional_u32(&mut out, input.outcome.guest_status);
    let _ = write!(out, ",\"phase\":");
    optional_string(&mut out, input.outcome.phase);
    let _ = write!(out, ",\"message\":");
    optional_string(&mut out, input.outcome.message);
    let _ = write!(
        out,
        ",\"message_truncated\":{},\"worker_code\":",
        input.outcome.message_truncated
    );
    optional_i32(&mut out, input.outcome.worker_code);
    let _ = write!(out, ",\"worker_signal\":");
    optional_i32(&mut out, input.outcome.worker_signal);
    let _ = write!(out, ",\"exit_reason\":");
    optional_string(&mut out, input.outcome.exit_reason);
    let _ = write!(out, ",\"exit_status\":");
    optional_u32(&mut out, input.outcome.exit_status);
    out.push_str("},\"resources\":{\"open_handles\":");
    optional_usize(&mut out, input.open_handles);
    let _ = write!(out, "}},\"interpretation\":");
    json_string(&mut out, INTERPRETATION);
    out.push('}');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn absent_stages_are_not_reported_as_success() {
        let input = SessionCompatibilityInput {
            source: "cli",
            protocol: "partial",
            stages: &[SessionStage::completed("image_admission", "parsed")],
            unsupported_capabilities: &[],
            outcome: SessionOutcome::new(SessionOutcomeKind::UnknownWorkerTermination),
            application: None,
            graphics_backend: None,
            open_handles: None,
        };
        let json = session_compat_report_json(&input);
        assert!(json.contains(r#""status":"partial""#), "{json}");
        assert!(
            json.contains(r#"{"category":"image_mapping","state":"not_observed","detail":null}"#),
            "{json}"
        );
        assert!(
            json.contains(r#"{"category":"cpu_execution","state":"not_observed","detail":null}"#),
            "{json}"
        );
    }

    #[test]
    fn unsupported_capabilities_are_explicit() {
        let input = SessionCompatibilityInput {
            source: "cli",
            protocol: "complete",
            stages: &[
                SessionStage::completed("image_admission", "parsed"),
                SessionStage::unsupported("frame_presentation", "no worker draw path"),
            ],
            unsupported_capabilities: &["frame_presentation"],
            outcome: SessionOutcome::new(SessionOutcomeKind::GuestExit),
            application: None,
            graphics_backend: None,
            open_handles: None,
        };
        let json = session_compat_report_json(&input);
        assert!(
            json.contains(r#"{"category":"frame_presentation","state":"unsupported","detail":"no worker draw path"}"#),
            "{json}"
        );
        assert!(
            json.contains(r#""unsupported_capabilities":["frame_presentation"]"#),
            "{json}"
        );
        assert!(json.contains(r#""status":"completed""#), "{json}");
    }
}
