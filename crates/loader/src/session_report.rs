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

/// Keys whose assigned value is a credential, a token or a session secret.
/// Matched case-insensitively against the text before `=`/`:`.
const SENSITIVE_KEYS: [&str; 12] = [
    "password",
    "passwd",
    "pwd",
    "token",
    "secret",
    "api_key",
    "api-key",
    "apikey",
    "authorization",
    "cookie",
    "credential",
    "access_key",
];

/// Redact personal paths and credentials from diagnostic text before it is
/// exported in a report.
///
/// A failure message is an arbitrary [`std::fmt::Display`] rendering of an
/// error, so it may quote an absolute host path (a user-data directory, a
/// game install) or a value copied out of the environment. This keeps the
/// diagnostic value of the text - the error itself, the file name, the
/// pointer - while removing:
///
/// - the current user's home directory prefix, replaced with `~`;
/// - any other `/Users/<name>` or `/home/<name>` prefix, replaced with
///   `<home>`;
/// - the value assigned to a [`SENSITIVE_KEYS`] name (`token=...`,
///   `"password": "..."`), replaced with `<redacted>`;
/// - an HTTP `Bearer` credential.
///
/// It is a best-effort textual filter, not a guarantee: free-form proprietary
/// content with no recognizable shape is not detected, so callers should
/// still not put guest memory or file contents into a message.
pub fn redact_diagnostic_text(text: &str) -> String {
    let home = std::env::var("HOME").ok();
    redact_with_home(text, home.as_deref())
}

fn redact_with_home(text: &str, home: Option<&str>) -> String {
    let home = home
        .map(|home| home.trim_end_matches('/'))
        .filter(|home| !home.is_empty());
    let mut redacted = match home {
        Some(home) => text.replace(home, "~"),
        None => text.to_owned(),
    };
    redacted = redact_user_directories(&redacted);
    redacted = redact_named_values(&redacted);
    redact_bearer(&redacted)
}

/// Replace `/Users/<name>` and `/home/<name>` prefixes (any user, including
/// one that is not this process's `HOME`) with `<home>`.
fn redact_user_directories(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    loop {
        let next = ["/Users/", "/home/"]
            .iter()
            .filter_map(|prefix| rest.find(prefix).map(|at| (at, *prefix)))
            .min_by_key(|(at, _)| *at);
        let Some((at, prefix)) = next else {
            out.push_str(rest);
            return out;
        };
        out.push_str(&rest[..at]);
        let after = &rest[at + prefix.len()..];
        let name_end = after
            .find(|ch: char| ch == '/' || ch.is_whitespace() || matches!(ch, '"' | '\'' | '\\'))
            .unwrap_or(after.len());
        if name_end == 0 {
            // `/Users//x` is not a user directory prefix; keep the text.
            out.push_str(prefix);
            rest = after;
            continue;
        }
        out.push_str("<home>");
        rest = &after[name_end..];
    }
}

