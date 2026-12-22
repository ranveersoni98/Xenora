// SPDX-License-Identifier: GPL-3.0-or-later

//! Deterministic failure reports for integration tests.
//!
//! Include the harness from a test crate with
//! `#[path = "support/failure_report.rs"] mod failure_report;` and wrap the
//! body of a test in [`FailureReport::capture`]. When the wrapped body
//! panics, the harness prints one bounded, reproducible report before the
//! panic continues to the test runner:
//!
//! - the seed (`XENORA_TEST_SEED`, default `0`),
//! - the captured `XENORA_*` configuration environment,
//! - the deterministic fixture identity (name, byte count, FNV-1a digest),
//! - execution metadata (target, profile, package version and any the test
//!   adds),
//! - the latest state and wait target of each guest thread the test recorded,
//! - the last [`LOG_CAPACITY`] log lines,
//! - the panic message and a copy-pasteable rerun command.
//!
//! When [`FailureReport::artifact_dir`] is set, the same text is also written
//! to a deterministic file name so a failure can be replayed from its record.
//!
//! Nothing is timed or ordered by wall clock, every list is bounded and the
//! output contains no addresses of host allocations, so the same failure
//! prints byte-for-byte the same report. The harness has no dependencies
//! beyond `core`/`std`.

#![allow(dead_code)]

use std::collections::{BTreeMap, VecDeque};
use std::fmt::Write as _;
use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// Maximum number of log lines retained per report; older lines are dropped.
pub const LOG_CAPACITY: usize = 64;

/// Maximum number of distinct threads listed per report.
pub const THREAD_CAPACITY: usize = 32;

/// Environment variable holding the reproduction seed.
pub const SEED_ENV: &str = "XENORA_TEST_SEED";

/// Environment prefix captured as configuration.
pub const CONFIG_PREFIX: &str = "XENORA_";

/// Extra environment variables captured verbatim, in addition to `XENORA_*`.
const CONFIG_EXTRA: &[&str] = &["RUST_BACKTRACE", "RUST_TEST_THREADS"];

/// Serializes environment reads with any test that mutates the environment.
///
/// A test that sets `XENORA_*` variables before constructing a report should
/// hold this lock (or its own equivalent) across the mutation and the report.
pub static ENVIRONMENT: Mutex<()> = Mutex::new(());

/// The seed for this run, or `0` when [`SEED_ENV`] is unset or invalid.
pub fn seed() -> u64 {
    std::env::var(SEED_ENV)
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(0)
}

/// Latest state of one guest thread, as seen by the test.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ThreadSnapshot {
    /// Stable thread name or guest thread id.
    pub id: String,
    /// Human-readable run state, for example `Running` or `Blocked`.
    pub state: String,
    /// What the thread is waiting for, if anything.
    pub wait_target: Option<String>,
}

impl ThreadSnapshot {
    pub fn new(id: impl Into<String>, state: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            state: state.into(),
            wait_target: None,
        }
    }

    /// Attach the object or address the thread is blocked on.
    pub fn waiting_on(mut self, target: impl Into<String>) -> Self {
        self.wait_target = Some(target.into());
        self
    }
}

/// Deterministic identity of the fixture a failure was recorded against.
///
/// The digest is FNV-1a over the exact bytes, so the same fixture has the same
/// identity on every host and a changed fixture cannot silently replay.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FixtureIdentity {
    pub name: String,
    pub bytes: usize,
    pub digest: String,
}

impl FixtureIdentity {
    /// Identify `bytes` under `name`.
    pub fn from_bytes(name: impl Into<String>, bytes: &[u8]) -> Self {
        // FNV-1a 64-bit: fixed offset basis and prime, no host dependence.
        let mut hash = 0xcbf2_9ce4_8422_2325u64;
        for byte in bytes {
            hash ^= u64::from(*byte);
            hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
        }
        Self {
            name: name.into(),
            bytes: bytes.len(),
            digest: format!("fnv1a64:{hash:016x}"),
        }
    }
}

/// A bounded, deterministic record of one test failure.
pub struct FailureReport {
    package: &'static str,
    binary: &'static str,
    test: &'static str,
    seed: u64,
    config: BTreeMap<String, String>,
    fixture: Option<FixtureIdentity>,
    metadata: BTreeMap<String, String>,
    artifact_dir: Option<PathBuf>,
    threads: Vec<ThreadSnapshot>,
    threads_dropped: usize,
    log: VecDeque<String>,
    log_dropped: usize,
    panic: Option<String>,
    rerun: Option<String>,
}

