// SPDX-License-Identifier: GPL-3.0-or-later

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use xenora_save::{DEFAULT_QUOTA_BYTES, MAX_BLOB_BYTES, MAX_UPDATE_BYTES, SaveError, SaveProvider};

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
            "xenora-save-test-{}-{nanos}-{sequence}",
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

fn snapshot_file(root: &TempRoot) -> PathBuf {
    let mut stack = vec![root.0.join("containers")];
    while let Some(directory) = stack.pop() {
        for entry in std::fs::read_dir(directory).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                stack.push(path);
            } else if path
                .file_name()
                .is_some_and(|name| name == "container.xnsv")
            {
                return path;
            }
        }
    }
    panic!("snapshot file not found")
}

fn provider(root: &TempRoot) -> SaveProvider {
    SaveProvider::open_with_default_quota(&root.0).unwrap()
}

#[test]
fn validates_publicly_documented_container_names() {
    let root = TempRoot::new();
    let provider = provider(&root);
    for name in ["a", "Save_slot_1", "path/to/save-1.2", "A/B_C/xyz-9.8"] {
        provider.create_container(name).unwrap();
    }
    for name in [
        "",
        "trailing.",
        "double..period",
        "missing/",
        "bad?char",
        "bad\\char",
        "bad:char",
        "bad.path/inside",
        "nonascii/é",
    ] {
        assert_eq!(
            provider.create_container(name).err().unwrap(),
            SaveError::InvalidContainerName,
            "{name}"
        );
    }
    let long = "a".repeat(257);
    assert_eq!(
        provider.create_container(&long).err().unwrap(),
        SaveError::InvalidContainerName
    );
}

#[test]
fn creation_is_not_enumerated_until_first_update() {
    let root = TempRoot::new();
    let provider = provider(&root);
    let container = provider.create_container("slot").unwrap();
    assert!(provider.enumerate_containers().unwrap().is_empty());
    assert_eq!(container.info().unwrap_err(), SaveError::ContainerNotFound);

    container.create_update().unwrap().submit().unwrap();
    let info = container.info().unwrap();
    assert_eq!(info.name, "slot");
    assert_eq!(info.blob_count, 0);
    assert_eq!(info.total_size, 0);
    assert!(!info.needs_sync);
    assert_eq!(provider.enumerate_containers().unwrap().len(), 1);
}

#[test]
fn atomic_update_persists_enumerates_and_reopens() {
    let root = TempRoot::new();
    {
        let provider = provider(&root);
        let container = provider.create_container("campaign/save-1").unwrap();
        let mut update = container.create_update().unwrap();
        update.write_blob("progress", b"chapter-2").unwrap();
        update.write_blob("settings", [1, 2, 3, 4]).unwrap();
        update.submit().unwrap();
        assert_eq!(container.read_blob("progress").unwrap(), b"chapter-2");
        assert_eq!(provider.quota().unwrap().used, 13);
    }

    let reopened = provider(&root);
    let container = reopened.create_container("campaign/save-1").unwrap();
    assert_eq!(container.read_blob("settings").unwrap(), [1, 2, 3, 4]);
    let blobs = container.enumerate_blobs().unwrap();
    assert_eq!(blobs[0].name, "progress");
    assert_eq!(blobs[1].name, "settings");
    let info = container.info().unwrap();
    assert_eq!(info.total_size, 13);
    assert_eq!(info.generation, 1);
    assert_eq!(reopened.quota().unwrap().limit, DEFAULT_QUOTA_BYTES);
}

fn crc32_update(mut crc: u32, bytes: &[u8]) -> u32 {
    for &byte in bytes {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            crc = if crc & 1 != 0 {
                (crc >> 1) ^ 0xedb8_8320
            } else {
                crc >> 1
            };
        }
    }
    crc
}

fn write_v1_snapshot(root: &TempRoot) {
    // Version 1 had no display-name field. This independently serialized
    // snapshot keeps the migration honest instead of reusing the writer under
    // test. `slot` hex-encodes to the storage path below.
    let entries = {
        let mut entries = Vec::new();
        entries.extend_from_slice(&4u16.to_le_bytes());
        entries.extend_from_slice(&3u32.to_le_bytes());
        entries.extend_from_slice(b"keep");
        entries.extend_from_slice(b"abc");
        entries
    };
    let mut header = Vec::new();
    header.extend_from_slice(&1u32.to_le_bytes());
    header.extend_from_slice(&7u64.to_le_bytes());
    header.extend_from_slice(&1u32.to_le_bytes());
    header.extend_from_slice(&(entries.len() as u64).to_le_bytes());
    let checksum = !crc32_update(crc32_update(!0, &header), &entries);
    let mut bytes = b"XNSAVE01".to_vec();
    bytes.extend_from_slice(&header);
    bytes.extend_from_slice(&checksum.to_le_bytes());
    bytes.extend_from_slice(&entries);
    let directory = root.0.join("containers/736c6f74");
    std::fs::create_dir_all(&directory).unwrap();
    std::fs::write(directory.join("container.xnsv"), bytes).unwrap();
}

#[test]
fn display_names_persist_independently_and_version_one_snapshots_still_load() {
    let root = TempRoot::new();
    {
        let provider = provider(&root);
        let container = provider.create_container("slot").unwrap();
        let mut update = container
            .create_update_with_display_name("Campaign Save")
            .unwrap();
        update.write_blob("progress", b"one").unwrap();
        update.submit().unwrap();
        assert_eq!(container.info().unwrap().display_name, "Campaign Save");
        assert!(
            container
                .create_update_with_display_name("bad\nname")
                .is_err()
        );
    }
    let reopened = provider(&root);
    assert_eq!(
        reopened
            .create_container("slot")
            .unwrap()
            .info()
            .unwrap()
            .display_name,
        "Campaign Save"
    );

    let legacy = TempRoot::new();
    write_v1_snapshot(&legacy);
    let provider = provider(&legacy);
    let container = provider.create_container("slot").unwrap();
    assert_eq!(container.read_blob("keep").unwrap(), b"abc");
    let info = container.info().unwrap();
    assert_eq!(info.display_name, "slot");
    assert_eq!(info.generation, 7);
}

