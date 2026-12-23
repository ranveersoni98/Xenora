// SPDX-License-Identifier: GPL-3.0-or-later

//! Robustness tests for the user-data crate: untrusted JSON, randomized
//! mutation, bounded resources, atomic replacement and concurrent writers.
//!
//! Nothing here runs a guest, a PE or a GPU.

use std::collections::BTreeMap;
use std::fs;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use xenora_userdata::achievements::{
    ACHIEVEMENTS_FILE, AchievementGame, AchievementSource, AchievementStore,
    MAX_ACHIEVEMENTS_PER_PROFILE, MAX_FILE_BYTES, MAX_PROFILES, ProfileMeta, StoreLoad,
    apply_report, load_store,
};
use xenora_userdata::config::{ConfigErrorKind, ConfigLayer, LayerOrigin};
use xenora_userdata::identity::{
    GameRecord, IdentitySource, MAX_ALIASES, MAX_DLC, MAX_EXECUTABLES, MAX_GAME_RECORD_BYTES,
};
use xenora_userdata::json::{
    self, DuplicateKeys, ErrorKind, MAX_ACHIEVEMENTS_BYTES, MAX_CONFIG_BYTES, MAX_DEPTH, Value,
};
use xenora_userdata::paths;
use xenora_userdata::state::{GameState, MAX_STATE_BYTES, StateError};

const NOW: &str = "2026-12-21T18:04:11Z";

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
            "xenora-userdata-hardening-{tag}-{}-{nanos}-{sequence}",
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

fn fixture(relative: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join(relative)
}

