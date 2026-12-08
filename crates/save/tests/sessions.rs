// SPDX-License-Identifier: GPL-3.0-or-later

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use xenora_save::{SaveError, SaveProvider};

static TEMP_SEQUENCE: AtomicU64 = AtomicU64::new(0);

struct TempRoot(PathBuf);

impl TempRoot {
    fn new() -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let sequence = TEMP_SEQUENCE.fetch_add(1, Ordering::SeqCst);
        let path = std::env::temp_dir().join(format!(
            "xenora-save-session-test-{}-{nanos}-{sequence}",
            std::process::id()
        ));
        std::fs::create_dir_all(&path).unwrap();
        Self(path)
    }
}

impl Drop for TempRoot {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn commit(provider: &SaveProvider, container: &str, blob: &str, bytes: &[u8]) {
    let handle = provider.create_container(container).unwrap();
    let mut update = handle.create_update().unwrap();
    update.write_blob(blob, bytes).unwrap();
    update.submit().unwrap();
}

#[test]
fn sessions_isolate_namespaces_quotas_and_survive_reopen() {
    let root = TempRoot::new();
    let one = SaveProvider::open_session(&root.0, "player-one", 1024).unwrap();
    commit(&one, "save/main", "state", &[7u8; 700]);
    assert_eq!(one.quota().unwrap().used, 700);

    // The session quota is independent of other sessions and of the shared
    // root provider.
    let mut update = one
        .create_container("save/extra")
        .unwrap()
        .create_update()
        .unwrap();
    update.write_blob("state", [1u8; 700]).unwrap();
    assert_eq!(update.submit().unwrap_err(), SaveError::QuotaExceeded);

    let two = SaveProvider::open_session(&root.0, "player-two", 1024).unwrap();
    assert!(two.enumerate_containers().unwrap().is_empty());
    commit(&two, "save/main", "state", &[9u8; 300]);
    let shared = SaveProvider::open_with_default_quota(&root.0).unwrap();
    commit(&shared, "shared-save", "state", &[3u8; 100]);

    assert_eq!(
        one.enumerate_containers()
            .unwrap()
            .iter()
            .map(|info| info.name.clone())
            .collect::<Vec<_>>(),
        vec!["save/main".to_owned()]
    );
    assert_eq!(
        two.enumerate_containers()
            .unwrap()
            .iter()
            .map(|info| info.name.clone())
            .collect::<Vec<_>>(),
        vec!["save/main".to_owned()]
    );
    assert_eq!(
        shared
            .enumerate_containers()
            .unwrap()
            .iter()
            .map(|info| info.name.clone())
            .collect::<Vec<_>>(),
        vec!["shared-save".to_owned()]
    );

    assert_eq!(
        SaveProvider::list_sessions(&root.0).unwrap(),
        vec!["player-one".to_owned(), "player-two".to_owned()]
    );

    // Reopening a session sees its committed containers.
    let reopened = SaveProvider::open_session(&root.0, "player-one", 1024).unwrap();
    let handle = reopened.create_container("save/main").unwrap();
    assert_eq!(handle.read_blob("state").unwrap(), vec![7u8; 700]);
}

#[test]
fn session_keys_are_validated_before_any_host_path_is_built() {
    let root = TempRoot::new();
    for name in [
        "",
        "..",
        ".",
        "player/one",
        "player\\one",
        "player one",
        "pl.ayer",
        "pl:ayer",
        "playeré",
        &"x".repeat(61),
    ] {
        assert_eq!(
            SaveProvider::open_session(&root.0, name, 1024)
                .map(|_| ())
                .unwrap_err(),
            SaveError::InvalidSessionName,
            "{name:?}"
        );
        assert_eq!(
            SaveProvider::delete_session(&root.0, name).unwrap_err(),
            SaveError::InvalidSessionName,
            "{name:?}"
        );
    }
    assert_eq!(
        SaveProvider::delete_session(&root.0, "missing").unwrap_err(),
        SaveError::SessionNotFound
    );
    assert!(SaveProvider::list_sessions(&root.0).unwrap().is_empty());
}

#[test]
fn deleting_a_session_removes_only_its_namespace() {
    let root = TempRoot::new();
    let one = SaveProvider::open_session(&root.0, "player-one", 1024).unwrap();
    commit(&one, "save/main", "state", &[1, 2, 3]);
    let two = SaveProvider::open_session(&root.0, "player-two", 1024).unwrap();
    commit(&two, "save/main", "state", &[4, 5, 6]);

    SaveProvider::delete_session(&root.0, "player-one").unwrap();
    assert_eq!(
        SaveProvider::delete_session(&root.0, "player-one").unwrap_err(),
        SaveError::SessionNotFound
    );
    assert_eq!(
        SaveProvider::list_sessions(&root.0).unwrap(),
        vec!["player-two".to_owned()]
    );
    let two = SaveProvider::open_session(&root.0, "player-two", 1024).unwrap();
    assert_eq!(
        two.create_container("save/main")
            .unwrap()
            .read_blob("state")
            .unwrap(),
        vec![4, 5, 6]
    );
}

#[test]
fn symlinked_session_storage_is_refused() {
    let root = TempRoot::new();
    let outside = root.0.join("outside");
    std::fs::create_dir_all(&outside).unwrap();

    let sessions = root.0.join("sessions");
    std::fs::create_dir_all(&sessions).unwrap();
    std::os::unix::fs::symlink(&outside, sessions.join("player-one")).unwrap();
    assert_eq!(
        SaveProvider::open_session(&root.0, "player-one", 1024)
            .map(|_| ())
            .unwrap_err(),
        SaveError::InvalidSessionName
    );
    assert_eq!(
        SaveProvider::delete_session(&root.0, "player-one").unwrap_err(),
        SaveError::InvalidSessionName
    );

    std::fs::remove_file(sessions.join("player-one")).unwrap();

    // A symlinked sessions directory below a separate root is refused.
    let other = TempRoot::new();
    let outside = other.0.join("outside");
    std::fs::create_dir_all(&outside).unwrap();
    std::os::unix::fs::symlink(&outside, other.0.join("sessions")).unwrap();
    assert_eq!(
        SaveProvider::open_session(&other.0, "player-one", 1024)
            .map(|_| ())
            .unwrap_err(),
        SaveError::InvalidSessionName
    );
    assert_eq!(
        SaveProvider::list_sessions(&other.0).unwrap_err(),
        SaveError::InvalidSessionName
    );
}
