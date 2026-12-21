// SPDX-License-Identifier: GPL-3.0-or-later

//! Ordered milestones and first-failure diagnostics for one startup attempt.

use std::fmt;

use xenora_loader::{
    DbtMetrics, ExitReason, SessionCompatibilityInput, SessionOutcome, SessionOutcomeKind,
    SessionStage, SessionStageState, session_compat_report_json,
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

/// CPU counters from a successful XTRE launch.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct LaunchDiagnostics {
    /// Guest steps reported by the entry scheduler.
    pub entry_guest_steps: usize,
    /// Counters for the main loader DBT engine during startup and entry.
    /// Package detach runs on a separate engine outside this measurement.
    pub dbt: DbtMetrics,
}

impl LaunchDiagnostics {
    /// Serialize the counters as a compact JSON object with deterministic field order.
    pub fn summary_json(&self) -> String {
        let dbt = self.dbt;
        format!(
            "{{\"entry_guest_steps\":{},\"dbt_scope\":\"main_engine_startup_and_entry\",\
             \"dbt\":{{\"instructions_executed\":{},\"blocks_compiled\":{},\"cache_hits\":{},\
             \"cache_misses\":{},\"blocks_invalidated\":{},\"native_bytes_emitted\":{},\
             \"dbt_dispatches\":{},\"interpreter_fallbacks\":{},\"service_calls\":{}}}}}",
            self.entry_guest_steps,
            dbt.instructions_executed,
            dbt.blocks_compiled,
            dbt.cache_hits,
            dbt.cache_misses,
            dbt.blocks_invalidated,
            dbt.native_bytes_emitted,
            dbt.dbt_dispatches,
            dbt.interpreter_fallbacks,
            dbt.service_calls,
        )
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

/// Number of samples each diagnostic histogram keeps. Older samples are
/// dropped so one session cannot grow host memory without bound.
pub const DIAGNOSTIC_SAMPLE_CAPACITY: usize = 120;

/// Nearest-rank summary of one bounded sample window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SampleSummary {
    pub samples: usize,
    pub min: u32,
    pub median: u32,
    pub p95: u32,
    pub max: u32,
}

#[derive(Clone, Debug, Default)]
struct SampleRing {
    values: Vec<u32>,
    next: usize,
}

impl SampleRing {
    fn push(&mut self, value: u32) {
        if self.values.len() == DIAGNOSTIC_SAMPLE_CAPACITY {
            self.values[self.next] = value;
            self.next = (self.next + 1) % DIAGNOSTIC_SAMPLE_CAPACITY;
        } else {
            self.values.push(value);
        }
    }

    fn summary(&self) -> Option<SampleSummary> {
        if self.values.is_empty() {
            return None;
        }
        let mut sorted = self.values.clone();
        sorted.sort_unstable();
        let nearest_rank = |percent: usize| {
            let index = (sorted.len() * percent).div_ceil(100).max(1) - 1;
            sorted[index.min(sorted.len() - 1)]
        };
        Some(SampleSummary {
            samples: sorted.len(),
            min: sorted[0],
            median: nearest_rank(50),
            p95: nearest_rank(95),
            max: sorted[sorted.len() - 1],
        })
    }
}

/// Deterministic, bounded session diagnostics for one interactive run.
///
/// The frame loop reports intervals in microseconds and memory observations in
/// bytes. Every histogram keeps at most [`DIAGNOSTIC_SAMPLE_CAPACITY`] samples,
/// summaries use nearest-rank percentiles (the lower median for an even
/// sample count), and only the first failure is retained so a later error never
/// hides the cause. This is host-observed timing only: it is not a GPU or Xbox
/// performance claim.
#[derive(Clone, Debug, Default)]
pub struct SessionDiagnostics {
    frames_begun: u64,
    frames_presented: u64,
    frame_us: SampleRing,
    input_to_present_us: SampleRing,
    memory_current: u64,
    memory_peak: u64,
    first_failure: Option<FirstFailure>,
}

impl SessionDiagnostics {
    pub fn frames_begun(&self) -> u64 {
        self.frames_begun
    }

    pub fn frames_presented(&self) -> u64 {
        self.frames_presented
    }

    pub fn frame_latency(&self) -> Option<SampleSummary> {
        self.frame_us.summary()
    }

    pub fn input_to_present(&self) -> Option<SampleSummary> {
        self.input_to_present_us.summary()
    }

    pub fn memory_watermark(&self) -> (u64, u64) {
        (self.memory_current, self.memory_peak)
    }

    pub fn first_failure(&self) -> Option<&FirstFailure> {
        self.first_failure.as_ref()
    }

    /// Count one frame that entered the guest frame loop.
    pub fn begin_frame(&mut self) {
        self.frames_begun = self.frames_begun.saturating_add(1);
    }

    /// Count one published frame and record its render duration.
    pub fn present_frame(&mut self, render_us: u32) {
        self.frames_presented = self.frames_presented.saturating_add(1);
        self.frame_us.push(render_us);
    }

    /// Record the host-observed delay between an input update and its present.
    pub fn observe_input_to_present(&mut self, delay_us: u32) {
        self.input_to_present_us.push(delay_us);
    }

    /// Record a memory observation; the peak is retained for the session.
    pub fn observe_memory(&mut self, bytes: u64) {
        self.memory_current = bytes;
        self.memory_peak = self.memory_peak.max(bytes);
    }

    /// Retain only the first failure of the session.
    pub fn record_failure(&mut self, failure: FirstFailure) {
        if self.first_failure.is_none() {
            self.first_failure = Some(failure);
        }
    }

