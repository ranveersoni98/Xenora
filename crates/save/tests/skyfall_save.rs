// SPDX-License-Identifier: GPL-3.0-or-later
//! SKYFALL V73 save regressions: many-update durability across reopen,
//! cross-provider serialized merges, and exact-byte round trips for edge
//! payloads. Complements (does not replace) `save.rs`/`sessions.rs`.

use std::path::{Path, PathBuf};
use std::time::{Instant, SystemTime, UNIX_EPOCH};
use xenora_save::{SaveError, SaveProvider};

struct TempRoot(PathBuf);

impl TempRoot {
    fn new(tag: &str) -> Self {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!("xenora-skyfall-save-{tag}-{unique}"));
        std::fs::create_dir_all(&path).unwrap();
        Self(path)
    }
    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempRoot {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn tree_files(root: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(&dir).unwrap() {
            let entry = entry.unwrap();
            let path = entry.path();
            if entry.file_type().unwrap().is_dir() {
                stack.push(path);
            } else {
                out.push(path);
            }
        }
    }
    out.sort();
    out
}

fn submit_one(provider: &SaveProvider, container: &str, blob: &str, bytes: &[u8]) {
    let handle = provider.create_container(container).unwrap();
    let mut update = handle.create_update().unwrap();
    update.write_blob(blob, bytes).unwrap();
    update.submit().unwrap();
    handle.close();
}

#[test]
fn three_hundred_updates_survive_reopen_with_bounded_files() {
    let root = TempRoot::new("churn");
    let started = Instant::now();
    for round in 0u32..300 {
        let provider = SaveProvider::open(root.path(), 64 * 1024 * 1024).unwrap();
        let handle = provider.create_container("slot").unwrap();
        let mut update = handle.create_update().unwrap();
        update.write_blob("progress", round.to_le_bytes()).unwrap();
        update
            .write_blob("trail", vec![(round % 251) as u8; 64])
            .unwrap();
        update.submit().unwrap();
        let info = handle.info().unwrap();
        assert_eq!(info.generation, u64::from(round) + 1);
        assert_eq!(
            handle.read_blob("progress").unwrap(),
            round.to_le_bytes().to_vec()
        );
        handle.close();
        provider.close();
    }
    let provider = SaveProvider::open(root.path(), 64 * 1024 * 1024).unwrap();
    let handle = provider.create_container("slot").unwrap();
    assert_eq!(handle.info().unwrap().generation, 300);
    assert_eq!(
        handle.read_blob("progress").unwrap(),
        299u32.to_le_bytes().to_vec()
    );
    assert_eq!(
        handle.read_blob("trail").unwrap(),
        vec![(299u32 % 251) as u8; 64]
    );
    handle.close();

    let files = tree_files(root.path());
    let snapshots: Vec<_> = files
        .iter()
        .filter(|p| p.to_string_lossy().ends_with(".xnsv"))
        .collect();
    assert_eq!(snapshots.len(), 2, "active plus rollback only: {files:?}");
    assert!(
        files.iter().all(|p| !p.to_string_lossy().contains(".tmp")),
        "no staged temporaries may survive: {files:?}"
    );
    eprintln!(
        "skyfall save churn: 300 updates in {:?}, {} files under root",
        started.elapsed(),
        files.len()
    );
}

#[test]
fn independent_providers_merge_serialized_updates_without_losing_blobs() {
    let root = TempRoot::new("merge");
    let first = SaveProvider::open(root.path(), 1024 * 1024).unwrap();
    let second = SaveProvider::open(root.path(), 1024 * 1024).unwrap();
    for round in 0u32..20 {
        submit_one(&first, "shared", "from-first", &round.to_le_bytes());
        submit_one(
            &second,
            "shared",
            "from-second",
            &(round * 10).to_le_bytes(),
        );
    }
    let handle = first.create_container("shared").unwrap();
    assert_eq!(
        handle.read_blob("from-first").unwrap(),
        19u32.to_le_bytes().to_vec()
    );
    assert_eq!(
        handle.read_blob("from-second").unwrap(),
        190u32.to_le_bytes().to_vec()
    );
    handle.close();
}

#[test]
fn unicode_display_name_empty_and_large_blobs_round_trip_exactly() {
    let root = TempRoot::new("payloads");
    let large: Vec<u8> = (0..1024 * 1024u32).map(|i| (i % 509) as u8).collect();
    {
        let provider = SaveProvider::open(root.path(), 8 * 1024 * 1024).unwrap();
        let handle = provider.create_container("profile-1").unwrap();
        let mut update = handle.create_update_with_display_name("セーブ 💾").unwrap();
        update.write_blob("empty", b"").unwrap();
        update.write_blob("large", &large[..]).unwrap();
        update.submit().unwrap();
        handle.close();
    }
    let provider = SaveProvider::open(root.path(), 8 * 1024 * 1024).unwrap();
    let handle = provider.create_container("profile-1").unwrap();
    assert_eq!(handle.info().unwrap().display_name, "セーブ 💾");
    assert_eq!(handle.read_blob("empty").unwrap(), Vec::<u8>::new());
    assert_eq!(handle.read_blob("large").unwrap(), large);
    handle.close();
}

#[test]
fn duplicate_action_is_rejected_and_unsubmitted_update_commits_nothing() {
    let root = TempRoot::new("duplicate");
    let provider = SaveProvider::open(root.path(), 1024 * 1024).unwrap();
    submit_one(&provider, "slot", "blob", b"committed");
    let handle = provider.create_container("slot").unwrap();
    let mut update = handle.create_update().unwrap();
    update.write_blob("blob", b"staged").unwrap();
    assert_eq!(
        update.write_blob("blob", b"again"),
        Err(SaveError::DuplicateBlobAction)
    );
    update.close();
    assert_eq!(handle.read_blob("blob").unwrap(), b"committed".to_vec());
    assert_eq!(handle.info().unwrap().generation, 1);
    handle.close();
}
