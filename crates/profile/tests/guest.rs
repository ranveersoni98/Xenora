// SPDX-License-Identifier: GPL-3.0-or-later

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use xenora_profile::{
    DEFAULT_GUEST_DISPLAY_NAME, GuestProfileStore, MAX_PROFILE_KEYS, MAX_PROFILE_VALUE_BYTES,
    ProfileError, ProfileValue,
};

static TEMP_SEQUENCE: AtomicU64 = AtomicU64::new(0);
const PROFILE_FILE: &str = "guest-profile.xnpr";

struct TempRoot(PathBuf);

impl TempRoot {
    fn new() -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let sequence = TEMP_SEQUENCE.fetch_add(1, Ordering::SeqCst);
        let path = std::env::temp_dir().join(format!(
            "xenora-guest-profile-test-{}-{nanos}-{sequence}",
            std::process::id()
        ));
        std::fs::create_dir_all(&path).unwrap();
        Self(path)
    }

    fn profile_path(&self) -> PathBuf {
        self.0.join(PROFILE_FILE)
    }
}

impl Drop for TempRoot {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn fresh_profile_defaults_and_typed_round_trip() {
    let root = TempRoot::new();
    let store = GuestProfileStore::open(&root.0).unwrap();
    assert_eq!(store.display_name().unwrap(), DEFAULT_GUEST_DISPLAY_NAME);
    assert!(store.setting_keys().unwrap().is_empty());

    store.set_display_name("Soleil").unwrap();
    store.set_setting("volume", ProfileValue::U32(7)).unwrap();
    store
        .set_setting("invert-y", ProfileValue::Bool(true))
        .unwrap();
    store
        .set_setting("play-time", ProfileValue::U64(1_000_000))
        .unwrap();
    store.set_setting("offset", ProfileValue::I64(-42)).unwrap();
    store
        .set_setting("language", ProfileValue::Utf8("fr-FR".to_owned()))
        .unwrap();
    store
        .set_setting("layout", ProfileValue::Bytes(vec![1, 2, 3, 250]))
        .unwrap();
    // Replacing a value keeps one key.
    store.set_setting("volume", ProfileValue::U32(11)).unwrap();
    store.save().unwrap();

    drop(store);
    let reopened = GuestProfileStore::open(&root.0).unwrap();
    assert_eq!(reopened.display_name().unwrap(), "Soleil");
    assert_eq!(
        reopened.setting_keys().unwrap(),
        vec![
            "invert-y".to_owned(),
            "language".to_owned(),
            "layout".to_owned(),
            "offset".to_owned(),
            "play-time".to_owned(),
            "volume".to_owned()
        ]
    );
    assert_eq!(
        reopened.setting("volume").unwrap(),
        Some(ProfileValue::U32(11))
    );
    assert_eq!(
        reopened.setting("invert-y").unwrap(),
        Some(ProfileValue::Bool(true))
    );
    assert_eq!(
        reopened.setting("play-time").unwrap(),
        Some(ProfileValue::U64(1_000_000))
    );
    assert_eq!(
        reopened.setting("offset").unwrap(),
        Some(ProfileValue::I64(-42))
    );
    assert_eq!(
        reopened.setting("language").unwrap(),
        Some(ProfileValue::Utf8("fr-FR".to_owned()))
    );
    assert_eq!(
        reopened.setting("layout").unwrap(),
        Some(ProfileValue::Bytes(vec![1, 2, 3, 250]))
    );
    assert_eq!(reopened.setting("missing").unwrap(), None);

