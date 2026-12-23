// SPDX-License-Identifier: GPL-3.0-or-later

//! Mutable per-game run state, schema version 1.
//!
//! `state.json` is deliberately separate from `game.json`:
//!
//! - `game.json` is identity and product metadata. It is written under the
//!   game-directory lock, it travels with the directory when the user copies it
//!   to another machine, and it is the file another Xenora process consults to
//!   decide whether a directory belongs to a title.
//! - run statistics change on every launch, exit and presented frame. Mixing
//!   them into `game.json` would rewrite identity on every run, race with the
//!   directory lock, and copy stale playtime between machines.
//!
//! A newer `state.json` is read-only: its fields are read where compatible and
//! [`GameState::save`] refuses to overwrite it.

use std::collections::BTreeMap;
use std::fmt;
use std::io;
use std::path::Path;

use crate::json::{self, Value};
use crate::paths;
use crate::time;

pub const STATE_FILE: &str = "state.json";
pub const STATE_SCHEMA_VERSION: u32 = 1;
pub const MAX_STATE_BYTES: usize = 64 * 1024;

/// Per-game run statistics.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GameState {
    pub schema_version: u32,
    pub last_launched_at: Option<String>,
    pub last_exit_code: Option<i32>,
    pub last_backend: Option<String>,
    pub launch_count: u64,
    pub total_playtime_seconds: u64,
    pub last_presented_frame: Option<u64>,
    /// Set when the file is newer than this binary; never serialized.
    pub read_only: bool,
}

impl Default for GameState {
    fn default() -> Self {
        Self {
            schema_version: STATE_SCHEMA_VERSION,
            last_launched_at: None,
            last_exit_code: None,
            last_backend: None,
            launch_count: 0,
            total_playtime_seconds: 0,
            last_presented_frame: None,
            read_only: false,
        }
    }
}

impl GameState {
    pub fn new() -> Self {
        Self::default()
    }

    /// Record a launch. The backend is a free-form label such as `"metal"`.
    pub fn record_launch(&mut self, at: &str, backend: Option<&str>) {
        self.launch_count = self.launch_count.saturating_add(1);
        self.last_launched_at = Some(at.to_owned());
        self.last_backend = backend.map(str::to_owned);
    }

    /// Record an exit and accumulate bounded playtime.
    pub fn record_exit(&mut self, exit_code: i32, played_seconds: u64) {
        self.last_exit_code = Some(exit_code);
        self.total_playtime_seconds = self.total_playtime_seconds.saturating_add(played_seconds);
    }

    /// Keep the highest frame number ever presented.
    pub fn record_presented_frame(&mut self, frame: u64) {
        self.last_presented_frame = Some(
            self.last_presented_frame
                .map_or(frame, |previous| previous.max(frame)),
        );
    }

    pub fn to_value(&self) -> Value {
        Value::object([
            (
                "schema_version",
                Value::from_i64(i64::from(self.schema_version)),
            ),
            (
                "last_launched_at",
                optional_value(self.last_launched_at.as_deref()),
            ),
            (
                "last_exit_code",
                self.last_exit_code
                    .map(|code| Value::from_i64(i64::from(code)))
                    .unwrap_or(Value::Null),
            ),
            ("last_backend", optional_value(self.last_backend.as_deref())),
            (
                "launch_count",
                Value::Number(json::Number::from_i64(
                    i64::try_from(self.launch_count).unwrap_or(i64::MAX),
                )),
            ),
            (
                "total_playtime_seconds",
                Value::Number(json::Number::from_i64(
                    i64::try_from(self.total_playtime_seconds).unwrap_or(i64::MAX),
                )),
            ),
            (
                "last_presented_frame",
                self.last_presented_frame
                    .map(|frame| {
                        Value::Number(json::Number::from_i64(
                            i64::try_from(frame).unwrap_or(i64::MAX),
                        ))
                    })
                    .unwrap_or(Value::Null),
            ),
        ])
    }