fn fixture_corpus() -> Vec<Vec<u8>> {
    [
        "achievements/valid.json",
        "achievements/duplicate_unlocks.json",
        "achievements/corrupt.json",
        "config/valid.json",
        "config/unknown_key.json",
        "config/wrong_version.json",
        "game/v1.json",
        "game/v2.json",
        "game/v3.json",
        "state/v1.json",
        "state/v2.json",
    ]
    .into_iter()
    .map(|relative| fs::read(fixture(relative)).unwrap())
    .collect()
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

/// Parse inside `catch_unwind` so a panic is reported as a failed assertion
/// naming the input instead of an opaque test abort.
fn parse_no_panic(text: &str, max: usize) -> Result<Value, json::Error> {
    match catch_unwind(AssertUnwindSafe(|| json::parse_strict(text, max))) {
        Ok(result) => result,
        Err(_) => panic!("the JSON reader panicked on: {:?}", preview(text)),
    }
}

fn preview(text: &str) -> String {
    text.chars().take(120).collect()
}

fn assert_round_trips(value: &Value) {
    let document = json::to_document(value);
    assert_eq!(document, json::to_document(value));
    let reparsed = parse_no_panic(&document, MAX_ACHIEVEMENTS_BYTES)
        .expect("the writer must emit a document the reader accepts");
    assert_eq!(&reparsed, value);
}

#[test]
fn malformed_documents_error_instead_of_panicking() {
    let documents = [
        "",
        " ",
        "{",
        "[",
        "\"",
        "{\"a\"",
        "{\"a\":",
        "{\"a\":1",
        "[1,",
        "nul",
        "tru",
        "fals",
        "-",
        "1.",
        "1e",
        "1e+",
        "01",
        "--1",
        "\"\\u\"",
        "\"\\u12\"",
        "\"\\ud800\"",
        "\"\\ud800\\ud800\"",
        "\"\\udc00\"",
        "\"\\u0000\"",
        "{\"a\":1,\"a\":2}",
        "{\"a\":1} trailing",
        "[1] []",
        "\"raw\nnewline\"",
        "\u{feff}{}",
    ];
    for document in documents {
        let _ = parse_no_panic(document, MAX_CONFIG_BYTES);
    }
    assert!(matches!(
        parse_no_panic("{\"a\":1,\"a\":2}", MAX_CONFIG_BYTES)
            .unwrap_err()
            .kind,
        ErrorKind::DuplicateKey(key) if key == "a"
    ));
    assert!(matches!(
        parse_no_panic("\"\\ud800\"", MAX_CONFIG_BYTES)
            .unwrap_err()
            .kind,
        ErrorKind::InvalidSurrogate
    ));
}

#[test]
fn every_truncated_fixture_prefix_is_handled_without_a_panic() {
    for bytes in fixture_corpus() {
        let Ok(text) = String::from_utf8(bytes) else {
            continue;
        };
        let step = (text.len() / 200).max(1);
        let mut cut = 0;
        while cut <= text.len() {
            if text.is_char_boundary(cut)
                && let Ok(value) = parse_no_panic(&text[..cut], MAX_ACHIEVEMENTS_BYTES)
            {
                assert_round_trips(&value);
            }
            cut += step;
        }
        if let Ok(value) = parse_no_panic(&text, MAX_ACHIEVEMENTS_BYTES) {
            assert_round_trips(&value);
        }
    }
}

#[test]
fn deep_nesting_is_bounded_not_recursive_without_limit() {
    for depth in [
        1,
        MAX_DEPTH - 1,
        MAX_DEPTH,
        MAX_DEPTH + 1,
        MAX_DEPTH + 50,
        1_000,
        10_000,
    ] {
        let arrays = format!("{}0{}", "[".repeat(depth), "]".repeat(depth));
        let result = parse_no_panic(&arrays, MAX_ACHIEVEMENTS_BYTES);
        assert_eq!(result.is_ok(), depth <= MAX_DEPTH, "array depth {depth}");
        let objects = format!("{}0{}", "{\"a\":".repeat(depth), "}".repeat(depth));
        let result = parse_no_panic(&objects, MAX_ACHIEVEMENTS_BYTES);
        assert_eq!(result.is_ok(), depth <= MAX_DEPTH, "object depth {depth}");
    }
    let deep = format!(
        "{}0{}",
        "[".repeat(MAX_DEPTH + 1),
        "]".repeat(MAX_DEPTH + 1)
    );
    assert!(matches!(
        parse_no_panic(&deep, MAX_ACHIEVEMENTS_BYTES)
            .unwrap_err()
            .kind,
        ErrorKind::TooDeep { max: MAX_DEPTH }
    ));
}

#[test]
fn huge_numbers_are_kept_as_spelling_and_never_overflow() {
    let documents = [
        "9".repeat(100_000),
        format!("-{}", "9".repeat(100_000)),
        format!("1.{}", "0".repeat(100_000)),
        format!("1e{}", "9".repeat(1_000)),
        format!("-1e-{}", "9".repeat(1_000)),
        format!("0.{}", "0".repeat(100_000)),
        "-0".to_owned(),
    ];
    for document in documents {
        let value = parse_no_panic(&document, MAX_ACHIEVEMENTS_BYTES).expect("grammar is valid");
        // Reading the value as a machine number must not panic either.
        let _ = value.as_i64();
        let _ = value.as_f64();
        let _ = value.as_str();
        assert_round_trips(&value);
    }
    let huge = parse_no_panic(&"9".repeat(1_000), MAX_ACHIEVEMENTS_BYTES).unwrap();
    assert_eq!(huge.as_i64(), None);
}

#[test]
fn duplicate_keys_follow_the_selected_policy() {
    let document = "{\"a\":1,\"a\":2,\"b\":{\"c\":3,\"c\":4}}";
    let error = parse_no_panic(document, MAX_CONFIG_BYTES).unwrap_err();
    assert!(matches!(error.kind, ErrorKind::DuplicateKey(_)));
    let value = json::parse(document, MAX_CONFIG_BYTES, DuplicateKeys::FirstWins).unwrap();
    assert_eq!(value.as_object().unwrap()["a"], Value::from_i64(1));
    assert_eq!(
        value.as_object().unwrap()["b"].as_object().unwrap()["c"],
        Value::from_i64(3)
    );
}

#[test]
fn invalid_utf8_is_a_typed_error_on_every_read_path() {
    let temp = TempDir::new("utf8");
    let path = temp.0.join("state.json");
    fs::write(&path, [b'{', b'"', 0xff, b'"', b':', b'1', b'}']).unwrap();

    let error = paths::read_bounded_string(&path, MAX_STATE_BYTES).unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
    assert!(matches!(
        GameState::load(&path),
        Err(StateError::Io(error)) if error.kind() == std::io::ErrorKind::InvalidData
    ));
    let config = ConfigLayer::from_file(LayerOrigin::PerGame, &path).unwrap_err();
    assert!(matches!(
        config.kind,
        ConfigErrorKind::Io(std::io::ErrorKind::InvalidData)
    ));
}

#[test]
fn oversized_files_and_collections_are_reported() {
    let temp = TempDir::new("bounds");
    let path = temp.0.join("state.json");
    fs::write(&path, vec![b' '; MAX_STATE_BYTES + 1]).unwrap();
    let error = paths::read_bounded(&path, MAX_STATE_BYTES).unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
    assert!(error.to_string().contains("limit"));
    assert!(matches!(GameState::load(&path), Err(StateError::Io(_))));

    // Achievement profile count.
    let mut store = AchievementStore::fresh(game(), None);
    store
        .merge_report(
            "p0",
            &ProfileMeta::default(),
            &[("1".to_owned(), 10)],
            AchievementSource::Imported,
            NOW,
        )
        .unwrap();
    let mut document = store.to_value().as_object().unwrap().clone();
    let profile = document["profiles"].as_object().unwrap()["p0"].clone();
    let mut profiles = BTreeMap::new();
    for index in 0..=MAX_PROFILES {
        profiles.insert(format!("p{index}"), profile.clone());
    }
    document.insert("profiles".into(), Value::Object(profiles));
    assert!(AchievementStore::from_value(&Value::Object(document)).is_err());

    // Achievements per profile.
    let achievement = first_achievement().as_object().unwrap().clone();
    let mut items = Vec::new();
    for index in 0..=MAX_ACHIEVEMENTS_PER_PROFILE {
        let mut item = achievement.clone();
        item.insert("id".into(), Value::string(&index.to_string()));
        items.push(Value::Object(item));
    }
    let mut profile_object = store.to_value().as_object().unwrap()["profiles"]
        .as_object()
        .unwrap()["p0"]
        .as_object()
        .unwrap()
        .clone();
    profile_object.insert("achievements".into(), Value::Array(items));
    let mut profiles = BTreeMap::new();
    profiles.insert("p0".to_owned(), Value::Object(profile_object));
    let mut document = store.to_value().as_object().unwrap().clone();
    document.insert("profiles".into(), Value::Object(profiles));
    assert!(AchievementStore::from_value(&Value::Object(document)).is_err());

    // Game record collections.
    let text = fs::read_to_string(fixture("game/v2.json")).unwrap();
    let base = json::parse_strict(&text, MAX_GAME_RECORD_BYTES).unwrap();
    let base = base.as_object().unwrap().clone();
    for (key, value) in [
        (
            "aliases",
            Value::Array(
                (0..=MAX_ALIASES)
                    .map(|index| Value::string(&format!("alias-{index}")))
                    .collect(),
            ),
        ),
        (
            "executables",
            Value::Array(
                (0..=MAX_EXECUTABLES)
                    .map(|index| Value::string(&format!("e{index}.exe")))
                    .collect(),
            ),
        ),
        (
            "dlc",
            Value::Array(
                (0..=MAX_DLC)
                    .map(|index| Value::object([("id", Value::string(&format!("d{index}")))]))
                    .collect(),
            ),
        ),
    ] {
        let mut object = base.clone();
        object.insert(key.into(), value);
        assert!(
            GameRecord::from_value(&Value::Object(object)).is_err(),
            "{key} should be bounded"
        );
    }
}

fn first_achievement() -> Value {
    let text = fs::read_to_string(fixture("achievements/valid.json")).unwrap();
    let value = json::parse_strict(&text, MAX_FILE_BYTES).unwrap();
    value.as_object().unwrap()["profiles"].as_object().unwrap()["player-one"]
        .as_object()
        .unwrap()["achievements"]
        .as_array()
        .unwrap()[0]
        .clone()
}

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        let mut value = self.0;
        value ^= value << 13;
        value ^= value >> 7;
        value ^= value << 17;
        self.0 = value;
        value
    }

    fn below(&mut self, bound: usize) -> usize {
        if bound == 0 {
            return 0;
        }
        (self.next() % bound as u64) as usize
    }

    fn byte(&mut self) -> u8 {
        self.next() as u8
    }
}

