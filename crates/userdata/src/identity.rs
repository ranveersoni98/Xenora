// SPDX-License-Identifier: GPL-3.0-or-later

//! Game identity and the per-game directory.
//!
//! The directory is derived from the game's own metadata, never from the
//! folder that happens to contain the executable:
//!
//! 1. an explicit override (`--game-name`, `XENORA_GAME_NAME`, global config);
//! 2. `MicrosoftGame.config`: the matched executable's `OverrideDisplayName`,
//!    then `ShellVisuals DefaultDisplayName`, then `Identity Name`;
//! 3. the PE version resource's `ProductName`;
//! 4. the PE version resource's `FileDescription`;
//! 5. the literal `Unknown Game`.
//!
//! The chosen name is sanitized to one path component and resolved to a
//! directory under an exclusive lock. A `game.json` record inside the
//! directory carries the identity, its source, aliases and observed
//! executables, so a directory is never stolen from another title.

use std::collections::BTreeMap;
use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::json::{self, Value};
use crate::lock::FileLock;
use crate::paths;
use crate::sha256;

pub const FALLBACK_IDENTITY: &str = "Unknown Game";
pub const MAX_DIRECTORY_BYTES: usize = 64;
pub const MAX_IDENTITY_BYTES: usize = 256;
pub const MAX_ALIASES: usize = 16;
pub const MAX_EXECUTABLES: usize = 16;
pub const GAME_RECORD_FILE: &str = "game.json";
pub const GAME_RECORD_SCHEMA_VERSION: u32 = 2;
pub const GAME_RECORD_V1_SCHEMA_VERSION: u32 = 1;
pub const MAX_DLC: usize = 64;
pub const GAME_DIRECTORIES_LOCK: &str = ".game-directories.lock";
pub const MAX_GAME_RECORD_BYTES: usize = 64 * 1024;
pub const MAX_MICROSOFT_GAME_CONFIG_BYTES: usize = 256 * 1024;
const MAX_XML_ELEMENTS: usize = 256;
const XML_SPACE: [char; 4] = [' ', '\t', '\r', '\n'];
const LOCK_TIMEOUT: Duration = Duration::from_secs(2);

/// Where the identity string came from, stored verbatim in `game.json` and
/// `achievements.json`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum IdentitySource {
    CliOverride,
    GlobalConfig,
    MicrosoftGameConfigOverrideDisplayName,
    MicrosoftGameConfigDefaultDisplayName,
    MicrosoftGameConfigIdentity,
    PeProductName,
    PeFileDescription,
    Fallback,
}

impl IdentitySource {
    pub const ALL: [Self; 8] = [
        Self::CliOverride,
        Self::GlobalConfig,
        Self::MicrosoftGameConfigOverrideDisplayName,
        Self::MicrosoftGameConfigDefaultDisplayName,
        Self::MicrosoftGameConfigIdentity,
        Self::PeProductName,
        Self::PeFileDescription,
        Self::Fallback,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::CliOverride => "cli_override",
            Self::GlobalConfig => "global_config",
            Self::MicrosoftGameConfigOverrideDisplayName => {
                "microsoft_game_config.override_display_name"
            }
            Self::MicrosoftGameConfigDefaultDisplayName => {
                "microsoft_game_config.default_display_name"
            }
            Self::MicrosoftGameConfigIdentity => "microsoft_game_config.identity",
            Self::PeProductName => "pe_product_name",
            Self::PeFileDescription => "pe_file_description",
            Self::Fallback => "fallback",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|source| source.as_str() == text)
    }
}

impl fmt::Display for IdentitySource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A chosen identity and where it came from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GameIdentity {
    pub identity: String,
    pub source: IdentitySource,
}

impl GameIdentity {
    /// The sanitized directory component for this identity.
    pub fn directory(&self) -> String {
        sanitize_identity(&self.identity)
    }
}

/// Metadata read from the game's own `MicrosoftGame.config`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MicrosoftGameConfig {
    pub executable_override_display_name: Option<String>,
    pub default_display_name: Option<String>,
    pub identity_name: Option<String>,
}

/// Product metadata from `MicrosoftGame.Config` and the package manifest.
///
/// Fields the title's files do not provide stay `None`; nothing is guessed.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PackageMetadata {
    pub display_name: Option<String>,
    pub publisher: Option<String>,
    pub version: Option<String>,
    pub title_id: Option<String>,
    pub product_id: Option<String>,
    pub msa_app_id: Option<String>,
    pub logo: Option<String>,
}

/// Everything identity resolution may consult.
#[derive(Debug, Clone, Default)]
pub struct IdentityInputs<'a> {
    /// The winning explicit name and the layer that supplied it.
    pub explicit_override: Option<(&'a str, IdentitySource)>,
    pub microsoft_game_config: Option<&'a MicrosoftGameConfig>,
    pub pe_product_name: Option<&'a str>,
    pub pe_file_description: Option<&'a str>,
}

/// Apply the documented identity order.
pub fn resolve_identity(inputs: &IdentityInputs<'_>) -> GameIdentity {
    if let Some((name, source)) = inputs.explicit_override
        && let Some(name) = non_empty(name)
    {
        return GameIdentity {
            identity: name.to_owned(),
            source,
        };
    }
    if let Some(config) = inputs.microsoft_game_config {
        for (name, source) in [
            (
                config.executable_override_display_name.as_deref(),
                IdentitySource::MicrosoftGameConfigOverrideDisplayName,
            ),
            (
                config.default_display_name.as_deref(),
                IdentitySource::MicrosoftGameConfigDefaultDisplayName,
            ),
            (
                config.identity_name.as_deref(),
                IdentitySource::MicrosoftGameConfigIdentity,
            ),
        ] {
            if let Some(name) = name.and_then(non_empty) {
                return GameIdentity {
                    identity: name.to_owned(),
                    source,
                };
            }
        }
    }
    for (name, source) in [
        (inputs.pe_product_name, IdentitySource::PeProductName),
        (
            inputs.pe_file_description,
            IdentitySource::PeFileDescription,
        ),
    ] {
        if let Some(name) = name.and_then(non_empty) {
            return GameIdentity {
                identity: name.to_owned(),
                source,
            };
        }
    }
    GameIdentity {
        identity: FALLBACK_IDENTITY.to_owned(),
        source: IdentitySource::Fallback,
    }
}

fn non_empty(text: &str) -> Option<&str> {
    let trimmed = text.trim();
    (!trimmed.is_empty()).then_some(trimmed)
}

/// Sanitize an identity into one directory component.
///
/// Alphanumerics, `-`, `_` and `.` are kept, whitespace and every other
/// character become `-`, runs of `-` collapse, leading/trailing `-` and `.` are
/// trimmed, and the result is truncated to 64 UTF-8 bytes on a character
/// boundary. An empty result becomes `Unknown Game`.
pub fn sanitize_identity(identity: &str) -> String {
    let mut mapped = String::with_capacity(identity.len());
    let mut previous_dash = false;
    for character in identity.trim().chars() {
        if character.is_alphanumeric() || matches!(character, '-' | '_' | '.') {
            mapped.push(character);
            previous_dash = false;
        } else if !previous_dash {
            mapped.push('-');
            previous_dash = true;
        }
    }
    let trimmed = mapped.trim_matches(|character| matches!(character, '-' | '.'));
    if trimmed.is_empty() || trimmed == "." || trimmed == ".." {
        return FALLBACK_IDENTITY.to_owned();
    }
    let mut truncated = String::new();
    for character in trimmed.chars() {
        if truncated.len() + character.len_utf8() > MAX_DIRECTORY_BYTES {
            break;
        }
        truncated.push(character);
    }
    let truncated = truncated.trim_end_matches(['-', '.']);
    if truncated.is_empty() {
        FALLBACK_IDENTITY.to_owned()
    } else {
        truncated.to_owned()
    }
}