#[test]
fn failed_validation_leaves_the_prior_snapshot_unchanged() {
    let root = TempRoot::new();
    let provider = SaveProvider::open(&root.0, 100).unwrap();
    let container = provider.create_container("slot").unwrap();
    let mut first = container.create_update().unwrap();
    first.write_blob("keep", [7u8; 60]).unwrap();
    first.submit().unwrap();
    assert_eq!(provider.quota().unwrap().used, 60);

    let mut duplicate = container.create_update().unwrap();
    duplicate.write_blob("a", b"1").unwrap();
    assert_eq!(
        duplicate.write_blob("a", b"2").unwrap_err(),
        SaveError::DuplicateBlobAction
    );

    let mut quota = container.create_update().unwrap();
    quota.write_blob("new", [9u8; 50]).unwrap();
    assert_eq!(quota.submit().unwrap_err(), SaveError::QuotaExceeded);
    assert_eq!(container.read_blob("keep").unwrap(), [7u8; 60]);
    assert_eq!(
        container.read_blob("new").unwrap_err(),
        SaveError::BlobNotFound
    );
    assert_eq!(provider.quota().unwrap().used, 60);

    let mut mixed = container.create_update().unwrap();
    mixed.write_blob("changed", b"must rollback").unwrap();
    mixed.delete_blob("absent").unwrap();
    assert_eq!(mixed.submit().unwrap_err(), SaveError::BlobNotFound);
    assert_eq!(container.read_blob("keep").unwrap(), [7u8; 60]);
    assert_eq!(
        container.read_blob("changed").unwrap_err(),
        SaveError::BlobNotFound
    );
}

#[test]
fn container_limit_rejects_new_commits_without_blocking_existing_ones() {
    const CONTAINER_LIMIT: usize = 1024;
    let root = TempRoot::new();
    let containers = root.0.join("containers");

    // Seed independent empty version-1 snapshots to reach the boundary
    // without performing a full provider scan and disk sync for each seed.
    let mut header = Vec::new();
    header.extend_from_slice(&1u32.to_le_bytes()); // version
    header.extend_from_slice(&1u64.to_le_bytes()); // generation
    header.extend_from_slice(&0u32.to_le_bytes()); // blob count
    header.extend_from_slice(&0u64.to_le_bytes()); // entry bytes
    let mut snapshot = b"XNSAVE01".to_vec();
    snapshot.extend_from_slice(&header);
    snapshot.extend_from_slice(&(!crc32_update(!0, &header)).to_le_bytes());
    for index in 0..CONTAINER_LIMIT - 1 {
        let name = format!("slot-{index:04}");
        let directory = containers.join(logical_name_hex(&name));
        std::fs::create_dir_all(&directory).unwrap();
        std::fs::write(directory.join("container.xnsv"), &snapshot).unwrap();
    }
    {
        let provider = provider(&root);
        let last = provider.create_container("last").unwrap();
        last.create_update().unwrap().submit().unwrap();
        assert_eq!(
            provider.enumerate_containers().unwrap().len(),
            CONTAINER_LIMIT
        );

        let overflow = provider.create_container("overflow").unwrap();
        let mut update = overflow.create_update().unwrap();
        update.write_blob("new", b"uncommitted").unwrap();
        assert_eq!(update.submit().unwrap_err(), SaveError::TooManyContainers);
        assert_eq!(overflow.info().unwrap_err(), SaveError::ContainerNotFound);
    }
    assert!(!containers.join(logical_name_hex("overflow")).exists());

    // A prior interrupted first commit can leave a directory without a snapshot.
    std::fs::create_dir(containers.join(logical_name_hex("interrupted"))).unwrap();
    let reopened = provider(&root);
    assert_eq!(
        reopened.enumerate_containers().unwrap().len(),
        CONTAINER_LIMIT
    );
    assert_eq!(reopened.quota().unwrap().used, 0);
    #[cfg(unix)]
    {
        let archive = root.0.join("last.xnsv");
        reopened.backup_container("last", &archive).unwrap();
        assert_eq!(
            reopened
                .restore_container("overflow", &archive)
                .unwrap_err(),
            SaveError::TooManyContainers
        );
        assert!(!containers.join(logical_name_hex("overflow")).exists());
    }
    {
        let existing = reopened.create_container("last").unwrap();
        let mut update = existing.create_update().unwrap();
        update.write_blob("kept", b"committed").unwrap();
        update.submit().unwrap();
        assert_eq!(existing.info().unwrap().generation, 2);
        assert_eq!(existing.read_blob("kept").unwrap(), b"committed");
    }
    assert_eq!(reopened.quota().unwrap().used, 9);
    reopened.delete_container("last").unwrap();
    let replacement = reopened.create_container("overflow").unwrap();
    replacement.create_update().unwrap().submit().unwrap();
    assert_eq!(
        reopened.enumerate_containers().unwrap().len(),
        CONTAINER_LIMIT
    );
}

fn logical_name_hex(name: &str) -> String {
    name.bytes().map(|byte| format!("{byte:02x}")).collect()
}

#[test]
fn committed_snapshots_keep_the_version_two_layout() {
    let root = TempRoot::new();
    let provider = provider(&root);
    let container = provider.create_container("slot").unwrap();
    let mut update = container.create_update().unwrap();
    update.write_blob("k", b"value").unwrap();
    update.submit().unwrap();
    let committed = std::fs::read(snapshot_file(&root)).unwrap();

    // Independent re-derivation of the documented layout: magic, version 2,
    // generation 1, one blob, display name `slot`, then `k` -> `value`.
    let entries = {
        let mut entries = Vec::new();
        entries.extend_from_slice(&4u16.to_le_bytes());
        entries.extend_from_slice(b"slot");
        entries.extend_from_slice(&1u16.to_le_bytes());
        entries.extend_from_slice(&5u32.to_le_bytes());
        entries.extend_from_slice(b"k");
        entries.extend_from_slice(b"value");
        entries
    };
    let mut header = Vec::new();
    header.extend_from_slice(&2u32.to_le_bytes());
    header.extend_from_slice(&1u64.to_le_bytes());
    header.extend_from_slice(&1u32.to_le_bytes());
    header.extend_from_slice(&(entries.len() as u64).to_le_bytes());
    let mut expected = b"XNSAVE01".to_vec();
    expected.extend_from_slice(&header);
    expected.extend_from_slice(&(!crc32_update(crc32_update(!0, &header), &entries)).to_le_bytes());
    expected.extend_from_slice(&entries);
    assert_eq!(committed, expected);
}

