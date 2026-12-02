// SPDX-License-Identifier: GPL-3.0-or-later

//! Ordered milestones and first-failure diagnostics for one startup attempt.

use std::fmt;

use xenora_loader::{
    ExitReason, SessionCompatibilityInput, SessionOutcome, SessionOutcomeKind, SessionStage,
    SessionStageState, session_compat_report_json,
};

use crate::config::GraphicsBackend;

/// The phase that first rejected an application startup.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FailurePhase {
    Config,
    Services,
    Package,
    Imports,
    Initialization,
    Execution,
    Shutdown,
}

impl FailurePhase {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Config => "config",
            Self::Services => "services",
            Self::Package => "package",
            Self::Imports => "imports",
            Self::Initialization => "initialization",
            Self::Execution => "execution",
            Self::Shutdown => "shutdown",
        }
    }
}

/// One structured, first-failure report. Later errors are not substituted for
/// the first one, and an unsupported condition is never represented as success.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FirstFailure {
    pub phase: FailurePhase,
    pub code: &'static str,
    pub message: String,
}

impl FirstFailure {
    pub fn new(phase: FailurePhase, code: &'static str, message: impl Into<String>) -> Self {
        Self {
            phase,
            code,
            message: message.into(),
        }
    }

    /// Compact JSON with the phase, code and message that stopped startup.
    pub fn to_json(&self) -> String {
        format!(
            "{{\"phase\":{},\"code\":{},\"message\":{}}}",
            json_string(self.phase.as_str()),
            json_string(self.code),
            json_string(&self.message),
        )
    }
}

impl fmt::Display for FirstFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{}: {}: {}",
            self.phase.as_str(),
            self.code,
            self.message
        )
    }
}

impl std::error::Error for FirstFailure {}

/// A completed startup milestone, in observed order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Milestone {
    ConfigValidated {
        modules: usize,
    },
    ServicesPrepared {
        gaming_runtime: bool,
    },
    StorageScopePrepared {
        scope: String,
    },
    GraphicsPrepared {
        backend: &'static str,
    },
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
    PackageInitialized {
        records: usize,
    },
    Entering {
        step_limit: usize,
    },
    Exited {
        reason: String,
        instructions: usize,
    },
    PackageShutdown {
        records: usize,
    },
}

impl Milestone {
    pub fn kind(&self) -> &'static str {
        match self {
            Self::ConfigValidated { .. } => "config-validated",
            Self::ServicesPrepared { .. } => "services-prepared",
            Self::StorageScopePrepared { .. } => "storage-scope-prepared",
            Self::GraphicsPrepared { .. } => "graphics-prepared",
            Self::Parsed { .. } => "parsed",
            Self::Mapped { .. } => "mapped",
            Self::Relocated { .. } => "relocated",
            Self::ImportsBound { .. } => "imports-bound",
            Self::TlsCompleted { .. } => "tls-completed",
            Self::PackageInitialized { .. } => "package-initialized",
            Self::Entering { .. } => "entering",
            Self::Exited { .. } => "exited",
            Self::PackageShutdown { .. } => "package-shutdown",
        }
    }
}

/// Observable result of one complete startup attempt.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StartupReport {
    pub application: String,
    pub modules: usize,
    pub gaming_runtime: bool,
    pub storage_scope: Option<String>,
    pub graphics_backend: GraphicsBackend,
    pub milestones: Vec<Milestone>,
    pub bound_imports: usize,
    pub tls_callbacks: usize,
    pub instructions_executed: usize,
    pub exit_reason: ExitReason,
    pub exit_status: Option<u32>,
    pub open_handles: usize,
    pub standard_output: Vec<u8>,
    pub standard_error: Vec<u8>,
}

impl StartupReport {
    /// A compact machine-readable summary. It records implementation evidence
    /// only; it is not an independent acceptance or Xbox compatibility result.
    pub fn summary_json(&self) -> String {
        let exit_reason = exit_reason_code(self.exit_reason);
        let output = String::from_utf8_lossy(&self.standard_output);
        let error = String::from_utf8_lossy(&self.standard_error);
        let phases = self
            .milestones
            .iter()
            .map(Milestone::kind)
            .collect::<Vec<_>>()
            .join(",");
        format!(
            "{{\"application\":{},\"modules\":{},\"gaming_runtime\":{},\"storage_scope\":{},\
             \"graphics_backend\":{},\"bound_imports\":{},\"tls_callbacks\":{},\
             \"instructions\":{},\"exit_reason\":{},\"exit_status\":{},\"open_handles\":{},\
             \"stdout\":{},\"stderr\":{},\"milestones\":{}}}",
            json_string(&self.application),
            self.modules,
            self.gaming_runtime,
            OptionStringJson(self.storage_scope.as_deref()),
            json_string(self.graphics_backend.name()),
            self.bound_imports,
            self.tls_callbacks,
            self.instructions_executed,
            json_string(exit_reason),
            OptionJson(self.exit_status),
            self.open_handles,
            json_string(&output),
            json_string(&error),
            json_string(&phases),
        )
    }