fn mutate(bytes: &mut Vec<u8>, rng: &mut Rng) {
    if bytes.is_empty() {
        bytes.push(rng.byte());
        return;
    }
    match rng.below(6) {
        0 => {
            let index = rng.below(bytes.len());
            bytes[index] ^= 1 << rng.below(8);
        }
        1 => {
            let len = rng.below(bytes.len());
            bytes.truncate(len);
        }
        2 => {
            let index = rng.below(bytes.len() + 1);
            bytes.insert(index, rng.byte());
        }
        3 => {
            let start = rng.below(bytes.len());
            let len = 1 + rng.below(bytes.len() - start);
            let slice = bytes[start..start + len].to_vec();
            let at = rng.below(bytes.len() + 1);
            bytes.splice(at..at, slice);
        }
        4 => {
            const INTERESTING: [u8; 12] = [
                0x00, b'"', b'\\', b'{', b'}', b'[', b']', b',', b':', 0x80, 0xc3, 0xff,
            ];
            let index = rng.below(bytes.len());
            bytes[index] = INTERESTING[rng.below(INTERESTING.len())];
        }
        _ => {
            let index = rng.below(bytes.len());
            bytes[index] = rng.byte();
        }
    }
    if bytes.len() > 128 * 1024 {
        bytes.truncate(128 * 1024);
    }
}