#[test]
fn abandoned_temporary_snapshot_is_ignored_before_replacement() {
    let root = TempRoot::new();
    {
        let provider = provider(&root);
        let container = provider.create_container("slot").unwrap();
        let mut update = container.create_update().unwrap();
        update.write_blob("kept", b"old value").unwrap();
        update.submit().unwrap();
    }

    let committed = snapshot_file(&root);
    let interrupted = committed.with_file_name(".container-1234-99.tmp");
    let other_file = committed.with_file_name("notes.tmp");
    std::fs::write(&interrupted, b"partial snapshot").unwrap();
    std::fs::write(&other_file, b"keep this file").unwrap();
    let reopened = provider(&root);
    let container = reopened.create_container("slot").unwrap();
    assert_eq!(reopened.enumerate_containers().unwrap().len(), 1);
    assert_eq!(container.info().unwrap().generation, 1);
    assert_eq!(container.read_blob("kept").unwrap(), b"old value");
    assert!(interrupted.exists());

    let mut update = container.create_update().unwrap();
    update.write_blob("kept", b"new value").unwrap();
    update.submit().unwrap();
    assert_eq!(container.info().unwrap().generation, 2);
    assert_eq!(container.read_blob("kept").unwrap(), b"new value");
    assert!(!interrupted.exists());
    assert_eq!(std::fs::read(other_file).unwrap(), b"keep this file");
}

#[test]
fn blob_and_update_size_bounds_are_enforced_before_commit() {
    let root = TempRoot::new();
    let provider = provider(&root);
    let container = provider.create_container("slot").unwrap();
    let mut update = container.create_update().unwrap();
    assert_eq!(
        update
            .write_blob("too-big", vec![0u8; MAX_BLOB_BYTES + 1])
            .unwrap_err(),
        SaveError::BlobTooLarge
    );

    let half_plus = MAX_UPDATE_BYTES / 2 + 1;
    update.write_blob("first", vec![1u8; half_plus]).unwrap();
    assert_eq!(
        update
            .write_blob("second", vec![2u8; half_plus])
            .unwrap_err(),
        SaveError::UpdateTooLarge
    );
    update.close();
    assert_eq!(container.info().unwrap_err(), SaveError::ContainerNotFound);

    let mut exact = container.create_update().unwrap();
    exact
        .write_blob("exact", vec![3u8; MAX_UPDATE_BYTES])
        .unwrap();
    exact.submit().unwrap();
    assert_eq!(
        container.read_blob("exact").unwrap().len(),
        MAX_UPDATE_BYTES
    );
}

#[test]
fn corrupt_snapshots_fail_closed_and_are_not_overwritten() {
    let root = TempRoot::new();
    let provider = provider(&root);
    let container = provider.create_container("slot").unwrap();
    let mut update = container.create_update().unwrap();
    update.write_blob("payload", b"correct").unwrap();
    update.submit().unwrap();

    let path = snapshot_file(&root);
    let mut bytes = std::fs::read(&path).unwrap();
    let last = bytes.len() - 1;
    bytes[last] ^= 1;
    std::fs::write(&path, &bytes).unwrap();

    assert!(matches!(
        container.read_blob("payload"),
        Err(SaveError::CorruptContainer(_))
    ));
    let mut update = container.create_update().unwrap();
    update.write_blob("other", b"must-not-commit").unwrap();
    assert!(matches!(
        update.submit(),
        Err(SaveError::CorruptContainer(_))
    ));
    assert_eq!(std::fs::read(&path).unwrap(), bytes);
}

#[test]
fn handles_expire_and_deletion_rejects_open_containers() {
    let root = TempRoot::new();
    let provider = provider(&root);
    let container = provider.create_container("slot").unwrap();
    container.create_update().unwrap().submit().unwrap();
    assert_eq!(
        provider.delete_container("slot").unwrap_err(),
        SaveError::ContainerInUse
    );

    let update = container.create_update().unwrap();
    container.close();
    assert_eq!(container.info().unwrap_err(), SaveError::HandleExpired);
    drop(update);
    provider.delete_container("slot").unwrap();
    assert!(
        provider
            .enumerate_containers()
            .unwrap()
            .iter()
            .all(|x| x.name != "slot")
    );

    provider.close();
    assert_eq!(provider.quota().unwrap_err(), SaveError::HandleExpired);
}

#[test]
fn dropped_update_releases_its_container_reference() {
    let root = TempRoot::new();
    let provider = provider(&root);
    let container = provider.create_container("slot").unwrap();
    container.create_update().unwrap().submit().unwrap();
    let update = container.create_update().unwrap();
    container.close();
    drop(update);
    provider.delete_container("slot").unwrap();
}

#[test]
fn nested_container_names_delete_independently() {
    let root = TempRoot::new();
    let provider = provider(&root);
    for name in ["a", "a/b"] {
        let container = provider.create_container(name).unwrap();
        let mut update = container.create_update().unwrap();
        update.write_blob("name", name.as_bytes()).unwrap();
        update.submit().unwrap();
        container.close();
    }
    provider.delete_container("a").unwrap();
    let nested = provider.create_container("a/b").unwrap();
    assert_eq!(nested.read_blob("name").unwrap(), b"a/b");
    assert!(
        provider
            .enumerate_containers()
            .unwrap()
            .iter()
            .all(|x| x.name != "a")
    );
}

#[test]
fn concurrent_reads_and_serialized_commits_are_race_free() {
    let root = TempRoot::new();
    let provider = provider(&root);
    let container = Arc::new(provider.create_container("slot").unwrap());
    container.create_update().unwrap().submit().unwrap();

    let mut threads = Vec::new();
    for thread in 0..4u8 {
        let container = Arc::clone(&container);
        threads.push(std::thread::spawn(move || {
            for iteration in 0..10u8 {
                let value = thread * 10 + iteration;
                let mut update = container.create_update().unwrap();
                update.write_blob("shared", [value]).unwrap();
                let unique = format!("thread-{thread}-iteration-{iteration}");
                update.write_blob(&unique, [value]).unwrap();
                update.submit().unwrap();
                let read = container.read_blob("shared").unwrap();
                assert_eq!(read.len(), 1);
                assert!(container.info().unwrap().generation >= 1);
            }
        }));
    }
    for thread in threads {
        thread.join().unwrap();
    }
    let final_value = container.read_blob("shared").unwrap();
    assert_eq!(final_value.len(), 1);
    assert_eq!(container.info().unwrap().generation, 41);
    assert_eq!(container.enumerate_blobs().unwrap().len(), 41);
    for thread in 0..4u8 {
        for iteration in 0..10u8 {
            let value = thread * 10 + iteration;
            let unique = format!("thread-{thread}-iteration-{iteration}");
            assert_eq!(container.read_blob(&unique).unwrap(), [value]);
        }
    }
}

