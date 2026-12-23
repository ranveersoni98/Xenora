// SPDX-License-Identifier: GPL-3.0-or-later

use std::fmt::{self, Write as _};
use std::io::{self, Read, Write as _};
use std::os::fd::RawFd;
use std::os::unix::net::UnixStream;
use std::os::unix::process::ExitStatusExt;
use std::process::{Command, ExitStatus};
use std::sync::{Arc, Mutex};

use xenora::worker_endpoint::{adopt_endpoint, inherit_endpoint};
use xenora_loader::session_report::redact_diagnostic_text;
use xenora_loader::startup::StartupEvent;
use xenora_loader::{
    SessionCompatibilityInput, SessionOutcome as LoaderSessionOutcome, SessionOutcomeKind,
    SessionStage, session_compat_report_json,
};

const SCHEMA_VERSION: u8 = 1;
const MAX_MESSAGE: usize = 1024;
const MAX_STREAM: usize = 2048;
const STAGE: u8 = 1;
const VERIFIED: u8 = 2;
const GUEST_EXIT: u8 = 3;
const FAILURE: u8 = 4;
const DEADLINE: u8 = 5;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub(super) enum Stage {
    Parsed,
    Mapped,
    Relocated,
    ImportsBound,
    TlsCompleted,
    EntryStarted,
    EntryReturned,
    FramebufferVerified,
    NativeGuestDrawCompleted,
    NativeGuestFramePresented,
}

const STAGES: [Stage; 8] = [
    Stage::Parsed,
    Stage::Mapped,
    Stage::Relocated,
    Stage::ImportsBound,
    Stage::TlsCompleted,
    Stage::EntryStarted,
    Stage::EntryReturned,
    Stage::FramebufferVerified,
];

impl Stage {
    fn name(self) -> &'static str {
        match self {
            Self::Parsed => "parsed",
            Self::Mapped => "mapped",
            Self::Relocated => "relocated",
            Self::ImportsBound => "imports_bound",
            Self::TlsCompleted => "tls_completed",
            Self::EntryStarted => "entry_started",
            Self::EntryReturned => "entry_returned",
            Self::FramebufferVerified => "framebuffer_verified",
            Self::NativeGuestDrawCompleted => "native_guest_draw_completed",
            Self::NativeGuestFramePresented => "native_guest_frame_presented",
        }
    }

    fn completed(self) -> bool {
        self != Self::EntryStarted
    }

    fn category(self) -> &'static str {
        match self {
            Self::Parsed => "image_admission",
            Self::Mapped => "image_mapping",
            Self::Relocated => "relocation",
            Self::ImportsBound => "import_binding",
            Self::TlsCompleted => "runtime_initialization",
            Self::EntryStarted | Self::EntryReturned => "cpu_execution",
            Self::FramebufferVerified | Self::NativeGuestDrawCompleted => "graphics_submission",
            Self::NativeGuestFramePresented => "frame_presentation",
        }
    }
}

#[derive(Clone, Copy)]
#[repr(u8)]
pub(super) enum FailurePhase {
    Worker,
    Admission,
    Startup,
    Execution,
    Verification,
}

const FAILURE_PHASES: [FailurePhase; 5] = [
    FailurePhase::Worker,
    FailurePhase::Admission,
    FailurePhase::Startup,
    FailurePhase::Execution,
    FailurePhase::Verification,
];

impl FailurePhase {
    fn name(self) -> &'static str {
        match self {
            Self::Worker => "worker",
            Self::Admission => "admission",
            Self::Startup => "startup",
            Self::Execution => "execution",
            Self::Verification => "verification",
        }
    }
}

#[derive(Clone, Default)]
pub(super) struct Reporter(Option<Arc<Mutex<Writer>>>);

struct Writer {
    channel: UnixStream,
    terminal: bool,
    /// Reused record buffer; cleared per send instead of allocating a Vec
    /// for every diagnostic record. Only touched under this Writer's lock.
    record: Vec<u8>,
}

