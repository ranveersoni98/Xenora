// SPDX-License-Identifier: GPL-3.0-or-later

//! The versioned per-game achievement store.
//!
//! `achievements.json` is keyed by profile and then by canonical achievement
//! id. Merging is monotonic: the highest percentage wins, `unlocked_at` is the
//! earliest observation of 100, and only transitions this merge actually
//! produced are returned to a notifier. A corrupt file is renamed aside and
//! never overwritten, and a file from a newer schema is read-only.

use std::collections::BTreeMap;
use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::atomic;
use crate::identity::IdentitySource;
use crate::json::{self, Value};
use crate::lock::FileLock;
use crate::paths;
use crate::time;

pub const ACHIEVEMENTS_SCHEMA_VERSION: u32 = 1;
pub const ACHIEVEMENTS_FILE: &str = "achievements.json";
pub const MAX_FILE_BYTES: usize = json::MAX_ACHIEVEMENTS_BYTES;
pub const MAX_PROFILES: usize = 16;
pub const MAX_ACHIEVEMENTS_PER_PROFILE: usize = 4_096;
pub const MAX_ID_BYTES: usize = 64;
pub const MAX_NAME_BYTES: usize = 512;
pub const MAX_DESCRIPTION_BYTES: usize = 4_096;
pub const MAX_SOURCES_PER_ACHIEVEMENT: usize = 4;
pub const MAX_REPORT_ENTRIES: usize = 64;
const LOCK_TIMEOUT: Duration = Duration::from_secs(2);

/// Where an achievement observation came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum AchievementSource {
    XboxLiveProgressUpdate,
    GameUiHint,
    Imported,
}

impl AchievementSource {
    pub const ALL: [Self; 3] = [
        Self::XboxLiveProgressUpdate,
        Self::GameUiHint,
        Self::Imported,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::XboxLiveProgressUpdate => "xboxlive_progress_update",
            Self::GameUiHint => "gameui_hint",
            Self::Imported => "imported",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|source| source.as_str() == text)
    }
}

/// How a profile's xuid was obtained. Never implies a verified Xbox identity.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum XuidKind {
    ReportedByTitle,
    LocalSynthetic,
    #[default]
    None,
}

impl XuidKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ReportedByTitle => "reported_by_title",
            Self::LocalSynthetic => "local_synthetic",
            Self::None => "none",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "reported_by_title" => Some(Self::ReportedByTitle),
            "local_synthetic" => Some(Self::LocalSynthetic),
            "none" => Some(Self::None),
            _ => None,
        }
    }
}

/// The game record stored in the achievement file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AchievementGame {
    pub identity: String,
    pub identity_source: IdentitySource,
    pub directory: String,
    pub executable: String,
    pub executable_sha256: Option<String>,
    pub service_configuration_id: Option<String>,
}

impl AchievementGame {
    fn to_value(&self) -> Value {
        Value::object([
            ("identity", Value::string(&self.identity)),
            (
                "identity_source",
                Value::string(self.identity_source.as_str()),
            ),
            ("directory", Value::string(&self.directory)),
            ("executable", Value::string(&self.executable)),
            (
                "executable_sha256",
                optional_value(self.executable_sha256.as_deref()),
            ),
            (
                "service_configuration_id",
                optional_value(self.service_configuration_id.as_deref()),
            ),
        ])
    }

    fn from_value(value: &Value) -> Result<Self, String> {
        let object = value
            .as_object()
            .ok_or_else(|| "game must be an object".to_owned())?;
        let identity = bounded_string(object, "identity", 1, 256)?;
        let identity_source =
            IdentitySource::parse(&required_string(object, "identity_source")?)
                .ok_or_else(|| "game.identity_source is not a known value".to_owned())?;
        let directory = bounded_string(object, "directory", 1, 256)?;
        let executable = bounded_string(object, "executable", 1, 255)?;
        let executable_sha256 = match object.get("executable_sha256") {
            None | Some(Value::Null) => None,
            Some(value) => {
                let text = value
                    .as_str()
                    .ok_or_else(|| "game.executable_sha256 must be a string or null".to_owned())?;
                if text.len() != 64
                    || !text
                        .bytes()
                        .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
                {
                    return Err("game.executable_sha256 must be 64 lowercase hex".to_owned());
                }
                Some(text.to_owned())
            }
        };
        let service_configuration_id = match object.get("service_configuration_id") {
            None | Some(Value::Null) => None,
            Some(value) => {
                let text = value.as_str().ok_or_else(|| {
                    "game.service_configuration_id must be a string or null".to_owned()
                })?;
                if text.len() > 128 || !text.bytes().all(|byte| (0x20..=0x7e).contains(&byte)) {
                    return Err(
                        "game.service_configuration_id must be printable ASCII, at most 128 bytes"
                            .to_owned(),
                    );
                }
                Some(text.to_owned())
            }
        };
        Ok(Self {
            identity,
            identity_source,
            directory,
            executable,
            executable_sha256,
            service_configuration_id,
        })
    }
}