/// A failure while deriving or recording an identity.
#[derive(Debug)]
pub enum IdentityError {
    Io(io::Error),
    Json(json::Error),
    InvalidGameRecord(String),
    InvalidMicrosoftGameConfig(&'static str),
    DirectoryCollision(String),
    /// An existing directory holds a `game.json` that cannot be understood
    /// (corrupt, unreadable, or written by a newer schema). Resolution stops
    /// instead of creating a second directory or overwriting the record.
    AmbiguousGameRecord {
        identity: String,
        path: PathBuf,
        reason: String,
    },
}

impl fmt::Display for IdentityError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(error) => write!(f, "user-data I/O error: {error}"),
            Self::Json(error) => write!(f, "invalid game.json: {error}"),
            Self::InvalidGameRecord(reason) => write!(f, "invalid game.json: {reason}"),
            Self::InvalidMicrosoftGameConfig(reason) => {
                write!(f, "invalid MicrosoftGame.config: {reason}")
            }
            Self::DirectoryCollision(name) => {
                write!(f, "every game directory candidate for {name:?} is occupied")
            }
            Self::AmbiguousGameRecord {
                identity,
                path,
                reason,
            } => write!(
                f,
                "cannot resolve {identity:?}: the existing game record at {} is unusable ({reason}); it was left untouched. Repair or remove it, or pass a different --game-name",
                path.display()
            ),
        }
    }
}

impl std::error::Error for IdentityError {}

impl From<io::Error> for IdentityError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

impl From<json::Error> for IdentityError {
    fn from(error: json::Error) -> Self {
        Self::Json(error)
    }
}

/// Parse the bounded XML subset of `MicrosoftGame.config` that carries display
/// metadata.
///
/// DTDs, entities, namespaces, processing instructions and CDATA are refused,
/// matching the subset already accepted by the CLI's manifest parser. When
/// `executable` is supplied, only that executable's `OverrideDisplayName` is
/// considered, matched case-insensitively.
pub fn parse_microsoft_game_config(
    xml: &str,
    executable: Option<&str>,
) -> Result<MicrosoftGameConfig, IdentityError> {
    use IdentityError::InvalidMicrosoftGameConfig as Invalid;
    let mut tail = xml_body(xml)?;
    let mut config = MicrosoftGameConfig::default();
    let mut matched_override: Option<Option<String>> = None;
    let mut elements = 0;
    while let Some(lt) = tail.find('<') {
        let text = &tail[..lt];
        if text.contains('&') {
            return Err(Invalid("entities are unsupported"));
        }
        tail = &tail[lt..];
        if let Some(comment) = tail.strip_prefix("<!--") {
            let (_, rest) = comment
                .split_once("-->")
                .ok_or(Invalid("unterminated comment"))?;
            tail = rest;
            continue;
        }
        if tail.starts_with("<!") || tail.starts_with("<?") {
            return Err(Invalid("unsupported XML construct"));
        }
        if let Some(closing) = tail.strip_prefix("</") {
            let (_, rest) = closing
                .split_once('>')
                .ok_or(Invalid("unterminated end tag"))?;
            tail = rest;
            continue;
        }
        tail = tail.strip_prefix('<').ok_or(Invalid("expected element"))?;
        let name_end = tail
            .find(|character: char| character.is_whitespace() || matches!(character, '>' | '/'))
            .ok_or(Invalid("unterminated start tag"))?;
        let name = &tail[..name_end];
        tail = &tail[name_end..];
        let (attributes, rest) = parse_attributes(tail)?;
        tail = rest;
        elements += 1;
        if elements > MAX_XML_ELEMENTS {
            return Err(Invalid("too many elements"));
        }
        match name {
            "Executable" => {
                let is_selected = executable.is_some_and(|wanted| {
                    attributes
                        .get("Name")
                        .is_some_and(|declared| declared.eq_ignore_ascii_case(wanted))
                });
                if is_selected {
                    if matched_override.is_some() {
                        return Err(Invalid("selected executable declared twice"));
                    }
                    matched_override = Some(
                        attributes
                            .get("OverrideDisplayName")
                            .map(|value| (*value).to_owned()),
                    );
                }
            }
            "ShellVisuals" if config.default_display_name.is_none() => {
                config.default_display_name = attributes
                    .get("DefaultDisplayName")
                    .map(|value| (*value).to_owned());
            }
            "Identity" if config.identity_name.is_none() => {
                config.identity_name = attributes.get("Name").map(|value| (*value).to_owned());
            }
            _ => {}
        }
    }
    config.executable_override_display_name = matched_override.flatten();
    Ok(config)
}

/// Read product metadata from the title's `MicrosoftGame.Config`.
///
/// Only the bounded XML subset already accepted for identity is read. Missing
/// elements stay `None`.
pub fn parse_package_metadata(xml: &str) -> Result<PackageMetadata, IdentityError> {
    let body = xml_body(xml)?;
    if body.contains("<!DOCTYPE") || body.contains("<?") {
        return Err(IdentityError::InvalidMicrosoftGameConfig(
            "unsupported XML construct",
        ));
    }
    let identity = element_attributes(body, "Identity")?.unwrap_or_default();
    let shell = element_attributes(body, "ShellVisuals")?.unwrap_or_default();
    let attribute =
        |map: &BTreeMap<&str, &str>, key: &str| map.get(key).map(|value| (*value).to_owned());
    Ok(PackageMetadata {
        display_name: attribute(&shell, "DefaultDisplayName"),
        publisher: attribute(&shell, "PublisherDisplayName")
            .or_else(|| attribute(&identity, "Publisher")),
        version: attribute(&identity, "Version"),
        title_id: element_text(body, "TitleId")?.map(str::to_owned),
        product_id: element_text(body, "StoreId")?.map(str::to_owned),
        msa_app_id: element_text(body, "MSAAppId")?.map(str::to_owned),
        logo: attribute(&shell, "Square480x480Logo")
            .or_else(|| attribute(&shell, "Square150x150Logo")),
    })
}

fn xml_body(xml: &str) -> Result<&str, IdentityError> {
    use IdentityError::InvalidMicrosoftGameConfig as Invalid;
    if xml.is_empty() || xml.len() > MAX_MICROSOFT_GAME_CONFIG_BYTES {
        return Err(Invalid("invalid size"));
    }
    if xml.chars().any(|character| {
        (character < ' ' && !XML_SPACE.contains(&character))
            || matches!(character, '\u{fffe}' | '\u{ffff}')
    }) {
        return Err(Invalid("control character"));
    }
    let tail = xml.strip_prefix('\u{feff}').unwrap_or(xml);
    if let Some(rest) = tail.strip_prefix("<?xml") {
        let end = rest.find("?>").ok_or(Invalid("unterminated declaration"))?;
        return Ok(&rest[end + 2..]);
    }
    Ok(tail)
}

fn element_attributes<'a>(
    body: &'a str,
    element: &str,
) -> Result<Option<BTreeMap<&'a str, &'a str>>, IdentityError> {
    let needle = format!("<{element}");
    let mut search = 0;
    while let Some(found) = body[search..].find(&needle) {
        let start = search + found;
        let after = &body[start + needle.len()..];
        if after.starts_with(|character: char| {
            character.is_whitespace() || matches!(character, '>' | '/')
        }) {
            let (attributes, _) = parse_attributes(after)?;
            return Ok(Some(attributes));
        }
        search = start + needle.len();
    }
    Ok(None)
}

