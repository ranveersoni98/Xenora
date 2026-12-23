// SPDX-License-Identifier: GPL-3.0-or-later

//! Host user-data integration: per-game configuration, identity resolution
//! and the `xenora game`/`xenora config` commands.
//!
//! Files live under `~/Documents/Xenora/<game>/` (or `XENORA_USERDATA_ROOT`).
//! Configuration is layered `CLI > environment > per-game > global > default`;
//! this module only fills environment variables that are not already set, so
//! the existing environment switches keep winning over file configuration.

use std::ffi::OsString;
use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use xenora_loader::pe::resources::{
    ResourceIdentifier, ResourceTable,
    version::{VersionInfo, VersionValue, VersionValueKind},
};
use xenora_userdata::config::{
    self, CONFIG_SCHEMA_VERSION, ConfigError, ConfigLayer, GameConfig, LayerOrigin,
    MAX_CONFIG_BYTES, merge_value, validate_document,
};
use xenora_userdata::identity::{
    GameIdentity, GameRecord, IdentityError, IdentityInputs, IdentitySource, MAX_GAME_RECORD_BYTES,
    MAX_MICROSOFT_GAME_CONFIG_BYTES, MicrosoftGameConfig, parse_microsoft_game_config,
    resolve_game_directory, resolve_identity,
};
use xenora_userdata::json::{self, Value};
use xenora_userdata::paths::{self, PathError, UserDataPaths};
use xenora_userdata::{atomic, time};

const GAME_ENV: &str = "XENORA_GAME_NAME";

const GAME_USAGE: &str = "\
usage: xenora game where [--exe PATH] [--microsoft-game-config PATH] [--game-name NAME]
       xenora game list

       Identity comes from --game-name or XENORA_GAME_NAME, then
       MicrosoftGame.config, then the PE version resource, then \"Unknown Game\".
       User data lives under $XENORA_USERDATA_ROOT or ~/Documents/Xenora.";

const CONFIG_USAGE: &str = "\
usage: xenora config get <key> [--exe PATH] [--microsoft-game-config PATH] [--game-name NAME]
       xenora config set <key> <value> [--exe PATH] [--microsoft-game-config PATH] [--game-name NAME]
       xenora config list [--exe PATH] [--microsoft-game-config PATH] [--game-name NAME]

       Keys are dotted, for example graphics.frame_cap. Values are JSON when
       they parse as JSON and strings otherwise. Environment variables still
       win over file configuration at run time.";

/// Every failure of the user-data integration.
#[derive(Debug)]
pub enum UserConfigError {
    Path(PathError),
    Identity(IdentityError),
    Config(ConfigError),
    Json(json::Error),
    Io(io::Error),
    Message(String),
}

impl fmt::Display for UserConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Path(error) => write!(f, "{error}"),
            Self::Identity(error) => write!(f, "{error}"),
            Self::Config(error) => write!(f, "{error}"),
            Self::Json(error) => write!(f, "invalid config.json: {error}"),
            Self::Io(error) => write!(f, "user-data I/O error: {error}"),
            Self::Message(message) => f.write_str(message),
        }
    }
}

impl std::error::Error for UserConfigError {}

impl From<PathError> for UserConfigError {
    fn from(error: PathError) -> Self {
        Self::Path(error)
    }
}

impl From<IdentityError> for UserConfigError {
    fn from(error: IdentityError) -> Self {
        Self::Identity(error)
    }
}

impl From<ConfigError> for UserConfigError {
    fn from(error: ConfigError) -> Self {
        Self::Config(error)
    }
}

impl From<json::Error> for UserConfigError {
    fn from(error: json::Error) -> Self {
        Self::Json(error)
    }
}

impl From<io::Error> for UserConfigError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

/// A resolved per-game directory and its record.
#[derive(Debug)]
pub struct ResolvedGame {
    pub paths: UserDataPaths,
    pub game: xenora_userdata::identity::ResolvedGameDirectory,
}

impl ResolvedGame {
    pub fn directory(&self) -> &str {
        &self.game.directory
    }

    pub fn path(&self) -> &Path {
        &self.game.path
    }

    pub fn config_path(&self) -> Result<PathBuf, PathError> {
        self.paths.game_config(self.directory())
    }
}

/// Identity plus the executable basename used for the game record.
struct Identity {
    game: GameIdentity,
    executable: Option<String>,
}