/// Metadata about the local profile a report belongs to.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProfileMeta {
    pub display_name: String,
    pub xuid: Option<String>,
    pub xuid_kind: XuidKind,
}

/// One achievement record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Achievement {
    pub id: String,
    pub xbox_id: String,
    pub name: Option<String>,
    pub description: Option<String>,
    pub progress: u8,
    pub unlocked: bool,
    pub unlocked_at: Option<String>,
    pub first_seen_at: String,
    pub last_reported_at: String,
    pub sources: Vec<AchievementSource>,
}

impl Achievement {
    fn to_value(&self) -> Value {
        Value::object([
            ("id", Value::string(&self.id)),
            ("xbox_id", Value::string(&self.xbox_id)),
            ("name", optional_value(self.name.as_deref())),
            ("description", optional_value(self.description.as_deref())),
            ("progress", Value::from_i64(i64::from(self.progress))),
            ("unlocked", Value::Bool(self.unlocked)),
            ("unlocked_at", optional_value(self.unlocked_at.as_deref())),
            ("first_seen_at", Value::string(&self.first_seen_at)),
            ("last_reported_at", Value::string(&self.last_reported_at)),
            (
                "sources",
                Value::Array(
                    self.sources
                        .iter()
                        .map(|source| Value::string(source.as_str()))
                        .collect(),
                ),
            ),
        ])
    }

    fn from_value(value: &Value) -> Result<Self, String> {
        let object = value
            .as_object()
            .ok_or_else(|| "achievement must be an object".to_owned())?;
        let raw_id = required_string(object, "id")?;
        let id = canonicalize_id(&raw_id)
            .ok_or_else(|| format!("achievement id {raw_id:?} is not canonical"))?;
        let xbox_id = required_string(object, "xbox_id")?;
        if xbox_id.is_empty() || xbox_id.len() > MAX_ID_BYTES {
            return Err("achievement xbox_id out of bounds".to_owned());
        }
        let name = bounded_optional_string(object, "name", MAX_NAME_BYTES)?;
        let description = bounded_optional_string(object, "description", MAX_DESCRIPTION_BYTES)?;
        let progress = object
            .get("progress")
            .and_then(Value::as_i64)
            .and_then(|value| u8::try_from(value).ok())
            .filter(|value| *value <= 100)
            .ok_or_else(|| "achievement progress must be an integer in 0..=100".to_owned())?;
        // The percentage wins over the stored boolean; a mismatch is
        // normalized rather than rejected.
        let unlocked = progress == 100;
        let _stored_unlocked = object.get("unlocked").and_then(Value::as_bool);
        let unlocked_at = optional_timestamp(object, "unlocked_at")?;
        let first_seen_at = required_timestamp(object, "first_seen_at")?.to_owned();
        let last_reported_at = required_timestamp(object, "last_reported_at")?.to_owned();
        let mut sources = Vec::new();
        for item in object
            .get("sources")
            .and_then(Value::as_array)
            .ok_or_else(|| "achievement sources must be an array".to_owned())?
        {
            let source = item
                .as_str()
                .and_then(AchievementSource::parse)
                .ok_or_else(|| "achievement source is not a known value".to_owned())?;
            add_source(&mut sources, source);
        }
        if sources.is_empty() {
            return Err("achievement needs at least one source".to_owned());
        }
        Ok(Self {
            id,
            xbox_id,
            name,
            description,
            progress,
            unlocked,
            unlocked_at,
            first_seen_at,
            last_reported_at,
            sources,
        })
    }
}

/// One profile and its achievements, keyed by canonical id in memory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProfileAchievements {
    pub display_name: String,
    pub xuid: Option<String>,
    pub xuid_kind: XuidKind,
    pub updated_at: String,
    pub achievements: BTreeMap<String, Achievement>,
}

impl ProfileAchievements {
    fn to_value(&self) -> Value {
        Value::object([
            ("display_name", Value::string(&self.display_name)),
            ("xuid", optional_value(self.xuid.as_deref())),
            ("xuid_kind", Value::string(self.xuid_kind.as_str())),
            ("updated_at", Value::string(&self.updated_at)),
            (
                "achievements",
                Value::Array(
                    self.achievements
                        .values()
                        .map(Achievement::to_value)
                        .collect(),
                ),
            ),
        ])
    }

    fn from_value(value: &Value) -> Result<Self, String> {
        let object = value
            .as_object()
            .ok_or_else(|| "profile must be an object".to_owned())?;
        let display_name = bounded_string(object, "display_name", 1, 64)?;
        let xuid = match object.get("xuid") {
            None | Some(Value::Null) => None,
            Some(value) => {
                let text = value
                    .as_str()
                    .ok_or_else(|| "profile xuid must be a string or null".to_owned())?;
                if text.len() > 20 || !text.bytes().all(|byte| byte.is_ascii_digit()) {
                    return Err("profile xuid must be at most 20 digits".to_owned());
                }
                Some(text.to_owned())
            }
        };
        let xuid_kind = XuidKind::parse(&required_string(object, "xuid_kind")?)
            .ok_or_else(|| "profile xuid_kind is not a known value".to_owned())?;
        let updated_at = required_timestamp(object, "updated_at")?.to_owned();
        let mut achievements = BTreeMap::new();
        let items = object
            .get("achievements")
            .and_then(Value::as_array)
            .ok_or_else(|| "profile achievements must be an array".to_owned())?;
        if items.len() > MAX_ACHIEVEMENTS_PER_PROFILE {
            return Err("profile has too many achievements".to_owned());
        }
        for item in items {
            let achievement = Achievement::from_value(item)?;
            if achievements
                .insert(achievement.id.clone(), achievement)
                .is_some()
            {
                return Err("profile has a duplicate achievement id".to_owned());
            }
        }
        Ok(Self {
            display_name,
            xuid,
            xuid_kind,
            updated_at,
            achievements,
        })
    }
}