fn element_text<'a>(body: &'a str, element: &str) -> Result<Option<&'a str>, IdentityError> {
    use IdentityError::InvalidMicrosoftGameConfig as Invalid;
    let open = format!("<{element}>");
    let close = format!("</{element}>");
    let Some(start) = body.find(&open) else {
        return Ok(None);
    };
    let content_start = start + open.len();
    let end = body[content_start..]
        .find(&close)
        .map(|offset| content_start + offset)
        .ok_or(Invalid("unterminated element"))?;
    let text = body[content_start..end].trim();
    if text.contains(['<', '&']) {
        return Err(Invalid("unsupported element content"));
    }
    if text.len() > 256 {
        return Err(Invalid("element text too long"));
    }
    Ok((!text.is_empty()).then_some(text))
}

fn parse_attributes(mut tail: &str) -> Result<(BTreeMap<&str, &str>, &str), IdentityError> {
    use IdentityError::InvalidMicrosoftGameConfig as Invalid;
    let mut attributes = BTreeMap::new();
    loop {
        tail = tail.trim_start_matches(XML_SPACE);
        if let Some(rest) = tail.strip_prefix("/>") {
            return Ok((attributes, rest));
        }
        if let Some(rest) = tail.strip_prefix('>') {
            return Ok((attributes, rest));
        }
        let key_end = tail
            .find(|character: char| {
                character.is_whitespace() || matches!(character, '=' | '>' | '/')
            })
            .ok_or(Invalid("unterminated attribute"))?;
        let key = &tail[..key_end];
        if key.is_empty() {
            return Err(Invalid("empty attribute name"));
        }
        tail = tail[key_end..].trim_start_matches(XML_SPACE);
        tail = tail
            .strip_prefix('=')
            .ok_or(Invalid("attribute without '='"))?
            .trim_start_matches(XML_SPACE);
        let quote = match tail.chars().next() {
            Some(quote @ ('\'' | '"')) => quote,
            _ => return Err(Invalid("attribute value must be quoted")),
        };
        let (value, rest) = tail[1..]
            .split_once(quote)
            .ok_or(Invalid("unterminated attribute value"))?;
        if value.contains(['<', '&']) {
            return Err(Invalid("unsupported character in attribute value"));
        }
        if key == "xmlns" || attributes.insert(key, value).is_some() {
            return Err(Invalid("duplicate or namespaced attribute"));
        }
        tail = rest;
    }
}

/// The contents of `<game>/game.json`.
///
/// This is identity and product metadata for the directory. It travels with
/// the directory when it is copied to another machine. Mutable run statistics
/// live in `state.json` instead (see [`crate::state`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GameRecord {
    pub schema_version: u32,
    pub identity: String,
    pub identity_source: IdentitySource,
    pub aliases: Vec<String>,
    pub created_at: String,
    pub last_seen_at: String,
    pub display_name: Option<String>,
    pub publisher: Option<String>,
    pub version: Option<String>,
    pub title_id: Option<String>,
    pub product_id: Option<String>,
    pub content_id: Option<String>,
    pub service_configuration_id: Option<String>,
    pub cover_art: Option<CoverArt>,
    pub executables: Vec<ExecutableRecord>,
    pub dlc: Vec<DlcRecord>,
}

/// One executable observed in the game directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExecutableRecord {
    pub name: String,
    pub sha256: Option<String>,
    pub size: Option<u64>,
    /// The PE COFF `TimeDateStamp`, informational only.
    pub pe_timestamp: Option<u32>,
}

impl ExecutableRecord {
    pub fn named(name: &str) -> Self {
        Self {
            name: name.to_owned(),
            sha256: None,
            size: None,
            pe_timestamp: None,
        }
    }

    fn to_value(&self) -> Value {
        Value::object([
            ("name", Value::string(&self.name)),
            ("sha256", optional_value(self.sha256.as_deref())),
            (
                "size",
                self.size
                    .map(|size| {
                        Value::Number(json::Number::from_i64(
                            i64::try_from(size).unwrap_or(i64::MAX),
                        ))
                    })
                    .unwrap_or(Value::Null),
            ),
            (
                "pe_timestamp",
                self.pe_timestamp
                    .map(|stamp| Value::from_i64(i64::from(stamp)))
                    .unwrap_or(Value::Null),
            ),
        ])
    }

    fn from_value(value: &Value) -> Result<Self, IdentityError> {
        match value {
            Value::String(name) => {
                let name = name.clone();
                check_executable_name(&name)?;
                Ok(Self::named(&name))
            }
            Value::Object(object) => {
                let name = string_field(object, "name")?;
                check_executable_name(&name)?;
                let sha256 = optional_string_field(object, "sha256")?;
                if let Some(digest) = &sha256
                    && (digest.len() != 64
                        || !digest
                            .bytes()
                            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)))
                {
                    return Err(IdentityError::InvalidGameRecord(
                        "executable sha256 must be 64 lowercase hex".into(),
                    ));
                }
                let size = optional_integer(object, "size")?
                    .map(|value| {
                        u64::try_from(value).map_err(|_| {
                            IdentityError::InvalidGameRecord("executable size out of range".into())
                        })
                    })
                    .transpose()?;
                let pe_timestamp = optional_integer(object, "pe_timestamp")?
                    .map(|value| {
                        u32::try_from(value).map_err(|_| {
                            IdentityError::InvalidGameRecord(
                                "executable pe_timestamp out of range".into(),
                            )
                        })
                    })
                    .transpose()?;
                Ok(Self {
                    name,
                    sha256,
                    size,
                    pe_timestamp,
                })
            }
            _ => Err(IdentityError::InvalidGameRecord(
                "executables must be names or objects".into(),
            )),
        }
    }
}

fn check_executable_name(name: &str) -> Result<(), IdentityError> {
    if name.is_empty() || name.len() > 255 {
        return Err(IdentityError::InvalidGameRecord(
            "executable name out of bounds".into(),
        ));
    }
    Ok(())
}

/// A downloadable-content entry, when package metadata names one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DlcRecord {
    pub id: String,
    pub name: Option<String>,
    pub path: Option<String>,
}

impl DlcRecord {
    fn to_value(&self) -> Value {
        Value::object([
            ("id", Value::string(&self.id)),
            ("name", optional_value(self.name.as_deref())),
            ("path", optional_value(self.path.as_deref())),
        ])
    }

    fn from_value(value: &Value) -> Result<Self, IdentityError> {
        let object = value.as_object().ok_or_else(|| {
            IdentityError::InvalidGameRecord("dlc entries must be objects".into())
        })?;
        let id = string_field(object, "id")?;
        if id.is_empty() || id.len() > 256 {
            return Err(IdentityError::InvalidGameRecord(
                "dlc id out of bounds".into(),
            ));
        }
        let name = bounded_optional(object, "name", 512)?;
        let path = bounded_optional(object, "path", 4_096)?;
        Ok(Self { id, name, path })
    }
}

/// Cover art for the title.
///
/// `path` is relative to the game directory and set only when the image was
/// actually copied there. Otherwise `source_path` names where it was found and
/// `resolved` is false.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CoverArt {
    pub source_path: Option<String>,
    pub path: Option<String>,
    pub resolved: bool,
}

impl CoverArt {
    pub fn unresolved(source_path: &str) -> Self {
        Self {
            source_path: Some(source_path.to_owned()),
            path: None,
            resolved: false,
        }
    }

    pub fn resolved(path: &str, source_path: Option<&str>) -> Self {
        Self {
            source_path: source_path.map(str::to_owned),
            path: Some(path.to_owned()),
            resolved: true,
        }
    }

    fn to_value(&self) -> Value {
        Value::object([
            ("source_path", optional_value(self.source_path.as_deref())),
            ("path", optional_value(self.path.as_deref())),
            ("resolved", Value::Bool(self.resolved)),
        ])
    }