impl Reporter {
    /// Adopt the socket inherited across the worker's exec.
    ///
    /// # Safety
    /// An open non-stdio descriptor must still belong to the worker's
    /// unclaimed inherited descriptors, with no other code using or closing it.
    pub(super) unsafe fn from_inherited(fd: RawFd) -> io::Result<Self> {
        // SAFETY: the caller owns the unclaimed inherited descriptor.
        let channel = UnixStream::from(unsafe {
            adopt_endpoint(fd, "startup diagnostic descriptor must be outside stdio")?
        });
        channel.peer_addr()?;
        Ok(Self(Some(Arc::new(Mutex::new(Writer {
            channel,
            terminal: false,
            record: Vec::new(),
        })))))
    }

    pub(super) fn observed(&self, event: &StartupEvent) {
        self.stage(match event {
            StartupEvent::Parsed { .. } => Stage::Parsed,
            StartupEvent::Mapped { .. } => Stage::Mapped,
            StartupEvent::Relocated { .. } => Stage::Relocated,
            StartupEvent::ImportsBound { .. } => Stage::ImportsBound,
            StartupEvent::TlsCompleted { .. } => Stage::TlsCompleted,
            StartupEvent::Entering { .. } => Stage::EntryStarted,
        });
    }

    pub(super) fn stage(&self, stage: Stage) {
        self.send(STAGE, &[stage as u8]);
    }

    pub(super) fn verified(&self) {
        self.send(VERIFIED, &[]);
    }

    pub(super) fn guest_exit(&self, status: u32) {
        self.send(GUEST_EXIT, &status.to_le_bytes());
    }

    pub(super) fn deadline(&self) {
        self.send(DEADLINE, &[]);
    }

    pub(super) fn failed(&self, phase: FailurePhase, error: impl fmt::Display) {
        let Some(writer) = &self.0 else {
            return;
        };
        // A terminal record ends the stream: `send` would discard this one, so
        // do not even format the message for it. The lock is released before
        // formatting; `send` re-checks the flag under its own hold.
        if writer.lock().map_or(true, |writer| writer.terminal) {
            return;
        }
        let mut message = BoundedMessage::default();
        let _ = write!(message, "{error}");
        let mut payload = vec![phase as u8, u8::from(message.truncated)];
        payload.extend_from_slice(message.text.as_bytes());
        self.send(FAILURE, &payload);
    }

    fn send(&self, tag: u8, payload: &[u8]) {
        let Some(writer) = &self.0 else { return };
        let Ok(mut writer) = writer.lock() else {
            return;
        };
        if writer.terminal {
            return;
        }
        writer.record.clear();
        writer.record.push(tag);
        writer
            .record
            .extend_from_slice(&(payload.len() as u16).to_le_bytes());
        writer.record.extend_from_slice(payload);
        // A failed or partial diagnostic write must not affect guest execution.
        // Stop emitting records if a valid boundary can no longer be assumed.
        let sent = {
            let Writer {
                channel, record, ..
            } = &mut *writer;
            channel.write_all(record).is_ok()
        };
        writer.terminal = tag != STAGE || !sent;
    }
}

#[derive(Default)]
struct BoundedMessage {
    text: String,
    truncated: bool,
}

impl fmt::Write for BoundedMessage {
    fn write_str(&mut self, value: &str) -> fmt::Result {
        if !self.truncated {
            let until = value.floor_char_boundary(value.len().min(MAX_MESSAGE - self.text.len()));
            self.text.push_str(&value[..until]);
            self.truncated = until < value.len();
        }
        Ok(())
    }
}

pub(super) struct Collector(UnixStream);

impl Collector {
    /// Add the diagnostic endpoint to this command and return its child descriptor.
    /// Drop the command after spawning to release the parent-side copies.
    pub(super) fn attach(command: &mut Command) -> io::Result<(Self, RawFd)> {
        let (supervisor, worker) = UnixStream::pair()?;
        supervisor.set_nonblocking(true)?;
        worker.set_nonblocking(true)?;
        let fd = inherit_endpoint(
            command,
            worker.into(),
            "startup diagnostic socket requires non-stdio descriptors",
        )?;
        Ok((Self(supervisor), fd))
    }