/// A note that a corrupt file was set aside.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Recovery {
    pub from: String,
    pub at: String,
}

impl Recovery {
    fn to_value(&self) -> Value {
        Value::object([
            ("from", Value::string(&self.from)),
            ("at", Value::string(&self.at)),
        ])
    }

    fn from_value(value: &Value) -> Result<Self, String> {
        let object = value
            .as_object()
            .ok_or_else(|| "recovery must be an object".to_owned())?;
        Ok(Self {
            from: required_string(object, "from")?,
            at: required_timestamp(object, "at")?.to_owned(),
        })
    }
}

/// The whole `achievements.json` document.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AchievementStore {
    pub schema_version: u32,
    pub game: AchievementGame,
    pub profiles: BTreeMap<String, ProfileAchievements>,
    pub recovery: Option<Recovery>,
    /// Set when the file is newer than this binary or could not be quarantined:
    /// the in-memory data stays usable but nothing may overwrite the file.
    pub read_only: bool,
}

impl AchievementStore {
    pub fn fresh(game: AchievementGame, recovery: Option<Recovery>) -> Self {
        Self {
            schema_version: ACHIEVEMENTS_SCHEMA_VERSION,
            game,
            profiles: BTreeMap::new(),
            recovery,
            read_only: false,
        }
    }

    pub fn to_value(&self) -> Value {
        Value::object([
            (
                "schema_version",
                Value::from_i64(i64::from(self.schema_version)),
            ),
            ("game", self.game.to_value()),
            (
                "profiles",
                Value::Object(
                    self.profiles
                        .iter()
                        .map(|(key, profile)| (key.clone(), profile.to_value()))
                        .collect(),
                ),
            ),
            (
                "recovery",
                self.recovery
                    .as_ref()
                    .map_or(Value::Null, Recovery::to_value),
            ),
        ])
    }

    /// Parse one document. Unknown fields are ignored so a newer schema can
    /// still be read; a schema newer than this binary sets `read_only`.
    pub fn from_value(value: &Value) -> Result<Self, String> {
        let object = value
            .as_object()
            .ok_or_else(|| "achievements document must be an object".to_owned())?;
        let schema_version = object
            .get("schema_version")
            .and_then(Value::as_i64)
            .and_then(|value| u32::try_from(value).ok())
            .ok_or_else(|| "schema_version must be a non-negative integer".to_owned())?;
        let read_only = schema_version > ACHIEVEMENTS_SCHEMA_VERSION;
        let game = AchievementGame::from_value(
            object
                .get("game")
                .ok_or_else(|| "missing game record".to_owned())?,
        )?;
        let profiles_object = object
            .get("profiles")
            .and_then(Value::as_object)
            .ok_or_else(|| "profiles must be an object".to_owned())?;
        if profiles_object.len() > MAX_PROFILES {
            return Err("too many profiles".to_owned());
        }
        let mut profiles = BTreeMap::new();
        for (key, profile) in profiles_object {
            if !valid_profile_key(key) {
                return Err(format!("invalid profile key {key:?}"));
            }
            profiles.insert(key.clone(), ProfileAchievements::from_value(profile)?);
        }
        let recovery = match object.get("recovery") {
            None | Some(Value::Null) => None,
            Some(value) => Some(Recovery::from_value(value)?),
        };
        Ok(Self {
            schema_version,
            game,
            profiles,
            recovery,
            read_only,
        })
    }

    pub fn to_document(&self) -> String {
        json::to_document(&self.to_value())
    }