    /// Compact JSON projection for the host application.
    pub fn summary_json(&self) -> String {
        let latency = SummaryJson(self.frame_latency());
        let input = SummaryJson(self.input_to_present());
        let failure = match &self.first_failure {
            Some(failure) => failure.to_json(),
            None => "null".to_owned(),
        };
        format!(
            "{{\"frames\":{{\"begun\":{},\"presented\":{}}},\
             \"frame_us\":{latency},\
             \"input_to_present_us\":{input},\
             \"memory\":{{\"current\":{},\"peak\":{}}},\
             \"first_failure\":{failure}}}",
            self.frames_begun, self.frames_presented, self.memory_current, self.memory_peak,
        )
    }
}

struct SummaryJson(Option<SampleSummary>);

impl fmt::Display for SummaryJson {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.0 {
            None => f.write_str(
                "{\"samples\":0,\"min\":null,\"median\":null,\"p95\":null,\"max\":null}",
            ),
            Some(summary) => write!(
                f,
                "{{\"samples\":{},\"min\":{},\"median\":{},\"p95\":{},\"max\":{}}}",
                summary.samples, summary.min, summary.median, summary.p95, summary.max,
            ),
        }
    }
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

#[cfg(test)]
mod session_diagnostics_tests {
    use super::{DIAGNOSTIC_SAMPLE_CAPACITY, FailurePhase, FirstFailure, SessionDiagnostics};

    #[test]
    fn empty_session_reports_zeroed_summaries() {
        let diagnostics = SessionDiagnostics::default();
        assert_eq!(diagnostics.frames_begun(), 0);
        assert_eq!(diagnostics.frames_presented(), 0);
        assert_eq!(diagnostics.frame_latency(), None);
        assert_eq!(diagnostics.input_to_present(), None);
        assert_eq!(diagnostics.memory_watermark(), (0, 0));
        let json = diagnostics.summary_json();
        assert!(json.contains("\"frame_us\":{\"samples\":0,\"min\":null"));
        assert!(json.contains("\"first_failure\":null"));
    }

    #[test]
    fn nearest_rank_percentiles_are_deterministic() {
        let mut diagnostics = SessionDiagnostics::default();
        for value in 1..=100 {
            diagnostics.present_frame(value);
        }
        let summary = diagnostics.frame_latency().expect("samples");
        assert_eq!(summary.samples, 100);
        assert_eq!(summary.min, 1);
        assert_eq!(summary.median, 50);
        assert_eq!(summary.p95, 95);
        assert_eq!(summary.max, 100);
        assert_eq!(diagnostics.frames_presented(), 100);
    }

    #[test]
    fn histograms_stay_bounded_and_keep_the_newest_samples() {
        let mut diagnostics = SessionDiagnostics::default();
        for value in 1..=150 {
            diagnostics.observe_input_to_present(value);
        }
        let summary = diagnostics.input_to_present().expect("samples");
        assert_eq!(summary.samples, DIAGNOSTIC_SAMPLE_CAPACITY);
        assert_eq!(summary.min, 31);
        assert_eq!(summary.max, 150);
    }

    #[test]
    fn memory_watermark_keeps_the_peak_after_a_drop() {
        let mut diagnostics = SessionDiagnostics::default();
        diagnostics.observe_memory(100);
        diagnostics.observe_memory(300);
        diagnostics.observe_memory(200);
        assert_eq!(diagnostics.memory_watermark(), (200, 300));
    }

    #[test]
    fn only_the_first_failure_is_retained() {
        let mut diagnostics = SessionDiagnostics::default();
        diagnostics.begin_frame();
        diagnostics.record_failure(FirstFailure::new(
            FailurePhase::Execution,
            "guest-exit",
            "first",
        ));
        diagnostics.record_failure(FirstFailure::new(
            FailurePhase::Shutdown,
            "handles",
            "second",
        ));
        let failure = diagnostics.first_failure().expect("failure");
        assert_eq!(failure.code, "guest-exit");
        assert_eq!(diagnostics.frames_begun(), 1);
        assert!(diagnostics.summary_json().contains(
            "\"first_failure\":{\"phase\":\"execution\",\"code\":\"guest-exit\",\"message\":\"first\"}"
        ));
    }

    #[test]
    fn summary_json_escapes_a_hostile_failure_message() {
        let mut diagnostics = SessionDiagnostics::default();
        diagnostics.record_failure(FirstFailure::new(
            FailurePhase::Config,
            "bad",
            "quote\" newline\n",
        ));
        assert!(
            diagnostics
                .summary_json()
                .contains("\"message\":\"quote\\\" newline\\n\"")
        );
    }
}

#[cfg(test)]
mod launch_diagnostics_tests {
    use super::{DbtMetrics, LaunchDiagnostics};

    #[test]
    fn launch_diagnostics_json_keeps_entry_steps_separate_from_dbt_counters() {
        let diagnostics = LaunchDiagnostics {
            entry_guest_steps: 10,
            dbt: DbtMetrics {
                instructions_executed: 11,
                blocks_compiled: 12,
                cache_hits: 13,
                cache_misses: 14,
                blocks_invalidated: 15,
                native_bytes_emitted: 16,
                dbt_dispatches: 17,
                interpreter_fallbacks: 18,
                service_calls: 19,
            },
        };

        assert_eq!(
            diagnostics.summary_json(),
            concat!(
                r#"{"entry_guest_steps":10,"dbt_scope":"main_engine_startup_and_entry","#,
                r#""dbt":{"instructions_executed":11,"blocks_compiled":12,"cache_hits":13,"#,
                r#""cache_misses":14,"blocks_invalidated":15,"native_bytes_emitted":16,"#,
                r#""dbt_dispatches":17,"interpreter_fallbacks":18,"service_calls":19}}"#
            )
        );
    }
}