    pub fn from_value(value: &Value) -> Result<Self, StateError> {
        let object = value
            .as_object()
            .ok_or_else(|| StateError::Invalid("state document must be an object".into()))?;
        let schema_version = object
            .get("schema_version")
            .and_then(Value::as_i64)
            .and_then(|value| u32::try_from(value).ok())
            .filter(|version| *version >= 1)
            .ok_or_else(|| StateError::Invalid("missing schema_version".into()))?;
        let read_only = schema_version > STATE_SCHEMA_VERSION;
        let last_launched_at = optional_timestamp(object, "last_launched_at")?;
        let last_exit_code = optional_integer(object, "last_exit_code")?
            .map(|value| {
                i32::try_from(value)
                    .map_err(|_| StateError::Invalid("last_exit_code out of range".into()))
            })
            .transpose()?;
        let last_backend = optional_string(object, "last_backend")?;
        let launch_count = unsigned(object, "launch_count")?;
        let total_playtime_seconds = unsigned(object, "total_playtime_seconds")?;
        let last_presented_frame = optional_integer(object, "last_presented_frame")?
            .map(|value| {
                u64::try_from(value)
                    .map_err(|_| StateError::Invalid("last_presented_frame out of range".into()))
            })
            .transpose()?;
        Ok(Self {
            schema_version,
            last_launched_at,
            last_exit_code,
            last_backend,
            launch_count,
            total_playtime_seconds,
            last_presented_frame,
            read_only,
        })
    }

    pub fn to_document(&self) -> String {
        json::to_document(&self.to_value())
    }

    /// Read `state.json`. A missing file yields a fresh state.
    pub fn load(path: &Path) -> Result<StateLoad, StateError> {
        let text = match paths::read_bounded_string(path, MAX_STATE_BYTES) {
            Ok(text) => text,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Ok(StateLoad::Missing(Self::new()));
            }
            Err(error) => return Err(StateError::Io(error)),
        };
        let value = json::parse_strict(&text, MAX_STATE_BYTES)?;
        let state = Self::from_value(&value)?;
        if state.read_only {
            Ok(StateLoad::NewerSchema(state))
        } else {
            Ok(StateLoad::Loaded(state))
        }
    }

    /// Atomically write `state.json`, refusing a newer schema.
    pub fn save(&self, path: &Path) -> Result<(), StateError> {
        if self.read_only {
            return Err(StateError::ReadOnly);
        }
        crate::atomic::write_atomic(path, self.to_document().as_bytes())?;
        Ok(())
    }
}

/// What reading `state.json` found.
#[derive(Debug)]
pub enum StateLoad {
    Missing(GameState),
    Loaded(GameState),
    NewerSchema(GameState),
}

#[derive(Debug)]
pub enum StateError {
    Io(io::Error),
    Json(json::Error),
    Invalid(String),
    ReadOnly,
}

impl fmt::Display for StateError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(error) => write!(f, "state I/O error: {error}"),
            Self::Json(error) => write!(f, "invalid state JSON: {error}"),
            Self::Invalid(reason) => write!(f, "invalid state: {reason}"),
            Self::ReadOnly => f.write_str("state.json is read-only (newer schema)"),
        }
    }
}

impl std::error::Error for StateError {}

impl From<io::Error> for StateError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

impl From<json::Error> for StateError {
    fn from(error: json::Error) -> Self {
        Self::Json(error)
    }
}

fn optional_value(text: Option<&str>) -> Value {
    text.map_or(Value::Null, Value::string)
}

fn optional_string(
    object: &BTreeMap<String, Value>,
    key: &str,
) -> Result<Option<String>, StateError> {
    match object.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => value
            .as_str()
            .map(|text| Some(text.to_owned()))
            .ok_or_else(|| StateError::Invalid(format!("{key} must be a string or null"))),
    }
}

fn optional_integer(
    object: &BTreeMap<String, Value>,
    key: &str,
) -> Result<Option<i64>, StateError> {
    match object.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => value
            .as_i64()
            .map(Some)
            .ok_or_else(|| StateError::Invalid(format!("{key} must be an integer or null"))),
    }
}

fn optional_timestamp(
    object: &BTreeMap<String, Value>,
    key: &str,
) -> Result<Option<String>, StateError> {
    let Some(text) = optional_string(object, key)? else {
        return Ok(None);
    };
    if time::parse_rfc3339(&text).is_none() {
        return Err(StateError::Invalid(format!(
            "{key} is not an RFC 3339 UTC timestamp"
        )));
    }
    Ok(Some(text))
}