/// Resolve a game identity from an explicit name, MicrosoftGame.config or PE
/// metadata. Nothing is created here.
fn resolve_identity_for(
    exe: Option<&Path>,
    microsoft_game_config: Option<&Path>,
    game_name: Option<&str>,
) -> Result<Identity, UserConfigError> {
    let environment_name = std::env::var(GAME_ENV).ok();
    let explicit: Option<(&str, IdentitySource)> = game_name
        .filter(|name| !name.trim().is_empty())
        .map(|name| (name, IdentitySource::CliOverride))
        .or_else(|| {
            environment_name
                .as_deref()
                .filter(|name| !name.trim().is_empty())
                .map(|name| (name, IdentitySource::CliOverride))
        });
    if exe.is_none() && explicit.is_none() {
        return Err(UserConfigError::Message(
            "no game selected: pass --exe PATH, --game-name NAME or set XENORA_GAME_NAME".into(),
        ));
    }

    let executable = exe
        .and_then(Path::file_name)
        .and_then(|name| name.to_str())
        .map(str::to_owned);
    let pe_bytes = exe.map(fs::read).transpose()?;
    let (pe_product_name, pe_file_description) = pe_bytes
        .as_deref()
        .map(pe_identity_strings)
        .unwrap_or((None, None));

    let config_path = microsoft_game_config
        .map(Path::to_path_buf)
        .or_else(|| exe.and_then(sibling_microsoft_game_config));
    let microsoft_config = match config_path {
        Some(path) => {
            let bytes =
                paths::read_bounded(&path, MAX_MICROSOFT_GAME_CONFIG_BYTES).map_err(|error| {
                    UserConfigError::Message(format!("{}: {error}", path.display()))
                })?;
            let text = String::from_utf8(bytes)
                .map_err(|_| UserConfigError::Message(format!("{}: not UTF-8", path.display())))?;
            Some(
                parse_microsoft_game_config(&text, executable.as_deref()).map_err(|error| {
                    UserConfigError::Message(format!("{}: {error}", path.display()))
                })?,
            )
        }
        None => None,
    };
    let empty = MicrosoftGameConfig::default();
    let identity = resolve_identity(&IdentityInputs {
        explicit_override: explicit,
        microsoft_game_config: Some(microsoft_config.as_ref().unwrap_or(&empty)),
        pe_product_name: pe_product_name.as_deref(),
        pe_file_description: pe_file_description.as_deref(),
    });
    Ok(Identity {
        game: identity,
        executable,
    })
}