#[test]
fn malformed_snapshot_bytes_are_rejected_without_panicking() {
    let root = TempRoot::new();
    let provider = provider(&root);
    let container = provider.create_container("slot").unwrap();
    let mut update = container.create_update().unwrap();
    update.write_blob("payload", b"abcdef").unwrap();
    update.submit().unwrap();
    let path = snapshot_file(&root);
    let original = std::fs::read(&path).unwrap();

    for index in 0..original.len() {
        let mut bad = original.clone();
        bad[index] ^= 0x80;
        std::fs::write(&path, &bad).unwrap();
        assert!(
            matches!(
                container.read_blob("payload"),
                Err(SaveError::CorruptContainer(_))
            ),
            "single-bit corruption at byte {index} was accepted"
        );
    }
    for len in 0..original.len() {
        std::fs::write(&path, &original[..len]).unwrap();
        assert!(
            matches!(
                container.read_blob("payload"),
                Err(SaveError::CorruptContainer(_))
            ),
            "truncated length {len} was accepted"
        );
    }
    std::fs::write(&path, &original).unwrap();
    assert_eq!(container.read_blob("payload").unwrap(), b"abcdef");
}

#[test]
fn empty_path_segments_have_distinct_persistent_names() {
    let root = TempRoot::new();
    let provider = provider(&root);
    for (name, value) in [
        ("/leading", &b"left"[..]),
        ("a//empty-segment", &b"right"[..]),
    ] {
        let container = provider.create_container(name).unwrap();
        let mut update = container.create_update().unwrap();
        update.write_blob("payload", value).unwrap();
        update.submit().unwrap();
        container.close();
    }
    for (name, value) in [
        ("/leading", &b"left"[..]),
        ("a//empty-segment", &b"right"[..]),
    ] {
        let container = provider.create_container(name).unwrap();
        assert_eq!(container.read_blob("payload").unwrap(), value);
    }
    let names: Vec<_> = provider
        .enumerate_containers()
        .unwrap()
        .into_iter()
        .map(|info| info.name)
        .collect();
    assert_eq!(names, ["/leading", "a//empty-segment"]);
}

#[cfg(unix)]
#[test]
fn symlinked_storage_components_are_rejected() {
    let root = TempRoot::new();
    let outside = root.0.join("outside");
    std::fs::create_dir(&outside).unwrap();
    std::os::unix::fs::symlink(&outside, root.0.join("containers")).unwrap();
    let provider = provider(&root);
    assert_eq!(
        provider.create_container("slot").err().unwrap(),
        SaveError::InvalidContainerName
    );
    assert_eq!(
        provider.enumerate_containers().err().unwrap(),
        SaveError::InvalidContainerName
    );
}

#[test]
fn ten_thousand_container_handle_churn_cycles_keep_deletion_consistent() {
    let root = TempRoot::new();
    let provider = provider(&root);
    let container = provider.create_container("slot").unwrap();
    container.create_update().unwrap().submit().unwrap();
    container.close();
    for _ in 0..10_000 {
        provider.create_container("slot").unwrap().close();
    }
    provider.delete_container("slot").unwrap();
    assert!(provider.enumerate_containers().unwrap().is_empty());
}

#[test]
fn existing_provider_open_does_not_create_namespaces() {
    let root = TempRoot::new();
    let missing = root.0.join("missing");
    assert_eq!(
        SaveProvider::open_existing(&missing, 100).err().unwrap(),
        SaveError::Io(std::io::ErrorKind::NotFound)
    );
    assert!(!missing.exists());
    assert_eq!(
        SaveProvider::open_existing_session(&root.0, "missing", 100)
            .err()
            .unwrap(),
        SaveError::SessionNotFound
    );
    assert!(!root.0.join("sessions").exists());

    let session = SaveProvider::open_session(&root.0, "saved", 100).unwrap();
    let container = session.create_container("slot").unwrap();
    container.create_update().unwrap().submit().unwrap();
    drop(container);
    drop(session);
    let reopened = SaveProvider::open_existing_session(&root.0, "saved", 100).unwrap();
    assert_eq!(reopened.enumerate_containers().unwrap()[0].name, "slot");
    assert!(
        SaveProvider::open_existing(&root.0, 100)
            .unwrap()
            .enumerate_containers()
            .unwrap()
            .is_empty()
    );
}