    fn from_value(value: &Value) -> Result<Self, IdentityError> {
        let object = value.as_object().ok_or_else(|| {
            IdentityError::InvalidGameRecord("cover_art must be an object".into())
        })?;
        let source_path = bounded_optional(object, "source_path", 4_096)?;
        let path = bounded_optional(object, "path", 4_096)?;
        let resolved = object
            .get("resolved")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if resolved && path.is_none() {
            return Err(IdentityError::InvalidGameRecord(
                "resolved cover art needs a path".into(),
            ));
        }
        Ok(Self {
            source_path,
            path,
            resolved,
        })
    }
}

/// Product metadata from the title's own configuration or package files.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GameMetadata {
    pub display_name: Option<String>,
    pub publisher: Option<String>,
    pub version: Option<String>,
    pub title_id: Option<String>,
    pub product_id: Option<String>,
    pub content_id: Option<String>,
    pub service_configuration_id: Option<String>,
    pub cover_art: Option<CoverArt>,
    pub dlc: Vec<DlcRecord>,
}

impl GameRecord {
    pub fn new(
        identity: &str,
        source: IdentitySource,
        executable: Option<&str>,
        now: &str,
    ) -> Self {
        let mut record = Self {
            schema_version: GAME_RECORD_SCHEMA_VERSION,
            identity: identity.to_owned(),
            identity_source: source,
            aliases: Vec::new(),
            created_at: now.to_owned(),
            last_seen_at: now.to_owned(),
            display_name: None,
            publisher: None,
            version: None,
            title_id: None,
            product_id: None,
            content_id: None,
            service_configuration_id: None,
            cover_art: None,
            executables: Vec::new(),
            dlc: Vec::new(),
        };
        if let Some(executable) = executable {
            record.add_executable(executable);
        }
        record
    }

    pub fn matches_identity(&self, identity: &str) -> bool {
        self.identity.eq_ignore_ascii_case(identity)
            || self
                .aliases
                .iter()
                .any(|alias| alias.eq_ignore_ascii_case(identity))
    }

    pub fn add_alias(&mut self, identity: &str) {
        if !self.matches_identity(identity) {
            while self.aliases.len() >= MAX_ALIASES {
                self.aliases.remove(0);
            }
            self.aliases.push(identity.to_owned());
        }
    }

    pub fn add_executable(&mut self, executable: &str) {
        self.add_executable_record(ExecutableRecord::named(executable));
    }

    pub fn add_executable_record(&mut self, executable: ExecutableRecord) {
        if let Some(known) = self
            .executables
            .iter_mut()
            .find(|known| known.name.eq_ignore_ascii_case(&executable.name))
        {
            *known = executable;
            return;
        }
        while self.executables.len() >= MAX_EXECUTABLES {
            self.executables.remove(0);
        }
        self.executables.push(executable);
    }

    pub fn add_dlc(&mut self, dlc: DlcRecord) {
        if let Some(known) = self
            .dlc
            .iter_mut()
            .find(|known| known.id.eq_ignore_ascii_case(&dlc.id))
        {
            *known = dlc;
            return;
        }
        while self.dlc.len() >= MAX_DLC {
            self.dlc.remove(0);
        }
        self.dlc.push(dlc);
    }

    /// Apply product metadata, keeping any field the source did not supply.
    pub fn apply_metadata(&mut self, metadata: &GameMetadata) {
        assign(&mut self.display_name, &metadata.display_name);
        assign(&mut self.publisher, &metadata.publisher);
        assign(&mut self.version, &metadata.version);
        assign(&mut self.title_id, &metadata.title_id);
        assign(&mut self.product_id, &metadata.product_id);
        assign(&mut self.content_id, &metadata.content_id);
        assign(
            &mut self.service_configuration_id,
            &metadata.service_configuration_id,
        );
        if metadata.cover_art.is_some() {
            self.cover_art.clone_from(&metadata.cover_art);
        }
        for dlc in &metadata.dlc {
            self.add_dlc(dlc.clone());
        }
    }

    pub fn to_value(&self) -> Value {
        Value::object([
            (
                "schema_version",
                Value::from_i64(i64::from(self.schema_version)),
            ),
            ("identity", Value::string(&self.identity)),
            (
                "identity_source",
                Value::string(self.identity_source.as_str()),
            ),
            (
                "aliases",
                Value::Array(
                    self.aliases
                        .iter()
                        .map(|alias| Value::string(alias))
                        .collect(),
                ),
            ),
            ("created_at", Value::string(&self.created_at)),
            ("last_seen_at", Value::string(&self.last_seen_at)),
            ("display_name", optional_value(self.display_name.as_deref())),
            ("publisher", optional_value(self.publisher.as_deref())),
            ("version", optional_value(self.version.as_deref())),
            ("title_id", optional_value(self.title_id.as_deref())),
            ("product_id", optional_value(self.product_id.as_deref())),
            ("content_id", optional_value(self.content_id.as_deref())),
            (
                "service_configuration_id",
                optional_value(self.service_configuration_id.as_deref()),
            ),
            (
                "cover_art",
                self.cover_art
                    .as_ref()
                    .map_or(Value::Null, CoverArt::to_value),
            ),
            (
                "executables",
                Value::Array(
                    self.executables
                        .iter()
                        .map(ExecutableRecord::to_value)
                        .collect(),
                ),
            ),
            (
                "dlc",
                Value::Array(self.dlc.iter().map(DlcRecord::to_value).collect()),
            ),
        ])
    }

    /// Read a version 1 or 2 record.
    ///
    /// A version 1 record is migrated in memory: new fields get their empty
    /// value and `schema_version` becomes 2, so the next write upgrades the
    /// file. A version newer than 2 is refused, which makes the directory
    /// count as occupied and never overwritten.
    pub fn from_value(value: &Value) -> Result<Self, IdentityError> {
        let object = value
            .as_object()
            .ok_or_else(|| IdentityError::InvalidGameRecord("expected an object".into()))?;
        let stored_version = object
            .get("schema_version")
            .and_then(Value::as_i64)
            .and_then(|value| u32::try_from(value).ok())
            .ok_or_else(|| IdentityError::InvalidGameRecord("missing schema_version".into()))?;
        if !(GAME_RECORD_V1_SCHEMA_VERSION..=GAME_RECORD_SCHEMA_VERSION).contains(&stored_version) {
            return Err(IdentityError::InvalidGameRecord(format!(
                "unsupported schema_version {stored_version}"
            )));
        }
        let identity = string_field(object, "identity")?;
        if identity.is_empty() || identity.len() > MAX_IDENTITY_BYTES {
            return Err(IdentityError::InvalidGameRecord(
                "identity out of bounds".into(),
            ));
        }
        let identity_source = IdentitySource::parse(&string_field(object, "identity_source")?)
            .ok_or_else(|| IdentityError::InvalidGameRecord("unknown identity_source".into()))?;
        let aliases = string_array(object, "aliases")?;
        if aliases.len() > MAX_ALIASES {
            return Err(IdentityError::InvalidGameRecord("too many aliases".into()));
        }
        let executables = object
            .get("executables")
            .and_then(Value::as_array)
            .ok_or_else(|| IdentityError::InvalidGameRecord("missing array executables".into()))?
            .iter()
            .map(ExecutableRecord::from_value)
            .collect::<Result<Vec<_>, _>>()?;
        if executables.len() > MAX_EXECUTABLES {
            return Err(IdentityError::InvalidGameRecord(
                "too many executables".into(),
            ));
        }
        let dlc = match object.get("dlc") {
            None | Some(Value::Null) => Vec::new(),
            Some(value) => value
                .as_array()
                .ok_or_else(|| IdentityError::InvalidGameRecord("dlc must be an array".into()))?
                .iter()
                .map(DlcRecord::from_value)
                .collect::<Result<Vec<_>, _>>()?,
        };
        if dlc.len() > MAX_DLC {
            return Err(IdentityError::InvalidGameRecord(
                "too many dlc entries".into(),
            ));
        }
        let cover_art = match object.get("cover_art") {
            None | Some(Value::Null) => None,
            Some(value) => Some(CoverArt::from_value(value)?),
        };
        Ok(Self {
            // Migrated on read; the next write persists version 2.
            schema_version: GAME_RECORD_SCHEMA_VERSION,
            identity,
            identity_source,
            aliases,
            created_at: string_field(object, "created_at")?,
            last_seen_at: string_field(object, "last_seen_at")?,
            display_name: bounded_optional(object, "display_name", 256)?,
            publisher: bounded_optional(object, "publisher", 256)?,
            version: bounded_optional(object, "version", 64)?,
            title_id: bounded_optional(object, "title_id", 64)?,
            product_id: bounded_optional(object, "product_id", 256)?,
            content_id: bounded_optional(object, "content_id", 256)?,
            service_configuration_id: bounded_optional(object, "service_configuration_id", 128)?,
            cover_art,
            executables,
            dlc,
        })
    }
}