impl FailureReport {
    /// Create a report for `test` in the integration test binary `binary`.
    ///
    /// `package` is the Cargo package name used in the rerun command, for
    /// example `xenora-loader`.
    pub fn new(package: &'static str, binary: &'static str, test: &'static str) -> Self {
        Self {
            package,
            binary,
            test,
            seed: seed(),
            config: environment(),
            fixture: None,
            metadata: BTreeMap::from([
                (
                    "target".to_owned(),
                    format!("{}-{}", std::env::consts::ARCH, std::env::consts::OS),
                ),
                (
                    "profile".to_owned(),
                    if cfg!(debug_assertions) {
                        "debug".to_owned()
                    } else {
                        "release".to_owned()
                    },
                ),
                (
                    "package_version".to_owned(),
                    env!("CARGO_PKG_VERSION").to_owned(),
                ),
            ]),
            artifact_dir: None,
            threads: Vec::new(),
            threads_dropped: 0,
            log: VecDeque::new(),
            log_dropped: 0,
            panic: None,
            rerun: None,
        }
    }

    /// Override the seed, for example when a test derives its own from an input.
    pub fn seed(mut self, seed: u64) -> Self {
        self.seed = seed;
        self
    }

    /// Add or replace one configuration entry.
    pub fn config(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.config.insert(key.into(), value.into());
        self
    }

    /// Record the identity of the fixture the failure was produced from.
    pub fn fixture(mut self, fixture: FixtureIdentity) -> Self {
        self.fixture = Some(fixture);
        self
    }

    /// Add or replace one execution-metadata entry.
    pub fn metadata(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.metadata.insert(key.into(), value.into());
        self
    }

    /// Write the rendered report to this directory when the body fails.
    pub fn artifact_dir(mut self, directory: impl Into<PathBuf>) -> Self {
        self.artifact_dir = Some(directory.into());
        self
    }

    /// Deterministic file name for this report inside an artifact directory.
    pub fn artifact_name(&self) -> String {
        format!(
            "{}-{}-seed{}.txt",
            self.binary,
            self.test.replace("::", "-"),
            self.seed
        )
    }

    /// Write the current report to `directory`, creating it if needed.
    pub fn save(&self, directory: &Path) -> std::io::Result<PathBuf> {
        std::fs::create_dir_all(directory)?;
        let path = directory.join(self.artifact_name());
        std::fs::write(&path, self.render())?;
        Ok(path)
    }

    fn persist(&self) {
        let Some(directory) = &self.artifact_dir else {
            return;
        };
        match self.save(directory) {
            Ok(path) => eprintln!("failure report artifact: {}", path.display()),
            Err(error) => eprintln!("failure report artifact could not be written: {error}"),
        }
    }

    /// Override the rerun command printed in the report.
    pub fn rerun(mut self, command: impl Into<String>) -> Self {
        self.rerun = Some(command.into());
        self
    }

    /// Record the latest state of a thread, replacing an earlier snapshot
    /// with the same id.
    pub fn thread(&mut self, snapshot: ThreadSnapshot) {
        if let Some(existing) = self
            .threads
            .iter_mut()
            .find(|entry| entry.id == snapshot.id)
        {
            *existing = snapshot;
        } else if self.threads.len() < THREAD_CAPACITY {
            self.threads.push(snapshot);
        } else {
            self.threads_dropped += 1;
        }
    }

    /// Append a log line, keeping only the most recent [`LOG_CAPACITY`] lines.
    pub fn log(&mut self, line: impl AsRef<str>) {
        if self.log.len() == LOG_CAPACITY {
            self.log.pop_front();
            self.log_dropped += 1;
        }
        self.log.push_back(line.as_ref().to_owned());
    }

    /// Run `body`; if it panics, print the report and resume the panic.
    pub fn capture<T>(mut self, body: impl FnOnce(&mut Self) -> T) -> T {
        match catch_unwind(AssertUnwindSafe(|| body(&mut self))) {
            Ok(value) => value,
            Err(payload) => {
                self.panic = Some(panic_message(payload.as_ref()));
                self.persist();
                eprintln!("{}", self.render());
                resume_unwind(payload)
            }
        }
    }

    /// Run `body`; if it panics, return the completed report instead of
    /// resuming the panic. Used by replay tests that compare two reports.
    pub fn capture_collect<T>(
        mut self,
        body: impl FnOnce(&mut Self) -> T,
    ) -> Result<T, FailureReport> {
        match catch_unwind(AssertUnwindSafe(|| body(&mut self))) {
            Ok(value) => Ok(value),
            Err(payload) => {
                self.panic = Some(panic_message(payload.as_ref()));
                self.persist();
                Err(self)
            }
        }
    }