fn sibling_microsoft_game_config(exe: &Path) -> Option<PathBuf> {
    let directory = exe.parent()?;
    for name in ["MicrosoftGame.config", "MicrosoftGame.Config"] {
        let candidate = directory.join(name);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

/// Resolve (creating the record on first use) the directory for a game.
fn resolve_game(
    exe: Option<&Path>,
    microsoft_game_config: Option<&Path>,
    game_name: Option<&str>,
) -> Result<ResolvedGame, UserConfigError> {
    let identity = resolve_identity_for(exe, microsoft_game_config, game_name)?;
    let paths = UserDataPaths::from_env()?;
    let now = time::now_rfc3339();
    let game = resolve_game_directory(
        paths.root(),
        &identity.game.identity,
        identity.game.source,
        identity.executable.as_deref(),
        &now,
    )?;
    Ok(ResolvedGame { paths, game })
}

/// Read the PE version resource's `ProductName` and `FileDescription`.
fn pe_identity_strings(file: &[u8]) -> (Option<String>, Option<String>) {
    let Ok(Some(table)) = ResourceTable::parse(file) else {
        return (None, None);
    };
    let Some(version_type) = table
        .types
        .iter()
        .find(|entry| entry.identifier == ResourceIdentifier::Id(16))
    else {
        return (None, None);
    };
    let Some(version_name) = version_type
        .names
        .iter()
        .find(|entry| entry.identifier == ResourceIdentifier::Id(1))
    else {
        return (None, None);
    };
    for language in &version_name.languages {
        let Some(raw) = language.data.payload(file) else {
            continue;
        };
        let Ok(version) = VersionInfo::parse(raw) else {
            continue;
        };
        let Some(table_key) = version_table_key(&version, raw) else {
            continue;
        };
        let product = version_string(&version, raw, &table_key, "ProductName");
        let description = version_string(&version, raw, &table_key, "FileDescription");
        if product.is_some() || description.is_some() {
            return (product, description);
        }
    }
    (None, None)
}

fn version_table_key(version: &VersionInfo<'_>, raw: &[u8]) -> Option<String> {
    let translation = version.query("\\VarFileInfo\\Translation").ok().flatten()?;
    if translation.kind != VersionValueKind::Binary || translation.byte_len < 4 {
        return None;
    }
    let bytes = raw.get(translation.offset..translation.offset + 4)?;
    let language = u16::from_le_bytes([bytes[0], bytes[1]]);
    let code_page = u16::from_le_bytes([bytes[2], bytes[3]]);
    Some(format!("{language:04x}{code_page:04x}"))
}

fn version_string(
    version: &VersionInfo<'_>,
    raw: &[u8],
    table_key: &str,
    name: &str,
) -> Option<String> {
    let query = format!("\\StringFileInfo\\{table_key}\\{name}");
    let value = version.query(&query).ok().flatten()?;
    utf16_value(raw, value)
}

fn utf16_value(raw: &[u8], value: VersionValue) -> Option<String> {
    if value.kind != VersionValueKind::Utf16 {
        return None;
    }
    let bytes = raw.get(value.offset..value.offset.checked_add(value.byte_len)?)?;
    let units: Vec<u16> = bytes
        .chunks_exact(2)
        .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
        .collect();
    let text = String::from_utf16(&units).ok()?;
    let text = text.trim_end_matches('\0');
    (!text.is_empty()).then(|| text.to_owned())
}

/// Map a config leaf to an existing environment switch.
///
/// Only keys with a clear one-to-one environment equivalent are listed, so a
/// file value never changes an unrelated default.
const ENVIRONMENT_BINDINGS: &[(&str, &str)] = &[
    ("general.save_root", "XENORA_SAVE_ROOT"),
    ("general.profile_root", "XENORA_PROFILE_ROOT"),
    ("general.local_profile", "XENORA_LOCAL_PROFILE"),
    ("general.guest_drive_root", "XENORA_GUEST_DRIVE_ROOT"),
    ("general.console", "XENORA_CONSOLE"),
    ("general.dbt_cache_dir", "XENORA_DBT_CACHE_DIR"),
    ("general.asset_snapshot", "XENORA_ASSET_SNAPSHOT"),
    (
        "general.asset_snapshot_extra",
        "XENORA_ASSET_SNAPSHOT_EXTRA",
    ),
    ("graphics.render_scale", "XENORA_RENDER_SCALE"),
    (
        "graphics.frames_in_flight",
        "XENORA_PRESENT_FRAMES_IN_FLIGHT",
    ),
    ("graphics.present_30hz_pacing", "XENORA_PRESENT_30HZ_PACING"),
    ("graphics.display_link", "XENORA_DISPLAY_LINK"),
    ("graphics.metal_hud", "XENORA_METAL_HUD"),
    ("graphics.upscaling.mode", "XENORA_METALFX"),
    ("input.controller", "XENORA_CONTROLLER"),
    ("input.keymap", "XENORA_KEYMAP"),
    ("input.keys", "XENORA_KEYS"),
    ("input.keys_file", "XENORA_KEYS_FILE"),
    ("input.hold_warmup", "XENORA_INPUT_HOLD_WARMUP"),
    ("audio.output", "XENORA_AUDIO_OUTPUT"),
    ("audio.interpolation", "XENORA_AUDIO_INTERPOLATION"),
];

/// Apply per-game (and global) configuration to unset environment switches
/// before `xenora run` parses its options.
///
/// Environment variables that are already set are never touched, and no
/// directory is created when neither a per-game nor a global config exists.
pub fn apply_run_configuration(
    exe: &Path,
    microsoft_game_config: Option<&Path>,
) -> Result<(), UserConfigError> {
    if paths::env_flag(paths::NO_CONFIG_ENV) {
        return Ok(());
    }
    let identity = resolve_identity_for(Some(exe), microsoft_game_config, None)?;
    let paths = UserDataPaths::from_env()?;
    let candidate = paths.game_config(&identity.game.directory())?;
    let global_exists = paths.global_config().is_file();
    if !candidate.is_file() && !global_exists {
        return Ok(());
    }
    let per_game = if candidate.is_file() {
        let now = time::now_rfc3339();
        Some(resolve_game_directory(
            paths.root(),
            &identity.game.identity,
            identity.game.source,
            identity.executable.as_deref(),
            &now,
        )?)
    } else {
        None
    };
    let per_game_path = match &per_game {
        Some(game) => paths.game_config(&game.directory)?,
        None => candidate,
    };
    let layers = config::file_layers(
        global_exists.then(|| paths.global_config()),
        per_game_path.is_file().then_some(per_game_path.as_path()),
    )?;
    if layers.is_empty() {
        return Ok(());
    }
    let mut merged = Value::object([(
        "schema_version",
        Value::from_i64(i64::from(CONFIG_SCHEMA_VERSION)),
    )]);
    for layer in &layers {
        merge_value(&mut merged, &layer.document);
    }
    // Cross-field rules need the merged document, not one layer.
    let _ = GameConfig::from_document(&merged)?;
    apply_environment(&merged);
    Ok(())
}

fn apply_environment(document: &Value) {
    for (key, variable) in ENVIRONMENT_BINDINGS {
        let Some(value) = get_path(document, key) else {
            continue;
        };
        let Some(text) = environment_text(value) else {
            continue;
        };
        if std::env::var_os(variable).is_some() {
            continue;
        }
        // SAFETY: `xenora run` calls this before it starts any thread, and the
        // worker inherits the resulting process environment.
        unsafe { std::env::set_var(variable, text) };
    }
}

fn environment_text(value: &Value) -> Option<String> {
    match value {
        Value::Null => None,
        Value::Bool(true) => Some("1".into()),
        Value::Bool(false) => Some("0".into()),
        Value::Number(number) => Some(number.as_str().to_owned()),
        Value::String(text) => Some(text.clone()),
        Value::Array(_) | Value::Object(_) => None,
    }
}

fn get_path<'a>(value: &'a Value, key: &str) -> Option<&'a Value> {
    let mut current = value;
    for segment in key.split('.') {
        let object = match current {
            Value::Object(object) => object,
            _ => return None,
        };
        current = object.get(segment)?;
    }
    Some(current)
}