fn assign(slot: &mut Option<String>, candidate: &Option<String>) {
    if let Some(value) = candidate {
        *slot = Some(value.clone());
    }
}

fn optional_value(text: Option<&str>) -> Value {
    text.map_or(Value::Null, Value::string)
}

fn string_field(object: &BTreeMap<String, Value>, key: &str) -> Result<String, IdentityError> {
    object
        .get(key)
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| IdentityError::InvalidGameRecord(format!("missing string {key}")))
}

fn bounded_optional(
    object: &BTreeMap<String, Value>,
    key: &str,
    max: usize,
) -> Result<Option<String>, IdentityError> {
    let Some(text) = optional_string_field(object, key)? else {
        return Ok(None);
    };
    if text.len() > max {
        return Err(IdentityError::InvalidGameRecord(format!(
            "{key} exceeds {max} bytes"
        )));
    }
    Ok(Some(text))
}

fn optional_string_field(
    object: &BTreeMap<String, Value>,
    key: &str,
) -> Result<Option<String>, IdentityError> {
    match object.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => value
            .as_str()
            .map(|text| Some(text.to_owned()))
            .ok_or_else(|| {
                IdentityError::InvalidGameRecord(format!("{key} must be a string or null"))
            }),
    }
}

fn optional_integer(
    object: &BTreeMap<String, Value>,
    key: &str,
) -> Result<Option<i64>, IdentityError> {
    match object.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => value.as_i64().map(Some).ok_or_else(|| {
            IdentityError::InvalidGameRecord(format!("{key} must be an integer or null"))
        }),
    }
}

fn string_array(object: &BTreeMap<String, Value>, key: &str) -> Result<Vec<String>, IdentityError> {
    object
        .get(key)
        .and_then(Value::as_array)
        .ok_or_else(|| IdentityError::InvalidGameRecord(format!("missing array {key}")))?
        .iter()
        .map(|item| {
            item.as_str().map(str::to_owned).ok_or_else(|| {
                IdentityError::InvalidGameRecord(format!("{key} must contain strings"))
            })
        })
        .collect()
}

/// A resolved per-game directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedGameDirectory {
    pub directory: String,
    pub path: PathBuf,
    pub record: GameRecord,
}

/// Resolve (creating if needed) the directory for `identity` under `root`.
///
/// The whole search runs under an exclusive lock on
/// `<root>/.game-directories.lock`. An existing directory whose `game.json`
/// is missing, corrupt or names another identity is treated as occupied and
/// never stolen.
pub fn resolve_game_directory(
    root: &Path,
    identity: &str,
    source: IdentitySource,
    executable: Option<&str>,
    now: &str,
) -> Result<ResolvedGameDirectory, IdentityError> {
    paths::create_private_dir(root)?;
    let lock_path = root.join(GAME_DIRECTORIES_LOCK);
    let _lock = FileLock::acquire(&lock_path, LOCK_TIMEOUT)?;
    let base = sanitize_identity(identity);

    // A display-name change may sanitize to a different base, so look for an
    // existing record whose identity or alias matches before trying names.
    if let Some((name, mut record)) = find_matching_record(root, identity)? {
        record.last_seen_at = now.to_owned();
        record.add_alias(identity);
        if let Some(executable) = executable {
            record.add_executable(executable);
        }
        let path = root.join(&name);
        write_record(&path, &record)?;
        return Ok(ResolvedGameDirectory {
            directory: name,
            path,
            record,
        });
    }

    for index in 1..=99u32 {
        let name = if index == 1 {
            base.clone()
        } else {
            format!("{base}-{index}")
        };
        let path = root.join(&name);
        if !path.exists() {
            let record = GameRecord::new(identity, source, executable, now);
            write_record(&path, &record)?;
            return Ok(ResolvedGameDirectory {
                directory: name,
                path,
                record,
            });
        }
        // A record we cannot understand is never skipped in favour of the
        // next candidate: that silently splits one title across two
        // directories. Report it and leave the file untouched instead.
        let Some(mut record) = read_record(&path).into_record(identity, &path)? else {
            continue;
        };
        if record.matches_identity(identity) {
            record.last_seen_at = now.to_owned();
            record.add_alias(identity);
            if let Some(executable) = executable {
                record.add_executable(executable);
            }
            write_record(&path, &record)?;
            return Ok(ResolvedGameDirectory {
                directory: name,
                path,
                record,
            });
        }
    }

    let digest = sha256::hex_digest(identity.as_bytes());
    let name = format!("{base}-{}", &digest[..8]);
    let path = root.join(&name);
    if path.exists() {
        match read_record(&path).into_record(identity, &path)? {
            Some(record) if record.matches_identity(identity) => {
                return Ok(ResolvedGameDirectory {
                    directory: name,
                    path,
                    record,
                });
            }
            _ => return Err(IdentityError::DirectoryCollision(identity.to_owned())),
        }
    }
    let record = GameRecord::new(identity, source, executable, now);
    write_record(&path, &record)?;
    Ok(ResolvedGameDirectory {
        directory: name,
        path,
        record,
    })
}

/// The outcome of looking for `game.json` in one directory.
///
/// The variants are kept apart so a caller can tell "there is no record" from
/// "there is a record I must not touch"; only the first may lead to treating
/// the directory as free or reusable.
#[derive(Debug)]
enum GameRecordRead {
    /// No `game.json` exists in the directory.
    Missing,
    /// A supported record was read. A version 1 record is migrated in memory.
    Present(GameRecord),
    /// The file exists but is not a valid record (bad JSON or bad fields).
    Corrupt(String),
    /// The file exists but could not be opened or read.
    Unreadable(io::Error),
    /// The record declares a schema version newer than this binary supports.
    UnsupportedVersion(u32),
}

impl GameRecordRead {
    /// The readable record, `None` when there is no record, or an actionable
    /// error when the record is ambiguous.
    fn into_record(
        self,
        identity: &str,
        directory: &Path,
    ) -> Result<Option<GameRecord>, IdentityError> {
        let reason = match self {
            Self::Missing => return Ok(None),
            Self::Present(record) => return Ok(Some(record)),
            Self::Corrupt(reason) => format!("it is not a valid record: {reason}"),
            Self::Unreadable(error) => format!("it could not be read: {error}"),
            Self::UnsupportedVersion(version) => format!(
                "its schema version {version} is newer than the supported {GAME_RECORD_SCHEMA_VERSION}; update Xenora"
            ),
        };
        Err(IdentityError::AmbiguousGameRecord {
            identity: identity.to_owned(),
            path: directory.join(GAME_RECORD_FILE),
            reason,
        })
    }
}

