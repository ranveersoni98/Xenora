// SPDX-License-Identifier: GPL-3.0-or-later

//! Guards the overlay needs once untrusted callers can write through it: the
//! reserved marker namespace, root disjointness, symlinked roots and marker
//! growth. Expectations come from the crate's documented guarantees: writes
//! and deletes never touch a package mount, deletes shadow package files, and
//! symlinked roots are refused.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use xenora_package_vfs::{PackageMount, PackageVfs, UserOverlayVfs, VfsError};

static SEQUENCE: AtomicU64 = AtomicU64::new(0);

struct TempRoot(PathBuf);

impl TempRoot {
    fn new() -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "xenora-overlay-guard-{}-{nanos}-{}",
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

fn entries(directory: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(directory)
        .map(|entries| {
            entries
                .map(|entry| entry.unwrap().file_name().into_string().unwrap())
                .collect()
        })
        .unwrap_or_default();
    names.sort();
    names
}

#[test]
fn reserved_names_are_refused_whatever_their_letter_case() {
    let temp = TempRoot::new();
    let package = temp.dir("package");
    std::fs::write(package.join("config.bin"), b"package").unwrap();
    let vfs = UserOverlayVfs::new(mount(&package), temp.dir("overlay")).unwrap();

    for path in [
        r"D:\.XNWHITEOUT-config.bin",
        r"D:\.XnWhiteout-other",
        r"D:\.XNWRITE-1-0.TMP",
    ] {
        assert_eq!(
            vfs.write_file(path, b"x").unwrap_err(),
            VfsError::InvalidPath,
            "{path}"
        );
    }
    // A differently cased marker name must never stand in for the real
    // marker on a case-insensitive host volume.
    vfs.delete_file(r"D:\config.bin").unwrap();
    assert_eq!(
        vfs.read_file(r"D:\config.bin").unwrap_err(),
        VfsError::NotFound
    );
}

#[test]
fn an_overlay_overlapping_a_package_is_refused_without_creating_anything() {
    let temp = TempRoot::new();
    let package = temp.dir("tree/package");
    std::fs::write(package.join("asset.bin"), b"asset").unwrap();
    let before = entries(&package);

    for overlay in [
        package.clone(),
        package.join("user"),
        package.join("nested/deeper/user"),
        // The package would live inside this overlay.
        temp.0.join("tree"),
    ] {
        assert!(
            matches!(
                UserOverlayVfs::new(mount(&package), &overlay).map(|_| ()),
                Err(VfsError::InvalidMount(_))
            ),
            "{}",
            overlay.display()
        );
        assert_eq!(entries(&package), before, "{}", overlay.display());
    }

    // An alias leading into the package is the same directory.
    let alias = temp.0.join("alias");
    std::os::unix::fs::symlink(&package, &alias).unwrap();
    assert!(matches!(
        UserOverlayVfs::new(mount(&package), alias.join("user")).map(|_| ()),
        Err(VfsError::InvalidMount(_))
    ));
    assert_eq!(entries(&package), before);

    // A parent component behind a directory that does not exist yet cannot be
    // used to create entries inside the package first.
    assert!(
        UserOverlayVfs::new(mount(&package), package.join("new/../../outside"))
            .map(|_| ())
            .is_err()
    );
    assert_eq!(entries(&package), before);

    // A disjoint sibling is accepted.
    UserOverlayVfs::new(mount(&package), temp.0.join("tree/user")).unwrap();
}

#[test]
fn a_trailing_separator_does_not_admit_a_symlinked_root() {
    let temp = TempRoot::new();
    let package = temp.dir("package");
    let overlay = temp.dir("overlay");
    let package_alias = temp.0.join("package-alias");
    let overlay_alias = temp.0.join("overlay-alias");
    std::os::unix::fs::symlink(&package, &package_alias).unwrap();
    std::os::unix::fs::symlink(&overlay, &overlay_alias).unwrap();

    for suffix in ["", "/", "/."] {
        let aliased = PathBuf::from(format!("{}{suffix}", package_alias.display()));
        assert_eq!(
            PackageVfs::new(mount(&aliased)).map(|_| ()).unwrap_err(),
            VfsError::InvalidPath,
            "package {}",
            aliased.display()
        );
        let aliased = PathBuf::from(format!("{}{suffix}", overlay_alias.display()));
        assert_eq!(
            UserOverlayVfs::new(mount(&package), &aliased)
                .map(|_| ())
                .unwrap_err(),
            VfsError::InvalidPath,
            "overlay {}",
            aliased.display()
        );
    }
}

#[test]
fn deleting_files_the_package_does_not_hold_leaves_no_marker_behind() {
    let temp = TempRoot::new();
    let package = temp.dir("package");
    let overlay = temp.dir("overlay");
    let vfs = UserOverlayVfs::new(mount(&package), &overlay).unwrap();

    for index in 0..8 {
        let path = format!(r"D:\scratch-{index}.tmp");
        vfs.write_file(&path, b"x").unwrap();
        vfs.delete_file(&path).unwrap();
    }
    assert_eq!(entries(&overlay.join("D")), Vec::<String>::new());
}
