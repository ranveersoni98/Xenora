// SPDX-License-Identifier: GPL-3.0-or-later

//! Fixture-driven tests for the user-data schemas.
//!
//! Fixtures live in `tests/fixtures/`. Nothing here runs a guest, a PE or a GPU.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use xenora_userdata::achievements::{
    ACHIEVEMENTS_FILE, AchievementGame, AchievementSource, AchievementStore, MAX_FILE_BYTES,
    MergeOutcome, ProfileMeta, StoreLoad, load_store,
};
use xenora_userdata::config::{
    AudioOutput, Backend, ConfigErrorKind, ConfigLayer, Controller, Interpolation, LayerOrigin,
    NotificationFallback, UpscalingMode, merge_layers,
};
use xenora_userdata::identity::{
    ExecutableRecord, GameRecord, IdentityInputs, IdentitySource, MAX_GAME_RECORD_BYTES,
    parse_microsoft_game_config, resolve_identity,
};
use xenora_userdata::json;
use xenora_userdata::state::{GameState, StateError};

const NOW: &str = "2026-12-21T18:04:11Z";
const LATER: &str = "2026-12-21T19:00:00Z";

fn fixture(relative: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join(relative)
}

fn game() -> AchievementGame {
    AchievementGame {
        identity: "Example Game VI".to_owned(),
        identity_source: IdentitySource::MicrosoftGameConfigDefaultDisplayName,
        directory: "Example-Game-VI".to_owned(),
        executable: "ExampleGameVI.exe".to_owned(),
        executable_sha256: None,
        service_configuration_id: None,
    }
}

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
            "xenora-userdata-fixtures-{tag}-{}-{nanos}-{sequence}",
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

#[test]
fn valid_achievements_fixture_parses() {
    let text = fs::read_to_string(fixture("achievements/valid.json")).unwrap();
    let value = json::parse_strict(&text, MAX_FILE_BYTES).unwrap();
    let store = AchievementStore::from_value(&value).unwrap();
    assert!(!store.read_only);
    assert_eq!(store.game.identity, "Example Game VI");
    assert_eq!(store.profiles.len(), 1);
    let profile = &store.profiles["player-one"];
    assert_eq!(profile.display_name, "Player One");
    let achievement = &profile.achievements["3"];
    assert_eq!(achievement.progress, 100);
    assert!(achievement.unlocked);
    assert_eq!(achievement.unlocked_at.as_deref(), Some(NOW));
    // The document is deterministic and round-trips through the reader.
    let document = store.to_document();
    assert_eq!(document, store.to_document());
    let reparsed =
        AchievementStore::from_value(&json::parse_strict(&document, MAX_FILE_BYTES).unwrap())
            .unwrap();
    assert_eq!(reparsed, store);
}

#[test]
fn corrupt_achievements_fixture_is_quarantined() {
    let temp = TempDir::new("corrupt");
    let path = temp.0.join(ACHIEVEMENTS_FILE);
    fs::copy(fixture("achievements/corrupt.json"), &path).unwrap();
    let load = load_store(&path, &game(), NOW).unwrap();
    let StoreLoad::Corrupt {
        store,
        quarantine,
        error,
    } = load
    else {
        panic!("expected the corrupt fixture to be quarantined");
    };
    assert!(!error.is_empty());
    let quarantine = quarantine.expect("rename should succeed in a writable directory");
    assert!(quarantine.exists());
    assert!(!path.exists());
    assert_eq!(store.recovery.as_ref().unwrap().at, NOW);
    assert!(!store.read_only);
}