    /// The same additive schema the CLI worker emits, built from milestones
    /// that this application session already recorded.
    pub fn compatibility_report_json(&self) -> String {
        let kinds: Vec<&'static str> = self.milestones.iter().map(Milestone::kind).collect();
        let mut initialization = Vec::new();
        for kind in [
            "config-validated",
            "services-prepared",
            "storage-scope-prepared",
            "graphics-prepared",
            "tls-completed",
            "package-initialized",
        ] {
            if kinds.contains(&kind) {
                initialization.push(kind);
            }
        }
        let initialization_detail = initialization.join(",");
        let mut stages = Vec::new();
        if !initialization_detail.is_empty() {
            stages.push(SessionStage {
                category: "runtime_initialization",
                state: SessionStageState::ObservedCompleted,
                detail: Some(initialization_detail.as_str()),
            });
        }
        for (kind, category) in [
            ("parsed", "image_admission"),
            ("mapped", "image_mapping"),
            ("relocated", "relocation"),
            ("imports-bound", "import_binding"),
        ] {
            if kinds.contains(&kind) {
                stages.push(SessionStage::completed(category, kind));
            }
        }
        if kinds.contains(&"exited") {
            stages.push(SessionStage::completed("cpu_execution", "exited"));
        } else if kinds.contains(&"entering") {
            stages.push(SessionStage::incomplete("cpu_execution", "entering"));
        }
        if kinds.contains(&"package-shutdown") {
            stages.push(SessionStage::completed(
                "session_shutdown",
                "package-shutdown",
            ));
        }

        let backend = self.graphics_backend.name();
        let unsupported: &[&str] = if backend == "none" {
            &["graphics_submission", "frame_presentation"]
        } else {
            // Preparing a backend is not evidence of a presented frame.
            &["frame_presentation"]
        };
        if backend == "none" {
            stages.push(SessionStage::unsupported(
                "graphics_submission",
                "no graphics backend selected",
            ));
        }
        stages.push(SessionStage::unsupported(
            "frame_presentation",
            "XTRE does not present frames to a window",
        ));
        let outcome = match self.exit_reason {
            ExitReason::ProcessExit(_) => {
                let mut outcome = SessionOutcome::new(SessionOutcomeKind::GuestExit);
                outcome.guest_status = self.exit_status;
                outcome.exit_status = self.exit_status;
                outcome.exit_reason = Some(exit_reason_code(self.exit_reason));
                outcome
            }
            other => {
                let mut outcome = SessionOutcome::new(SessionOutcomeKind::KnownFailure);
                outcome.phase = Some("execution");
                outcome.exit_reason = Some(exit_reason_code(other));
                outcome.exit_status = self.exit_status;
                outcome
            }
        };

        session_compat_report_json(&SessionCompatibilityInput {
            source: "xtre",
            protocol: "complete",
            stages: &stages,
            unsupported_capabilities: unsupported,
            outcome,
            application: Some(self.application.as_str()),
            graphics_backend: Some(backend),
            open_handles: Some(self.open_handles),
        })
    }
}

/// Stable machine-readable code for an execution stop. The loader's `Display`
/// text is human-facing and can change; this summary keeps a fixed vocabulary.
fn exit_reason_code(reason: ExitReason) -> &'static str {
    match reason {
        ExitReason::Halt => "halt",
        ExitReason::Syscall(_) => "syscall",
        ExitReason::StepLimitExceeded => "step-limit-exceeded",
        ExitReason::JitCacheExhausted => "jit-cache-exhausted",
        ExitReason::PersistentCacheRejected => "persistent-cache-rejected",
        ExitReason::MemoryFault(_) => "memory-fault",
        ExitReason::IllegalInstruction(_) => "illegal-instruction",
        ExitReason::StackUnderflow => "stack-underflow",
        ExitReason::DivideError => "divide-error",
        ExitReason::GeneralProtection => "general-protection",
        ExitReason::SimdException => "simd-exception",
        ExitReason::ServiceAbiViolation => "service-abi-violation",
        ExitReason::ProcessExit(_) => "process-exit",
        ExitReason::GuestBlocked => "guest-blocked",
        ExitReason::GuestYield => "guest-yield",
        ExitReason::GuestThreadExited => "guest-thread-exited",
        ExitReason::CallbackReturned => "callback-returned",
        ExitReason::InvalidUnwind => "invalid-unwind",
    }
}

struct OptionStringJson<'a>(Option<&'a str>);

impl fmt::Display for OptionStringJson<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.0 {
            Some(value) => f.write_str(&json_string(value)),
            None => f.write_str("null"),
        }
    }
}

struct OptionJson(Option<u32>);

impl fmt::Display for OptionJson {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.0 {
            Some(value) => write!(f, "{value}"),
            None => f.write_str("null"),
        }
    }
}

pub(crate) fn json_string(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('"');
    for character in value.chars() {
        match character {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c.is_control() => {
                use fmt::Write;
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

#[cfg(test)]
mod tests {
    use super::{FailurePhase, FirstFailure, json_string};

    #[test]
    fn json_string_escapes_quotes_and_backslashes() {
        assert_eq!(json_string(r#"a"b\c"#), r#""a\"b\\c""#);
    }

    #[test]
    fn json_string_escapes_control_characters() {
        assert_eq!(json_string("a\nb\rc\td"), r#""a\nb\rc\td""#);
        assert_eq!(json_string("\u{0001}\u{001f}"), r#""\u0001\u001f""#);
    }

    #[test]
    fn json_string_preserves_non_ascii_text() {
        assert_eq!(json_string("café — 世界"), "\"café — 世界\"");
    }

    #[test]
    fn first_failure_json_is_valid_for_a_hostile_message() {
        let failure = FirstFailure::new(FailurePhase::Execution, "bad-exit", "quote\" newline\n");
        assert_eq!(
            failure.to_json(),
            "{\"phase\":\"execution\",\"code\":\"bad-exit\",\"message\":\"quote\\\" newline\\n\"}"
        );
    }
}
