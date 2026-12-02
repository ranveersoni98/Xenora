// SPDX-License-Identifier: GPL-3.0-or-later

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use xenora_package_vfs::{MAX_FILE_HANDLES, PackageMount, PackageVfs, VfsError};

static SEQUENCE: AtomicU64 = AtomicU64::new(0);

struct TempRoot(PathBuf);

impl TempRoot {
    fn new() -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "xenora-vfs-test-{}-{nanos}-{}",
            std::process::id(),
            SEQUENCE.fetch_add(1, Ordering::SeqCst)
        ));
        std::fs::create_dir_all(&path).unwrap();
        Self(path)
    }

    fn package(&self, name: &str) -> PathBuf {
        let path = self.0.join(name);
        std::fs::create_dir_all(&path).unwrap();
        path
    }
}

impl Drop for TempRoot {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn mount(drive: char, root: PathBuf) -> PackageMount {
    PackageMount { drive, root }
}

fn write(path: &PathBuf, bytes: &[u8]) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, bytes).unwrap();
}

#[test]
fn multi_mount_reads_and_case_insensitive_lookup() {
    let temp = TempRoot::new();
    let game = temp.package("game");
    let data = temp.package("data");
    write(&game.join("Assets/Config.bin"), b"game");
    write(&data.join("Tables/Numbers.bin"), &[1, 2, 3]);
    let vfs = PackageVfs::new(vec![mount('D', game), mount('t', data)]).unwrap();

    assert_eq!(vfs.read_file(r"D:\assets\config.bin").unwrap(), b"game");
    assert_eq!(vfs.read_file(r"d:/ASSETS/CONFIG.BIN").unwrap(), b"game");
    assert_eq!(vfs.read_file(r"T:\tables\numbers.bin").unwrap(), [1, 2, 3]);
    assert_eq!(
        vfs.read_file(r"X:\tables\numbers.bin").unwrap_err(),
        VfsError::DriveNotMounted
    );
}

#[test]
fn traversal_drive_relative_and_host_absolute_paths_are_rejected() {
    let temp = TempRoot::new();
    let root = temp.package("game");
    write(&root.join("ok.txt"), b"ok");
    let vfs = PackageVfs::new(vec![mount('D', root)]).unwrap();
    for path in [
        "",
        "D:",
        "D:ok.txt",
        r"D:\..\outside",
        r"D:\a\..\ok.txt",
        r"D:\.\ok.txt",
        r"\D:\ok.txt",
        "/tmp/passwd",
        "1:\\ok.txt",
    ] {
        assert_eq!(
            vfs.read_file(path).unwrap_err(),
            VfsError::InvalidPath,
            "{path}"
        );
    }
    assert_eq!(
        vfs.read_file("D:\u{1}bad").unwrap_err(),
        VfsError::InvalidPath
    );
}

#[test]
fn missing_targets_directories_duplicates_and_size_bounds_are_explicit() {
    let temp = TempRoot::new();
    let root = temp.package("game");
    write(&root.join("ok.txt"), b"ok");
    std::fs::create_dir(root.join("directory")).unwrap();
    let vfs = PackageVfs::new(vec![mount('D', root.clone())]).unwrap();
    assert_eq!(
        vfs.read_file(r"D:\missing").unwrap_err(),
        VfsError::NotFound
    );
    assert_eq!(
        vfs.open_file(r"D:\directory").err().unwrap(),
        VfsError::NotFile
    );

    let large = root.join("large.bin");
    let file = std::fs::File::create(&large).unwrap();
    file.set_len(64 * 1024 * 1024 + 1).unwrap();
    assert_eq!(
        vfs.open_file(r"D:\large.bin").err().unwrap(),
        VfsError::FileTooLarge
    );

    assert!(matches!(
        PackageVfs::new(vec![mount('D', root.clone()), mount('d', root)]),
        Err(VfsError::InvalidMount(_))
    ));
}

#[cfg(unix)]
#[test]
fn symlinked_mounts_and_components_are_rejected() {
    let temp = TempRoot::new();
    let real = temp.package("real");
    let outside = temp.package("outside");
    write(&real.join("ok.txt"), b"ok");
    write(&outside.join("secret.txt"), b"secret");
    std::os::unix::fs::symlink(outside.join("secret.txt"), real.join("link.txt")).unwrap();
    std::os::unix::fs::symlink(&outside, real.join("linkdir")).unwrap();
    let vfs = PackageVfs::new(vec![mount('D', real.clone())]).unwrap();
    assert_eq!(
        vfs.read_file(r"D:\link.txt").unwrap_err(),
        VfsError::InvalidPath
    );
    assert_eq!(
        vfs.read_file(r"D:\linkdir\secret.txt").unwrap_err(),
        VfsError::InvalidPath
    );

    let alias = temp.0.join("mount-alias");
    std::os::unix::fs::symlink(&real, &alias).unwrap();
    assert!(matches!(
        PackageVfs::new(vec![mount('D', alias)]),
        Err(VfsError::InvalidMount(_)) | Err(VfsError::InvalidPath)
    ));
}

#[test]
fn lifecycle_handle_bound_and_close_expiry() {
    let temp = TempRoot::new();
    let root = temp.package("game");
    write(&root.join("ok.txt"), b"ok");
    let vfs = PackageVfs::new(vec![mount('D', root)]).unwrap();
    let first = vfs.open_file(r"D:\ok.txt").unwrap();
    let mut handles = Vec::new();
    for _ in 1..MAX_FILE_HANDLES {
        handles.push(vfs.open_file(r"D:\ok.txt").unwrap());
    }
    assert_eq!(
        vfs.open_file(r"D:\ok.txt").err().unwrap(),
        VfsError::TooManyHandles
    );
    drop(handles);
    assert!(vfs.open_file(r"D:\ok.txt").is_ok());
    first.close();
    assert_eq!(first.size().unwrap_err(), VfsError::HandleExpired);

    let live = vfs.open_file(r"D:\ok.txt").unwrap();
    vfs.close();
    assert_eq!(live.read_all().unwrap_err(), VfsError::HandleExpired);
    assert_eq!(
        vfs.read_file(r"D:\ok.txt").unwrap_err(),
        VfsError::HandleExpired
    );
}

#[test]
fn concurrent_reads_and_opens_are_race_free() {
    let temp = TempRoot::new();
    let root = temp.package("game");
    write(&root.join("ok.txt"), b"shared");
    let vfs = Arc::new(PackageVfs::new(vec![mount('D', root)]).unwrap());
    let file = Arc::new(vfs.open_file(r"D:\ok.txt").unwrap());
    let mut threads = Vec::new();
    for _ in 0..4 {
        let vfs = Arc::clone(&vfs);
        let file = Arc::clone(&file);
        threads.push(std::thread::spawn(move || {
            for _ in 0..20 {
                assert_eq!(file.read_all().unwrap(), b"shared");
                let independent = vfs.open_file(r"D:\OK.TXT").unwrap();
                assert_eq!(independent.size().unwrap(), 6);
            }
        }));
    }
    for thread in threads {
        thread.join().unwrap();
    }
}

#[test]
fn ten_thousand_open_close_cycles_leave_handle_table_reusable() {
    let temp = TempRoot::new();
    let root = temp.package("game");
    write(&root.join("ok.txt"), b"ok");
    let vfs = PackageVfs::new(vec![mount('D', root)]).unwrap();
    for _ in 0..10_000 {
        let file = vfs.open_file(r"D:\ok.txt").unwrap();
        assert_eq!(file.size().unwrap(), 2);
    }
    assert_eq!(vfs.read_file(r"D:\ok.txt").unwrap(), b"ok");
}