#[test]
fn duplicate_and_out_of_order_unlocks_raise_nothing() {
    let text = fs::read_to_string(fixture("achievements/duplicate_unlocks.json")).unwrap();
    let value = json::parse_strict(&text, MAX_FILE_BYTES).unwrap();
    let mut store = AchievementStore::from_value(&value).unwrap();
    let earliest = store.profiles["default"].achievements["7"]
        .unlocked_at
        .clone();
    assert_eq!(earliest.as_deref(), Some("2026-12-20T22:11:05Z"));

    // A later report of 100 for an already-unlocked id, and an out-of-order 10.
    let MergeOutcome {
        transitions,
        dropped,
    } = store
        .merge_report(
            "default",
            &ProfileMeta::default(),
            &[("7".to_owned(), 100), ("7".to_owned(), 10)],
            AchievementSource::XboxLiveProgressUpdate,
            LATER,
        )
        .unwrap();
    assert!(transitions.is_empty());
    assert_eq!(dropped, 0);
    let achievement = &store.profiles["default"].achievements["7"];
    assert_eq!(achievement.progress, 100);
    assert_eq!(achievement.unlocked_at, earliest);
    assert_eq!(achievement.last_reported_at, LATER);
}

#[test]
fn valid_config_fixture_layers_into_the_typed_config() {
    let layer = ConfigLayer::from_file(LayerOrigin::PerGame, &fixture("config/valid.json"))
        .unwrap()
        .expect("fixture exists");
    let config = merge_layers(&[layer]).unwrap();
    assert_eq!(config.general.wall_seconds, Some(60));
    assert_eq!(
        config.general.save_root.as_deref(),
        Some("/tmp/xenora-saves")
    );
    assert_eq!(config.graphics.backend, Some(Backend::Metal));
    assert!(config.graphics.present_window);
    assert_eq!(config.graphics.frame_cap, Some(60));
    assert_eq!(config.graphics.render_scale, Some(0.75));
    assert_eq!(config.graphics.frames_in_flight, Some(3));
    assert_eq!(config.graphics.upscaling.mode, UpscalingMode::Temporal);
    assert_eq!(config.graphics.upscaling.quality.as_deref(), Some("high"));
    assert_eq!(config.input.controller, Some(Controller::Gamepad));
    assert_eq!(config.audio.output, AudioOutput::CoreAudio);
    assert_eq!(config.audio.interpolation, Interpolation::Cubic);
    assert!(config.achievements.record);
    assert!(!config.achievements.notify);
    assert!(config.notifications.progress_updates);
    assert!(!config.notifications.sound);
    assert_eq!(config.notifications.fallback, NotificationFallback::Stderr);
}

#[test]
fn unknown_config_key_fixture_reports_its_pointer() {
    let error = ConfigLayer::from_file(LayerOrigin::PerGame, &fixture("config/unknown_key.json"))
        .unwrap_err();
    assert_eq!(error.pointer, "/graphics/bogus");
    assert!(matches!(error.kind, ConfigErrorKind::Invalid(_)));
    assert!(error.source.unwrap().ends_with("unknown_key.json"));
}

#[test]
fn newer_config_fixture_is_refused_whole() {
    let error = ConfigLayer::from_file(LayerOrigin::Global, &fixture("config/wrong_version.json"))
        .unwrap_err();
    assert_eq!(error.kind, ConfigErrorKind::NewerSchema(2));
    assert_eq!(error.pointer, "/schema_version");
}

#[test]
fn identity_config_variants_pick_the_documented_source() {
    for (file, expected_identity, expected_source) in [
        (
            "identity/override-display-name.config",
            "Demo Override",
            IdentitySource::MicrosoftGameConfigOverrideDisplayName,
        ),
        (
            "identity/default-display-name.config",
            "Example Default",
            IdentitySource::MicrosoftGameConfigDefaultDisplayName,
        ),
        (
            "identity/identity-name.config",
            "Example Identity",
            IdentitySource::MicrosoftGameConfigIdentity,
        ),
    ] {
        let xml = fs::read_to_string(fixture(file)).unwrap();
        let config = parse_microsoft_game_config(&xml, Some("Demo.exe")).unwrap();
        let resolved = resolve_identity(&IdentityInputs {
            microsoft_game_config: Some(&config),
            pe_product_name: Some("PE Product"),
            pe_file_description: Some("PE Description"),
            ..IdentityInputs::default()
        });
        assert_eq!(resolved.identity, expected_identity, "{file}");
        assert_eq!(resolved.source, expected_source, "{file}");
    }
}