#[cfg(unix)]
#[test]
fn backup_and_create_only_restore_preserve_both_snapshot_versions() {
    use std::os::unix::fs::PermissionsExt;

    let destination = TempRoot::new();
    for legacy in [false, true] {
        let source_root = TempRoot::new();
        if legacy {
            write_v1_snapshot(&source_root);
        }
        let source = provider(&source_root);
        if !legacy {
            let slot = source.create_container("slot").unwrap();
            let mut update = slot.create_update_with_display_name("Chapter 3").unwrap();
            update.write_blob("keep", [0, 255, 13, 10]).unwrap();
            update.submit().unwrap();
        }
        let committed = snapshot_file(&source_root);
        let original = std::fs::read(&committed).unwrap();
        let archive = destination.0.join(if legacy {
            "legacy.xnsv"
        } else {
            "current.xnsv"
        });
        source.backup_container("slot", &archive).unwrap();
        assert_eq!(std::fs::read(&archive).unwrap(), original);
        assert_eq!(
            std::fs::metadata(&archive).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(
            source.backup_container("slot", &archive).unwrap_err(),
            SaveError::Io(std::io::ErrorKind::AlreadyExists)
        );
        assert_eq!(std::fs::read(&archive).unwrap(), original);

        let target_root = TempRoot::new();
        let target = provider(&target_root);
        target.restore_container("copy", &archive).unwrap();
        assert_eq!(
            std::fs::read(snapshot_file(&target_root)).unwrap(),
            original
        );
        let info = &target.enumerate_containers().unwrap()[0];
        assert_eq!(info.name, "copy");
        assert_eq!(info.display_name, if legacy { "copy" } else { "Chapter 3" });
        assert_eq!(
            target.restore_container("copy", &archive).unwrap_err(),
            SaveError::Io(std::io::ErrorKind::AlreadyExists)
        );
        assert_eq!(
            std::fs::read(snapshot_file(&target_root)).unwrap(),
            original
        );
        assert_eq!(
            source.backup_container("slot", &committed).unwrap_err(),
            SaveError::Io(std::io::ErrorKind::InvalidInput)
        );
        assert_eq!(std::fs::read(committed).unwrap(), original);
    }
}

#[cfg(unix)]
#[test]
fn restore_rejects_invalid_archives_and_destinations_before_publication() {
    use std::os::unix::fs::symlink;

    let archive_root = TempRoot::new();
    write_v1_snapshot(&archive_root);
    let archive = snapshot_file(&archive_root);
    let corrupt = archive_root.0.join("corrupt.xnsv");
    let mut bytes = std::fs::read(&archive).unwrap();
    *bytes.last_mut().unwrap() ^= 1;
    std::fs::write(&corrupt, bytes).unwrap();
    let oversized = archive_root.0.join("oversized.xnsv");
    std::fs::File::create(&oversized)
        .unwrap()
        .set_len(64 * 1024 * 1024 + 1)
        .unwrap();
    let linked = archive_root.0.join("linked.xnsv");
    symlink(&archive, &linked).unwrap();
    let source = provider(&archive_root);
    let output = archive_root.0.join("new-backup.xnsv");
    symlink(&output, archive_root.0.join("backup-link.xnsv")).unwrap();
    assert_eq!(
        source
            .backup_container("slot", archive_root.0.join("backup-link.xnsv"))
            .unwrap_err(),
        SaveError::Io(std::io::ErrorKind::AlreadyExists)
    );
    assert!(!output.exists());

    let target_root = TempRoot::new();
    let target = SaveProvider::open(&target_root.0, 2).unwrap();
    for path in [&corrupt, &oversized, &linked, &archive_root.0] {
        assert_eq!(
            target.restore_container("copy", path).unwrap_err(),
            SaveError::CorruptContainer("copy".to_owned())
        );
    }
    assert_eq!(
        target.restore_container("../copy", &archive).unwrap_err(),
        SaveError::InvalidContainerName
    );
    assert_eq!(
        target
            .restore_container("copy", archive_root.0.join("other/../corrupt.xnsv"))
            .unwrap_err(),
        SaveError::Io(std::io::ErrorKind::InvalidInput)
    );
    let open = target.create_container("copy").unwrap();
    assert_eq!(
        target.restore_container("copy", &archive).unwrap_err(),
        SaveError::ContainerInUse
    );
    drop(open);
    assert_eq!(
        target.restore_container("copy", &archive).unwrap_err(),
        SaveError::QuotaExceeded
    );
    assert!(!target_root.0.join("containers").exists());

    let containers = target_root.0.join("containers");
    std::fs::create_dir(&containers).unwrap();
    let linked_container = containers.join(logical_name_hex("copy"));
    symlink(&archive_root.0, &linked_container).unwrap();
    assert_eq!(
        target.restore_container("copy", &archive).unwrap_err(),
        SaveError::InvalidContainerName
    );
    assert!(!archive_root.0.join("container.xnsv").exists());
    std::fs::remove_file(linked_container).unwrap();
    assert!(target.enumerate_containers().unwrap().is_empty());
}

#[cfg(unix)]
#[test]
fn concurrent_backups_publish_once_and_leave_no_temporary_files() {
    let source_root = TempRoot::new();
    write_v1_snapshot(&source_root);
    let source = provider(&source_root);
    let expected = std::fs::read(snapshot_file(&source_root)).unwrap();
    let output_root = TempRoot::new();
    let archive = output_root.0.join("backup.xnsv");
    let start = std::sync::Barrier::new(2);
    std::thread::scope(|scope| {
        let backup = || {
            start.wait();
            source.backup_container("slot", &archive)
        };
        let other = scope.spawn(backup);
        let local = backup();
        let other = other.join().unwrap();
        assert_ne!(local.is_ok(), other.is_ok());
        assert_eq!(
            local.and(other).unwrap_err(),
            SaveError::Io(std::io::ErrorKind::AlreadyExists)
        );
    });
    assert_eq!(std::fs::read(&archive).unwrap(), expected);
    assert_eq!(std::fs::read_dir(&output_root.0).unwrap().count(), 1);
}

#[cfg(unix)]
#[test]
fn independent_process_updates_merge_and_restores_share_quota() {
    use std::io::{Read, Write};
    use std::process::{Command, Stdio};

    const QUOTA: u64 = 5;
    if let Some(root) = std::env::var_os("XENORA_TEST_SAVE_WRITER_ROOT") {
        let id = std::env::var("XENORA_TEST_SAVE_WRITER_ID").unwrap();
        let archive = std::env::var_os("XENORA_TEST_SAVE_WRITER_ARCHIVE").unwrap();
        let provider = SaveProvider::open_existing(root, QUOTA).unwrap();
        let container = provider.create_container("shared").unwrap();
        let mut update = container.create_update().unwrap();
        update.write_blob(&id, id.as_bytes()).unwrap();
        std::io::stdin().read_exact(&mut [0]).unwrap();
        update.submit().unwrap();
        match provider.restore_container(&format!("restored-{id}"), archive) {
            Ok(()) => println!("restore committed"),
            Err(SaveError::QuotaExceeded) => println!("restore refused by quota"),
            Err(error) => panic!("restore failed: {error}"),
        }
        return;
    }

    let root = TempRoot::new();
    let archive_root = TempRoot::new();
    write_v1_snapshot(&archive_root);
    let archive = snapshot_file(&archive_root);
    let provider = SaveProvider::open_existing(&root.0, QUOTA).unwrap();
    let container = provider.create_container("shared").unwrap();
    container.create_update().unwrap().submit().unwrap();
    drop(container);

    let mut children = ["a", "b"].map(|id| {
        Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "independent_process_updates_merge_and_restores_share_quota",
                "--nocapture",
            ])
            .env("XENORA_TEST_SAVE_WRITER_ROOT", &root.0)
            .env("XENORA_TEST_SAVE_WRITER_ID", id)
            .env("XENORA_TEST_SAVE_WRITER_ARCHIVE", &archive)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap()
    });
    for child in &mut children {
        child.stdin.take().unwrap().write_all(b"1").unwrap();
    }
    let output = children.map(|child| {
        let output = child.wait_with_output().unwrap();
        assert!(output.status.success(), "child writer failed: {output:?}");
        String::from_utf8(output.stdout).unwrap()
    });
    assert_eq!(
        output
            .iter()
            .filter(|line| line.contains("restore committed"))
            .count(),
        1
    );
    assert_eq!(
        output
            .iter()
            .filter(|line| line.contains("restore refused by quota"))
            .count(),
        1
    );
    let merged = provider.create_container("shared").unwrap();
    assert_eq!(merged.info().unwrap().generation, 3);
    assert_eq!(merged.read_blob("a").unwrap(), b"a");
    assert_eq!(merged.read_blob("b").unwrap(), b"b");
    assert_eq!(provider.enumerate_containers().unwrap().len(), 2);
    assert_eq!(provider.quota().unwrap().used, QUOTA);
}