    pub(super) fn report(self, termination: Termination<'_>, program: bool) -> Report {
        let mut wire = Vec::with_capacity(MAX_STREAM + 1);
        let transport = self.0.take((MAX_STREAM + 1) as u64).read_to_end(&mut wire);
        let over_limit = wire.len() > MAX_STREAM;
        wire.truncate(MAX_STREAM);
        let mut report = Report::decode(&wire, program);
        if over_limit || transport.is_err_and(|error| error.kind() != io::ErrorKind::WouldBlock) {
            report.protocol = "malformed";
        }
        report.finish(termination, program);
        report
    }
}

#[derive(Clone, Copy)]
pub(super) enum Termination<'a> {
    Exited(ExitStatus),
    Deadline,
    SupervisorError(&'a dyn fmt::Display),
}

enum Outcome {
    Verified,
    GuestExit(u32),
    Failure {
        phase: FailurePhase,
        message: String,
        truncated: bool,
    },
    Deadline,
    Unknown,
    SupervisorError {
        message: String,
        truncated: bool,
    },
}

pub(super) struct Report {
    stages: Vec<Stage>,
    outcome: Outcome,
    protocol: &'static str,
    exit_code: Option<i32>,
    signal: Option<i32>,
}

impl Report {
    fn decode(mut wire: &[u8], program: bool) -> Self {
        let mut report = Self {
            stages: Vec::new(),
            outcome: Outcome::Unknown,
            protocol: "partial",
            exit_code: None,
            signal: None,
        };
        while !wire.is_empty() {
            if !matches!(report.outcome, Outcome::Unknown) {
                report.protocol = "malformed";
                break;
            }
            let Some(([tag, lo, hi], tail)) = wire.split_first_chunk::<3>() else {
                report.protocol = "truncated";
                break;
            };
            let size = usize::from(u16::from_le_bytes([*lo, *hi]));
            if size > MAX_MESSAGE + 2 {
                report.protocol = "malformed";
                break;
            }
            let Some((payload, rest)) = tail.split_at_checked(size) else {
                report.protocol = "truncated";
                break;
            };
            if !report.apply(*tag, payload, program) {
                report.protocol = "malformed";
                break;
            }
            wire = rest;
        }
        if report.protocol == "partial" && !matches!(report.outcome, Outcome::Unknown) {
            report.protocol = "complete";
        }
        report
    }

    fn apply(&mut self, tag: u8, payload: &[u8], program: bool) -> bool {
        let last = self.stages.last().copied();
        self.outcome = match (tag, payload) {
            (STAGE, [id])
                if STAGES.get(self.stages.len()).is_some_and(|stage| {
                    *id == *stage as u8 && !(program && *stage == Stage::FramebufferVerified)
                }) =>
            {
                self.stages.push(STAGES[self.stages.len()]);
                return true;
            }
            (STAGE, [id])
                if program
                    && last == Some(Stage::EntryReturned)
                    && *id == Stage::NativeGuestDrawCompleted as u8 =>
            {
                self.stages.push(Stage::NativeGuestDrawCompleted);
                return true;
            }
            (STAGE, [id])
                if program
                    && last == Some(Stage::NativeGuestDrawCompleted)
                    && *id == Stage::NativeGuestFramePresented as u8 =>
            {
                self.stages.push(Stage::NativeGuestFramePresented);
                return true;
            }
            (VERIFIED, []) if !program && last == Some(Stage::FramebufferVerified) => {
                Outcome::Verified
            }
            (GUEST_EXIT, [a, b, c, d])
                if program
                    && matches!(
                        last,
                        Some(
                            Stage::ImportsBound
                                | Stage::TlsCompleted
                                | Stage::EntryReturned
                                | Stage::NativeGuestDrawCompleted
                                | Stage::NativeGuestFramePresented
                        )
                    ) =>
            {
                Outcome::GuestExit(u32::from_le_bytes([*a, *b, *c, *d]))
            }
            (FAILURE, [phase, truncated @ (0 | 1), message @ ..]) => {
                let Some(&phase) = FAILURE_PHASES.get(usize::from(*phase)) else {
                    return false;
                };
                let Ok(message) = std::str::from_utf8(message) else {
                    return false;
                };
                Outcome::Failure {
                    phase,
                    message: message.into(),
                    truncated: *truncated != 0,
                }
            }
            (DEADLINE, []) => Outcome::Deadline,
            _ => return false,
        };
        true
    }