    // Deleting a key persists after the next save.
    reopened.delete_setting("invert-y").unwrap();
    reopened.delete_setting("absent").unwrap();
    reopened.save().unwrap();
    drop(reopened);
    let reopened = GuestProfileStore::open(&root.0).unwrap();
    assert_eq!(reopened.setting("invert-y").unwrap(), None);
    assert_eq!(reopened.setting_keys().unwrap().len(), 5);
}

#[test]
fn validation_bounds_are_enforced_before_persistence() {
    let root = TempRoot::new();
    let store = GuestProfileStore::open(&root.0).unwrap();

    store.set_display_name("").unwrap_err();
    store.set_display_name(&"x".repeat(65)).unwrap_err();
    store.set_display_name("bad\u{1}name").unwrap_err();

    for key in ["", "..", "a/b", "a b", " clé!", &"k".repeat(65)] {
        assert_eq!(
            store
                .set_setting(key, ProfileValue::Bool(true))
                .unwrap_err(),
            ProfileError::InvalidStore(
                "setting key must be 1..=64 bytes of ASCII letters, digits, `_` or `-`"
            ),
            "{key:?}"
        );
    }
    assert_eq!(
        store
            .set_setting(
                "text",
                ProfileValue::Utf8("x".repeat(MAX_PROFILE_VALUE_BYTES + 1))
            )
            .unwrap_err(),
        ProfileError::InvalidStore("setting value exceeds the 64 KiB bound")
    );
    assert_eq!(
        store
            .set_setting(
                "bytes",
                ProfileValue::Bytes(vec![0; MAX_PROFILE_VALUE_BYTES + 1])
            )
            .unwrap_err(),
        ProfileError::InvalidStore("setting value exceeds the 64 KiB bound")
    );

    for index in 0..MAX_PROFILE_KEYS {
        store
            .set_setting(&format!("key-{index}"), ProfileValue::U32(index as u32))
            .unwrap();
    }
    assert_eq!(
        store
            .set_setting("one-more", ProfileValue::Bool(false))
            .unwrap_err(),
        ProfileError::InvalidStore("too many settings")
    );
    // Replacing an existing key is still allowed at the bound.
    store.set_setting("key-0", ProfileValue::U32(9)).unwrap();

    // Nothing invalid was persisted: the store still has no file until save.
    assert!(!root.profile_path().exists());
}

#[test]
fn corrupt_profiles_fail_closed_and_old_snapshots_survive() {
    let root = TempRoot::new();
    let store = GuestProfileStore::open(&root.0).unwrap();
    store.set_display_name("Valid").unwrap();
    store.set_setting("keep", ProfileValue::U32(1)).unwrap();
    store.save().unwrap();
    let good = std::fs::read(root.profile_path()).unwrap();

    // Truncated, empty and foreign-magic files fail closed.
    std::fs::write(root.profile_path(), &good[..good.len() - 1]).unwrap();
    assert!(GuestProfileStore::open(&root.0).is_err());
    std::fs::write(root.profile_path(), []).unwrap();
    assert!(GuestProfileStore::open(&root.0).is_err());
    let mut foreign = good.clone();
    foreign[0] = b'Z';
    std::fs::write(root.profile_path(), &foreign).unwrap();
    assert!(GuestProfileStore::open(&root.0).is_err());

    // A flipped payload byte breaks the checksum.
    let mut flipped = good.clone();
    let last = flipped.len() - 1;
    flipped[last] ^= 0xff;
    std::fs::write(root.profile_path(), &flipped).unwrap();
    assert_eq!(
        GuestProfileStore::open(&root.0).map(|_| ()).unwrap_err(),
        ProfileError::InvalidStore("guest profile data is corrupt")
    );

    // The last valid snapshot still round-trips after being restored.
    std::fs::write(root.profile_path(), &good).unwrap();
    let store = GuestProfileStore::open(&root.0).unwrap();
    assert_eq!(store.display_name().unwrap(), "Valid");
    assert_eq!(store.setting("keep").unwrap(), Some(ProfileValue::U32(1)));
}

#[test]
fn save_replaces_atomically_and_cleans_temporary_files() {
    let root = TempRoot::new();
    let store = GuestProfileStore::open(&root.0).unwrap();
    store
        .set_setting("generation", ProfileValue::U32(1))
        .unwrap();
    store.save().unwrap();
    store
        .set_setting("generation", ProfileValue::U32(2))
        .unwrap();
    store
        .set_setting("extra", ProfileValue::Bool(true))
        .unwrap();
    store.save().unwrap();

    // No temporary file is left behind by successful saves.
    for entry in std::fs::read_dir(&root.0).unwrap() {
        let name = entry.unwrap().file_name();
        assert!(!name.to_str().unwrap().starts_with(".guest-profile-"));
    }
    drop(store);
    let reopened = GuestProfileStore::open(&root.0).unwrap();
    assert_eq!(
        reopened.setting("generation").unwrap(),
        Some(ProfileValue::U32(2))
    );
    assert_eq!(
        reopened.setting("extra").unwrap(),
        Some(ProfileValue::Bool(true))
    );

    // A stale temporary file from an interrupted save is removed on open.
    std::fs::write(root.0.join(".guest-profile-999-0.tmp"), b"interrupted").unwrap();
    drop(reopened);
    let reopened = GuestProfileStore::open(&root.0).unwrap();
    assert_eq!(
        reopened.setting("generation").unwrap(),
        Some(ProfileValue::U32(2))
    );
    assert!(!root.0.join(".guest-profile-999-0.tmp").exists());

    // Closing the store expires its operations before any save.
    reopened.close();
    assert_eq!(
        reopened.display_name().unwrap_err(),
        ProfileError::HandleExpired
    );
    assert_eq!(reopened.save().unwrap_err(), ProfileError::HandleExpired);
}

#[test]
fn symlinked_profile_storage_is_refused() {
    let root = TempRoot::new();
    let store = GuestProfileStore::open(&root.0).unwrap();
    store.save().unwrap();
    drop(store);

    let outside = root.0.join("outside");
    std::fs::create_dir_all(&outside).unwrap();
    std::os::unix::fs::symlink(root.profile_path(), outside.join("profile.xnpr")).unwrap();
    assert_eq!(
        GuestProfileStore::open(&outside).map(|_| ()).unwrap_err(),
        ProfileError::InvalidStore("symlinked profile storage")
    );

    // A symlink planted next to the stored profile is refused on open.
    std::os::unix::fs::symlink(&outside, root.0.join("linked")).unwrap();
    assert_eq!(
        GuestProfileStore::open(&root.0).map(|_| ()).unwrap_err(),
        ProfileError::InvalidStore("symlinked profile storage")
    );
}

mod named {
    use super::{GuestProfileStore, PROFILE_FILE, ProfileError, ProfileValue, TempRoot};
    use std::{fs, io::ErrorKind, path::Path};