#[test]
fn randomized_mutations_never_panic_and_round_trip() {
    let corpus = fixture_corpus();
    let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
    for iteration in 0..800usize {
        let mut bytes = corpus[iteration % corpus.len()].clone();
        for _ in 0..1 + rng.below(4) {
            mutate(&mut bytes, &mut rng);
        }
        // The reader only accepts `&str`; invalid UTF-8 is fed through the
        // lossy conversion so the reader still sees every byte's meaning.
        let text = match String::from_utf8(bytes.clone()) {
            Ok(text) => text,
            Err(_) => String::from_utf8_lossy(&bytes).into_owned(),
        };
        if let Ok(value) = parse_no_panic(&text, MAX_ACHIEVEMENTS_BYTES) {
            let document = json::to_document(&value);
            let reparsed =
                parse_no_panic(&document, MAX_ACHIEVEMENTS_BYTES).unwrap_or_else(|error| {
                    panic!("iteration {iteration}: writer output rejected: {error}")
                });
            assert_eq!(reparsed, value, "iteration {iteration}");
        }
    }
}

#[test]
fn concurrent_thread_writers_lose_no_update() {
    let temp = TempDir::new("threads");
    let game = game();
    let mut workers = Vec::new();
    for worker in 0..4u32 {
        let directory = temp.0.clone();
        let game = game.clone();
        workers.push(std::thread::spawn(move || {
            for step in 0..10u32 {
                apply_report(
                    &directory,
                    &game,
                    "default",
                    &ProfileMeta::default(),
                    &[(format!("w{worker}-{step}"), 10)],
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
    let store = loaded_store(&temp.0.join(ACHIEVEMENTS_FILE), &game);
    let profile = &store.profiles["default"];
    assert_eq!(profile.achievements.len(), 40);
    for worker in 0..4u32 {
        for step in 0..10u32 {
            assert!(
                profile
                    .achievements
                    .contains_key(&format!("w{worker}-{step}")),
                "lost w{worker}-{step}"
            );
        }
    }
}

/// Child-process body for [`concurrent_process_writers_lose_no_update`].
#[test]
fn process_writer_helper() {
    let Some(directory) = std::env::var_os("XENORA_USERDATA_PROCESS_HELPER") else {
        return;
    };
    let directory = PathBuf::from(directory);
    let tag = std::env::var("XENORA_USERDATA_PROCESS_TAG").unwrap_or_default();
    let game = game();
    for step in 0..5u32 {
        apply_report(
            &directory,
            &game,
            "default",
            &ProfileMeta::default(),
            &[(format!("{tag}-{step}"), 20)],
            AchievementSource::XboxLiveProgressUpdate,
            NOW,
        )
        .unwrap();
    }
}

#[test]
fn concurrent_process_writers_lose_no_update() {
    let temp = TempDir::new("processes");
    let executable = std::env::current_exe().unwrap();
    let mut children = Vec::new();
    for tag in ["alpha", "beta"] {
        children.push(
            std::process::Command::new(&executable)
                .arg("process_writer_helper")
                .arg("--exact")
                .arg("--nocapture")
                .env("XENORA_USERDATA_PROCESS_HELPER", &temp.0)
                .env("XENORA_USERDATA_PROCESS_TAG", tag)
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
                .unwrap(),
        );
    }
    for mut child in children {
        assert!(child.wait().unwrap().success(), "a writer process failed");
    }
    let store = loaded_store(&temp.0.join(ACHIEVEMENTS_FILE), &game());
    let profile = &store.profiles["default"];
    assert_eq!(profile.achievements.len(), 10);
    for tag in ["alpha", "beta"] {
        for step in 0..5u32 {
            assert!(
                profile.achievements.contains_key(&format!("{tag}-{step}")),
                "lost {tag}-{step}"
            );
        }
    }
}

fn loaded_store(path: &Path, game: &AchievementGame) -> AchievementStore {
    match load_store(path, game, NOW).unwrap() {
        StoreLoad::Loaded(store) => store,
        other => panic!("expected a loaded store, got {other:?}"),
    }
}