#[test]
fn invalid_identity_config_fixture_is_refused() {
    let xml = fs::read_to_string(fixture("identity/invalid-doctype.config")).unwrap();
    assert!(parse_microsoft_game_config(&xml, Some("Demo.exe")).is_err());
}

#[test]
fn game_record_v1_fixture_migrates_to_v2() {
    let text = fs::read_to_string(fixture("game/v1.json")).unwrap();
    let value = json::parse_strict(&text, MAX_GAME_RECORD_BYTES).unwrap();
    let record = GameRecord::from_value(&value).unwrap();
    assert_eq!(record.schema_version, 2);
    assert_eq!(
        record.executables,
        [ExecutableRecord::named("game_scarlett_master.exe")]
    );
    assert_eq!(record.aliases, ["Example Game VI"]);
    assert_eq!(record.display_name, None);
    assert!(record.dlc.is_empty());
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
}

#[test]
fn game_record_v2_fixture_round_trips_with_metadata() {
    let text = fs::read_to_string(fixture("game/v2.json")).unwrap();
    let value = json::parse_strict(&text, MAX_GAME_RECORD_BYTES).unwrap();
    let record = GameRecord::from_value(&value).unwrap();
    assert_eq!(record.title_id.as_deref(), Some("7952987A"));
    assert_eq!(record.product_id.as_deref(), Some("9NL3WWNZLZZN"));
    assert_eq!(record.publisher.as_deref(), Some("Rockstar Games"));
    assert_eq!(record.executables[0].size, Some(120_181_760));
    assert_eq!(record.executables[0].pe_timestamp, Some(1_730_000_000));
    assert_eq!(record.dlc.len(), 1);
    let cover = record.cover_art.as_ref().unwrap();
    assert!(!cover.resolved);
    assert!(cover.path.is_none());
    assert!(cover.source_path.is_some());
    assert_eq!(GameRecord::from_value(&record.to_value()).unwrap(), record);
    // Run statistics belong to state.json, not game.json.
    let object = record.to_value();
    let object = object.as_object().unwrap();
    for key in [
        "last_launched_at",
        "last_exit_code",
        "last_backend",
        "launch_count",
        "total_playtime_seconds",
        "last_presented_frame",
    ] {
        assert!(object.get(key).is_none(), "{key}");
    }
}

#[test]
fn newer_game_record_fixture_is_refused() {
    let text = fs::read_to_string(fixture("game/v3.json")).unwrap();
    let value = json::parse_strict(&text, MAX_GAME_RECORD_BYTES).unwrap();
    assert!(GameRecord::from_value(&value).is_err());
}

#[test]
fn state_fixtures_separate_run_stats_and_refuse_a_newer_schema() {
    let text = fs::read_to_string(fixture("state/v1.json")).unwrap();
    let value = json::parse_strict(&text, 64 * 1024).unwrap();
    let state = GameState::from_value(&value).unwrap();
    assert_eq!(state.launch_count, 3);
    assert_eq!(state.total_playtime_seconds, 4200);
    assert_eq!(state.last_backend.as_deref(), Some("metal"));
    assert!(!state.read_only);

    let text = fs::read_to_string(fixture("state/v2.json")).unwrap();
    let value = json::parse_strict(&text, 64 * 1024).unwrap();
    let newer = GameState::from_value(&value).unwrap();
    assert!(newer.read_only);
    let temp = TempDir::new("state");
    let path = temp.0.join("state.json");
    fs::copy(fixture("state/v2.json"), &path).unwrap();
    let before = fs::read(&path).unwrap();
    assert!(matches!(newer.save(&path), Err(StateError::ReadOnly)));
    assert_eq!(fs::read(&path).unwrap(), before);
}