    /// Render the report. Every section is always present so the format is
    /// stable, including for a report rendered before any panic.
    pub fn render(&self) -> String {
        let mut out = String::new();
        out.push_str("=== Xenora test failure report ===\n");
        let _ = writeln!(out, "test: {}::{}", self.binary, self.test);
        let _ = writeln!(out, "seed: {} (set {} to reproduce)", self.seed, SEED_ENV);

        out.push_str("configuration:\n");
        if self.config.is_empty() {
            out.push_str("  <none>\n");
        } else {
            for (key, value) in &self.config {
                let _ = writeln!(out, "  {key}={}", shell_quote(value));
            }
        }

        out.push_str("fixture:\n");
        match &self.fixture {
            Some(fixture) => {
                let _ = writeln!(out, "  name: {}", fixture.name);
                let _ = writeln!(out, "  bytes: {}", fixture.bytes);
                let _ = writeln!(out, "  digest: {}", fixture.digest);
            }
            None => out.push_str("  <none recorded>\n"),
        }

        out.push_str("metadata:\n");
        if self.metadata.is_empty() {
            out.push_str("  <none>\n");
        } else {
            for (key, value) in &self.metadata {
                let _ = writeln!(out, "  {key}: {value}");
            }
        }

        out.push_str("threads:\n");
        if self.threads.is_empty() {
            out.push_str("  <none recorded>\n");
        } else {
            for thread in &self.threads {
                let _ = write!(out, "  {}: {}", thread.id, thread.state);
                match &thread.wait_target {
                    Some(target) => {
                        let _ = writeln!(out, " (waiting on {target})");
                    }
                    None => out.push('\n'),
                }
            }
        }
        if self.threads_dropped > 0 {
            let _ = writeln!(
                out,
                "  ... {} more thread(s) omitted (capacity {})",
                self.threads_dropped, THREAD_CAPACITY
            );
        }

        let _ = writeln!(
            out,
            "log (last {} lines, {} earlier line(s) dropped):",
            LOG_CAPACITY, self.log_dropped
        );
        if self.log.is_empty() {
            out.push_str("  <empty>\n");
        } else {
            let width = self.log.len().to_string().len();
            for (index, line) in self.log.iter().enumerate() {
                let _ = writeln!(out, "  {:>width$} | {line}", index + 1, width = width);
            }
        }

        match &self.panic {
            Some(message) => {
                let _ = writeln!(out, "panic: {message}");
            }
            None => out.push_str("panic: none\n"),
        }

        out.push_str("rerun:\n");
        let _ = writeln!(out, "  {}", self.rerun_command());
        out.push_str("=== end report ===");
        out
    }

    fn rerun_command(&self) -> String {
        if let Some(command) = &self.rerun {
            return command.clone();
        }
        let mut command = format!("{SEED_ENV}={}", self.seed);
        for (key, value) in &self.config {
            if key == SEED_ENV {
                continue;
            }
            let _ = write!(command, " {key}={}", shell_quote(value));
        }
        let _ = write!(
            command,
            " cargo test -p {} --test {} {} -- --exact --nocapture",
            self.package, self.binary, self.test
        );
        command
    }
}

/// Snapshot the configuration environment, sorted for determinism.
fn environment() -> BTreeMap<String, String> {
    let _serial = ENVIRONMENT
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    let mut config = BTreeMap::new();
    for (key, value) in std::env::vars() {
        if key.starts_with(CONFIG_PREFIX) || CONFIG_EXTRA.contains(&key.as_str()) {
            config.insert(key, value);
        }
    }
    config
}

/// Quote a value for a POSIX shell only when it is not already safe.
fn shell_quote(value: &str) -> String {
    let safe = !value.is_empty()
        && value.bytes().all(|byte| {
            byte.is_ascii_alphanumeric()
                || matches!(byte, b'_' | b'-' | b'.' | b'/' | b':' | b'=' | b',')
        });
    if safe {
        value.to_owned()
    } else {
        format!("'{}'", value.replace('\'', "'\\''"))
    }
}

fn panic_message(payload: &(dyn std::any::Any + Send)) -> String {
    if let Some(message) = payload.downcast_ref::<&str>() {
        (*message).to_owned()
    } else if let Some(message) = payload.downcast_ref::<String>() {
        message.clone()
    } else {
        "<non-string panic payload>".to_owned()
    }
}