fn read_record(directory: &Path) -> GameRecordRead {
    let path = directory.join(GAME_RECORD_FILE);
    let text = match paths::read_bounded_string(&path, MAX_GAME_RECORD_BYTES) {
        Ok(text) => text,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return GameRecordRead::Missing,
        Err(error) => return GameRecordRead::Unreadable(error),
    };
    let value = match json::parse_strict(&text, MAX_GAME_RECORD_BYTES) {
        Ok(value) => value,
        Err(error) => return GameRecordRead::Corrupt(error.to_string()),
    };
    // A future schema is a different problem from malformed JSON: the record
    // may be perfectly valid, just written by a newer Xenora.
    let stored_version = value
        .as_object()
        .and_then(|object| object.get("schema_version"))
        .and_then(Value::as_i64)
        .and_then(|version| u32::try_from(version).ok());
    if let Some(version) = stored_version
        && version > GAME_RECORD_SCHEMA_VERSION
    {
        return GameRecordRead::UnsupportedVersion(version);
    }
    match GameRecord::from_value(&value) {
        Ok(record) => GameRecordRead::Present(record),
        Err(error) => GameRecordRead::Corrupt(error.to_string()),
    }
}

/// Find an existing directory whose record names `identity` directly or as an
/// alias. Entries are visited in sorted name order so the choice is
/// deterministic when a title has several directories.
fn find_matching_record(root: &Path, identity: &str) -> io::Result<Option<(String, GameRecord)>> {
    let mut entries: Vec<_> = fs::read_dir(root)?.collect::<Result<_, _>>()?;
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if !file_type.is_dir() {
            continue;
        }
        let GameRecordRead::Present(record) = read_record(&entry.path()) else {
            continue;
        };
        if record.matches_identity(identity) {
            return Ok(Some((
                entry.file_name().to_string_lossy().into_owned(),
                record,
            )));
        }
    }
    Ok(None)
}

