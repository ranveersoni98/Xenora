// SPDX-License-Identifier: GPL-3.0-or-later

//! Per-game configuration, schema version 1.
//!
//! Files are strict JSON. Unknown keys are rejected with a JSON pointer,
//! `schema_version` must be exactly 1 (a newer file is refused whole and never
//! overwritten) and `null` means "inherit from the next lower layer". Layering
//! is per leaf key: `CLI > environment > per-game > global > built-in default`.
//!
//! The CLI and environment layers are represented as ordinary
//! [`ConfigLayer`] documents in this milestone. Wiring them to the run parser
//! and to `ConfigHandle` hot reload belongs to later milestones.

use std::collections::BTreeMap;
use std::fmt;
use std::io;
use std::path::{Path, PathBuf};

use crate::json::{self, Value};
use crate::paths;

pub const CONFIG_SCHEMA_VERSION: u32 = 1;
pub const CONFIG_FILE: &str = "config.json";
pub const MAX_CONFIG_BYTES: usize = json::MAX_CONFIG_BYTES;

macro_rules! string_enum {
    ($name:ident { $first:ident => $first_text:literal, $($variant:ident => $text:literal),+ $(,)? }) => {
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
        pub enum $name {
            #[default]
            $first,
            $($variant),+
        }

        impl $name {
            pub const ALL: &'static [Self] = &[Self::$first, $(Self::$variant),+];
            pub const TEXT: &'static [&'static str] = &[$first_text, $($text),+];

            pub fn as_str(self) -> &'static str {
                match self { Self::$first => $first_text, $(Self::$variant => $text),+ }
            }

            pub fn parse(text: &str) -> Option<Self> {
                match text { $first_text => Some(Self::$first), $($text => Some(Self::$variant),)+ _ => None }
            }
        }
    };
}