fn unsigned(object: &BTreeMap<String, Value>, key: &str) -> Result<u64, StateError> {
    match object.get(key) {
        None | Some(Value::Null) => Ok(0),
        Some(value) => value
            .as_i64()
            .and_then(|number| u64::try_from(number).ok())
            .ok_or_else(|| StateError::Invalid(format!("{key} must be a non-negative integer"))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::PathBuf;

    const NOW: &str = "2026-12-21T18:04:11Z";

    fn temp_dir(tag: &str) -> PathBuf {
        let path = std::env::temp_dir().canonicalize().unwrap().join(format!(
            "xenora-userdata-state-{tag}-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).unwrap();
        path
    }

    #[test]
    fn run_statistics_accumulate() {
        let mut state = GameState::new();
        state.record_launch(NOW, Some("metal"));
        state.record_presented_frame(10);
        state.record_presented_frame(4);
        state.record_exit(0, 90);
        state.record_launch(NOW, Some("reference"));
        state.record_exit(1, 30);
        assert_eq!(state.launch_count, 2);
        assert_eq!(state.total_playtime_seconds, 120);
        assert_eq!(state.last_exit_code, Some(1));
        assert_eq!(state.last_backend.as_deref(), Some("reference"));
        assert_eq!(state.last_presented_frame, Some(10));
    }

    #[test]
    fn round_trips_and_missing_file_is_fresh() {
        let directory = temp_dir("roundtrip");
        let path = directory.join(STATE_FILE);
        let load = GameState::load(&path).unwrap();
        assert!(matches!(load, StateLoad::Missing(_)));
        let mut state = GameState::new();
        state.record_launch(NOW, Some("metal"));
        state.record_exit(0, 42);
        state.save(&path).unwrap();
        let StateLoad::Loaded(read) = GameState::load(&path).unwrap() else {
            panic!("expected a loaded state");
        };
        assert_eq!(read, state);
        fs::remove_dir_all(&directory).unwrap();
    }

    #[test]
    fn newer_schema_is_read_only_and_never_overwritten() {
        let directory = temp_dir("newer");
        let path = directory.join(STATE_FILE);
        let mut object = GameState::new().to_value().as_object().unwrap().clone();
        object.insert("schema_version".into(), Value::from_i64(2));
        object.insert("future_field".into(), Value::Bool(true));
        fs::write(&path, json::to_document(&Value::Object(object))).unwrap();
        let before = fs::read(&path).unwrap();
        let StateLoad::NewerSchema(state) = GameState::load(&path).unwrap() else {
            panic!("expected a newer schema");
        };
        assert!(state.read_only);
        assert!(matches!(state.save(&path), Err(StateError::ReadOnly)));
        assert_eq!(fs::read(&path).unwrap(), before);
        fs::remove_dir_all(&directory).unwrap();
    }

    #[test]
    fn rejects_malformed_documents() {
        for document in [
            "{}",
            r#"{"schema_version":0}"#,
            r#"{"schema_version":1,"launch_count":-1}"#,
            r#"{"schema_version":1,"last_launched_at":"yesterday"}"#,
            r#"{"schema_version":1,"last_exit_code":1.5}"#,
        ] {
            let value = json::parse_strict(document, MAX_STATE_BYTES).unwrap();
            assert!(GameState::from_value(&value).is_err(), "{document}");
        }
    }

    #[test]
    fn identity_and_run_state_live_in_different_documents() {
        let state_keys: Vec<String> = GameState::new()
            .to_value()
            .as_object()
            .unwrap()
            .keys()
            .cloned()
            .collect();
        for forbidden in ["identity", "identity_source", "executables", "aliases"] {
            assert!(!state_keys.iter().any(|key| key == forbidden));
        }
        let record = crate::identity::GameRecord::new(
            "Example Game VI",
            crate::identity::IdentitySource::PeProductName,
            Some("ExampleGameVI.exe"),
            NOW,
        );
        for forbidden in [
            "last_launched_at",
            "last_exit_code",
            "last_backend",
            "launch_count",
            "total_playtime_seconds",
            "last_presented_frame",
        ] {
            assert!(
                record
                    .to_value()
                    .as_object()
                    .unwrap()
                    .get(forbidden)
                    .is_none(),
                "{forbidden}"
            );
        }
    }
}