    fn finish(&mut self, termination: Termination<'_>, program: bool) {
        match termination {
            Termination::Exited(status) => {
                self.exit_code = status.code();
                self.signal = status.signal();
                let expected = match self.outcome {
                    Outcome::Verified => Some(0),
                    Outcome::GuestExit(guest) => Some(i32::from(super::host_exit_code(guest))),
                    Outcome::Failure { .. } => Some(if program {
                        i32::from(super::FAILURE_CODE)
                    } else {
                        1
                    }),
                    Outcome::Deadline => Some(i32::from(super::DEADLINE_CODE)),
                    _ => None,
                };
                if expected.is_some() && (expected != status.code() || self.protocol != "complete")
                {
                    self.outcome = Outcome::Unknown;
                    if self.protocol == "complete" {
                        self.protocol = "malformed";
                    }
                }
            }
            Termination::Deadline => self.outcome = Outcome::Deadline,
            Termination::SupervisorError(error) => {
                let mut message = BoundedMessage::default();
                let _ = write!(message, "{error}");
                self.outcome = Outcome::SupervisorError {
                    message: message.text,
                    truncated: message.truncated,
                };
            }
        }
    }

    pub(super) fn json(&self) -> String {
        let mut json = format!("{{\"schema_version\":{SCHEMA_VERSION},\"events\":[");
        for (index, stage) in self.stages.iter().enumerate() {
            if index != 0 {
                json.push(',');
            }
            let _ = write!(
                json,
                "{{\"stage\":\"{}\",\"completed\":{}}}",
                stage.name(),
                stage.completed()
            );
        }
        json.push_str("],\"last_completed_stage\":");
        if let Some(stage) = self.stages.iter().rev().find(|stage| stage.completed()) {
            json_string(&mut json, stage.name());
        } else {
            json.push_str("null");
        }
        let _ = write!(
            json,
            ",\"protocol\":\"{}\",\"outcome\":{{\"kind\":",
            self.protocol
        );
        let kind = match self.outcome {
            Outcome::Verified => "verified",
            Outcome::GuestExit(_) => "guest_exit",
            Outcome::Failure { .. } => "known_failure",
            Outcome::Deadline => "wall_timeout",
            Outcome::Unknown => "unknown_worker_termination",
            Outcome::SupervisorError { .. } => "supervisor_error",
        };
        json_string(&mut json, kind);
        match &self.outcome {
            Outcome::GuestExit(guest) => {
                let _ = write!(json, ",\"guest_status\":{guest}");
            }
            Outcome::Failure {
                phase,
                message,
                truncated,
            } => {
                let _ = write!(json, ",\"phase\":\"{}\"", phase.name());
                append_message(&mut json, message, *truncated);
            }
            Outcome::SupervisorError { message, truncated } => {
                append_message(&mut json, message, *truncated)
            }
            _ => {}
        }
        if let Some(code) = self.exit_code {
            let _ = write!(json, ",\"worker_code\":{code}");
        }
        if let Some(signal) = self.signal {
            let _ = write!(json, ",\"worker_signal\":{signal}");
        }
        json.push_str("}}");
        json
    }