    /// Merge one bounded report for `profile_key`.
    pub fn merge_report(
        &mut self,
        profile_key: &str,
        meta: &ProfileMeta,
        entries: &[(String, u8)],
        source: AchievementSource,
        now: &str,
    ) -> Result<MergeOutcome, AchievementError> {
        if self.read_only {
            return Err(AchievementError::ReadOnly);
        }
        if !valid_profile_key(profile_key) {
            return Err(AchievementError::InvalidProfileKey(profile_key.to_owned()));
        }
        if time::parse_rfc3339(now).is_none() {
            return Err(AchievementError::InvalidTimestamp(now.to_owned()));
        }

        let mut deduplicated: BTreeMap<String, u8> = BTreeMap::new();
        let mut outcome = MergeOutcome::default();
        for (raw_id, percent) in entries {
            let Some(id) = canonicalize_id(raw_id) else {
                outcome.dropped += 1;
                continue;
            };
            if *percent > 100 {
                outcome.dropped += 1;
                continue;
            }
            let slot = deduplicated.entry(id).or_insert(0);
            *slot = (*slot).max(*percent);
        }
        while deduplicated.len() > MAX_REPORT_ENTRIES {
            if let Some(last) = deduplicated.keys().next_back().cloned() {
                deduplicated.remove(&last);
                outcome.dropped += 1;
            }
        }

        if !self.profiles.contains_key(profile_key) {
            if self.profiles.len() >= MAX_PROFILES {
                return Err(AchievementError::TooManyProfiles);
            }
            self.profiles.insert(
                profile_key.to_owned(),
                ProfileAchievements {
                    display_name: if meta.display_name.is_empty() {
                        profile_key.to_owned()
                    } else {
                        meta.display_name.clone()
                    },
                    xuid: meta.xuid.clone(),
                    xuid_kind: meta.xuid_kind,
                    updated_at: now.to_owned(),
                    achievements: BTreeMap::new(),
                },
            );
        }
        let profile = self
            .profiles
            .get_mut(profile_key)
            .ok_or(AchievementError::TooManyProfiles)?;
        if !meta.display_name.is_empty() {
            profile.display_name = meta.display_name.clone();
        }
        if meta.xuid.is_some() {
            profile.xuid = meta.xuid.clone();
        }
        if meta.xuid_kind != XuidKind::None {
            profile.xuid_kind = meta.xuid_kind;
        }
        profile.updated_at = later(&profile.updated_at, now);

        for (id, percent) in deduplicated {
            match profile.achievements.get_mut(&id) {
                Some(achievement) => {
                    let previous = achievement.progress;
                    if percent > previous {
                        achievement.progress = percent;
                        if percent == 100 {
                            achievement.unlocked = true;
                            if achievement.unlocked_at.is_none() {
                                achievement.unlocked_at = Some(now.to_owned());
                            }
                            outcome.transitions.push(Transition::Unlocked {
                                profile: profile_key.to_owned(),
                                id: id.clone(),
                            });
                        } else {
                            outcome.transitions.push(Transition::ProgressRaised {
                                profile: profile_key.to_owned(),
                                id: id.clone(),
                                progress: percent,
                            });
                        }
                    } else if achievement.progress == 100 && achievement.unlocked_at.is_none() {
                        achievement.unlocked_at = Some(achievement.last_reported_at.clone());
                    }
                    achievement.unlocked = achievement.progress == 100;
                    achievement.last_reported_at = later(&achievement.last_reported_at, now);
                    add_source(&mut achievement.sources, source);
                }
                None => {
                    if profile.achievements.len() >= MAX_ACHIEVEMENTS_PER_PROFILE {
                        outcome.dropped += 1;
                        continue;
                    }
                    let unlocked = percent == 100;
                    profile.achievements.insert(
                        id.clone(),
                        Achievement {
                            id: id.clone(),
                            xbox_id: id.clone(),
                            name: None,
                            description: None,
                            progress: percent,
                            unlocked,
                            unlocked_at: unlocked.then(|| now.to_owned()),
                            first_seen_at: now.to_owned(),
                            last_reported_at: now.to_owned(),
                            sources: vec![source],
                        },
                    );
                    if unlocked {
                        outcome.transitions.push(Transition::Unlocked {
                            profile: profile_key.to_owned(),
                            id,
                        });
                    }
                }
            }
        }
        Ok(outcome)
    }
}

/// A state change produced by one merge.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Transition {
    Unlocked {
        profile: String,
        id: String,
    },
    ProgressRaised {
        profile: String,
        id: String,
        progress: u8,
    },
}

impl Transition {
    pub fn id(&self) -> &str {
        match self {
            Self::Unlocked { id, .. } | Self::ProgressRaised { id, .. } => id,
        }
    }

    pub fn is_unlock(&self) -> bool {
        matches!(self, Self::Unlocked { .. })
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MergeOutcome {
    pub transitions: Vec<Transition>,
    pub dropped: usize,
}

/// The result of a persisted merge.
#[derive(Debug)]
pub struct ApplyOutcome {
    pub merge: MergeOutcome,
    pub store: AchievementStore,
    pub persisted: bool,
}

/// What reading the store found.
#[derive(Debug)]
pub enum StoreLoad {
    Missing(AchievementStore),
    Loaded(AchievementStore),
    NewerSchema(AchievementStore),
    Corrupt {
        store: AchievementStore,
        quarantine: Option<PathBuf>,
        error: String,
    },
}

#[derive(Debug)]
pub enum AchievementError {
    Io(io::Error),
    Json(json::Error),
    ReadOnly,
    InvalidProfileKey(String),
    InvalidTimestamp(String),
    TooManyProfiles,
}

impl fmt::Display for AchievementError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(error) => write!(f, "achievement I/O error: {error}"),
            Self::Json(error) => write!(f, "invalid achievements JSON: {error}"),
            Self::ReadOnly => {
                f.write_str("achievements file is read-only (newer schema or not quarantinable)")
            }
            Self::InvalidProfileKey(key) => write!(f, "invalid profile key {key:?}"),
            Self::InvalidTimestamp(timestamp) => {
                write!(f, "invalid RFC 3339 UTC timestamp {timestamp:?}")
            }
            Self::TooManyProfiles => {
                write!(f, "achievement store already has {MAX_PROFILES} profiles")
            }
        }
    }
}