/// Replace the value assigned to a [`SENSITIVE_KEYS`] name.
fn redact_named_values(text: &str) -> String {
    let lower = text.to_ascii_lowercase();
    let mut out = String::with_capacity(text.len());
    let mut cursor = 0usize;
    while cursor < text.len() {
        let hit = SENSITIVE_KEYS
            .iter()
            .filter_map(|key| lower[cursor..].find(key).map(|at| (cursor + at, key.len())))
            .min_by_key(|(at, _)| *at);
        let Some((at, key_len)) = hit else {
            out.push_str(&text[cursor..]);
            break;
        };
        // The key must be a whole name: not the tail of a longer identifier.
        let before_ok = at == 0
            || !text[..at]
                .chars()
                .next_back()
                .is_some_and(|ch| ch.is_ascii_alphanumeric() || ch == '_');
        if !before_ok {
            out.push_str(&text[cursor..at + key_len]);
            cursor = at + key_len;
            continue;
        }
        let after_key = at + key_len;
        let rest = &text[after_key..];
        let trimmed = rest.trim_start();
        let spaces = rest.len() - trimmed.len();
        let Some(delimiter) = trimmed.chars().next() else {
            out.push_str(&text[cursor..]);
            break;
        };
        if delimiter != '=' && delimiter != ':' {
            out.push_str(&text[cursor..after_key]);
            cursor = after_key;
            continue;
        }
        let mut value = &trimmed[delimiter.len_utf8()..];
        let leading = value.len() - value.trim_start().len();
        value = value.trim_start();
        let quote = value.chars().next().filter(|ch| matches!(ch, '"' | '\''));
        if let Some(quote) = quote {
            value = &value[1..];
        }
        let value_end = value
            .find(|ch: char| {
                if let Some(quote) = quote {
                    ch == quote
                } else {
                    ch.is_whitespace()
                        || matches!(ch, ',' | ';' | '&' | '"' | '\'' | '}' | ']' | ')')
                }
            })
            .unwrap_or(value.len());
        out.push_str(&text[cursor..after_key]);
        out.push_str(&trimmed[..delimiter.len_utf8() + leading]);
        if quote.is_some() {
            out.push_str(
                &text[after_key + (rest.len() - trimmed.len()) + delimiter.len_utf8() + leading..]
                    [..1],
            );
        }
        // An empty assignment carries nothing to redact.
        if value_end > 0 {
            out.push_str("<redacted>");
        }
        cursor = text.len() - value[value_end..].len();
    }
    out
}

/// Replace `<scheme> <credential>` for the `Bearer` scheme.
fn redact_bearer(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    loop {
        let Some(at) = rest.find("Bearer ") else {
            out.push_str(rest);
            return out;
        };
        out.push_str(&rest[..at + "Bearer ".len()]);
        let after = &rest[at + "Bearer ".len()..];
        let end = after
            .find(|ch: char| {
                ch.is_whitespace() || matches!(ch, '"' | '\'' | ';' | ',' | ')' | ']' | '}')
            })
            .unwrap_or(after.len());
        if end > 0 {
            out.push_str("<redacted>");
        }
        rest = &after[end..];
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
    // The message is an arbitrary error rendering: redact at the emission
    // point so every consumer of this shared report (CLI and XTRE) gets the
    // same treatment.
    let message = input.outcome.message.map(redact_diagnostic_text);
    optional_string(&mut out, message.as_deref());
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

    #[test]
    fn report_messages_do_not_export_home_paths_or_credentials() {
        let text = "open /Users/alice/Documents/Xenora/ExampleGame/config.json failed: \
                    token=abc123 password=\"hunter2\" Bearer eyJhbGciOi; retry";
        let redacted = redact_with_home(text, Some("/Users/alice"));
        assert_eq!(
            redacted,
            "open ~/Documents/Xenora/ExampleGame/config.json failed: \
             token=<redacted> password=\"<redacted>\" Bearer <redacted>; retry"
        );
        // Another user's home is not this process's HOME but is still personal.
        assert_eq!(
            redact_with_home("at /home/bob/.cache/x", None),
            "at <home>/.cache/x"
        );
        // Text with nothing to redact is unchanged.
        assert_eq!(
            redact_with_home("invalid PE header at 0x400", Some("/Users/alice")),
            "invalid PE header at 0x400"
        );
    }

    #[test]
    fn outcome_message_is_redacted_in_the_rendered_report() {
        let home = std::env::var("HOME").expect("HOME is set on the test host");
        let message = format!("cannot open {home}/Documents/Xenora/state.json: token=s3cret");
        let input = SessionCompatibilityInput {
            source: "cli",
            protocol: "complete",
            stages: &[],
            unsupported_capabilities: &[],
            outcome: SessionOutcome {
                message: Some(&message),
                ..SessionOutcome::new(SessionOutcomeKind::KnownFailure)
            },
            application: None,
            graphics_backend: None,
            open_handles: None,
        };
        let json = session_compat_report_json(&input);
        assert!(!json.contains(&home), "{json}");
        assert!(!json.contains("s3cret"), "{json}");
        assert!(json.contains("~/Documents/Xenora/state.json"), "{json}");
        assert!(json.contains("token=<redacted>"), "{json}");
    }
}