    /// The additive session report shares its schema with XTRE. It translates
    /// only the stages and values this supervisor already received over the
    /// diagnostic socket; it does not inspect the guest file again.
    pub(super) fn session_json(&self) -> String {
        let mut stages = Vec::new();
        for stage in [
            Stage::Parsed,
            Stage::Mapped,
            Stage::Relocated,
            Stage::ImportsBound,
            Stage::TlsCompleted,
        ] {
            if self.stages.contains(&stage) {
                stages.push(SessionStage::completed(stage.category(), stage.name()));
            }
        }
        if self.stages.contains(&Stage::EntryReturned) {
            stages.push(SessionStage::completed("cpu_execution", "entry_returned"));
        } else if self.stages.contains(&Stage::EntryStarted) {
            stages.push(SessionStage::incomplete("cpu_execution", "entry_started"));
        }
        let native_guest_draw = self.stages.contains(&Stage::NativeGuestDrawCompleted);
        if native_guest_draw {
            stages.push(SessionStage::completed(
                "graphics_submission",
                "native_guest_draw_completed",
            ));
        } else if self.stages.contains(&Stage::FramebufferVerified) {
            stages.push(SessionStage::completed(
                "graphics_submission",
                "framebuffer_verified",
            ));
        } else {
            stages.push(SessionStage::unsupported(
                "graphics_submission",
                "no guest draw path in this worker",
            ));
        }
        let native_guest_presented = self.stages.contains(&Stage::NativeGuestFramePresented);
        if native_guest_presented {
            stages.push(SessionStage::completed(
                "frame_presentation",
                "native_guest_frame_presented",
            ));
        } else {
            stages.push(SessionStage::unsupported(
                "frame_presentation",
                "no guest presentation path in this worker",
            ));
        }
        let has_graphics = native_guest_draw || self.stages.contains(&Stage::FramebufferVerified);
        let unsupported_capabilities: &[&str] = match (has_graphics, native_guest_presented) {
            (true, true) => &[],
            (true, false) => &["frame_presentation"],
            (false, _) => &["graphics_submission", "frame_presentation"],
        };

        let kind = match self.outcome {
            Outcome::Verified => SessionOutcomeKind::Verified,
            Outcome::GuestExit(_) => SessionOutcomeKind::GuestExit,
            Outcome::Failure { .. } => SessionOutcomeKind::KnownFailure,
            Outcome::Deadline => SessionOutcomeKind::WallTimeout,
            Outcome::Unknown => SessionOutcomeKind::UnknownWorkerTermination,
            Outcome::SupervisorError { .. } => SessionOutcomeKind::SupervisorError,
        };
        let mut outcome = LoaderSessionOutcome::new(kind);
        match &self.outcome {
            Outcome::GuestExit(status) => outcome.guest_status = Some(*status),
            Outcome::Failure {
                phase,
                message,
                truncated,
            } => {
                outcome.phase = Some(phase.name());
                outcome.message = Some(message);
                outcome.message_truncated = *truncated;
            }
            Outcome::SupervisorError { message, truncated } => {
                outcome.message = Some(message);
                outcome.message_truncated = *truncated;
            }
            _ => {}
        }
        outcome.worker_code = self.exit_code;
        outcome.worker_signal = self.signal;

        session_compat_report_json(&SessionCompatibilityInput {
            source: "cli",
            protocol: self.protocol,
            stages: &stages,
            unsupported_capabilities,
            outcome,
            application: None,
            graphics_backend: if native_guest_draw {
                Some("metal")
            } else {
                None
            },
            open_handles: None,
        })
    }
}

fn append_message(json: &mut String, message: &str, truncated: bool) {
    // Every exported message is an arbitrary error rendering that may quote a
    // host path or a credential. Redact at this single emission point so both
    // the failure and supervisor-error arms get the same treatment.
    let message = redact_diagnostic_text(message);
    json.push_str(",\"message\":");
    json_string(json, &message);
    let _ = write!(json, ",\"message_truncated\":{truncated}");
}