string_enum!(Backend {
    Reference => "reference",
    Metal => "metal",
});
string_enum!(Resolution {
    P1080 => "1080p",
    P1440 => "1440p",
});
string_enum!(UpscalingMode {
    Off => "off",
    Spatial => "spatial",
    Temporal => "temporal",
    Interpolation => "interpolation",
});
string_enum!(Controller {
    Auto => "auto",
    Off => "off",
    Gamepad => "gamepad",
    Keyboard => "keyboard",
});
string_enum!(Keymap {
    Pc => "pc",
    Xbox => "xbox",
    Legacy => "legacy",
});
string_enum!(AudioOutput {
    Auto => "auto",
    CoreAudio => "coreaudio",
    Offline => "offline",
});
string_enum!(Interpolation {
    Linear => "linear",
    Cubic => "cubic",
});
string_enum!(RequestAuthorization {
    OnFirstEvent => "on_first_event",
    AtStartup => "at_startup",
    Never => "never",
});
string_enum!(NotificationFallback {
    Auto => "auto",
    Osascript => "osascript",
    Stderr => "stderr",
    Off => "off",
});

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct GeneralConfig {
    pub trace: bool,
    pub wall_seconds: Option<u32>,
    pub save_root: Option<String>,
    pub profile_root: Option<String>,
    pub local_profile: Option<String>,
    pub guest_drive_root: Option<String>,
    pub console: Option<String>,
    pub dbt_cache_dir: Option<String>,
    pub asset_snapshot: Option<String>,
    pub asset_snapshot_extra: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct UpscalingConfig {
    pub mode: UpscalingMode,
    pub quality: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct GraphicsConfig {
    pub backend: Option<Backend>,
    pub present_window: bool,
    pub resolution: Option<Resolution>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub fullscreen: bool,
    pub vsync: Option<bool>,
    pub frame_cap: Option<u32>,
    pub render_scale: Option<f64>,
    pub frames_in_flight: Option<u32>,
    pub present_30hz_pacing: Option<bool>,
    pub display_link: Option<bool>,
    pub metal_hud: bool,
    pub upscaling: UpscalingConfig,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct InputConfig {
    pub controller: Option<Controller>,
    pub keymap: Option<Keymap>,
    pub keys: Option<String>,
    pub keys_file: Option<String>,
    pub hold_warmup: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct AudioConfig {
    pub output: AudioOutput,
    pub interpolation: Interpolation,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AchievementsConfig {
    pub record: bool,
    pub notify: bool,
}

impl Default for AchievementsConfig {
    fn default() -> Self {
        Self {
            record: true,
            notify: true,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NotificationsConfig {
    pub request_authorization: RequestAuthorization,
    pub progress_updates: bool,
    pub sound: bool,
    pub fallback: NotificationFallback,
}

impl Default for NotificationsConfig {
    fn default() -> Self {
        Self {
            request_authorization: RequestAuthorization::OnFirstEvent,
            progress_updates: false,
            sound: true,
            fallback: NotificationFallback::Auto,
        }
    }
}

/// The fully resolved configuration after every layer is applied.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct GameConfig {
    pub general: GeneralConfig,
    pub graphics: GraphicsConfig,
    pub input: InputConfig,
    pub audio: AudioConfig,
    pub achievements: AchievementsConfig,
    pub notifications: NotificationsConfig,
}

impl GameConfig {
    /// Validate a merged document and build the typed configuration.
    pub fn from_document(value: &Value) -> Result<Self, ConfigError> {
        validate_document(value)?;
        let object = value
            .as_object()
            .ok_or_else(|| invalid("", "expected an object"))?;

        let general = object.get("general").and_then(Value::as_object);
        let graphics = object.get("graphics").and_then(Value::as_object);
        let input = object.get("input").and_then(Value::as_object);
        let audio = object.get("audio").and_then(Value::as_object);
        let achievements = object.get("achievements").and_then(Value::as_object);
        let notifications = object.get("notifications").and_then(Value::as_object);

        let config = Self {
            general: general_from(general),
            graphics: graphics_from(graphics),
            input: input_from(input),
            audio: audio_from(audio),
            achievements: achievements_from(achievements),
            notifications: notifications_from(notifications),
        };
        config.validate_cross_fields()?;
        Ok(config)
    }

    fn validate_cross_fields(&self) -> Result<(), ConfigError> {
        let graphics = &self.graphics;
        if graphics.present_window && graphics.backend != Some(Backend::Metal) {
            return Err(invalid(
                "/graphics/backend",
                "present_window requires backend \"metal\"",
            ));
        }
        if graphics.upscaling.mode != UpscalingMode::Off && !graphics.present_window {
            return Err(invalid(
                "/graphics/upscaling/mode",
                "upscaling requires present_window",
            ));
        }
        if let Some(controller) = self.input.controller
            && controller != Controller::Off
            && !graphics.present_window
        {
            return Err(invalid(
                "/input/controller",
                "a controller mode other than \"off\" requires present_window",
            ));
        }
        if graphics.resolution.is_some() && (graphics.width.is_some() || graphics.height.is_some())
        {
            return Err(invalid(
                "/graphics/resolution",
                "resolution cannot be combined with width/height",
            ));
        }
        if graphics.width.is_some() != graphics.height.is_some() {
            return Err(invalid(
                "/graphics/width",
                "width and height must be given together",
            ));
        }
        Ok(())
    }
}

fn general_from(object: Option<&BTreeMap<String, Value>>) -> GeneralConfig {
    let Some(object) = object else {
        return GeneralConfig::default();
    };
    GeneralConfig {
        trace: boolean(object, "trace").unwrap_or(false),
        wall_seconds: integer(object, "wall_seconds").and_then(|value| u32::try_from(value).ok()),
        save_root: text(object, "save_root"),
        profile_root: text(object, "profile_root"),
        local_profile: text(object, "local_profile"),
        guest_drive_root: text(object, "guest_drive_root"),
        console: text(object, "console"),
        dbt_cache_dir: text(object, "dbt_cache_dir"),
        asset_snapshot: text(object, "asset_snapshot"),
        asset_snapshot_extra: text(object, "asset_snapshot_extra"),
    }
}

fn graphics_from(object: Option<&BTreeMap<String, Value>>) -> GraphicsConfig {
    let Some(object) = object else {
        return GraphicsConfig::default();
    };
    let upscaling = object.get("upscaling").and_then(Value::as_object);
    GraphicsConfig {
        backend: named(object, "backend", Backend::parse),
        present_window: boolean(object, "present_window").unwrap_or(false),
        resolution: named(object, "resolution", Resolution::parse),
        width: integer(object, "width").and_then(|value| u32::try_from(value).ok()),
        height: integer(object, "height").and_then(|value| u32::try_from(value).ok()),
        fullscreen: boolean(object, "fullscreen").unwrap_or(false),
        vsync: boolean(object, "vsync"),
        frame_cap: integer(object, "frame_cap").and_then(|value| u32::try_from(value).ok()),
        render_scale: object.get("render_scale").and_then(Value::as_f64),
        frames_in_flight: integer(object, "frames_in_flight")
            .and_then(|value| u32::try_from(value).ok()),
        present_30hz_pacing: boolean(object, "present_30hz_pacing"),
        display_link: boolean(object, "display_link"),
        metal_hud: boolean(object, "metal_hud").unwrap_or(false),
        upscaling: UpscalingConfig {
            mode: upscaling
                .and_then(|object| named(object, "mode", UpscalingMode::parse))
                .unwrap_or(UpscalingMode::Off),
            quality: upscaling.and_then(|object| text(object, "quality")),
        },
    }
}

fn input_from(object: Option<&BTreeMap<String, Value>>) -> InputConfig {
    let Some(object) = object else {
        return InputConfig::default();
    };
    InputConfig {
        controller: named(object, "controller", Controller::parse),
        keymap: named(object, "keymap", Keymap::parse),
        keys: text(object, "keys"),
        keys_file: text(object, "keys_file"),
        hold_warmup: boolean(object, "hold_warmup"),
    }
}

fn audio_from(object: Option<&BTreeMap<String, Value>>) -> AudioConfig {
    let Some(object) = object else {
        return AudioConfig::default();
    };
    AudioConfig {
        output: named(object, "output", AudioOutput::parse).unwrap_or(AudioOutput::Auto),
        interpolation: named(object, "interpolation", Interpolation::parse)
            .unwrap_or(Interpolation::Linear),
    }
}

fn achievements_from(object: Option<&BTreeMap<String, Value>>) -> AchievementsConfig {
    let Some(object) = object else {
        return AchievementsConfig::default();
    };
    AchievementsConfig {
        record: boolean(object, "record").unwrap_or(true),
        notify: boolean(object, "notify").unwrap_or(true),
    }
}

fn notifications_from(object: Option<&BTreeMap<String, Value>>) -> NotificationsConfig {
    let Some(object) = object else {
        return NotificationsConfig::default();
    };
    NotificationsConfig {
        request_authorization: named(object, "request_authorization", RequestAuthorization::parse)
            .unwrap_or(RequestAuthorization::OnFirstEvent),
        progress_updates: boolean(object, "progress_updates").unwrap_or(false),
        sound: boolean(object, "sound").unwrap_or(true),
        fallback: named(object, "fallback", NotificationFallback::parse)
            .unwrap_or(NotificationFallback::Auto),
    }
}

fn integer(object: &BTreeMap<String, Value>, key: &str) -> Option<i64> {
    object.get(key).and_then(Value::as_i64)
}

fn boolean(object: &BTreeMap<String, Value>, key: &str) -> Option<bool> {
    object.get(key).and_then(Value::as_bool)
}

fn text(object: &BTreeMap<String, Value>, key: &str) -> Option<String> {
    object.get(key).and_then(Value::as_str).map(str::to_owned)
}

fn named<T>(
    object: &BTreeMap<String, Value>,
    key: &str,
    parse: impl Fn(&str) -> Option<T>,
) -> Option<T> {
    object.get(key).and_then(Value::as_str).and_then(parse)
}

/// Which precedence layer a document belongs to. The declaration order is the
/// precedence order, lowest first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum LayerOrigin {
    Global,
    PerGame,
    Environment,
    Cli,
}

impl LayerOrigin {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Global => "global",
            Self::PerGame => "per-game",
            Self::Environment => "environment",
            Self::Cli => "cli",
        }
    }
}

/// One configuration document and where it came from.
#[derive(Debug, Clone)]
pub struct ConfigLayer {
    pub origin: LayerOrigin,
    pub source: Option<PathBuf>,
    pub document: Value,
}

impl ConfigLayer {
    pub fn new(origin: LayerOrigin, document: Value) -> Self {
        Self {
            origin,
            source: None,
            document,
        }
    }

    /// Read and validate one layer. A missing file is `Ok(None)`.
    pub fn from_file(origin: LayerOrigin, path: &Path) -> Result<Option<Self>, ConfigError> {
        let text = match paths::read_bounded_string(path, MAX_CONFIG_BYTES) {
            Ok(text) => text,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(io_error(Some(path.to_path_buf()), "", error)),
        };
        Self::from_text(origin, Some(path.to_path_buf()), &text).map(Some)
    }

    /// Parse and validate an in-memory document, such as a CLI or environment
    /// stub.
    pub fn from_text(
        origin: LayerOrigin,
        source: Option<PathBuf>,
        text: &str,
    ) -> Result<Self, ConfigError> {
        let document = json::parse_strict(text, MAX_CONFIG_BYTES)
            .map_err(|error| json_error(source.clone(), error))?;
        validate_document(&document).map_err(|mut error| {
            error.source = source.clone();
            error
        })?;
        Ok(Self {
            origin,
            source,
            document,
        })
    }
}

/// A configuration failure with an optional file and a JSON pointer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigError {
    pub source: Option<PathBuf>,
    pub pointer: String,
    pub kind: ConfigErrorKind,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfigErrorKind {
    Io(io::ErrorKind),
    Json(String),
    NewerSchema(u32),
    UnsupportedSchema(u32),
    Invalid(String),
}

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(source) = &self.source {
            write!(f, "{}", source.display())?;
            if !self.pointer.is_empty() {
                write!(f, ": {}", self.pointer)?;
            }
            write!(f, ": ")?;
        } else if !self.pointer.is_empty() {
            write!(f, "{}: ", self.pointer)?;
        }
        match &self.kind {
            ConfigErrorKind::Io(kind) => write!(f, "I/O error ({kind:?})"),
            ConfigErrorKind::Json(message) => write!(f, "invalid JSON: {message}"),
            ConfigErrorKind::NewerSchema(version) => write!(
                f,
                "schema_version {version} is newer than supported version {CONFIG_SCHEMA_VERSION}; refusing to use or overwrite it"
            ),
            ConfigErrorKind::UnsupportedSchema(version) => {
                write!(f, "unsupported schema_version {version}")
            }
            ConfigErrorKind::Invalid(message) => f.write_str(message),
        }
    }
}

impl std::error::Error for ConfigError {}

fn invalid(pointer: &str, message: impl Into<String>) -> ConfigError {
    ConfigError {
        source: None,
        pointer: pointer.to_owned(),
        kind: ConfigErrorKind::Invalid(message.into()),
    }
}

fn io_error(source: Option<PathBuf>, pointer: &str, error: io::Error) -> ConfigError {
    ConfigError {
        source,
        pointer: pointer.to_owned(),
        kind: ConfigErrorKind::Io(error.kind()),
    }
}

fn json_error(source: Option<PathBuf>, error: json::Error) -> ConfigError {
    ConfigError {
        source,
        pointer: String::new(),
        kind: ConfigErrorKind::Json(error.to_string()),
    }
}

fn child(pointer: &str, key: &str) -> String {
    format!("{pointer}/{}", key.replace('~', "~0").replace('/', "~1"))
}

/// Validate types, ranges, enums and unknown keys without applying cross-field
/// rules. Cross-field rules need the merged document, not one layer.
pub fn validate_document(value: &Value) -> Result<(), ConfigError> {
    let object = expect_object(value, "")?;
    let version = object
        .get("schema_version")
        .ok_or_else(|| invalid("/schema_version", "missing schema_version"))?;
    let version = expect_int(version, "/schema_version", 0, i64::MAX)?;
    let version = u32::try_from(version).unwrap_or(u32::MAX);
    if version > CONFIG_SCHEMA_VERSION {
        return Err(ConfigError {
            source: None,
            pointer: "/schema_version".to_owned(),
            kind: ConfigErrorKind::NewerSchema(version),
        });
    }
    if version != CONFIG_SCHEMA_VERSION {
        return Err(ConfigError {
            source: None,
            pointer: "/schema_version".to_owned(),
            kind: ConfigErrorKind::UnsupportedSchema(version),
        });
    }
    check_keys(
        object,
        "",
        &[
            "schema_version",
            "general",
            "graphics",
            "input",
            "audio",
            "achievements",
            "notifications",
        ],
    )?;
    if let Some(general) = object.get("general") {
        validate_general(general)?;
    }
    if let Some(graphics) = object.get("graphics") {
        validate_graphics(graphics)?;
    }
    if let Some(input) = object.get("input") {
        validate_input(input)?;
    }
    if let Some(audio) = object.get("audio") {
        validate_audio(audio)?;
    }
    if let Some(achievements) = object.get("achievements") {
        validate_achievements(achievements)?;
    }
    if let Some(notifications) = object.get("notifications") {
        validate_notifications(notifications)?;
    }
    Ok(())
}

fn validate_general(value: &Value) -> Result<(), ConfigError> {
    let pointer = "/general";
    let object = expect_object(value, pointer)?;
    check_keys(
        object,
        pointer,
        &[
            "trace",
            "wall_seconds",
            "save_root",
            "profile_root",
            "local_profile",
            "guest_drive_root",
            "console",
            "dbt_cache_dir",
            "asset_snapshot",
            "asset_snapshot_extra",
        ],
    )?;
    bool_field(object, "trace", pointer)?;
    int_field(object, "wall_seconds", pointer, 1, 3_600)?;
    for key in [
        "save_root",
        "profile_root",
        "local_profile",
        "guest_drive_root",
        "console",
        "dbt_cache_dir",
        "asset_snapshot",
        "asset_snapshot_extra",
    ] {
        string_field(object, key, pointer)?;
    }
    Ok(())
}

fn validate_graphics(value: &Value) -> Result<(), ConfigError> {
    let pointer = "/graphics";
    let object = expect_object(value, pointer)?;
    check_keys(
        object,
        pointer,
        &[
            "backend",
            "present_window",
            "resolution",
            "width",
            "height",
            "fullscreen",
            "vsync",
            "frame_cap",
            "render_scale",
            "frames_in_flight",
            "present_30hz_pacing",
            "display_link",
            "metal_hud",
            "upscaling",
        ],
    )?;
    enum_field(object, "backend", pointer, Backend::TEXT)?;
    bool_field(object, "present_window", pointer)?;
    enum_field(object, "resolution", pointer, Resolution::TEXT)?;
    int_field(object, "width", pointer, 320, 7_680)?;
    int_field(object, "height", pointer, 320, 7_680)?;
    bool_field(object, "fullscreen", pointer)?;
    bool_field(object, "vsync", pointer)?;
    int_field(object, "frame_cap", pointer, 0, 240)?;
    if let Some(value) = member(object, "render_scale") {
        let scale = expect_number(value, &child(pointer, "render_scale"))?;
        if !(0.5..1.0).contains(&scale) {
            return Err(invalid(
                &child(pointer, "render_scale"),
                "must be at least 0.5 and below 1.0",
            ));
        }
    }
    int_field(object, "frames_in_flight", pointer, 2, 3)?;
    bool_field(object, "present_30hz_pacing", pointer)?;
    bool_field(object, "display_link", pointer)?;
    bool_field(object, "metal_hud", pointer)?;
    if let Some(upscaling) = object.get("upscaling") {
        let pointer = child(pointer, "upscaling");
        let object = expect_object(upscaling, &pointer)?;
        check_keys(object, &pointer, &["mode", "quality"])?;
        enum_field(object, "mode", &pointer, UpscalingMode::TEXT)?;
        string_field(object, "quality", &pointer)?;
    }
    Ok(())
}

fn validate_input(value: &Value) -> Result<(), ConfigError> {
    let pointer = "/input";
    let object = expect_object(value, pointer)?;
    check_keys(
        object,
        pointer,
        &["controller", "keymap", "keys", "keys_file", "hold_warmup"],
    )?;
    enum_field(object, "controller", pointer, Controller::TEXT)?;
    enum_field(object, "keymap", pointer, Keymap::TEXT)?;
    string_field(object, "keys", pointer)?;
    string_field(object, "keys_file", pointer)?;
    bool_field(object, "hold_warmup", pointer)?;
    Ok(())
}

fn validate_audio(value: &Value) -> Result<(), ConfigError> {
    let pointer = "/audio";
    let object = expect_object(value, pointer)?;
    check_keys(object, pointer, &["output", "interpolation"])?;
    enum_field(object, "output", pointer, AudioOutput::TEXT)?;
    enum_field(object, "interpolation", pointer, Interpolation::TEXT)?;
    Ok(())
}

fn validate_achievements(value: &Value) -> Result<(), ConfigError> {
    let pointer = "/achievements";
    let object = expect_object(value, pointer)?;
    check_keys(object, pointer, &["record", "notify"])?;
    bool_field(object, "record", pointer)?;
    bool_field(object, "notify", pointer)?;
    Ok(())
}

fn validate_notifications(value: &Value) -> Result<(), ConfigError> {
    let pointer = "/notifications";
    let object = expect_object(value, pointer)?;
    check_keys(
        object,
        pointer,
        &[
            "request_authorization",
            "progress_updates",
            "sound",
            "fallback",
        ],
    )?;
    enum_field(
        object,
        "request_authorization",
        pointer,
        RequestAuthorization::TEXT,
    )?;
    bool_field(object, "progress_updates", pointer)?;
    bool_field(object, "sound", pointer)?;
    enum_field(object, "fallback", pointer, NotificationFallback::TEXT)?;
    Ok(())
}

fn check_keys(
    object: &BTreeMap<String, Value>,
    pointer: &str,
    allowed: &[&str],
) -> Result<(), ConfigError> {
    for key in object.keys() {
        if key == "$schema" || key.starts_with("x-") {
            continue;
        }
        if !allowed.contains(&key.as_str()) {
            return Err(invalid(&child(pointer, key), "unknown key"));
        }
    }
    Ok(())
}

fn expect_object<'a>(
    value: &'a Value,
    pointer: &str,
) -> Result<&'a BTreeMap<String, Value>, ConfigError> {
    value
        .as_object()
        .ok_or_else(|| invalid(pointer, "expected an object"))
}

