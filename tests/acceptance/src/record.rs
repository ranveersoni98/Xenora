// SPDX-License-Identifier: GPL-3.0-or-later

//! Machine-readable acceptance evidence.
//!
//! One record describes one fixture case on one engine or backend. A run
//! writes records as JSON lines, each carrying the source commit and host it
//! was produced on.

use std::fmt::Write as _;
use std::process::Command;

/// Why a case did not meet its expectation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FailureClass {
    /// The result differs from the independently derived expectation.
    WrongResult,
    /// Two engines or backends disagree.
    Divergence,
    /// Guest execution stopped on an instruction Xenora does not execute.
    UnsupportedInstruction,
    /// A production contract the workload needs is missing.
    UnsupportedContract,
    /// A resource outlived the run that owned it.
    Leak,
    /// The harness could not set the case up.
    Setup,
}

impl FailureClass {
    pub const fn code(self) -> &'static str {
        match self {
            Self::WrongResult => "wrong-result",
            Self::Divergence => "divergence",
            Self::UnsupportedInstruction => "unsupported-instruction",
            Self::UnsupportedContract => "unsupported-contract",
            Self::Leak => "leak",
            Self::Setup => "setup",
        }
    }
}

/// The first problem a case found.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Failure {
    pub class: FailureClass,
    pub detail: String,
}

impl Failure {
    pub fn new(class: FailureClass, detail: impl Into<String>) -> Self {
        Self {
            class,
            detail: detail.into(),
        }
    }
}

/// A production contract known to be missing, with the exact failure it
/// causes. The case stays in the suite and is reported as blocked.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Blocker {
    /// Tracking issue URL.
    pub issue: &'static str,
    pub class: FailureClass,
    /// Text the failure detail must contain, so another defect is not hidden
    /// behind a known one.
    pub signature: &'static str,
}

/// How a record counts towards its milestone.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
    Pass,
    Fail,
    /// Failed exactly as a tracked blocker predicts. Not verified.
    Blocked,
    /// A tracked blocker no longer reproduces; the case must be promoted.
    Resolved,
}

impl Status {
    pub const fn code(self) -> &'static str {
        match self {
            Self::Pass => "pass",
            Self::Fail => "fail",
            Self::Blocked => "blocked",
            Self::Resolved => "resolved",
        }
    }
}

/// One acceptance result.
#[derive(Clone, Debug)]
pub struct Record {
    pub milestone: &'static str,
    pub fixture: String,
    pub case: String,
    /// Execution engine, or `n/a` for host-only checks.
    pub engine: String,
    pub runtime: String,
    /// `none`, `reference` or `metal`.
    pub gpu_backend: &'static str,
    pub expected: String,
    pub actual: String,
    /// Resource cleanup observed after the run.
    pub cleanup: String,
    pub limitations: &'static str,
    pub failure: Option<Failure>,
    pub blocker: Option<Blocker>,
}

impl Record {
    pub fn status(&self) -> Status {
        match (&self.blocker, &self.failure) {
            (None, None) => Status::Pass,
            (None, Some(_)) => Status::Fail,
            (Some(_), None) => Status::Resolved,
            (Some(blocker), Some(failure)) => {
                if failure.class == blocker.class && failure.detail.contains(blocker.signature) {
                    Status::Blocked
                } else {
                    Status::Fail
                }
            }
        }
    }

    /// One JSON object without a trailing newline.
    pub fn to_json(&self, env: &Environment) -> String {
        let mut out = String::from("{");
        let mut field = |name: &str, value: &str| {
            if out.len() > 1 {
                out.push(',');
            }
            let _ = write!(out, "\"{name}\":\"{}\"", escape(value));
        };
        field("milestone", self.milestone);
        field("fixture", &self.fixture);
        field("case", &self.case);
        field("engine", &self.engine);
        field("runtime", &self.runtime);
        field("gpu_backend", self.gpu_backend);
        field("expected", &self.expected);
        field("actual", &self.actual);
        field("cleanup", &self.cleanup);
        field("limitations", self.limitations);
        field("status", self.status().code());
        field("blocker", self.blocker.map_or("", |b| b.issue));
        field(
            "failure_class",
            self.failure.as_ref().map_or("", |f| f.class.code()),
        );
        field(
            "failure_detail",
            self.failure.as_ref().map_or("", |f| &f.detail),
        );
        field("commit", &env.commit);
        field("dirty", if env.dirty { "true" } else { "false" });
        field("host_arch", &env.host_arch);
        field("os_version", &env.os_version);
        field("hardware", &env.hardware);
        field("build", env.build);
        out.push('}');
        out
    }
}

/// Escape a string for a JSON string literal.
pub fn escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c < ' ' => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out
}

/// Where the evidence was produced.
#[derive(Clone, Debug)]
pub struct Environment {
    pub commit: String,
    pub dirty: bool,
    pub host_arch: String,
    pub os_version: String,
    pub hardware: String,
    pub build: &'static str,
}