#[cfg(unix)]
#[test]
fn reads_leave_lock_absent_and_writers_reject_unsafe_lock_leaves() {
    use std::os::unix::fs::{PermissionsExt, symlink};

    let root = TempRoot::new();
    write_v1_snapshot(&root);
    let provider = SaveProvider::open_existing(&root.0, DEFAULT_QUOTA_BYTES).unwrap();
    let lock = root.0.join(".xenora-save.lock");
    let archive = root.0.join("export.xnsv");
    assert_eq!(provider.enumerate_containers().unwrap().len(), 1);
    assert_eq!(
        provider
            .create_container("slot")
            .unwrap()
            .read_blob("keep")
            .unwrap(),
        b"abc"
    );
    provider.backup_container("slot", &archive).unwrap();
    assert!(!lock.exists());
    assert_eq!(
        provider
            .backup_container("slot", root.0.join(".XENORA-SAVE.LOCK"))
            .unwrap_err(),
        SaveError::Io(std::io::ErrorKind::InvalidInput)
    );

    let outside = TempRoot::new();
    let target = outside.0.join("external");
    std::fs::write(&target, b"preserve").unwrap();
    let refuses_write = || {
        assert!(matches!(
            provider.restore_container("copy", &archive),
            Err(SaveError::Io(_))
        ));
        assert_eq!(provider.enumerate_containers().unwrap().len(), 1);
    };
    symlink(&target, &lock).unwrap();
    refuses_write();
    std::fs::remove_file(&lock).unwrap();
    std::fs::create_dir(&lock).unwrap();
    refuses_write();
    std::fs::remove_dir(&lock).unwrap();
    std::fs::hard_link(&target, &lock).unwrap();
    refuses_write();
    assert_eq!(std::fs::read(&target).unwrap(), b"preserve");
    std::fs::remove_file(&lock).unwrap();

    provider.restore_container("copy", &archive).unwrap();
    assert_eq!(
        std::fs::metadata(&lock).unwrap().permissions().mode() & 0o777,
        0o600
    );
    provider.delete_container("copy").unwrap();
    assert!(lock.exists());
}

#[cfg(unix)]
fn replace_save_blob(provider: &SaveProvider, name: &str, bytes: &[u8]) {
    let container = provider.create_container(name).unwrap();
    let mut update = container.create_update().unwrap();
    update.write_blob("keep", bytes).unwrap();
    update.submit().unwrap();
}

#[cfg(unix)]
#[test]
fn previous_export_keeps_original_v1_bytes_and_rotates_inside_the_same_quota() {
    let root = TempRoot::new();
    write_v1_snapshot(&root);
    let provider = SaveProvider::open_existing(&root.0, 5).unwrap();
    let archive_root = TempRoot::new();
    let archive = archive_root.0.join("prior.xnsv");
    assert_eq!(
        provider
            .backup_previous_container("slot", &archive)
            .unwrap_err(),
        SaveError::Io(std::io::ErrorKind::NotFound)
    );
    assert!(!root.0.join(".xenora-save.lock").exists());
    assert!(!archive.exists());

    let active = snapshot_file(&root);
    let original_v1 = std::fs::read(&active).unwrap();
    replace_save_blob(&provider, "slot", b"four");
    let first_update = std::fs::read(&active).unwrap();
    provider
        .backup_previous_container("slot", &archive)
        .unwrap();
    assert_eq!(std::fs::read(&archive).unwrap(), original_v1);
    assert_eq!(provider.quota().unwrap().used, 4);
    assert_eq!(provider.enumerate_containers().unwrap().len(), 1);
    assert_eq!(
        provider
            .backup_previous_container("slot", &archive)
            .unwrap_err(),
        SaveError::Io(std::io::ErrorKind::AlreadyExists)
    );

    replace_save_blob(&provider, "slot", b"new");
    let current = std::fs::read(&active).unwrap();
    let latest_archive = archive_root.0.join("latest-prior.xnsv");
    let container = provider.create_container("slot").unwrap();
    let mut over_quota = container.create_update().unwrap();
    over_quota.write_blob("extra", b"over").unwrap();
    assert_eq!(over_quota.submit().unwrap_err(), SaveError::QuotaExceeded);
    provider
        .backup_previous_container("slot", &latest_archive)
        .unwrap();
    assert_eq!(std::fs::read(latest_archive).unwrap(), first_update);
    assert_eq!(std::fs::read(&active).unwrap(), current);
    assert_eq!(provider.quota().unwrap().used, 3);

    let directory = active.parent().unwrap();
    let mut files: Vec<_> = std::fs::read_dir(directory)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    files.sort();
    assert_eq!(files, ["container.xnsv", "previous.xnsv"]);
}