fn get_path_mut<'a>(value: &'a mut Value, segments: &[&str]) -> Result<&'a mut Value, String> {
    let mut current = value;
    for segment in segments {
        if !matches!(current, Value::Object(_)) {
            *current = Value::object(std::iter::empty::<(String, Value)>());
        }
        let Value::Object(object) = current else {
            unreachable!("just replaced with an object");
        };
        current = object.entry((*segment).to_owned()).or_insert(Value::Null);
    }
    Ok(current)
}

fn parse_cli_value(text: &str) -> Value {
    json::parse_strict(text, MAX_CONFIG_BYTES).unwrap_or_else(|_| Value::string(text))
}

fn config_document(path: &Path) -> Result<Option<Value>, UserConfigError> {
    match ConfigLayer::from_file(LayerOrigin::PerGame, path)? {
        Some(layer) => Ok(Some(layer.document)),
        None => Ok(None),
    }
}

fn write_config(path: &Path, document: &Value) -> Result<(), UserConfigError> {
    if let Some(parent) = path.parent() {
        paths::create_private_dir(parent)?;
    }
    let text = json::to_document(document);
    atomic::write_atomic(path, text.as_bytes())?;
    Ok(())
}

fn scalar_text(value: &Value) -> Option<String> {
    match value {
        Value::Null => Some("null".into()),
        Value::Bool(true) => Some("true".into()),
        Value::Bool(false) => Some("false".into()),
        Value::Number(number) => Some(number.as_str().to_owned()),
        Value::String(_) => {
            let document = json::to_document(value);
            Some(document.trim_end().to_owned())
        }
        Value::Array(_) | Value::Object(_) => None,
    }
}

fn list_leaves(prefix: &str, value: &Value, output: &mut Vec<String>) {
    match value {
        Value::Object(object) => {
            for (key, child) in object {
                let path = if prefix.is_empty() {
                    key.clone()
                } else {
                    format!("{prefix}.{key}")
                };
                list_leaves(&path, child, output);
            }
        }
        other => {
            if let Some(text) = scalar_text(other) {
                output.push(format!("{prefix} = {text}"));
            }
        }
    }
}