impl std::error::Error for AchievementError {}

impl From<io::Error> for AchievementError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

impl From<json::Error> for AchievementError {
    fn from(error: json::Error) -> Self {
        Self::Json(error)
    }
}

/// Canonicalize an achievement id.
///
/// All-digit ids lose leading zeros except one (`"0003"` becomes `"3"`).
/// Other ids must be printable `[A-Za-z0-9._-]`. The result is 1..=64 bytes.
pub fn canonicalize_id(raw: &str) -> Option<String> {
    if raw.is_empty() || raw.len() > MAX_ID_BYTES {
        return None;
    }
    if raw.bytes().all(|byte| byte.is_ascii_digit()) {
        let trimmed = raw.trim_start_matches('0');
        return Some(if trimmed.is_empty() {
            "0".to_owned()
        } else {
            trimmed.to_owned()
        });
    }
    if raw
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
    {
        return Some(raw.to_owned());
    }
    None
}

/// Normalize a profile key to `^[a-z0-9_-]{1,64}$`, or `default`.
pub fn profile_key(raw: &str) -> String {
    let mut key = String::new();
    for character in raw.trim().to_lowercase().chars() {
        if key.len() >= MAX_ID_BYTES {
            break;
        }
        if character.is_ascii_alphanumeric() || matches!(character, '-' | '_') {
            key.push(character);
        } else {
            key.push('-');
        }
    }
    if key.is_empty() {
        "default".to_owned()
    } else {
        key
    }
}

fn valid_profile_key(key: &str) -> bool {
    !key.is_empty()
        && key.len() <= MAX_ID_BYTES
        && key.bytes().all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || matches!(byte, b'-' | b'_')
        })
}

fn add_source(sources: &mut Vec<AchievementSource>, source: AchievementSource) {
    if !sources.contains(&source) && sources.len() < MAX_SOURCES_PER_ACHIEVEMENT {
        sources.push(source);
        sources.sort_unstable();
    }
}

fn later(current: &str, candidate: &str) -> String {
    if candidate > current {
        candidate.to_owned()
    } else {
        current.to_owned()
    }
}

fn optional_value(text: Option<&str>) -> Value {
    text.map_or(Value::Null, Value::string)
}

fn required_string(object: &BTreeMap<String, Value>, key: &str) -> Result<String, String> {
    object
        .get(key)
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| format!("missing string field {key}"))
}

fn bounded_string(
    object: &BTreeMap<String, Value>,
    key: &str,
    min: usize,
    max: usize,
) -> Result<String, String> {
    let text = required_string(object, key)?;
    if text.len() < min || text.len() > max {
        return Err(format!("{key} must be {min}..={max} bytes"));
    }
    Ok(text)
}

fn bounded_optional_string(
    object: &BTreeMap<String, Value>,
    key: &str,
    max: usize,
) -> Result<Option<String>, String> {
    match object.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => {
            let text = value
                .as_str()
                .ok_or_else(|| format!("{key} must be a string or null"))?;
            if text.len() > max {
                return Err(format!("{key} exceeds {max} bytes"));
            }
            Ok(Some(text.to_owned()))
        }
    }
}

fn required_timestamp<'a>(
    object: &'a BTreeMap<String, Value>,
    key: &str,
) -> Result<&'a str, String> {
    let text = object
        .get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| format!("missing timestamp {key}"))?;
    if time::parse_rfc3339(text).is_none() {
        return Err(format!("{key} is not an RFC 3339 UTC timestamp"));
    }
    Ok(text)
}

fn optional_timestamp(
    object: &BTreeMap<String, Value>,
    key: &str,
) -> Result<Option<String>, String> {
    match object.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(_) => Ok(Some(required_timestamp(object, key)?.to_owned())),
    }
}