fn expect_int(value: &Value, pointer: &str, min: i64, max: i64) -> Result<i64, ConfigError> {
    let number = value
        .as_i64()
        .ok_or_else(|| invalid(pointer, "expected an integer"))?;
    if number < min || number > max {
        return Err(invalid(
            pointer,
            format!("must be between {min} and {max}, got {number}"),
        ));
    }
    Ok(number)
}

fn expect_number(value: &Value, pointer: &str) -> Result<f64, ConfigError> {
    value
        .as_f64()
        .ok_or_else(|| invalid(pointer, "expected a number"))
}

/// A member that is absent or `null` means "inherit".
fn member<'a>(object: &'a BTreeMap<String, Value>, key: &str) -> Option<&'a Value> {
    object.get(key).filter(|value| !value.is_null())
}

fn int_field(
    object: &BTreeMap<String, Value>,
    key: &str,
    parent: &str,
    min: i64,
    max: i64,
) -> Result<(), ConfigError> {
    if let Some(value) = member(object, key) {
        expect_int(value, &child(parent, key), min, max)?;
    }
    Ok(())
}

fn bool_field(
    object: &BTreeMap<String, Value>,
    key: &str,
    parent: &str,
) -> Result<(), ConfigError> {
    if let Some(value) = member(object, key)
        && value.as_bool().is_none()
    {
        return Err(invalid(&child(parent, key), "expected a boolean"));
    }
    Ok(())
}