struct GameOptions {
    exe: Option<PathBuf>,
    microsoft_game_config: Option<PathBuf>,
    game_name: Option<String>,
}

fn parse_game_options(tokens: &[OsString]) -> Result<(Vec<String>, GameOptions), String> {
    let mut positional = Vec::new();
    let mut options = GameOptions {
        exe: None,
        microsoft_game_config: None,
        game_name: None,
    };
    let mut index = 0;
    while index < tokens.len() {
        let token = tokens[index]
            .to_str()
            .ok_or("user-data arguments must be UTF-8")?;
        match token {
            "--exe" | "--microsoft-game-config" | "--game-name" => {
                let value = tokens
                    .get(index + 1)
                    .ok_or_else(|| format!("missing value for {token}"))?;
                let value_text = value
                    .to_str()
                    .ok_or("user-data arguments must be UTF-8")?
                    .to_owned();
                match token {
                    "--exe" => options.exe = Some(PathBuf::from(value_text)),
                    "--microsoft-game-config" => {
                        options.microsoft_game_config = Some(PathBuf::from(value_text));
                    }
                    _ => options.game_name = Some(value_text),
                }
                index += 2;
            }
            _ if token.starts_with("--") => {
                return Err(format!("unrecognized user-data option {token}"));
            }
            _ => {
                positional.push(token.to_owned());
                index += 1;
            }
        }
    }
    Ok((positional, options))
}

fn executable(options: &GameOptions) -> Option<&Path> {
    options.exe.as_deref()
}

/// `xenora game where|list`.
pub fn game_command(args: impl IntoIterator<Item = OsString>) -> ExitCode {
    let args: Vec<OsString> = args.into_iter().collect();
    let Some(action) = args.first().and_then(|arg| arg.to_str()) else {
        eprintln!("{GAME_USAGE}");
        return ExitCode::from(2);
    };
    if action == "--help" {
        println!("{GAME_USAGE}");
        return ExitCode::SUCCESS;
    }
    let result = match action {
        "where" => parse_game_options(&args[1..]).and_then(|(positional, options)| {
            if !positional.is_empty() {
                return Err("game where takes no positional arguments".into());
            }
            let game = resolve_game(
                executable(&options),
                options.microsoft_game_config.as_deref(),
                options.game_name.as_deref(),
            )
            .map_err(|error| error.to_string())?;
            println!("Game: {}", game.game.record.identity);
            println!("Source: {}", game.game.record.identity_source);
            println!("Directory: {}", game.path().display());
            println!(
                "Config: {}",
                game.config_path().map_err(|e| e.to_string())?.display()
            );
            Ok(())
        }),
        "list" => parse_game_options(&args[1..]).and_then(|(positional, _)| {
            if !positional.is_empty() {
                return Err("game list takes no positional arguments".into());
            }
            list_games().map_err(|error| error.to_string())
        }),
        other => Err(format!("unknown game subcommand {other}")),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("xenora game: {message}");
            ExitCode::FAILURE
        }
    }
}

fn list_games() -> Result<(), UserConfigError> {
    let paths = UserDataPaths::from_env()?;
    let entries = match fs::read_dir(paths.root()) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    let mut directories: Vec<_> = entries
        .collect::<Result<Vec<_>, _>>()?
        .into_iter()
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .collect();
    directories.sort();
    for directory in directories {
        let record = paths.game_record(&directory)?;
        let text = match paths::read_bounded_string(&record, MAX_GAME_RECORD_BYTES) {
            Ok(text) => text,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => {
                eprintln!("{directory}: {error}");
                continue;
            }
        };
        match json::parse_strict(&text, MAX_GAME_RECORD_BYTES)
            .map_err(UserConfigError::from)
            .and_then(|value| GameRecord::from_value(&value).map_err(UserConfigError::from))
        {
            Ok(game) => println!("{directory}\t{}", game.identity),
            Err(error) => eprintln!("{directory}: {error}"),
        }
    }
    Ok(())
}