/// Read the store without modifying the file.
pub fn load_store(
    path: &Path,
    game: &AchievementGame,
    now: &str,
) -> Result<StoreLoad, AchievementError> {
    let text = match paths::read_bounded_string(path, MAX_FILE_BYTES) {
        Ok(text) => text,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Ok(StoreLoad::Missing(AchievementStore::fresh(
                game.clone(),
                None,
            )));
        }
        Err(error) => return Err(AchievementError::Io(error)),
    };
    let parsed = json::parse_strict(&text, MAX_FILE_BYTES)
        .map_err(|error| error.to_string())
        .and_then(|value| AchievementStore::from_value(&value));
    match parsed {
        Ok(store) if store.schema_version > ACHIEVEMENTS_SCHEMA_VERSION => {
            Ok(StoreLoad::NewerSchema(store))
        }
        Ok(store) => Ok(StoreLoad::Loaded(store)),
        Err(error) => {
            let (quarantine, rename_error) = quarantine(path, now);
            let mut store = AchievementStore::fresh(game.clone(), None);
            if let Some(path) = &quarantine {
                store.recovery = Some(Recovery {
                    from: path
                        .file_name()
                        .map(|name| name.to_string_lossy().into_owned())
                        .unwrap_or_default(),
                    at: now.to_owned(),
                });
            } else {
                // The corrupt file cannot be moved aside: never overwrite it.
                store.read_only = true;
            }
            let error = match rename_error {
                Some(rename_error) => format!("{error}; quarantine failed: {rename_error}"),
                None => error,
            };
            Ok(StoreLoad::Corrupt {
                store,
                quarantine,
                error,
            })
        }
    }
}

fn quarantine(path: &Path, now: &str) -> (Option<PathBuf>, Option<String>) {
    let seconds = time::parse_rfc3339(now).unwrap_or(0);
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| ACHIEVEMENTS_FILE.to_owned());
    let mut candidate = path.with_file_name(format!("{name}.corrupt-{seconds}"));
    let mut suffix = 2;
    while candidate.exists() {
        candidate = path.with_file_name(format!("{name}.corrupt-{seconds}-{suffix}"));
        suffix += 1;
    }
    match fs::rename(path, &candidate) {
        Ok(()) => (Some(candidate), None),
        Err(error) => (None, Some(error.to_string())),
    }
}

impl AchievementStore {
    /// Save under the caller's lock with an atomic replacement.
    pub fn save(&self, path: &Path) -> Result<(), AchievementError> {
        if self.read_only {
            return Err(AchievementError::ReadOnly);
        }
        atomic::write_atomic(path, self.to_document().as_bytes())?;
        Ok(())
    }
}