    #[test]
    fn named_profiles_reopen_with_typed_settings_and_legacy_format() {
        let area = TempRoot::new();
        let root = area.0.join("profiles");
        let user =
            GuestProfileStore::create_local(&root, "z-player", "Étoile", Some("fr-FR"), Some("FR"))
                .unwrap();
        user.set_setting("volume", ProfileValue::U32(7)).unwrap();
        user.save().unwrap();
        GuestProfileStore::create_local(&root, "a-player", "Player A", None, None).unwrap();

        assert_eq!(
            GuestProfileStore::list_local_profiles(&root).unwrap(),
            ["a-player", "z-player"]
        );
        let reopened = GuestProfileStore::open_local(&root, "z-player").unwrap();
        let fixture = reopened.local_user_fixture("z-player").unwrap();
        assert_eq!(fixture.fixture_key, "z-player");
        assert_eq!(fixture.modern_gamertag, "Étoile");
        assert_eq!(fixture.classic_gamertag, "Étoile");
        assert_eq!(
            (fixture.locale.as_str(), fixture.region.as_str()),
            ("fr-FR", "FR")
        );
        assert_eq!(
            reopened.setting("volume").unwrap(),
            Some(ProfileValue::U32(7))
        );
        let defaults = GuestProfileStore::open_local(&root, "a-player")
            .unwrap()
            .local_user_fixture("a-player")
            .unwrap();
        assert_eq!(
            (defaults.locale.as_str(), defaults.region.as_str()),
            ("en-US", "US")
        );

        let directory = root.join("z-player");
        assert_eq!(
            &fs::read(directory.join(PROFILE_FILE)).unwrap()[..8],
            b"XNPROF01"
        );
        assert_eq!(
            GuestProfileStore::open(directory)
                .unwrap()
                .display_name()
                .unwrap(),
            "Étoile"
        );
        reopened.close();
        assert_eq!(
            reopened.local_user_fixture("z-player").unwrap_err(),
            ProfileError::HandleExpired
        );
    }