#[cfg(unix)]
#[test]
fn previous_export_distinguishes_interruptions_before_and_after_active_publication() {
    let root = TempRoot::new();
    let provider = provider(&root);
    replace_save_blob(&provider, "slot", b"one");
    let active = snapshot_file(&root);
    replace_save_blob(&provider, "slot", b"two");
    let generation_two = std::fs::read(&active).unwrap();
    replace_save_blob(&provider, "slot", b"three");
    let generation_three = std::fs::read(&active).unwrap();

    let directory = active.parent().unwrap();
    let previous = directory.join("previous.xnsv");
    let pending = directory.join("previous-pending.xnsv");
    // Match the on-disk files after publishing pending-old but before changing
    // the active snapshot. The former rollback must still be readable.
    std::fs::write(&previous, &generation_two).unwrap();
    std::fs::write(&pending, &generation_three).unwrap();
    let exports = TempRoot::new();
    let before = exports.0.join("before.xnsv");
    provider.backup_previous_container("slot", &before).unwrap();
    assert_eq!(std::fs::read(before).unwrap(), generation_two);

    // Keep sidecars unchanged and install a valid distinct active snapshot,
    // as if termination happened immediately after publishing the active file.
    let other_root = TempRoot::new();
    replace_save_blob(
        &SaveProvider::open_with_default_quota(&other_root.0).unwrap(),
        "slot",
        b"four",
    );
    let replacement = std::fs::read(snapshot_file(&other_root)).unwrap();
    std::fs::write(&active, &replacement).unwrap();
    let after = exports.0.join("after.xnsv");
    provider.backup_previous_container("slot", &after).unwrap();
    assert_eq!(std::fs::read(after).unwrap(), generation_three);

    replace_save_blob(&provider, "slot", b"five");
    assert_eq!(std::fs::read(&previous).unwrap(), replacement);
    assert!(!pending.exists());
    let subsequent = exports.0.join("subsequent.xnsv");
    provider
        .backup_previous_container("slot", &subsequent)
        .unwrap();
    assert_eq!(std::fs::read(subsequent).unwrap(), replacement);

    // Refuse to replace an unexpected directory at the pending path. The
    // failed prepublication write keeps the active and logical prior intact.
    std::fs::create_dir(&pending).unwrap();
    let unchanged = std::fs::read(&active).unwrap();
    let container = provider.create_container("slot").unwrap();
    let mut update = container.create_update().unwrap();
    update.write_blob("keep", b"unpublished").unwrap();
    assert_eq!(
        update.submit().unwrap_err(),
        SaveError::CorruptContainer("slot".to_owned())
    );
    assert_eq!(std::fs::read(&active).unwrap(), unchanged);
    let after_failure = exports.0.join("after-failure.xnsv");
    assert_eq!(
        provider
            .backup_previous_container("slot", &after_failure)
            .unwrap_err(),
        SaveError::CorruptContainer("slot".to_owned())
    );
    assert!(!after_failure.exists());
    std::fs::remove_dir(&pending).unwrap();
    provider
        .backup_previous_container("slot", &after_failure)
        .unwrap();
    assert_eq!(std::fs::read(after_failure).unwrap(), replacement);
}

#[cfg(unix)]
#[test]
fn corrupt_active_save_requires_explicit_prior_export_and_create_only_recovery() {
    let root = TempRoot::new();
    let provider = provider(&root);
    replace_save_blob(&provider, "slot", b"recover this");
    let active = snapshot_file(&root);
    let original = std::fs::read(&active).unwrap();
    replace_save_blob(&provider, "slot", b"later");
    let mut corrupt = std::fs::read(&active).unwrap();
    *corrupt.last_mut().unwrap() ^= 1;
    std::fs::write(&active, &corrupt).unwrap();
    let container = provider.create_container("slot").unwrap();
    assert_eq!(
        container.read_blob("keep").unwrap_err(),
        SaveError::CorruptContainer("slot".to_owned())
    );
    assert_eq!(
        container.create_update().unwrap().submit().unwrap_err(),
        SaveError::CorruptContainer("slot".to_owned())
    );

    let exports = TempRoot::new();
    let archive = exports.0.join("recover.xnsv");
    provider
        .backup_previous_container("slot", &archive)
        .unwrap();
    assert_eq!(std::fs::read(&archive).unwrap(), original);
    assert_eq!(std::fs::read(active).unwrap(), corrupt);
    let recovered_root = TempRoot::new();
    let recovered = SaveProvider::open_with_default_quota(&recovered_root.0).unwrap();
    recovered.restore_container("copy", &archive).unwrap();
    assert_eq!(
        recovered
            .create_container("copy")
            .unwrap()
            .read_blob("keep")
            .unwrap(),
        b"recover this"
    );
    assert_eq!(
        std::fs::read(snapshot_file(&recovered_root)).unwrap(),
        original
    );
}

#[cfg(unix)]
#[test]
fn corrupt_pending_history_fails_closed_and_recreated_names_start_without_history() {
    let root = TempRoot::new();
    let provider = provider(&root);
    let name = "a".repeat(60);
    let nested = format!("{name}b");
    replace_save_blob(&provider, &name, b"one");
    let active = snapshot_file(&root);
    let oldest = std::fs::read(&active).unwrap();
    replace_save_blob(&provider, &name, b"two");
    replace_save_blob(&provider, &name, b"three");
    replace_save_blob(&provider, &nested, b"nested");
    let directory = active.parent().unwrap();
    let previous = directory.join("previous.xnsv");
    let pending = directory.join("previous-pending.xnsv");
    let exports = TempRoot::new();
    let archive = exports.0.join("prior.xnsv");
    provider.backup_previous_container(&name, &archive).unwrap();
    let finalized = std::fs::read(&archive).unwrap();
    let corrupt = b"corrupt pending";
    std::fs::write(&pending, corrupt).unwrap();

    let failed_export = exports.0.join("failed.xnsv");
    let active_bytes = std::fs::read(&active).unwrap();
    assert_eq!(
        provider
            .backup_previous_container(&name, &failed_export)
            .unwrap_err(),
        SaveError::CorruptContainer(name.clone())
    );
    assert!(!failed_export.exists());
    let container = provider.create_container(&name).unwrap();
    assert_eq!(container.read_blob("keep").unwrap(), b"three");
    let mut update = container.create_update().unwrap();
    update.write_blob("keep", b"unpublished").unwrap();
    assert_eq!(
        update.submit().unwrap_err(),
        SaveError::CorruptContainer(name.clone())
    );
    assert_eq!(std::fs::read(&active).unwrap(), active_bytes);
    assert_eq!(std::fs::read(&previous).unwrap(), finalized);
    assert_eq!(std::fs::read(&pending).unwrap(), corrupt);
    drop(container);

    provider.delete_container(&name).unwrap();
    assert!(!previous.exists());
    assert!(!pending.exists());
    assert_eq!(
        provider
            .create_container(&nested)
            .unwrap()
            .read_blob("keep")
            .unwrap(),
        b"nested"
    );
    // An orphaned history file cannot attach itself to the next lineage.
    std::fs::write(&previous, &oldest).unwrap();
    std::fs::write(&pending, &oldest).unwrap();
    let no_history = exports.0.join("no-history.xnsv");
    assert_eq!(
        provider
            .backup_previous_container(&name, &no_history)
            .unwrap_err(),
        SaveError::ContainerNotFound
    );
    replace_save_blob(&provider, &name, b"new lineage");
    assert_eq!(
        provider
            .backup_previous_container(&name, &no_history)
            .unwrap_err(),
        SaveError::Io(std::io::ErrorKind::NotFound)
    );
    assert!(!previous.exists());
    assert!(!pending.exists());
    assert!(!no_history.exists());

    provider.delete_container(&name).unwrap();
    std::fs::write(&previous, &oldest).unwrap();
    provider.restore_container(&name, &archive).unwrap();
    assert!(!previous.exists());
    assert_eq!(
        provider
            .backup_previous_container(&name, &no_history)
            .unwrap_err(),
        SaveError::Io(std::io::ErrorKind::NotFound)
    );
}