impl Environment {
    /// Collect the commit, tree state and host description. A value that
    /// cannot be read is reported as `unknown`, never guessed.
    pub fn detect() -> Self {
        let root = env!("CARGO_MANIFEST_DIR");
        let run = |program: &str, args: &[&str]| -> Option<String> {
            let output = Command::new(program)
                .args(args)
                .current_dir(root)
                .output()
                .ok()?;
            output
                .status
                .success()
                .then(|| String::from_utf8_lossy(&output.stdout).trim().to_string())
        };
        let unknown = || "unknown".to_string();
        let status = run("git", &["status", "--porcelain"]);
        Self {
            commit: run("git", &["rev-parse", "HEAD"]).unwrap_or_else(unknown),
            // An unreadable tree state cannot be called clean.
            dirty: status.is_none_or(|text| !text.is_empty()),
            host_arch: std::env::consts::ARCH.to_string(),
            os_version: run("sw_vers", &["-productVersion"]).unwrap_or_else(unknown),
            hardware: run("sysctl", &["-n", "machdep.cpu.brand_string"]).unwrap_or_else(unknown),
            build: if cfg!(debug_assertions) {
                "debug"
            } else {
                "release"
            },
        }
    }
}

/// A short, stable digest used to report large values in records.
pub fn digest(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    Sha256::digest(bytes)
        .iter()
        .take(8)
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// Panic with every record that fails the gate, for use by integration tests.
/// Blocked records are allowed and stay visible in the evidence; a resolved
/// blocker fails the gate until the case is promoted.
pub fn assert_gate(records: &[Record]) {
    assert!(!records.is_empty(), "a milestone produced no records");
    let failed: Vec<String> = records
        .iter()
        .filter_map(|record| {
            let detail = match record.status() {
                Status::Pass | Status::Blocked => return None,
                Status::Resolved => format!(
                    "blocker no longer reproduces, promote the case: {}",
                    record.blocker.expect("a blocked record").issue
                ),
                Status::Fail => {
                    let failure = record.failure.as_ref().expect("a failed record");
                    format!("{}: {}", failure.class.code(), failure.detail)
                }
            };
            Some(format!(
                "{} {} [{}] {detail}",
                record.milestone, record.case, record.engine
            ))
        })
        .collect();
    assert!(
        failed.is_empty(),
        "{} of {} cases failed:\n{}",
        failed.len(),
        records.len(),
        failed.join("\n")
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(failure: Option<Failure>) -> Record {
        Record {
            milestone: "V1",
            fixture: "f".into(),
            case: "quote\"and\\slash".into(),
            engine: "interpreter".into(),
            runtime: "line\nbreak".into(),
            gpu_backend: "none",
            expected: "e".into(),
            actual: "a".into(),
            cleanup: "c".into(),
            limitations: "l",
            failure,
            blocker: None,
        }
    }

    #[test]
    fn records_escape_text_and_name_the_failure_class() {
        let env = Environment {
            commit: "abc".into(),
            dirty: true,
            host_arch: "aarch64".into(),
            os_version: "1".into(),
            hardware: "h".into(),
            build: "debug",
        };
        let json = sample(Some(Failure::new(FailureClass::Leak, "x"))).to_json(&env);
        assert!(json.contains(r#""case":"quote\"and\\slash""#), "{json}");
        assert!(json.contains(r#""runtime":"line\nbreak""#), "{json}");
        assert!(json.contains(r#""status":"fail","blocker":"","failure_class":"leak""#));
        assert!(json.contains(r#""dirty":"true""#));
        let json = sample(None).to_json(&env);
        assert!(json.contains(r#""status":"pass","blocker":"","failure_class":"""#));
    }

    #[test]
    #[should_panic(expected = "1 of 2 cases failed")]
    fn a_single_failed_record_fails_the_gate() {
        assert_gate(&[
            sample(None),
            sample(Some(Failure::new(FailureClass::WrongResult, "x"))),
        ]);
    }

    #[test]
    fn a_blocker_covers_only_the_failure_it_predicts() {
        let blocker = Blocker {
            issue: "i",
            class: FailureClass::UnsupportedInstruction,
            signature: "bytes c5 fd db",
        };
        let status = |failure: Option<Failure>| {
            Record {
                blocker: Some(blocker),
                ..sample(failure)
            }
            .status()
        };
        let unsupported =
            |detail: &str| Some(Failure::new(FailureClass::UnsupportedInstruction, detail));
        assert_eq!(
            status(unsupported("at 1, bytes c5 fd db d1")),
            Status::Blocked
        );
        assert_eq!(status(unsupported("at 1, bytes 9c")), Status::Fail);
        assert_eq!(
            status(Some(Failure::new(
                FailureClass::WrongResult,
                "bytes c5 fd db"
            ))),
            Status::Fail
        );
        assert_eq!(status(None), Status::Resolved);
    }

    #[test]
    #[should_panic(expected = "promote the case")]
    fn a_resolved_blocker_fails_the_gate() {
        assert_gate(&[Record {
            blocker: Some(Blocker {
                issue: "i",
                class: FailureClass::Leak,
                signature: "",
            }),
            ..sample(None)
        }]);
    }
}