/// Lock, re-read, merge and persist one report.
///
/// The lock is `<game_dir>/.locks/achievements.lock` with a 2 s timeout. A
/// report is never written without it. When a corrupt file cannot be
/// quarantined the merge still happens in memory and `persisted` is false; the
/// file is never overwritten.
pub fn apply_report(
    game_dir: &Path,
    game: &AchievementGame,
    profile_key: &str,
    meta: &ProfileMeta,
    entries: &[(String, u8)],
    source: AchievementSource,
    now: &str,
) -> Result<ApplyOutcome, AchievementError> {
    paths::create_private_dir(game_dir)?;
    let locks = game_dir.join(".locks");
    paths::create_private_dir(&locks)?;
    let _lock = FileLock::acquire(&locks.join("achievements.lock"), LOCK_TIMEOUT)?;
    let path = game_dir.join(ACHIEVEMENTS_FILE);
    let loaded = load_store(&path, game, now)?;
    let mut store = match loaded {
        StoreLoad::Missing(store) | StoreLoad::Loaded(store) => store,
        StoreLoad::NewerSchema(_) => return Err(AchievementError::ReadOnly),
        StoreLoad::Corrupt { store, .. } => store,
    };
    let merge = store.merge_report(profile_key, meta, entries, source, now)?;
    let persisted = !store.read_only;
    if persisted {
        store.save(&path)?;
    }
    Ok(ApplyOutcome {
        merge,
        store,
        persisted,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    const NOW: &str = "2026-12-21T18:04:11Z";
    const LATER: &str = "2026-12-21T18:05:00Z";
    const LATEST: &str = "2026-12-21T18:06:00Z";

    static SEQUENCE: AtomicU64 = AtomicU64::new(0);

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let sequence = SEQUENCE.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().canonicalize().unwrap().join(format!(
                "xenora-userdata-achievements-{tag}-{}-{nanos}-{sequence}",
                std::process::id()
            ));
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn game() -> AchievementGame {
        AchievementGame {
            identity: "Example Game VI".to_owned(),
            identity_source: IdentitySource::MicrosoftGameConfigDefaultDisplayName,
            directory: "Example-Game-VI".to_owned(),
            executable: "ExampleGameVI.exe".to_owned(),
            executable_sha256: Some("0".repeat(64)),
            service_configuration_id: Some("00000000-0000-0000-0000-000000000000".to_owned()),
        }
    }

    fn meta() -> ProfileMeta {
        ProfileMeta {
            display_name: "Player One".to_owned(),
            xuid: Some("2533274812345678".to_owned()),
            xuid_kind: XuidKind::ReportedByTitle,
        }
    }

    fn entry(id: u32, percent: u8) -> (String, u8) {
        (id.to_string(), percent)
    }

    fn store() -> AchievementStore {
        AchievementStore::fresh(game(), None)
    }

    #[test]
    fn canonical_ids_strip_leading_zeros_and_refuse_other_characters() {
        assert_eq!(canonicalize_id("0003").as_deref(), Some("3"));
        assert_eq!(canonicalize_id("0").as_deref(), Some("0"));
        assert_eq!(canonicalize_id("000").as_deref(), Some("0"));
        assert_eq!(canonicalize_id("A-1_b.2").as_deref(), Some("A-1_b.2"));
        for bad in ["", "a b", "é", "1/2", &"1".repeat(65)] {
            assert_eq!(canonicalize_id(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn profile_keys_are_normalized() {
        assert_eq!(profile_key("Player-One"), "player-one");
        assert_eq!(profile_key("  "), "default");
        assert_eq!(profile_key("a b/c"), "a-b-c");
        assert_eq!(profile_key("é").len(), 1);
        assert!(valid_profile_key(&profile_key("Player One")));
    }

    #[test]
    fn merge_is_monotonic_and_keeps_the_earliest_unlock() {
        let mut store = store();
        let first = store
            .merge_report(
                "player-one",
                &meta(),
                &[entry(3, 25)],
                AchievementSource::XboxLiveProgressUpdate,
                NOW,
            )
            .unwrap();
        assert!(first.transitions.is_empty());
        let raised = store
            .merge_report(
                "player-one",
                &meta(),
                &[entry(3, 50)],
                AchievementSource::XboxLiveProgressUpdate,
                LATER,
            )
            .unwrap();
        assert_eq!(
            raised.transitions,
            [Transition::ProgressRaised {
                profile: "player-one".to_owned(),
                id: "3".to_owned(),
                progress: 50
            }]
        );
        // A lower percentage is ignored.
        let lower = store
            .merge_report(
                "player-one",
                &meta(),
                &[entry(3, 40)],
                AchievementSource::XboxLiveProgressUpdate,
                LATEST,
            )
            .unwrap();
        assert!(lower.transitions.is_empty());
        let unlocked = store
            .merge_report(
                "player-one",
                &meta(),
                &[entry(3, 100)],
                AchievementSource::XboxLiveProgressUpdate,
                LATEST,
            )
            .unwrap();
        assert_eq!(unlocked.transitions.len(), 1);
        assert!(unlocked.transitions[0].is_unlock());
        let achievement = &store.profiles["player-one"].achievements["3"];
        assert_eq!(achievement.progress, 100);
        assert!(achievement.unlocked);
        assert_eq!(achievement.unlocked_at.as_deref(), Some(LATEST));
        assert_eq!(achievement.first_seen_at, NOW);
        assert_eq!(achievement.last_reported_at, LATEST);

        // A second 100 raises nothing and never moves unlocked_at.
        let duplicate = store
            .merge_report(
                "player-one",
                &meta(),
                &[entry(3, 100)],
                AchievementSource::XboxLiveProgressUpdate,
                "2026-12-21T18:07:00Z",
            )
            .unwrap();
        assert!(duplicate.transitions.is_empty());
        assert_eq!(
            store.profiles["player-one"].achievements["3"]
                .unlocked_at
                .as_deref(),
            Some(LATEST)
        );
    }

    #[test]
    fn out_of_order_and_duplicate_entries_keep_the_maximum() {
        let mut store = store();
        store
            .merge_report(
                "default",
                &ProfileMeta::default(),
                &[entry(7, 100), entry(7, 10), ("0007".to_owned(), 60)],
                AchievementSource::XboxLiveProgressUpdate,
                NOW,
            )
            .unwrap();
        let achievement = &store.profiles["default"].achievements["7"];
        assert_eq!(achievement.progress, 100);
        assert_eq!(achievement.unlocked_at.as_deref(), Some(NOW));
    }

    #[test]
    fn profiles_are_isolated_and_bounded() {
        let mut store = store();
        store
            .merge_report(
                "one",
                &meta(),
                &[entry(1, 10)],
                AchievementSource::XboxLiveProgressUpdate,
                NOW,
            )
            .unwrap();
        store
            .merge_report(
                "two",
                &meta(),
                &[entry(1, 20)],
                AchievementSource::XboxLiveProgressUpdate,
                NOW,
            )
            .unwrap();
        assert_eq!(store.profiles["one"].achievements["1"].progress, 10);
        assert_eq!(store.profiles["two"].achievements["1"].progress, 20);
        for index in 3..=MAX_PROFILES {
            store
                .merge_report(
                    &format!("p{index}"),
                    &meta(),
                    &[],
                    AchievementSource::XboxLiveProgressUpdate,
                    NOW,
                )
                .unwrap();
        }
        assert_eq!(store.profiles.len(), MAX_PROFILES);
        assert!(matches!(
            store.merge_report(
                "overflow",
                &meta(),
                &[],
                AchievementSource::XboxLiveProgressUpdate,
                NOW
            ),
            Err(AchievementError::TooManyProfiles)
        ));
    }

    #[test]
    fn reports_are_capped_at_sixty_four_entries() {
        let mut store = store();
        let entries: Vec<(String, u8)> = (0..100u32).map(|id| (format!("a{id:03}"), 10)).collect();
        let outcome = store
            .merge_report(
                "default",
                &ProfileMeta::default(),
                &entries,
                AchievementSource::XboxLiveProgressUpdate,
                NOW,
            )
            .unwrap();
        assert_eq!(
            store.profiles["default"].achievements.len(),
            MAX_REPORT_ENTRIES
        );
        assert_eq!(outcome.dropped, 100 - MAX_REPORT_ENTRIES);
    }

    #[test]
    fn document_round_trips_and_normalizes_the_unlocked_flag() {
        let mut store = store();
        store
            .merge_report(
                "player-one",
                &meta(),
                &[entry(3, 100), entry(4, 50)],
                AchievementSource::XboxLiveProgressUpdate,
                NOW,
            )
            .unwrap();
        let text = store.to_document();
        assert!(text.ends_with("}\n"));
        let value = json::parse_strict(&text, MAX_FILE_BYTES).unwrap();
        let mut object = value.as_object().unwrap().clone();
        let mut profiles = object["profiles"].as_object().unwrap().clone();
        let mut profile = profiles["player-one"].as_object().unwrap().clone();
        let mut achievements = profile["achievements"].as_array().unwrap().to_vec();
        // Corrupt only the boolean of the first achievement, keeping 100 %.
        let mut first = achievements[0].as_object().unwrap().clone();
        first.insert("unlocked".into(), Value::Bool(false));
        achievements[0] = Value::Object(first);
        profile.insert("achievements".into(), Value::Array(achievements));
        profiles.insert("player-one".into(), Value::Object(profile));
        object.insert("profiles".into(), Value::Object(profiles));
        let parsed = AchievementStore::from_value(&Value::Object(object)).unwrap();
        // The percentage wins even though the stored boolean said false.
        assert!(parsed.profiles["player-one"].achievements["3"].unlocked);
    }

    #[test]
    fn newer_schema_is_read_only() {
        let mut object = store().to_value().as_object().unwrap().clone();
        object.insert("schema_version".into(), Value::from_i64(2));
        object.insert("future_field".into(), Value::Bool(true));
        let mut parsed = AchievementStore::from_value(&Value::Object(object)).unwrap();
        assert!(parsed.read_only);
        assert!(matches!(
            parsed.merge_report(
                "default",
                &ProfileMeta::default(),
                &[],
                AchievementSource::Imported,
                NOW
            ),
            Err(AchievementError::ReadOnly)
        ));
    }

    #[test]
    fn corrupt_file_is_quarantined_and_not_overwritten() {
        let temp = TempDir::new("corrupt");
        let path = temp.0.join(ACHIEVEMENTS_FILE);
        fs::write(&path, b"{ this is not json").unwrap();
        let load = load_store(&path, &game(), NOW).unwrap();
        let StoreLoad::Corrupt {
            store,
            quarantine,
            error,
        } = load
        else {
            panic!("expected a corrupt load");
        };
        assert!(!error.is_empty());
        let quarantine = quarantine.unwrap();
        assert!(quarantine.exists());
        assert!(!path.exists());
        assert!(
            quarantine
                .file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("achievements.json.corrupt-")
        );
        assert_eq!(store.recovery.as_ref().unwrap().at, NOW);
        assert!(!store.read_only);
        store.save(&path).unwrap();
        let reloaded = load_store(&path, &game(), NOW).unwrap();
        assert!(matches!(reloaded, StoreLoad::Loaded(_)));
    }

    #[test]
    fn persisted_merge_serializes_concurrent_writers() {
        let temp = TempDir::new("concurrent");
        let game = game();
        let mut workers = Vec::new();
        for worker in 0..2u32 {
            let directory = temp.0.clone();
            let game = game.clone();
            workers.push(std::thread::spawn(move || {
                for step in 1..=50u8 {
                    let percent = if worker == 0 {
                        step
                    } else {
                        step.saturating_mul(2).min(100)
                    };
                    apply_report(
                        &directory,
                        &game,
                        "default",
                        &ProfileMeta::default(),
                        &[entry(9, percent)],
                        AchievementSource::XboxLiveProgressUpdate,
                        NOW,
                    )
                    .unwrap();
                }
            }));
        }
        for worker in workers {
            worker.join().unwrap();
        }
        let load = load_store(&temp.0.join(ACHIEVEMENTS_FILE), &game, NOW).unwrap();
        let StoreLoad::Loaded(store) = load else {
            panic!("expected a loaded store");
        };
        assert_eq!(store.profiles["default"].achievements["9"].progress, 100);
        assert_eq!(
            store.profiles["default"].achievements["9"]
                .unlocked_at
                .as_deref(),
            Some(NOW)
        );
    }

    #[test]
    fn malformed_records_are_rejected() {
        let good = store().to_value();
        for mutate in [
            |object: &mut BTreeMap<String, Value>| {
                object.remove("schema_version");
            },
            |object: &mut BTreeMap<String, Value>| {
                object.insert(
                    "profiles".into(),
                    Value::object([("Bad Key", Value::Object(BTreeMap::new()))]),
                );
            },
            |object: &mut BTreeMap<String, Value>| {
                object.insert("profiles".into(), Value::string("not an object"));
            },
        ] {
            let mut object = good.as_object().unwrap().clone();
            mutate(&mut object);
            assert!(AchievementStore::from_value(&Value::Object(object)).is_err());
        }
    }
}