fn string_field(
    object: &BTreeMap<String, Value>,
    key: &str,
    parent: &str,
) -> Result<(), ConfigError> {
    if let Some(value) = member(object, key)
        && value.as_str().is_none()
    {
        return Err(invalid(&child(parent, key), "expected a string"));
    }
    Ok(())
}

fn enum_field(
    object: &BTreeMap<String, Value>,
    key: &str,
    parent: &str,
    allowed: &[&str],
) -> Result<(), ConfigError> {
    if let Some(value) = member(object, key) {
        let text = value
            .as_str()
            .ok_or_else(|| invalid(&child(parent, key), "expected a string"))?;
        if !allowed.contains(&text) {
            return Err(invalid(
                &child(parent, key),
                format!("expected one of {allowed:?}, got {text:?}"),
            ));
        }
    }
    Ok(())
}

/// Merge `overlay` into `base` per leaf key.
///
/// Objects merge recursively, arrays and scalars replace, and `null` inherits
/// the lower value instead of erasing it.
pub fn merge_value(base: &mut Value, overlay: &Value) {
    match (base, overlay) {
        (Value::Object(base_map), Value::Object(overlay_map)) => {
            for (key, value) in overlay_map {
                match base_map.get_mut(key) {
                    Some(slot) => merge_value(slot, value),
                    None => {
                        if !value.is_null() {
                            base_map.insert(key.clone(), value.clone());
                        }
                    }
                }
            }
        }
        (_, Value::Null) => {}
        (slot, value) => *slot = value.clone(),
    }
}