    #[test]
    fn named_creation_validates_before_writes_and_refuses_existing_names() {
        let area = TempRoot::new();
        let root = area.0.join("missing");
        assert!(
            GuestProfileStore::list_local_profiles(&root)
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            GuestProfileStore::open_local(&root, "player")
                .err()
                .unwrap(),
            ProfileError::Io(ErrorKind::NotFound)
        );

        for key in [
            "",
            "local-fixture-user",
            "UPPER",
            "../escape",
            "a/b",
            &"x".repeat(65),
        ] {
            assert!(GuestProfileStore::create_local(&root, key, "Name", None, None).is_err());
        }
        for (name, locale, region) in [
            ("", None, None),
            ("Name", Some("bad locale"), None),
            ("Name", None, Some("us")),
        ] {
            assert!(GuestProfileStore::create_local(&root, "valid", name, locale, region).is_err());
        }
        assert!(
            GuestProfileStore::create_local(Path::new("relative"), "valid", "Name", None, None)
                .is_err()
        );
        assert!(!root.exists());

        GuestProfileStore::create_local(&root, "player", "Original", None, None).unwrap();
        let archive = root.join("player").join(PROFILE_FILE);
        let original = fs::read(&archive).unwrap();
        assert_eq!(
            GuestProfileStore::create_local(&root, "player", "Replacement", None, None)
                .err()
                .unwrap(),
            ProfileError::Io(ErrorKind::AlreadyExists)
        );
        assert_eq!(fs::read(archive).unwrap(), original);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(root.join("player"))
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o077,
                0
            );
            assert_eq!(
                fs::metadata(root.join("player").join(PROFILE_FILE))
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o077,
                0
            );
        }
    }

    #[test]
    fn named_reads_preserve_temporary_files_and_refuse_broken_entries() {
        let root = TempRoot::new();
        GuestProfileStore::create_local(&root.0, "valid", "Valid", None, None).unwrap();
        let stale = root.0.join("valid/.guest-profile-crashed.tmp");
        fs::write(&stale, b"preserve").unwrap();
        fs::write(root.0.join(".noise"), b"ignored").unwrap();
        assert!(GuestProfileStore::open_local(&root.0, "valid").is_ok());
        assert_eq!(
            GuestProfileStore::list_local_profiles(&root.0).unwrap(),
            ["valid"]
        );
        assert_eq!(fs::read(&stale).unwrap(), b"preserve");

        let broken = root.0.join("broken");
        fs::create_dir(&broken).unwrap();
        assert_eq!(
            GuestProfileStore::list_local_profiles(&root.0).unwrap_err(),
            ProfileError::Io(ErrorKind::NotFound)
        );
        fs::write(broken.join(PROFILE_FILE), b"corrupt").unwrap();
        assert!(matches!(
            GuestProfileStore::list_local_profiles(&root.0),
            Err(ProfileError::InvalidStore(_))
        ));
    }

    #[test]
    fn named_store_prevents_rebinding_or_publishing_invalid_fixture_settings() {
        let root = TempRoot::new();
        let profile =
            GuestProfileStore::create_local(&root.0, "player", "Name", Some("fr-CA"), Some("CA"))
                .unwrap();
        let path = root.0.join("player").join(PROFILE_FILE);
        let original = fs::read(&path).unwrap();
        assert!(profile.local_user_fixture("other").is_err());

        profile.set_setting("locale", ProfileValue::U32(7)).unwrap();
        assert!(matches!(profile.save(), Err(ProfileError::InvalidStore(_))));
        assert_eq!(fs::read(&path).unwrap(), original);
        profile
            .set_setting("locale", ProfileValue::Utf8("en-GB".to_owned()))
            .unwrap();
        profile
            .set_setting("region", ProfileValue::Utf8("gb".to_owned()))
            .unwrap();
        assert!(matches!(
            profile.save(),
            Err(ProfileError::InvalidFixture(_))
        ));
        assert_eq!(fs::read(&path).unwrap(), original);
        assert_eq!(fs::read_dir(path.parent().unwrap()).unwrap().count(), 1);
        let reopened = GuestProfileStore::open_local(&root.0, "player").unwrap();
        let fixture = reopened.local_user_fixture("player").unwrap();
        assert_eq!(
            (fixture.locale.as_str(), fixture.region.as_str()),
            ("fr-CA", "CA")
        );
        assert!(reopened.local_user_fixture("other").is_err());

        profile
            .set_setting("region", ProfileValue::Utf8("GB".to_owned()))
            .unwrap();
        profile.save().unwrap();
        let repaired = GuestProfileStore::open_local(&root.0, "player")
            .unwrap()
            .local_user_fixture("player")
            .unwrap();
        assert_eq!(
            (repaired.locale.as_str(), repaired.region.as_str()),
            ("en-GB", "GB")
        );
    }

    #[test]
    fn legacy_store_keeps_locale_and_region_as_generic_settings() {
        let root = TempRoot::new();
        let profile = GuestProfileStore::open(&root.0).unwrap();
        profile.set_setting("locale", ProfileValue::U32(7)).unwrap();
        profile
            .set_setting("region", ProfileValue::Bool(true))
            .unwrap();
        profile.save().unwrap();
        let reopened = GuestProfileStore::open(&root.0).unwrap();
        assert_eq!(
            reopened.setting("locale").unwrap(),
            Some(ProfileValue::U32(7))
        );
        assert_eq!(
            reopened.setting("region").unwrap(),
            Some(ProfileValue::Bool(true))
        );
    }

    #[cfg(unix)]
    #[test]
    fn named_reads_refuse_symlinked_roots_children_and_snapshot_leaves() {
        use std::os::unix::fs::symlink;

        let area = TempRoot::new();
        let root = area.0.join("profiles");
        GuestProfileStore::create_local(&root, "player", "Player", None, None).unwrap();
        let linked_root = area.0.join("linked-root");
        symlink(&root, &linked_root).unwrap();
        assert!(GuestProfileStore::open_local(linked_root.join("."), "player").is_err());
        assert!(
            GuestProfileStore::create_local(&linked_root, "imposter", "Name", None, None).is_err()
        );
        assert!(!root.join("imposter").exists());

        symlink(root.join("player"), root.join("linked")).unwrap();
        assert!(GuestProfileStore::open_local(&root, "linked").is_err());
        assert!(GuestProfileStore::list_local_profiles(&root).is_err());

        let leaf = root.join("player").join(PROFILE_FILE);
        let outside = area.0.join("snapshot");
        fs::rename(&leaf, &outside).unwrap();
        symlink(&outside, &leaf).unwrap();
        assert!(GuestProfileStore::open_local(&root, "player").is_err());
        assert!(!fs::read(outside).unwrap().is_empty());

        fs::remove_file(&leaf).unwrap();
        let status = std::process::Command::new("mkfifo")
            .arg(&leaf)
            .status()
            .unwrap();
        assert!(status.success());
        assert!(GuestProfileStore::open_local(&root, "player").is_err());
    }
}