/// `xenora config get|set|list`.
pub fn config_command(args: impl IntoIterator<Item = OsString>) -> ExitCode {
    let args: Vec<OsString> = args.into_iter().collect();
    let Some(action) = args.first().and_then(|arg| arg.to_str()) else {
        eprintln!("{CONFIG_USAGE}");
        return ExitCode::from(2);
    };
    if action == "--help" {
        println!("{CONFIG_USAGE}");
        return ExitCode::SUCCESS;
    }
    let result = match action {
        "get" => parse_game_options(&args[1..]).and_then(|(positional, options)| match positional
            .as_slice()
        {
            [key] => config_get(key, &options),
            _ => Err("usage: xenora config get <key> [options]".into()),
        }),
        "set" => parse_game_options(&args[1..]).and_then(|(positional, options)| match positional
            .as_slice()
        {
            [key, value] => config_set(key, value, &options),
            _ => Err("usage: xenora config set <key> <value> [options]".into()),
        }),
        "list" => parse_game_options(&args[1..]).and_then(|(positional, options)| {
            if !positional.is_empty() {
                return Err("usage: xenora config list [options]".into());
            }
            config_list(&options)
        }),
        other => Err(format!("unknown config subcommand {other}")),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("xenora config: {message}");
            ExitCode::FAILURE
        }
    }
}

fn game_config_path(options: &GameOptions) -> Result<PathBuf, String> {
    let game = resolve_game(
        executable(options),
        options.microsoft_game_config.as_deref(),
        options.game_name.as_deref(),
    )
    .map_err(|error| error.to_string())?;
    game.config_path().map_err(|error| error.to_string())
}

fn config_get(key: &str, options: &GameOptions) -> Result<(), String> {
    let path = game_config_path(options)?;
    let document = config_document(&path).map_err(|error| error.to_string())?;
    let Some(document) = document else {
        return Err(format!(
            "{} has no configuration; run `xenora config set {key} <value>` first",
            path.display()
        ));
    };
    match get_path(&document, key) {
        Some(value) => {
            print!("{}", json::to_document(value));
            Ok(())
        }
        None => Err(format!("{key} is not set in {}", path.display())),
    }
}

fn config_set(key: &str, value: &str, options: &GameOptions) -> Result<(), String> {
    let segments: Vec<&str> = key.split('.').collect();
    if segments.iter().any(|segment| segment.is_empty()) {
        return Err(format!("invalid configuration key {key:?}"));
    }
    let path = game_config_path(options)?;
    let mut document = config_document(&path)
        .map_err(|error| error.to_string())?
        .unwrap_or_else(|| {
            Value::object([(
                "schema_version",
                Value::from_i64(i64::from(CONFIG_SCHEMA_VERSION)),
            )])
        });
    let slot = get_path_mut(&mut document, &segments)?;
    *slot = parse_cli_value(value);
    validate_document(&document).map_err(|error| error.to_string())?;
    write_config(&path, &document).map_err(|error| error.to_string())?;
    println!(
        "{key} = {}",
        scalar_text(get_path(&document, key).unwrap_or(&Value::Null)).unwrap_or_default()
    );
    Ok(())
}

fn config_list(options: &GameOptions) -> Result<(), String> {
    let path = game_config_path(options)?;
    let Some(document) = config_document(&path).map_err(|error| error.to_string())? else {
        return Ok(());
    };
    let mut lines = Vec::new();
    list_leaves("", &document, &mut lines);
    for line in lines {
        println!("{line}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dotted_paths_read_and_create_objects() {
        let mut document = Value::object([(
            "schema_version",
            Value::from_i64(i64::from(CONFIG_SCHEMA_VERSION)),
        )]);
        *get_path_mut(&mut document, &["graphics", "frame_cap"]).unwrap() = Value::from_i64(60);
        assert_eq!(
            get_path(&document, "graphics.frame_cap"),
            Some(&Value::from_i64(60))
        );
        assert_eq!(get_path(&document, "graphics.missing"), None);
    }

    #[test]
    fn environment_bindings_only_cover_existing_switches() {
        for (key, variable) in ENVIRONMENT_BINDINGS {
            assert!(key.contains('.'), "{key}");
            assert!(variable.starts_with("XENORA_"), "{variable}");
        }
    }

    #[test]
    fn values_render_as_environment_text() {
        assert_eq!(environment_text(&Value::Bool(true)).as_deref(), Some("1"));
        assert_eq!(environment_text(&Value::Bool(false)).as_deref(), Some("0"));
        assert_eq!(
            environment_text(&Value::string("metal")).as_deref(),
            Some("metal")
        );
        assert_eq!(environment_text(&Value::Null), None);
    }
}