/// Apply every layer in precedence order and return the effective config.
pub fn merge_layers(layers: &[ConfigLayer]) -> Result<GameConfig, ConfigError> {
    let mut ordered: Vec<&ConfigLayer> = layers.iter().collect();
    ordered.sort_by_key(|layer| layer.origin);
    let mut merged = Value::object([(
        "schema_version",
        Value::from_i64(i64::from(CONFIG_SCHEMA_VERSION)),
    )]);
    for layer in ordered {
        merge_value(&mut merged, &layer.document);
    }
    GameConfig::from_document(&merged)
}

/// Read the global and per-game files, if present, as layers.
///
/// Environment and CLI documents are added by the caller; files sit below
/// them.
pub fn file_layers(
    global: Option<&Path>,
    per_game: Option<&Path>,
) -> Result<Vec<ConfigLayer>, ConfigError> {
    let mut layers = Vec::new();
    if let Some(path) = global
        && let Some(layer) = ConfigLayer::from_file(LayerOrigin::Global, path)?
    {
        layers.push(layer);
    }
    if let Some(path) = per_game
        && let Some(layer) = ConfigLayer::from_file(LayerOrigin::PerGame, path)?
    {
        layers.push(layer);
    }
    Ok(layers)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn layer(origin: LayerOrigin, text: &str) -> ConfigLayer {
        ConfigLayer::from_text(origin, None, text).unwrap()
    }

    #[test]
    fn defaults_match_the_documented_baseline() {
        let config = GameConfig::default();
        assert!(!config.general.trace);
        assert_eq!(config.graphics.backend, None);
        assert!(!config.graphics.present_window);
        assert_eq!(config.graphics.upscaling.mode, UpscalingMode::Off);
        assert_eq!(config.input.controller, None);
        assert_eq!(config.audio.output, AudioOutput::Auto);
        assert_eq!(config.audio.interpolation, Interpolation::Linear);
        assert!(config.achievements.record);
        assert!(config.achievements.notify);
        assert_eq!(
            config.notifications.request_authorization,
            RequestAuthorization::OnFirstEvent
        );
        assert!(!config.notifications.progress_updates);
        assert!(config.notifications.sound);
        assert_eq!(config.notifications.fallback, NotificationFallback::Auto);
    }

    #[test]
    fn precedence_is_cli_then_environment_then_game_then_global() {
        let documents = [
            (
                LayerOrigin::Global,
                r#"{"schema_version":1,"graphics":{"frame_cap":30,"metal_hud":true}}"#,
            ),
            (
                LayerOrigin::PerGame,
                r#"{"schema_version":1,"graphics":{"frame_cap":60}}"#,
            ),
            (
                LayerOrigin::Environment,
                r#"{"schema_version":1,"graphics":{"frame_cap":90}}"#,
            ),
            (
                LayerOrigin::Cli,
                r#"{"schema_version":1,"graphics":{"frame_cap":120}}"#,
            ),
        ];
        let all: Vec<ConfigLayer> = documents
            .iter()
            .map(|(origin, text)| layer(*origin, text))
            .collect();
        let config = merge_layers(&all).unwrap();
        assert_eq!(config.graphics.frame_cap, Some(120));
        assert!(config.graphics.metal_hud);

        for (expected, keep) in [(90, 3), (60, 2), (30, 1)] {
            let subset: Vec<ConfigLayer> = all[..keep].to_vec();
            assert_eq!(
                merge_layers(&subset).unwrap().graphics.frame_cap,
                Some(expected),
                "with {keep} layers"
            );
        }
        assert_eq!(merge_layers(&[]).unwrap(), GameConfig::default());
    }

    #[test]
    fn null_inherits_from_the_lower_layer() {
        let layers = [
            layer(
                LayerOrigin::Global,
                r#"{"schema_version":1,"graphics":{"frame_cap":30},"audio":{"output":"offline"}}"#,
            ),
            layer(
                LayerOrigin::PerGame,
                r#"{"schema_version":1,"graphics":{"frame_cap":null},"audio":{"output":null}}"#,
            ),
        ];
        let config = merge_layers(&layers).unwrap();
        assert_eq!(config.graphics.frame_cap, Some(30));
        assert_eq!(config.audio.output, AudioOutput::Offline);
    }

    #[test]
    fn nested_objects_merge_per_leaf() {
        let layers = [
            layer(
                LayerOrigin::Global,
                r#"{"schema_version":1,"graphics":{"upscaling":{"mode":"temporal","quality":"high"},"present_window":true,"backend":"metal"}}"#,
            ),
            layer(
                LayerOrigin::PerGame,
                r#"{"schema_version":1,"graphics":{"upscaling":{"quality":"medium"}}}"#,
            ),
        ];
        let config = merge_layers(&layers).unwrap();
        assert_eq!(config.graphics.upscaling.mode, UpscalingMode::Temporal);
        assert_eq!(config.graphics.upscaling.quality.as_deref(), Some("medium"));
    }

    #[test]
    fn unknown_keys_report_a_json_pointer() {
        let error = ConfigLayer::from_text(
            LayerOrigin::PerGame,
            Some(PathBuf::from("/tmp/config.json")),
            r#"{"schema_version":1,"graphics":{"bogus":1}}"#,
        )
        .unwrap_err();
        assert_eq!(error.pointer, "/graphics/bogus");
        assert_eq!(error.source, Some(PathBuf::from("/tmp/config.json")));
        assert!(error.to_string().contains("/graphics/bogus"));
    }

    #[test]
    fn forward_compatible_keys_are_ignored() {
        let config = merge_layers(&[layer(
            LayerOrigin::PerGame,
            r#"{"$schema":"x","schema_version":1,"x-note":"hi","graphics":{"x-future":{"a":1}}}"#,
        )])
        .unwrap();
        assert_eq!(config, GameConfig::default());
    }

    #[test]
    fn newer_schema_is_refused_whole() {
        let error = ConfigLayer::from_text(
            LayerOrigin::Global,
            None,
            r#"{"schema_version":2,"audio":{"output":"offline"}}"#,
        )
        .unwrap_err();
        assert_eq!(error.kind, ConfigErrorKind::NewerSchema(2));
        assert_eq!(error.pointer, "/schema_version");
    }

    #[test]
    fn wrong_types_ranges_and_enums_are_rejected() {
        for (document, pointer) in [
            (
                r#"{"schema_version":1,"general":{"wall_seconds":0}}"#,
                "/general/wall_seconds",
            ),
            (
                r#"{"schema_version":1,"general":{"wall_seconds":1.5}}"#,
                "/general/wall_seconds",
            ),
            (
                r#"{"schema_version":1,"graphics":{"backend":"vulkan"}}"#,
                "/graphics/backend",
            ),
            (
                r#"{"schema_version":1,"graphics":{"width":100}}"#,
                "/graphics/width",
            ),
            (
                r#"{"schema_version":1,"graphics":{"render_scale":1.0}}"#,
                "/graphics/render_scale",
            ),
            (
                r#"{"schema_version":1,"graphics":{"frames_in_flight":4}}"#,
                "/graphics/frames_in_flight",
            ),
            (
                r#"{"schema_version":1,"audio":{"output":true}}"#,
                "/audio/output",
            ),
        ] {
            let error = ConfigLayer::from_text(LayerOrigin::PerGame, None, document).unwrap_err();
            assert_eq!(error.pointer, pointer, "{document}");
        }
    }

    #[test]
    fn cross_field_invariants_apply_to_the_merged_document() {
        let error = merge_layers(&[layer(
            LayerOrigin::PerGame,
            r#"{"schema_version":1,"graphics":{"present_window":true}}"#,
        )])
        .unwrap_err();
        assert_eq!(error.pointer, "/graphics/backend");

        let error = merge_layers(&[layer(
            LayerOrigin::PerGame,
            r#"{"schema_version":1,"graphics":{"present_window":true,"backend":"metal","resolution":"1080p","width":1920}}"#,
        )])
        .unwrap_err();
        assert_eq!(error.pointer, "/graphics/resolution");

        let error = merge_layers(&[layer(
            LayerOrigin::PerGame,
            r#"{"schema_version":1,"graphics":{"width":1920}}"#,
        )])
        .unwrap_err();
        assert_eq!(error.pointer, "/graphics/width");

        let error = merge_layers(&[layer(
            LayerOrigin::PerGame,
            r#"{"schema_version":1,"input":{"controller":"gamepad"}}"#,
        )])
        .unwrap_err();
        assert_eq!(error.pointer, "/input/controller");

        // A layer that only supplies the other half is fine once merged.
        let config = merge_layers(&[
            layer(
                LayerOrigin::Global,
                r#"{"schema_version":1,"graphics":{"present_window":true,"backend":"metal"}}"#,
            ),
            layer(
                LayerOrigin::PerGame,
                r#"{"schema_version":1,"input":{"controller":"gamepad"}}"#,
            ),
        ])
        .unwrap();
        assert_eq!(config.input.controller, Some(Controller::Gamepad));
    }

    #[test]
    fn missing_file_is_not_an_error() {
        let directory = std::env::temp_dir().canonicalize().unwrap().join(format!(
            "xenora-userdata-config-missing-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&directory);
        std::fs::create_dir_all(&directory).unwrap();
        let layers = file_layers(
            Some(&directory.join("none-global.json")),
            Some(&directory.join("none-game.json")),
        )
        .unwrap();
        assert!(layers.is_empty());
        std::fs::remove_dir_all(&directory).unwrap();
    }
}