#[cfg(unix)]
#[test]
fn corrupt_active_with_pending_history_cannot_export_an_ambiguous_generation() {
    let root = TempRoot::new();
    let provider = provider(&root);
    replace_save_blob(&provider, "slot", b"finalized prior");
    let active = snapshot_file(&root);
    let finalized = std::fs::read(&active).unwrap();
    replace_save_blob(&provider, "slot", b"still current");
    let mut current = std::fs::read(&active).unwrap();
    let pending = active.with_file_name("previous-pending.xnsv");
    let previous = active.with_file_name("previous.xnsv");
    // Interruption before publishing a replacement: the pending old bytes
    // are still the active generation and do not belong in a prior export.
    std::fs::write(&pending, &current).unwrap();
    let pending_bytes = current.clone();
    *current.last_mut().unwrap() ^= 1;
    std::fs::write(&active, &current).unwrap();

    let exports = TempRoot::new();
    let archive = exports.0.join("ambiguous.xnsv");
    assert_eq!(
        provider
            .backup_previous_container("slot", &archive)
            .unwrap_err(),
        SaveError::CorruptContainer("slot".to_owned())
    );
    assert!(!archive.exists());
    assert_eq!(std::fs::read(active).unwrap(), current);
    assert_eq!(std::fs::read(pending).unwrap(), pending_bytes);
    assert_eq!(std::fs::read(previous).unwrap(), finalized);
}

#[cfg(unix)]
#[test]
fn prior_finalization_failure_reports_already_published_active_snapshot() {
    let root = TempRoot::new();
    let provider = provider(&root);
    replace_save_blob(&provider, "slot", b"prior");
    let active = snapshot_file(&root);
    let earlier = std::fs::read(&active).unwrap();
    let previous = active.with_file_name("previous.xnsv");
    std::fs::create_dir(&previous).unwrap();
    let container = provider.create_container("slot").unwrap();
    let mut update = container.create_update().unwrap();
    update.write_blob("keep", b"new active").unwrap();
    assert!(matches!(
        update.submit(),
        Err(SaveError::HistoryNotFinalized(_))
    ));
    assert_eq!(container.read_blob("keep").unwrap(), b"new active");
    assert_eq!(
        std::fs::read(active.with_file_name("previous-pending.xnsv")).unwrap(),
        earlier
    );
    let exports = TempRoot::new();
    let archive = exports.0.join("unfinalized.xnsv");
    provider
        .backup_previous_container("slot", &archive)
        .unwrap();
    assert_eq!(std::fs::read(archive).unwrap(), earlier);
}

#[cfg(unix)]
#[test]
fn deletion_cleanup_error_reports_that_the_active_snapshot_is_gone() {
    let root = TempRoot::new();
    let provider = provider(&root);
    replace_save_blob(&provider, "slot", b"earlier");
    replace_save_blob(&provider, "slot", b"active");
    let active = snapshot_file(&root);
    let pending = active.with_file_name("previous-pending.xnsv");
    std::fs::create_dir(&pending).unwrap();

    assert!(matches!(
        provider.delete_container("slot"),
        Err(SaveError::DeletionCleanupIncomplete(_))
    ));
    assert!(!active.exists());
    assert!(pending.is_dir());
    let exports = TempRoot::new();
    let archive = exports.0.join("deleted.xnsv");
    assert_eq!(
        provider.backup_previous_container("slot", &archive),
        Err(SaveError::ContainerNotFound)
    );
    assert!(!archive.exists());
}

#[test]
fn opening_a_missing_root_creates_it_and_persists_the_first_commit() {
    // Unlike `TempRoot`, this path (including its parents) does not
    // exist yet: `SaveProvider::open` must create the whole namespace,
    // the first commit must publish a private snapshot file below it,
    // and a fresh provider must read the committed blob back. This is
    // the shape of a first-ever guest run against the default
    // `~/Documents/Example Publisher/ExampleGame/saves` root once the service
    // layer opens a session below it.
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let sequence = TEMP_SEQUENCE.fetch_add(1, Ordering::SeqCst);
    let root = std::env::temp_dir().join(format!(
        "xenora-save-missing-{}-{nanos}-{sequence}",
        std::process::id()
    ));
    let nested = root.join("saves").join("sessions").join("player-one");
    assert!(!root.exists());

    let provider = SaveProvider::open_with_default_quota(&nested).unwrap();
    assert!(nested.is_dir());
    let container = provider.create_container("slot").unwrap();
    let mut update = container.create_update().unwrap();
    update.write_blob("state", b"first-run").unwrap();
    update.submit().unwrap();

    let snapshot = snapshot_file_in(&nested);
    assert!(snapshot.is_file());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        assert_eq!(
            std::fs::metadata(&snapshot).unwrap().permissions().mode() & 0o777,
            0o600,
            "snapshot file must stay private to the owner"
        );
    }

    let reopened = SaveProvider::open_with_default_quota(&nested).unwrap();
    assert_eq!(
        reopened
            .create_container("slot")
            .unwrap()
            .read_blob("state")
            .unwrap(),
        b"first-run"
    );
    std::fs::remove_dir_all(&root).unwrap();
}

fn snapshot_file_in(root: &std::path::Path) -> PathBuf {
    let mut stack = vec![root.join("containers")];
    while let Some(directory) = stack.pop() {
        for entry in std::fs::read_dir(directory).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                stack.push(path);
            } else if path
                .file_name()
                .is_some_and(|name| name == "container.xnsv")
            {
                return path;
            }
        }
    }
    panic!("snapshot file not found below {root:?}")
}