fn write_record(directory: &Path, record: &GameRecord) -> Result<(), IdentityError> {
    paths::create_private_dir(directory)?;
    let path = directory.join(GAME_RECORD_FILE);
    let document = json::to_document(&record.to_value());
    crate::atomic::write_atomic(&path, document.as_bytes())?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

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
                "xenora-userdata-identity-{tag}-{}-{nanos}-{sequence}",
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

    const NOW: &str = "2026-12-21T18:04:11Z";

    #[test]
    fn sanitization_matches_the_documented_goldens() {
        for (identity, expected) in [
            ("Example Game VI", "Example-Game-VI"),
            ("Marvel's Spider-Man 2", "Marvel-s-Spider-Man-2"),
            ("龍が如く 8", "龍が如く-8"),
            ("../../etc", "etc"),
            ("", "Unknown Game"),
            ("   ", "Unknown Game"),
            ("...", "Unknown Game"),
            ("..", "Unknown Game"),
            (".", "Unknown Game"),
            ("a//b::c", "a-b-c"),
            ("  padded  ", "padded"),
        ] {
            assert_eq!(sanitize_identity(identity), expected, "{identity:?}");
        }
        let repeated = "A".repeat(100);
        assert_eq!(sanitize_identity(&repeated), "A".repeat(64));
    }

    #[test]
    fn truncation_stops_at_a_character_boundary() {
        let identity = format!("{}{}", "A".repeat(62), "龍");
        assert_eq!(sanitize_identity(&identity), "A".repeat(62));
        let identity = format!("{}{}", "A".repeat(63), "龍");
        assert_eq!(sanitize_identity(&identity), "A".repeat(63));
        assert!(sanitize_identity(&identity).len() <= MAX_DIRECTORY_BYTES);
    }

    #[test]
    fn identity_order_prefers_explicit_then_game_config_then_pe() {
        let config = MicrosoftGameConfig {
            executable_override_display_name: Some("Override".into()),
            default_display_name: Some("Default".into()),
            identity_name: Some("Identity".into()),
        };
        let inputs = IdentityInputs {
            explicit_override: Some(("Explicit", IdentitySource::CliOverride)),
            microsoft_game_config: Some(&config),
            pe_product_name: Some("Product"),
            pe_file_description: Some("Description"),
        };
        assert_eq!(
            resolve_identity(&inputs).source,
            IdentitySource::CliOverride
        );
        assert_eq!(resolve_identity(&inputs).identity, "Explicit");

        let inputs = IdentityInputs {
            explicit_override: Some(("  ", IdentitySource::CliOverride)),
            ..inputs
        };
        let resolved = resolve_identity(&inputs);
        assert_eq!(resolved.identity, "Override");
        assert_eq!(
            resolved.source,
            IdentitySource::MicrosoftGameConfigOverrideDisplayName
        );

        let config = MicrosoftGameConfig {
            executable_override_display_name: None,
            default_display_name: Some("Default".into()),
            identity_name: Some("Identity".into()),
        };
        let inputs = IdentityInputs {
            microsoft_game_config: Some(&config),
            pe_product_name: Some("Product"),
            ..IdentityInputs::default()
        };
        assert_eq!(
            resolve_identity(&inputs).source,
            IdentitySource::MicrosoftGameConfigDefaultDisplayName
        );

        let config = MicrosoftGameConfig {
            executable_override_display_name: None,
            default_display_name: None,
            identity_name: Some("Identity".into()),
        };
        let inputs = IdentityInputs {
            microsoft_game_config: Some(&config),
            ..IdentityInputs::default()
        };
        assert_eq!(
            resolve_identity(&inputs).source,
            IdentitySource::MicrosoftGameConfigIdentity
        );

        let inputs = IdentityInputs {
            pe_product_name: Some("Product"),
            pe_file_description: Some("Description"),
            ..IdentityInputs::default()
        };
        assert_eq!(resolve_identity(&inputs).identity, "Product");
        let inputs = IdentityInputs {
            pe_file_description: Some("Description"),
            ..IdentityInputs::default()
        };
        assert_eq!(resolve_identity(&inputs).identity, "Description");
        assert_eq!(
            resolve_identity(&IdentityInputs::default()).identity,
            FALLBACK_IDENTITY
        );
    }

    #[test]
    fn microsoft_game_config_variants() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
            <Game configVersion="1">
              <Identity Name="Example Identity" Publisher="Example"/>
              <ShellVisuals DefaultDisplayName="Example Default" Square150x150Logo="x.png"/>
              <ExecutableList>
                <Executable Name="Demo.exe" TargetDeviceFamily="PC" OverrideDisplayName="Demo Override"/>
                <Executable Name="Other.exe"/>
              </ExecutableList>
            </Game>"#;
        let config = parse_microsoft_game_config(xml, Some("demo.EXE")).unwrap();
        assert_eq!(
            config.executable_override_display_name.as_deref(),
            Some("Demo Override")
        );
        assert_eq!(
            config.default_display_name.as_deref(),
            Some("Example Default")
        );
        assert_eq!(config.identity_name.as_deref(), Some("Example Identity"));
        let config = parse_microsoft_game_config(xml, Some("Other.exe")).unwrap();
        assert_eq!(config.executable_override_display_name, None);
        let config = parse_microsoft_game_config(xml, None).unwrap();
        assert_eq!(config.executable_override_display_name, None);
    }

    #[test]
    fn microsoft_game_config_rejects_unsafe_subset() {
        for xml in [
            "",
            "<!DOCTYPE Game><Game/>",
            "<Game xmlns=\"hidden\"/>",
            "<Game><Identity Name=\"unterminated/></Game>",
            "<Game><Identity Name=\"a&amp;b\"/></Game>",
            "<Game><Identity Name=\"a\" Name=\"b\"/></Game>",
        ] {
            assert!(
                parse_microsoft_game_config(xml, Some("demo.exe")).is_err(),
                "{xml:?}"
            );
        }
    }

    #[test]
    fn moving_the_game_keeps_the_same_directory() {
        let first = TempDir::new("move-a");
        let second = TempDir::new("move-b");
        let a = resolve_game_directory(
            &first.0,
            "Example Game VI",
            IdentitySource::PeProductName,
            Some("ExampleGameVI.exe"),
            NOW,
        )
        .unwrap();
        let b = resolve_game_directory(
            &second.0,
            "Example Game VI",
            IdentitySource::PeProductName,
            Some("renamed.exe"),
            NOW,
        )
        .unwrap();
        assert_eq!(a.directory, "Example-Game-VI");
        assert_eq!(a.directory, b.directory);
    }

    #[test]
    fn resolving_twice_keeps_one_directory_and_updates_the_record() {
        let root = TempDir::new("twice");
        let first = resolve_game_directory(
            &root.0,
            "Same Game",
            IdentitySource::PeProductName,
            Some("one.exe"),
            NOW,
        )
        .unwrap();
        let later = "2026-12-22T00:00:00Z";
        let second = resolve_game_directory(
            &root.0,
            "Same Game",
            IdentitySource::PeProductName,
            Some("two.exe"),
            later,
        )
        .unwrap();
        assert_eq!(first.path, second.path);
        assert_eq!(second.directory, "Same-Game");
        assert_eq!(second.record.last_seen_at, later);
        assert_eq!(second.record.created_at, NOW);
        let names: Vec<&str> = second
            .record
            .executables
            .iter()
            .map(|executable| executable.name.as_str())
            .collect();
        assert_eq!(names, ["one.exe", "two.exe"]);
    }

    #[test]
    fn a_different_identity_with_the_same_sanitized_name_gets_a_suffix() {
        let root = TempDir::new("collision");
        let first =
            resolve_game_directory(&root.0, "A B", IdentitySource::PeProductName, None, NOW)
                .unwrap();
        let second =
            resolve_game_directory(&root.0, "A-B", IdentitySource::PeProductName, None, NOW)
                .unwrap();
        assert_eq!(first.directory, "A-B");
        assert_eq!(second.directory, "A-B-2");
        assert_ne!(first.path, second.path);
    }

    #[test]
    fn aliases_keep_a_renamed_title_in_its_directory() {
        let root = TempDir::new("alias");
        let first = resolve_game_directory(
            &root.0,
            "Old Name",
            IdentitySource::PeProductName,
            None,
            NOW,
        )
        .unwrap();
        assert_eq!(first.directory, "Old-Name");
        // A record that already knows the new display name as an alias.
        let mut record = GameRecord::from_value(
            &json::parse_strict(
                &fs::read_to_string(first.path.join(GAME_RECORD_FILE)).unwrap(),
                MAX_GAME_RECORD_BYTES,
            )
            .unwrap(),
        )
        .unwrap();
        record.add_alias("New Name");
        write_record(&first.path, &record).unwrap();
        let renamed = resolve_game_directory(
            &root.0,
            "new name",
            IdentitySource::PeProductName,
            None,
            NOW,
        )
        .unwrap();
        assert_eq!(renamed.directory, "Old-Name");
        assert_eq!(renamed.record.identity, "Old Name");
    }

    /// The directories under `root`, excluding the resolution lock file.
    fn directory_names(root: &Path) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(root)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|name| name != GAME_DIRECTORIES_LOCK)
            .collect();
        names.sort();
        names
    }

    #[test]
    fn a_malformed_record_is_reported_and_never_stolen() {
        let root = TempDir::new("corrupt");
        let occupied = root.0.join("Same");
        fs::create_dir_all(&occupied).unwrap();
        let path = occupied.join(GAME_RECORD_FILE);
        fs::write(&path, b"{not json").unwrap();
        let error =
            resolve_game_directory(&root.0, "Same", IdentitySource::PeProductName, None, NOW)
                .unwrap_err();
        assert!(matches!(error, IdentityError::AmbiguousGameRecord { .. }));
        assert_eq!(fs::read(&path).unwrap(), b"{not json");
        // No second directory was created next to the unusable record.
        assert_eq!(directory_names(&root.0), ["Same"]);
    }

    #[test]
    fn an_interrupted_write_leaves_a_temporary_that_is_not_a_record() {
        let root = TempDir::new("interrupted");
        let occupied = root.0.join("Same");
        fs::create_dir_all(&occupied).unwrap();
        let temporary = occupied.join(format!(".{GAME_RECORD_FILE}.{}.0.tmp", std::process::id()));
        fs::write(&temporary, b"{\"schema_version\":2").unwrap();
        let resolved =
            resolve_game_directory(&root.0, "Same", IdentitySource::PeProductName, None, NOW)
                .unwrap();
        // The half-written temporary is not a record: the directory stays
        // occupied and nothing is written into it.
        assert_eq!(resolved.directory, "Same-2");
        assert!(!occupied.join(GAME_RECORD_FILE).exists());
        assert_eq!(fs::read(&temporary).unwrap(), b"{\"schema_version\":2");
    }

    #[test]
    fn a_future_schema_version_is_reported_and_preserved() {
        let root = TempDir::new("future");
        let occupied = root.0.join("Same");
        fs::create_dir_all(&occupied).unwrap();
        let path = occupied.join(GAME_RECORD_FILE);
        let future = format!("{{\"schema_version\":{}}}", GAME_RECORD_SCHEMA_VERSION + 1);
        fs::write(&path, &future).unwrap();
        let error =
            resolve_game_directory(&root.0, "Same", IdentitySource::PeProductName, None, NOW)
                .unwrap_err();
        match error {
            IdentityError::AmbiguousGameRecord { reason, .. } => {
                assert!(reason.contains("newer"), "{reason}");
            }
            other => panic!("expected an ambiguous record, got {other:?}"),
        }
        assert_eq!(fs::read_to_string(&path).unwrap(), future);
        assert_eq!(directory_names(&root.0), ["Same"]);
    }

    #[test]
    fn an_unreadable_record_is_reported_and_preserved() {
        use std::os::unix::fs::PermissionsExt;
        let root = TempDir::new("permissions");
        let occupied = root.0.join("Same");
        fs::create_dir_all(&occupied).unwrap();
        let path = occupied.join(GAME_RECORD_FILE);
        fs::write(&path, b"{\"schema_version\":2}").unwrap();
        let mut permissions = fs::metadata(&path).unwrap().permissions();
        permissions.set_mode(0o000);
        fs::set_permissions(&path, permissions).unwrap();
        let result =
            resolve_game_directory(&root.0, "Same", IdentitySource::PeProductName, None, NOW);
        // Restore the mode before asserting so cleanup always works.
        let mut permissions = fs::metadata(&path).unwrap().permissions();
        permissions.set_mode(0o600);
        fs::set_permissions(&path, permissions).unwrap();
        if fs::read(&path).is_ok() {
            // A privileged process ignores mode bits; there is nothing to
            // verify in that case.
            return;
        }
        let error = result.unwrap_err();
        match error {
            IdentityError::AmbiguousGameRecord { reason, .. } => {
                assert!(reason.contains("read"), "{reason}");
            }
            other => panic!("expected an ambiguous record, got {other:?}"),
        }
        assert_eq!(fs::read(&path).unwrap(), b"{\"schema_version\":2}");
        assert_eq!(directory_names(&root.0), ["Same"]);
    }

    #[test]
    fn concurrent_resolution_of_one_identity_agrees_on_one_directory() {
        use std::sync::{Arc, Barrier};
        let root = TempDir::new("concurrent");
        let barrier = Arc::new(Barrier::new(8));
        let mut workers = Vec::new();
        for worker in 0..8 {
            let root = root.0.clone();
            let barrier = Arc::clone(&barrier);
            workers.push(std::thread::spawn(move || {
                barrier.wait();
                let resolved = resolve_game_directory(
                    &root,
                    "Concurrent Game",
                    IdentitySource::PeProductName,
                    Some(&format!("worker-{worker}.exe")),
                    NOW,
                )
                .unwrap();
                resolved.directory
            }));
        }
        let directories: Vec<String> = workers
            .into_iter()
            .map(|worker| worker.join().unwrap())
            .collect();
        assert!(directories.windows(2).all(|pair| pair[0] == pair[1]));
        assert_eq!(directories[0], "Concurrent-Game");
        assert_eq!(directory_names(&root.0), ["Concurrent-Game"]);
        let GameRecordRead::Present(record) = read_record(&root.0.join("Concurrent-Game")) else {
            panic!("expected one readable record");
        };
        assert_eq!(record.executables.len(), 8);
    }

    #[test]
    fn after_ninety_nine_candidates_a_hash_suffix_is_used() {
        let root = TempDir::new("hash");
        for index in 1..=99u32 {
            let name = if index == 1 {
                "Busy".to_owned()
            } else {
                format!("Busy-{index}")
            };
            let path = root.0.join(&name);
            fs::create_dir_all(&path).unwrap();
            let record = GameRecord::new(
                &format!("Other {index}"),
                IdentitySource::PeProductName,
                None,
                NOW,
            );
            write_record(&path, &record).unwrap();
        }
        let resolved =
            resolve_game_directory(&root.0, "Busy", IdentitySource::PeProductName, None, NOW)
                .unwrap();
        let expected = format!("Busy-{}", &sha256::hex_digest(b"Busy")[..8]);
        assert_eq!(resolved.directory, expected);
        assert!(resolved.path.is_dir());
    }

    /// A `game.json` that cannot be read (corrupt JSON, or a schema newer
    /// than this binary) is treated as an occupied directory and never
    /// overwritten, but it is also not quarantined or reported: resolution
    /// silently falls through to a second directory. This pins that shape so
    /// the behavior is visible; see the run-state and achievements stores for
    /// the quarantine-or-read-only handling this record lacks.
    #[test]
    fn an_unreadable_game_record_is_left_alone_and_a_second_directory_is_used() {
        let root = TempDir::new("unreadable-record");
        let first = root.0.join("Example Game VI");
        fs::create_dir_all(&first).unwrap();
        let path = first.join(GAME_RECORD_FILE);
        fs::write(&path, b"{not json").unwrap();
        let resolved = resolve_game_directory(
            &root.0,
            "Example Game VI",
            IdentitySource::PeProductName,
            None,
            NOW,
        )
        .unwrap();
        assert_ne!(resolved.directory, "Example Game VI");
        assert_eq!(fs::read(&path).unwrap(), b"{not json");
    }

    #[test]
    fn record_round_trips_and_rejects_newer_versions() {
        let mut record = GameRecord::new(
            "Example Game VI",
            IdentitySource::MicrosoftGameConfigDefaultDisplayName,
            Some("ExampleGameVI.exe"),
            NOW,
        );
        record.add_alias("Example Game VI");
        record.apply_metadata(&GameMetadata {
            display_name: Some("Example Game VI".into()),
            publisher: Some("Rockstar Games".into()),
            version: Some("1.0.2.1".into()),
            title_id: Some("7952987A".into()),
            product_id: Some("9NL3WWNZLZZN".into()),
            cover_art: Some(CoverArt::unresolved(
                "/games/ExampleGameVI/xbs_logo_480.png",
            )),
            dlc: vec![DlcRecord {
                id: "dlc-1".into(),
                name: Some("Example DLC".into()),
                path: None,
            }],
            ..GameMetadata::default()
        });
        record.add_executable_record(ExecutableRecord {
            name: "ExampleGameVI.exe".into(),
            sha256: Some("0".repeat(64)),
            size: Some(123),
            pe_timestamp: Some(1_700_000_000),
        });
        let value = record.to_value();
        assert_eq!(GameRecord::from_value(&value).unwrap(), record);
        let document = json::to_document(&value);
        assert!(document.ends_with("}\n"));

        let mut newer = value.as_object().unwrap().clone();
        newer.insert("schema_version".into(), Value::from_i64(3));
        assert!(GameRecord::from_value(&Value::Object(newer)).is_err());
    }

    #[test]
    fn a_v1_record_migrates_to_v2_on_the_next_write() {
        let v1 = json::parse_strict(
            r#"{
              "schema_version": 1,
              "identity": "Example Game VI",
              "identity_source": "pe_product_name",
              "aliases": ["Example Game VI"],
              "created_at": "2026-12-21T18:04:11Z",
              "last_seen_at": "2026-12-21T18:04:11Z",
              "executables": ["ExampleGameVI.exe"]
            }"#,
            MAX_GAME_RECORD_BYTES,
        )
        .unwrap();
        let record = GameRecord::from_value(&v1).unwrap();
        // Migrated in memory.
        assert_eq!(record.schema_version, GAME_RECORD_SCHEMA_VERSION);
        assert_eq!(record.aliases, ["Example Game VI"]);
        assert_eq!(
            record.executables,
            [ExecutableRecord::named("ExampleGameVI.exe")]
        );
        assert_eq!(record.display_name, None);
        assert_eq!(record.title_id, None);
        assert!(record.dlc.is_empty());
        assert_eq!(record.cover_art, None);
        // The next write persists version 2 and executable objects.
        let written = record.to_value();
        assert_eq!(
            written.as_object().unwrap()["schema_version"].as_i64(),
            Some(2)
        );
        assert!(
            written.as_object().unwrap()["executables"]
                .as_array()
                .unwrap()[0]
                .as_object()
                .is_some()
        );
        // The original document was not modified.
        assert_eq!(v1.as_object().unwrap()["schema_version"].as_i64(), Some(1));
    }

    #[test]
    fn package_metadata_is_read_from_the_title_files() {
        let xml = r#"<?xml version="1.0" encoding="utf-8"?>
            <Game configVersion="1">
              <MSAAppId>000000004060F900</MSAAppId>
              <TitleId>7952987A</TitleId>
              <StoreId>9NL3WWNZLZZN</StoreId>
              <Identity Name="RockstarGamesInc.28872443D20A7" Publisher="CN=3164" Version="1.0.2.1" />
              <ShellVisuals DefaultDisplayName="Example Game VI" PublisherDisplayName="Rockstar Games" Square480x480Logo="xbs_logo_480.png" />
            </Game>"#;
        let metadata = parse_package_metadata(xml).unwrap();
        assert_eq!(metadata.display_name.as_deref(), Some("Example Game VI"));
        assert_eq!(metadata.publisher.as_deref(), Some("Rockstar Games"));
        assert_eq!(metadata.version.as_deref(), Some("1.0.2.1"));
        assert_eq!(metadata.title_id.as_deref(), Some("7952987A"));
        assert_eq!(metadata.product_id.as_deref(), Some("9NL3WWNZLZZN"));
        assert_eq!(metadata.msa_app_id.as_deref(), Some("000000004060F900"));
        assert_eq!(metadata.logo.as_deref(), Some("xbs_logo_480.png"));
        assert!(parse_package_metadata("<!DOCTYPE Game><Game/>").is_err());
    }
}
