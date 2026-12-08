// SPDX-License-Identifier: GPL-3.0-or-later

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};

use xenora_save::{DEFAULT_QUOTA_BYTES, SaveProvider};

static NEXT_DIR: AtomicU64 = AtomicU64::new(0);

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        let id = NEXT_DIR.fetch_add(1, Ordering::Relaxed);
        let path = Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join(format!("save-management-{}-{id}", std::process::id()));
        fs::create_dir(&path).unwrap();
        Self(path)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn saves(action: &str) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_xenora"));
    command
        .env_remove("XENORA_SAVE_ROOT")
        .args(["saves", action]);
    command
}

fn stdout(result: Output) -> String {
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    assert!(result.stderr.is_empty());
    String::from_utf8(result.stdout).unwrap()
}

fn run_file_command(action: &str, root: &Path, name: &str, archive: &Path) -> Output {
    saves(action)
        .arg("--root")
        .arg(root)
        .args(["--session", "local_1", "--container", name, "--file"])
        .arg(archive)
        .output()
        .unwrap()
}

#[test]
fn lists_inspects_and_round_trips_one_offline_container() {
    let area = TempDir::new();
    let original = area.0.join("original root");
    let restored = area.0.join("restored root");
    let archive = area.0.join("progress backup.xnsv");

    let provider = SaveProvider::open_session(&original, "local_1", DEFAULT_QUOTA_BYTES).unwrap();
    let container = provider.create_container("chapter/progress").unwrap();
    let mut update = container
        .create_update_with_display_name("Chapter progress")
        .unwrap();
    let bytes = b"\x00save-work\xff\x0d\x0a";
    update.write_blob("player", bytes).unwrap();
    update.submit().unwrap();
    drop(container);
    drop(provider);

    let output = saves("list")
        .env("XENORA_SAVE_ROOT", &original)
        .output()
        .unwrap();
    assert_eq!(stdout(output), "session\tlocal_1\n");

    let output = saves("list")
        .arg("--root")
        .arg(&original)
        .args(["--session", "local_1"])
        .output()
        .unwrap();
    assert_eq!(
        stdout(output),
        format!(
            "container\tchapter/progress\t{} bytes\t1 blobs\n",
            bytes.len()
        )
    );

    let output = saves("inspect")
        .arg("--root")
        .arg(&original)
        .args(["--session", "local_1", "--container", "chapter/progress"])
        .output()
        .unwrap();
    let description = stdout(output);
    assert!(description.contains("Display name: \"Chapter progress\""));
    assert!(description.contains("blob\t\"player\""));
    assert!(!description.contains("save-work"));

    stdout(run_file_command(
        "backup",
        &original,
        "chapter/progress",
        &archive,
    ));
    let before = fs::read(&archive).unwrap();
    assert_eq!(&before[..8], b"XNSAVE01");
    assert_eq!(
        run_file_command("backup", &original, "chapter/progress", &archive)
            .status
            .code(),
        Some(1)
    );
    assert_eq!(fs::read(&archive).unwrap(), before);

    stdout(run_file_command(
        "restore",
        &restored,
        "chapter/progress",
        &archive,
    ));
    assert_eq!(
        run_file_command("restore", &restored, "chapter/progress", &archive)
            .status
            .code(),
        Some(1)
    );
    let provider = SaveProvider::open_session(&restored, "local_1", DEFAULT_QUOTA_BYTES).unwrap();
    assert_eq!(
        provider
            .create_container("chapter/progress")
            .unwrap()
            .read_blob("player")
            .unwrap(),
        bytes
    );
    let second_backup = area.0.join("restored backup.xnsv");
    provider
        .backup_container("chapter/progress", &second_backup)
        .unwrap();
    assert_eq!(fs::read(second_backup).unwrap(), before);
}

#[test]
fn invalid_options_and_corrupt_archives_leave_saves_untouched() {
    let area = TempDir::new();
    let root = area.0.join("root");
    let bad = area.0.join("bad.xnsv");
    fs::write(&bad, b"invalid archive bytes").unwrap();

    let result = saves("list").arg("--root").arg(&root).output().unwrap();
    assert_eq!(result.status.code(), Some(1));
    assert!(!root.exists());
    let result = saves("inspect")
        .arg("--root")
        .arg(&root)
        .arg("--container")
        .output()
        .unwrap();
    assert_eq!(result.status.code(), Some(2));
    assert!(!root.exists());

    assert_eq!(
        run_file_command("restore", &root, "chapter/progress", &bad)
            .status
            .code(),
        Some(1)
    );
    assert_eq!(
        run_file_command("restore", &root, "../escape", &bad)
            .status
            .code(),
        Some(1)
    );
    let provider = SaveProvider::open_session(&root, "local_1", DEFAULT_QUOTA_BYTES).unwrap();
    assert!(provider.enumerate_containers().unwrap().is_empty());
    assert!(!area.0.join("escape").exists());
}

#[test]
fn previous_snapshot_export_round_trips_without_overwriting_saves() {
    let area = TempDir::new();
    let original = area.0.join("original root");
    let restored = area.0.join("restored root");
    let archive = area.0.join("previous.xnsv");

    let provider = SaveProvider::open_session(&original, "local_1", DEFAULT_QUOTA_BYTES).unwrap();
    let container = provider.create_container("chapter/progress").unwrap();
    for bytes in [b"prior progress".as_slice(), b"latest progress".as_slice()] {
        let mut update = container.create_update().unwrap();
        update.write_blob("player", bytes).unwrap();
        update.submit().unwrap();
    }

    let export = || {
        saves("backup")
            .arg("--root")
            .arg(&original)
            .args(["--session", "local_1", "--container", "chapter/progress"])
            .arg("--previous")
            .arg("--file")
            .arg(&archive)
            .output()
            .unwrap()
    };
    assert!(stdout(export()).contains("previous snapshot"));
    let saved = fs::read(&archive).unwrap();
    assert_eq!(export().status.code(), Some(1));
    assert_eq!(fs::read(&archive).unwrap(), saved);

    stdout(run_file_command(
        "restore",
        &restored,
        "chapter/recovered",
        &archive,
    ));
    let recovery = SaveProvider::open_session(&restored, "local_1", DEFAULT_QUOTA_BYTES).unwrap();
    assert_eq!(
        recovery
            .create_container("chapter/recovered")
            .unwrap()
            .read_blob("player")
            .unwrap(),
        b"prior progress"
    );
    assert_eq!(container.read_blob("player").unwrap(), b"latest progress");
}