fn json_string(output: &mut String, value: &str) {
    output.push('"');
    for ch in value.chars() {
        match ch {
            '"' => output.push_str("\\\""),
            '\\' => output.push_str("\\\\"),
            '\u{0}'..='\u{1f}' => {
                let _ = write!(output, "\\u{:04x}", u32::from(ch));
            }
            _ => output.push(ch),
        }
    }
    output.push('"');
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Stdio;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::{Duration, Instant};

    fn fake_worker(script: &str, limit: Duration) -> Report {
        let mut command = Command::new("/bin/sh");
        let (collector, fd) = Collector::attach(&mut command).unwrap();
        command.args(["-c", script, "diagnostic-worker", &fd.to_string()]);
        let child = command.spawn().unwrap();
        drop(command);
        let status = super::super::wait_for_worker(child, Instant::now(), limit).unwrap();
        collector.report(
            status.map_or(Termination::Deadline, Termination::Exited),
            true,
        )
    }

    #[test]
    fn diagnostic_endpoint_is_closed_for_later_execs() {
        const SELF_TEST_FD: &str = "XENORA_TEST_INHERITED_REPORT_FD";
        if let Ok(fd) = std::env::var(SELF_TEST_FD) {
            // SAFETY: the test's parent set up an inherited worker descriptor
            // that has not been adopted by this test process.
            let reporter = unsafe { Reporter::from_inherited(fd.parse().unwrap()) }.unwrap();
            reporter.stage(Stage::Parsed);
            let mut descendant = Command::new("/bin/cat")
                .stdout(Stdio::null())
                .spawn()
                .unwrap();
            drop(reporter);
            assert!(descendant.wait().unwrap().success());
            return;
        }

        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .args([
                "--exact",
                "runner::diagnostics::tests::diagnostic_endpoint_is_closed_for_later_execs",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::null());
        let (mut collector, fd) = Collector::attach(&mut command).unwrap();
        command.env(SELF_TEST_FD, fd.to_string());
        let mut worker = command.spawn().unwrap();
        drop(command);

        collector.0.set_nonblocking(false).unwrap();
        collector
            .0
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut bytes = Vec::new();
        let read = collector.0.read_to_end(&mut bytes);
        let running = worker.try_wait().unwrap().is_none();
        // Close the pipe now so the descendant (and thus the worker) can exit.
        drop(worker.stdin.take());
        assert!(worker.wait().unwrap().success());
        read.expect("diagnostic socket did not close while the descendant was running");
        assert!(
            running,
            "the worker had no living descendant blocked on stdin"
        );
        assert_eq!(bytes, [STAGE, 1, 0, Stage::Parsed as u8]);
    }

    #[test]
    fn signal_preserves_complete_records_and_identifies_early_worker_exit() {
        // The first record is Parsed. The second record starts a Mapped
        // event, but the process dies before sending its payload.
        let report = fake_worker(
            r#"printf '\001\001\000\000\001\001\000' >&"$1"; kill -TERM "$$""#,
            Duration::from_secs(2),
        );
        let json = report.json();
        assert_eq!(report.stages, [Stage::Parsed]);
        assert_eq!(report.protocol, "truncated");
        assert_eq!(report.signal, Some(15));
        assert!(
            json.contains(r#""kind":"unknown_worker_termination","worker_signal":15"#),
            "{json}"
        );
    }

    #[test]
    fn supervisor_deadline_keeps_the_last_completed_stage() {
        let report = fake_worker(
            r#"printf '\001\001\000\000\001\001\000\001' >&"$1"; while :; do :; done"#,
            Duration::from_millis(250),
        );
        assert_eq!(report.stages, [Stage::Parsed, Stage::Mapped]);
        assert_eq!(
            report.json(),
            r#"{"schema_version":1,"events":[{"stage":"parsed","completed":true},{"stage":"mapped","completed":true}],"last_completed_stage":"mapped","protocol":"partial","outcome":{"kind":"wall_timeout"}}"#
        );
    }

    #[test]
    fn malformed_record_does_not_jump_to_a_later_stage_or_synthesize_success() {
        for suffix in [
            &[1, 1, 0, 2, 1, 1, 0, 1][..], // Relocated without Mapped; a later record is ignored.
            &[42, 0, 0],                   // Unknown tag.
            &[1, 255, 255],                // Oversized record.
            &[4, 3, 0, 2, 0, 0xff],        // Invalid UTF-8 in failure message.
            &[2, 0, 0],                    // Fixture verification on a program stream.
        ] {
            let mut wire = vec![1, 1, 0, 0];
            wire.extend_from_slice(suffix);
            let report = Report::decode(&wire, true);
            assert_eq!(report.protocol, "malformed");
            assert_eq!(report.stages, [Stage::Parsed]);
            assert!(matches!(report.outcome, Outcome::Unknown));
        }
    }

    #[test]
    fn guest_exit_after_tls_needs_no_entry_event() {
        let mut wire = vec![];
        for stage in &STAGES[..=Stage::TlsCompleted as usize] {
            wire.extend([STAGE, 1, 0, *stage as u8]);
        }

        let guest = [GUEST_EXIT, 4, 0, 73, 0, 0, 0];
        // Relocated is still too early: no guest code can have run before
        // imports are bound, so an exit there is contradictory.
        let mut premature = wire[..wire.len() - 8].to_vec();
        premature.extend(guest);
        assert_eq!(Report::decode(&premature, true).protocol, "malformed");

        wire.extend(guest);
        let report = Report::decode(&wire, true);
        assert_eq!(report.stages.last(), Some(&Stage::TlsCompleted));
        assert_eq!(report.protocol, "complete");
        assert!(matches!(report.outcome, Outcome::GuestExit(73)));
    }

    #[test]
    fn guest_exit_after_imports_bound_covers_exit_during_initialization() {
        let mut wire = vec![];
        for stage in &STAGES[..=Stage::ImportsBound as usize] {
            wire.extend([STAGE, 1, 0, *stage as u8]);
        }
        wire.extend([GUEST_EXIT, 4, 0, 33, 0, 0, 0]);

        let report = Report::decode(&wire, true);
        assert_eq!(report.stages.last(), Some(&Stage::ImportsBound));
        assert_eq!(report.protocol, "complete");
        assert!(matches!(report.outcome, Outcome::GuestExit(33)));
    }

    #[test]
    fn a_worker_exit_code_alone_does_not_imply_a_timeout() {
        let report = fake_worker("exit 124", Duration::from_secs(2));
        assert_eq!(report.exit_code, Some(124));
        assert!(matches!(report.outcome, Outcome::Unknown));
    }

    #[test]
    fn diagnostic_transport_caps_storage() {
        let report = fake_worker(
            r#"printf '\001\001\000\000' >&"$1"; /bin/dd if=/dev/zero bs=4096 count=1 >&"$1" 2>/dev/null; exit 125"#,
            Duration::from_secs(2),
        );
        assert_eq!(report.protocol, "malformed");
        assert_eq!(report.stages, [Stage::Parsed]);
    }

    #[test]
    fn failure_text_preserves_utf8_and_escapes_control_characters() {
        let mut message = BoundedMessage::default();
        write!(message, "{}😀rest", "x".repeat(MAX_MESSAGE - 2)).unwrap();
        assert_eq!(message.text, "x".repeat(MAX_MESSAGE - 2));
        assert!(message.truncated);

        let mut escaped = String::new();
        json_string(&mut escaped, "ž\n\u{001b}\"\\");
        assert_eq!(escaped, r#""ž\u000a\u001b\"\\""#);
    }

    #[test]
    fn session_report_promotes_native_guest_frame_presented_when_reported() {
        let mut draw_only = vec![];
        for stage in &STAGES[..=Stage::EntryReturned as usize] {
            draw_only.extend([STAGE, 1, 0, *stage as u8]);
        }
        draw_only.extend([STAGE, 1, 0, Stage::NativeGuestDrawCompleted as u8]);
        draw_only.extend([GUEST_EXIT, 4, 0, 0, 0, 0, 0]);
        let draw_json = Report::decode(&draw_only, true).session_json();
        assert!(
            draw_json.contains(r#""graphics_backend":"metal""#),
            "{draw_json}"
        );
        assert!(
            draw_json.contains(r#""category":"frame_presentation","state":"unsupported""#),
            "{draw_json}"
        );
        assert!(
            draw_json.contains(r#""unsupported_capabilities":["frame_presentation"]"#),
            "{draw_json}"
        );

        let mut presented = vec![];
        for stage in &STAGES[..=Stage::EntryReturned as usize] {
            presented.extend([STAGE, 1, 0, *stage as u8]);
        }
        presented.extend([STAGE, 1, 0, Stage::NativeGuestDrawCompleted as u8]);
        presented.extend([STAGE, 1, 0, Stage::NativeGuestFramePresented as u8]);
        presented.extend([GUEST_EXIT, 4, 0, 0, 0, 0, 0]);
        let report = Report::decode(&presented, true);
        assert_eq!(report.protocol, "complete");
        let startup_json = report.json();
        assert!(
            startup_json.contains(r#""native_guest_frame_presented""#),
            "{startup_json}"
        );
        let presented_json = report.session_json();
        assert!(
            presented_json.contains(r#""category":"frame_presentation","state":"observed_completed","detail":"native_guest_frame_presented""#),
            "{presented_json}"
        );
        assert!(
            presented_json.contains(r#""unsupported_capabilities":[]"#),
            "{presented_json}"
        );

        let mut out_of_order = vec![];
        for stage in &STAGES[..=Stage::EntryReturned as usize] {
            out_of_order.extend([STAGE, 1, 0, *stage as u8]);
        }
        out_of_order.extend([STAGE, 1, 0, Stage::NativeGuestFramePresented as u8]);
        assert_eq!(Report::decode(&out_of_order, true).protocol, "malformed");
    }

    struct CountingDisplay<'a>(&'a AtomicUsize);

    impl fmt::Display for CountingDisplay<'_> {
        fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            self.0.fetch_add(1, Ordering::SeqCst);
            formatter.write_str("counting display")
        }
    }

    fn in_process_reporter() -> (Reporter, UnixStream) {
        let (worker, supervisor) = UnixStream::pair().unwrap();
        let reporter = Reporter(Some(Arc::new(Mutex::new(Writer {
            channel: worker,
            terminal: false,
            record: Vec::new(),
        }))));
        (reporter, supervisor)
    }

    #[test]
    fn a_terminal_stream_does_not_format_later_failures() {
        let (reporter, _supervisor) = in_process_reporter();
        // A non-stage record ends the stream: send discards everything after it.
        reporter.guest_exit(0);
        let format_calls = AtomicUsize::new(0);
        reporter.failed(FailurePhase::Execution, CountingDisplay(&format_calls));
        assert_eq!(format_calls.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn failure_record_framing_is_unchanged() {
        let (reporter, supervisor) = in_process_reporter();
        reporter.failed(FailurePhase::Admission, "bad");
        supervisor.set_nonblocking(true).unwrap();
        let mut reader = &supervisor;
        let mut bytes = Vec::new();
        let mut chunk = [0u8; 64];
        loop {
            match reader.read(&mut chunk) {
                Ok(0) => break,
                Ok(read) => bytes.extend_from_slice(&chunk[..read]),
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(error) => panic!("reading diagnostic record: {error}"),
            }
        }
        let mut expected = vec![FAILURE, 5, 0, FailurePhase::Admission as u8, 0];
        expected.extend_from_slice(b"bad");
        assert_eq!(bytes, expected);
    }

    #[test]
    fn exported_json_message_redacts_the_home_directory_and_keeps_the_error() {
        let home = std::env::var("HOME").expect("HOME is set on the test host");
        let mut json = String::new();
        append_message(
            &mut json,
            &format!("cannot open {home}/Documents/Xenora/state.json: permission denied"),
            false,
        );
        assert!(!json.contains(&home), "{json}");
        assert!(json.contains("~/Documents/Xenora/state.json"), "{json}");
        assert!(json.contains("cannot open"), "{json}");
        assert!(json.contains("permission denied"), "{json}");
    }

    #[test]
    fn exported_json_message_redacts_other_homes_and_credentials() {
        for (message, expected, secret) in [
            (
                "at /Users/other/Library/Cache",
                "at <home>/Library/Cache",
                "other",
            ),
            (
                "at /home/x/.cache/xenora",
                "at <home>/.cache/xenora",
                "/home/x",
            ),
            (
                "request failed: token=abc",
                "request failed: token=<redacted>",
                "abc",
            ),
            (
                "auth password: hunter2",
                "auth password: <redacted>",
                "hunter2",
            ),
            ("header Bearer abc", "header Bearer <redacted>", "abc"),
        ] {
            let mut json = String::new();
            append_message(&mut json, message, false);
            assert!(json.contains(expected), "{message} -> {json}");
            assert!(!json.contains(secret), "{message} leaked {secret}: {json}");
        }
    }

    #[test]
    fn exported_json_mixed_message_redacts_only_the_sensitive_parts() {
        let mut json = String::new();
        append_message(
            &mut json,
            "open /home/x/.config failed: token=abc password: x Bearer abc; retry",
            true,
        );
        assert!(json.contains("open <home>/.config failed:"), "{json}");
        assert!(json.contains("token=<redacted>"), "{json}");
        assert!(json.contains("password: <redacted>"), "{json}");
        assert!(json.contains("Bearer <redacted>"), "{json}");
        assert!(json.contains("; retry"), "{json}");
        assert!(json.contains(r#""message_truncated":true"#), "{json}");
        assert!(!json.contains("abc") && !json.contains(" x "), "{json}");
    }
}
