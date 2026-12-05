// SPDX-License-Identifier: GPL-3.0-or-later

//! The metadata, listing and directory-creation view a guest file layer needs
//! over both layers. Expectations follow the documented merge rules: an overlay
//! file replaces the package file of the same case-folded name, a whiteout
//! hides it, directories merge, and nothing is ever written to a package.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use xenora_package_vfs::{
    DirectoryEntry, MAX_OVERLAY_DIRECTORIES, PackageMount, PackageVfs, UserOverlayVfs, VfsError,
};

static SEQUENCE: AtomicU64 = AtomicU64::new(0);

struct TempRoot(PathBuf);

impl TempRoot {
    fn new() -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "xenora-merged-view-{}-{nanos}-{}",
            std::process::id(),
            SEQUENCE.fetch_add(1, Ordering::SeqCst)
        ));
        std::fs::create_dir_all(&path).unwrap();
        Self(path)
    }

    fn dir(&self, name: &str) -> PathBuf {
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

fn mount(root: &Path) -> Vec<PackageMount> {
    vec![PackageMount {
        drive: 'D',
        root: root.to_path_buf(),
    }]
}

fn package(temp: &TempRoot) -> PathBuf {
    let package = temp.dir("package");
    std::fs::write(package.join("a.bin"), b"a").unwrap();
    std::fs::write(package.join("b.bin"), b"bb").unwrap();
    std::fs::create_dir(package.join("Dir")).unwrap();
    std::fs::write(package.join("Dir/Inner.bin"), b"inner").unwrap();
    package
}

fn summary(listing: &[DirectoryEntry]) -> Vec<(&str, bool, u64)> {
    listing
        .iter()
        .map(|entry| (entry.name.as_str(), entry.is_directory, entry.len))
        .collect()
}

#[test]
fn metadata_reports_the_stored_case_and_the_winning_layer() {
    let temp = TempRoot::new();
    let package = package(&temp);
    let vfs = UserOverlayVfs::new(mount(&package), temp.dir("overlay")).unwrap();

    let found = vfs.metadata(r"d:\DIR\INNER.BIN").unwrap();
    assert_eq!(found.components, ["Dir", "Inner.bin"]);
    assert_eq!((found.is_directory, found.len), (false, 5));
    assert!(!found.from_overlay);

    let root = vfs.metadata(r"D:\").unwrap();
    assert!(root.components.is_empty());
    assert!(root.is_directory);

    vfs.write_file(r"D:\Dir\Inner.bin", b"new").unwrap();
    let replaced = vfs.metadata(r"D:\dir\inner.bin").unwrap();
    assert_eq!((replaced.len, replaced.from_overlay), (3, true));
    let directory = vfs.metadata(r"D:\dir").unwrap();
    assert_eq!(directory.components, ["Dir"]);
    assert!(!directory.from_overlay);
    assert_eq!(vfs.content_bytes(), 3);

    assert_eq!(vfs.metadata(r"D:\absent").unwrap_err(), VfsError::NotFound);
    assert_eq!(
        std::fs::read(package.join("Dir/Inner.bin")).unwrap(),
        b"inner"
    );
}

#[test]
fn listings_merge_both_layers_once_and_hide_deletions() {
    let temp = TempRoot::new();
    let package = package(&temp);
    let overlay = temp.dir("overlay");
    {
        let vfs = UserOverlayVfs::new(mount(&package), &overlay).unwrap();
        vfs.write_file(r"D:\B.BIN", b"new!!").unwrap();
        vfs.write_file(r"D:\c.bin", b"c").unwrap();
        vfs.write_file(r"D:\Dir\own.bin", b"own").unwrap();
        vfs.delete_file(r"D:\a.bin").unwrap();
    }

    // A second instance sees the same view: nothing here lives only in memory.
    let vfs = UserOverlayVfs::new(mount(&package), &overlay).unwrap();
    assert_eq!(
        summary(&vfs.read_directory(r"D:\").unwrap()),
        [("B.BIN", false, 5), ("c.bin", false, 1), ("Dir", true, 0)]
    );
    assert_eq!(
        summary(&vfs.read_directory(r"D:\DIR").unwrap()),
        [("Inner.bin", false, 5), ("own.bin", false, 3)]
    );
    assert_eq!(
        vfs.read_directory(r"D:\b.bin").unwrap_err(),
        VfsError::NotDirectory
    );
    assert_eq!(
        vfs.read_directory(r"D:\a.bin").unwrap_err(),
        VfsError::NotFound
    );
    // The read-only layer below is unchanged.
    assert_eq!(
        summary(&vfs.package_vfs().read_directory(r"D:\").unwrap()),
        [("a.bin", false, 1), ("b.bin", false, 2), ("Dir", true, 0)]
    );
}

#[test]
fn read_only_listings_leave_out_what_cannot_be_opened() {
    let temp = TempRoot::new();
    let package = package(&temp);
    std::fs::write(package.join(".XnWhiteout-b.bin"), b"").unwrap();
    std::fs::write(temp.0.join("outside"), b"outside").unwrap();
    std::os::unix::fs::symlink(temp.0.join("outside"), package.join("link")).unwrap();
    let vfs = PackageVfs::new(mount(&package)).unwrap();

    assert_eq!(
        summary(&vfs.read_directory(r"D:\").unwrap()),
        [("a.bin", false, 1), ("b.bin", false, 2), ("Dir", true, 0)]
    );
    assert_eq!(vfs.metadata(r"D:\link").unwrap_err(), VfsError::InvalidPath);
    assert_eq!(
        vfs.metadata(r"D:\..\outside").unwrap_err(),
        VfsError::InvalidPath
    );
    vfs.close();
    assert_eq!(
        vfs.read_directory(r"D:\").unwrap_err(),
        VfsError::HandleExpired
    );
}

#[test]
fn directories_are_created_only_under_a_visible_parent_and_a_free_name() {
    let temp = TempRoot::new();
    let package = package(&temp);
    let vfs = UserOverlayVfs::new(mount(&package), temp.dir("overlay")).unwrap();

    vfs.create_directory(r"D:\saves").unwrap();
    assert!(vfs.metadata(r"D:\SAVES").unwrap().is_directory);
    vfs.create_directory(r"D:\saves\slot").unwrap();
    for taken in [r"D:\saves", r"D:\a.bin", r"D:\dir"] {
        assert_eq!(
            vfs.create_directory(taken).unwrap_err(),
            VfsError::AlreadyExists,
            "{taken}"
        );
    }
    for orphan in [r"D:\missing\child", r"D:\a.bin\child"] {
        assert_eq!(
            vfs.create_directory(orphan).unwrap_err(),
            VfsError::NotFound,
            "{orphan}"
        );
    }
    assert_eq!(
        vfs.create_directory(r"D:\saves\.xnwhiteout-x").unwrap_err(),
        VfsError::InvalidPath
    );

    // A deleted package file frees its name for a directory.
    vfs.delete_file(r"D:\a.bin").unwrap();
    vfs.create_directory(r"D:\a.bin").unwrap();
    assert!(vfs.metadata(r"D:\a.bin").unwrap().is_directory);
    assert!(vfs.read_directory(r"D:\a.bin").unwrap().is_empty());
    assert_eq!(std::fs::read(package.join("a.bin")).unwrap(), b"a");
    assert!(!package.join("saves").exists());
}

#[test]
fn the_overlay_directory_bound_is_enforced() {
    let temp = TempRoot::new();
    let package = package(&temp);
    let overlay = temp.dir("overlay");
    // The drive directory itself counts toward the bound.
    for index in 0..MAX_OVERLAY_DIRECTORIES - 1 {
        std::fs::create_dir_all(overlay.join(format!("D/d{index}"))).unwrap();
    }
    let vfs = UserOverlayVfs::new(mount(&package), &overlay).unwrap();
    assert_eq!(
        vfs.create_directory(r"D:\one-more").unwrap_err(),
        VfsError::DirectoryLimit
    );
    assert!(!overlay.join("D/one-more").exists());
}
