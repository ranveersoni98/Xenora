// SPDX-License-Identifier: GPL-3.0-or-later

//! Atomic file replacement: write a sibling temporary file, `fsync` it, rename
//! it over the target, then `fsync` the directory.
//!
//! A reader that takes no lock always sees either the previous complete file or
//! the new complete file, never a partial one. When the target already holds
//! exactly the requested bytes, the temporary write, `fsync` and rename are
//! skipped: nothing changes, so the guarantee holds trivially and unchanged
//! documents cost no disk writes.

use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime};

use crate::paths::O_NOFOLLOW;

static SEQUENCE: AtomicU64 = AtomicU64::new(0);
static SKIPPED_WRITES: AtomicU64 = AtomicU64::new(0);

/// How many writes this process has skipped because the target already held
/// the requested bytes.
pub fn skipped_writes() -> u64 {
    SKIPPED_WRITES.load(Ordering::Relaxed)
}

/// A leftover temporary sibling must be at least this old before cleanup may
/// remove it, so a concurrent writer's in-flight file is never deleted.
pub const STALE_TEMPORARY_AGE: Duration = Duration::from_secs(300);

/// Replace `path` with `bytes`, creating it with mode 0600 if absent.
pub fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    write_atomic_with(path, bytes, 0o600, |_| Ok(())).map(|_| ())
}

/// `true` when `path` already holds exactly `bytes`.
///
/// The read is bounded by the incoming document: one byte past it is enough to
/// prove the file differs, so an oversized file is never read whole. Any error
/// (missing file, symlink, permissions) means "not current" and falls through
/// to the normal write, which reports the real error.
fn already_current(path: &Path, bytes: &[u8]) -> bool {
    let Ok(file) = crate::paths::open_private_read(path) else {
        return false;
    };
    let Ok(metadata) = file.metadata() else {
        return false;
    };
    if metadata.len() != u64::try_from(bytes.len()).unwrap_or(u64::MAX) {
        return false;
    }
    let limit = u64::try_from(bytes.len())
        .unwrap_or(u64::MAX)
        .saturating_add(1);
    let mut existing = Vec::with_capacity(bytes.len());
    if file.take(limit).read_to_end(&mut existing).is_err() {
        return false;
    }
    existing == bytes
}

/// [`write_atomic`] with an injection point before the rename, for tests.
///
/// Returns whether the target was replaced; `false` means the content was
/// already current and the write was skipped.
fn write_atomic_with(
    path: &Path,
    bytes: &[u8],
    mode: u32,
    before_rename: impl FnOnce(&Path) -> io::Result<()>,
) -> io::Result<bool> {
    if already_current(path, bytes) {
        SKIPPED_WRITES.fetch_add(1, Ordering::Relaxed);
        return Ok(false);
    }
    let parent = parent_directory(path);
    let name = path
        .file_name()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "path has no file name"))?;
    let sequence = SEQUENCE.fetch_add(1, Ordering::Relaxed);
    let mut temporary_name = OsString::from(".");
    temporary_name.push(name);
    temporary_name.push(format!(".{}.{}.tmp", std::process::id(), sequence));
    let temporary = parent.join(temporary_name);

    let result = write_temporary(&temporary, bytes, mode)
        .and_then(|()| before_rename(&temporary))
        .and_then(|()| fs::rename(&temporary, path))
        .and_then(|()| sync_directory(parent));
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    result.map(|()| true)
}

/// The directory to create the temporary in and `fsync` after the rename.
///
/// `Path::parent` returns `Some("")` for a bare file name, and opening the
/// empty path for a directory sync fails after the rename already succeeded.
fn parent_directory(path: &Path) -> &Path {
    match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    }
}

fn write_temporary(path: &Path, bytes: &[u8], mode: u32) -> io::Result<()> {
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(mode)
        .custom_flags(O_NOFOLLOW)
        .open(path)?;
    file.write_all(bytes)?;
    file.sync_all()
}

fn sync_directory(path: &Path) -> io::Result<()> {
    File::open(path)?.sync_all()
}

/// Best-effort removal of leftover temporary siblings from a crashed writer.
///
/// Only files matching the exact generated shape and older than
/// [`STALE_TEMPORARY_AGE`] are touched, so a concurrent writer's temporary is
/// never removed between its write and its rename.
pub fn clean_stale_temporaries(directory: &Path, target_name: &str) -> io::Result<usize> {
    clean_stale_temporaries_before(directory, target_name, SystemTime::now())
}

fn clean_stale_temporaries_before(
    directory: &Path,
    target_name: &str,
    now: SystemTime,
) -> io::Result<usize> {
    let mut removed = 0;
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if !is_temporary_name(name, target_name) {
            continue;
        }
        let Ok(modified) = entry.metadata().and_then(|metadata| metadata.modified()) else {
            continue;
        };
        let Ok(age) = now.duration_since(modified) else {
            continue;
        };
        if age < STALE_TEMPORARY_AGE {
            continue;
        }
        if fs::remove_file(entry.path()).is_ok() {
            removed += 1;
        }
    }
    Ok(removed)
}

/// `.name.pid.sequence.tmp`, the exact shape [`write_atomic_with`] generates.
///
/// A plain prefix/suffix match would also accept a temporary belonging to a
/// different target whose name merely starts with this one.
fn is_temporary_name(name: &str, target_name: &str) -> bool {
    let Some(rest) = name.strip_prefix(&format!(".{target_name}.")) else {
        return false;
    };
    let Some(rest) = rest.strip_suffix(".tmp") else {
        return false;
    };
    let mut parts = rest.split('.');
    let all_digits =
        |text: &str| !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit());
    matches!(
        (parts.next(), parts.next(), parts.next()),
        (Some(pid), Some(sequence), None) if all_digits(pid) && all_digits(sequence)
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    #[test]
    fn replaces_content_completely() {
        let directory = std::env::temp_dir()
            .canonicalize()
            .unwrap()
            .join(format!("xenora-userdata-atomic-{}", std::process::id()));
        let _ = fs::remove_dir_all(&directory);
        fs::create_dir_all(&directory).unwrap();
        let path = directory.join("achievements.json");
        write_atomic(&path, b"{\"a\":1}").unwrap();
        write_atomic(&path, b"{\"b\":2}").unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"{\"b\":2}");
        assert!(fs::read_dir(&directory).unwrap().all(|entry| {
            !entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .ends_with(".tmp")
        }));
        fs::remove_dir_all(&directory).unwrap();
    }

    #[test]
    fn unchanged_content_skips_the_write() {
        use std::os::unix::fs::MetadataExt;

        let directory = std::env::temp_dir().canonicalize().unwrap().join(format!(
            "xenora-userdata-atomic-skip-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&directory);
        fs::create_dir_all(&directory).unwrap();
        let path = directory.join("achievements.json");

        // An absent file is a real write.
        let first = write_atomic_with(&path, b"{\"a\":1}", 0o600, |_| Ok(())).unwrap();
        let inode = fs::metadata(&path).unwrap().ino();

        // The same content again: skipped, so no rename happened (same inode)
        // and no temporary is left behind.
        let before = skipped_writes();
        let second = write_atomic_with(&path, b"{\"a\":1}", 0o600, |_| Ok(())).unwrap();
        assert_eq!([first, second].iter().filter(|wrote| **wrote).count(), 1);
        assert!(skipped_writes() > before);
        assert_eq!(fs::metadata(&path).unwrap().ino(), inode);
        assert!(fs::read_dir(&directory).unwrap().all(|entry| {
            !entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .ends_with(".tmp")
        }));

        // Different content is written even when the length matches, the file
        // is a prefix of the new bytes, or the new document is longer.
        for changed in [&b"{\"a\":2}"[..], &b"{\"a\":1"[..], &b"{\"a\":1} "[..]] {
            assert!(write_atomic_with(&path, changed, 0o600, |_| Ok(())).unwrap());
            assert_eq!(fs::read(&path).unwrap(), changed);
        }
        fs::remove_dir_all(&directory).unwrap();
    }

    #[test]
    fn failure_before_rename_keeps_the_old_file_and_cleans_up() {
        let directory = std::env::temp_dir().canonicalize().unwrap().join(format!(
            "xenora-userdata-atomic-fail-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&directory);
        fs::create_dir_all(&directory).unwrap();
        let path = directory.join("config.json");
        write_atomic(&path, b"{\"old\":true}").unwrap();
        let result = write_atomic_with(&path, b"{\"new\":true}", 0o600, |temporary| {
            // The failure happens after the temporary is complete and before
            // the rename: the target still holds the old document.
            assert_eq!(fs::read(temporary).unwrap(), b"{\"new\":true}");
            assert_eq!(fs::read(&path).unwrap(), b"{\"old\":true}");
            Err(io::Error::other("injected failure"))
        });
        assert!(result.is_err());
        assert_eq!(fs::read(&path).unwrap(), b"{\"old\":true}");
        // Only the surviving target remains: the temporary was removed.
        assert_eq!(fs::read_dir(&directory).unwrap().count(), 1);
        fs::remove_dir_all(&directory).unwrap();
    }

    #[test]
    fn a_bare_file_name_uses_the_current_directory() {
        assert_eq!(parent_directory(Path::new("config.json")), Path::new("."));
        assert_eq!(
            parent_directory(Path::new("/tmp/xenora/config.json")),
            Path::new("/tmp/xenora")
        );
        assert_eq!(parent_directory(Path::new("/config.json")), Path::new("/"));
    }

    #[test]
    fn stale_temporary_cleanup_spares_a_live_writer() {
        let directory = std::env::temp_dir().canonicalize().unwrap().join(format!(
            "xenora-userdata-atomic-stale-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&directory);
        fs::create_dir_all(&directory).unwrap();
        let target = directory.join("achievements.json");
        write_atomic(&target, b"{}").unwrap();
        let temporary = directory.join(".achievements.json.12345.0.tmp");
        fs::write(&temporary, b"partial").unwrap();
        // A different target whose name shares this prefix is not ours.
        let other = directory.join(".achievements.json.backup.12345.0.tmp");
        fs::write(&other, b"partial").unwrap();

        // Fresh enough to belong to a writer that may still rename it.
        assert_eq!(
            clean_stale_temporaries(&directory, "achievements.json").unwrap(),
            0
        );
        assert!(temporary.exists());

        // The same file, seen after the staleness window, is a crash leftover.
        let later = SystemTime::now() + STALE_TEMPORARY_AGE + Duration::from_secs(1);
        assert_eq!(
            clean_stale_temporaries_before(&directory, "achievements.json", later).unwrap(),
            1
        );
        assert!(!temporary.exists());
        assert!(other.exists());
        assert!(target.exists());
        fs::remove_dir_all(&directory).unwrap();
    }

    #[test]
    fn a_reader_never_observes_a_partial_file() {
        let directory = std::env::temp_dir().canonicalize().unwrap().join(format!(
            "xenora-userdata-atomic-reader-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&directory);
        fs::create_dir_all(&directory).unwrap();
        let path = directory.join("achievements.json");
        let first = crate::json::to_document(&crate::json::Value::object([(
            "writer",
            crate::json::Value::from_i64(1),
        )]));
        let second = crate::json::to_document(&crate::json::Value::object([(
            "writer",
            crate::json::Value::from_i64(2),
        )]));
        write_atomic(&path, first.as_bytes()).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let writer_stop = Arc::clone(&stop);
        let writer_path = path.clone();
        let writer = std::thread::spawn(move || {
            let mut flip = false;
            while !writer_stop.load(Ordering::Relaxed) {
                let document = if flip { &first } else { &second };
                write_atomic(&writer_path, document.as_bytes()).unwrap();
                flip = !flip;
            }
        });
        for _ in 0..2_000 {
            let bytes = fs::read(&path).unwrap();
            let text = std::str::from_utf8(&bytes).unwrap();
            crate::json::parse_strict(text, crate::json::MAX_CONFIG_BYTES).unwrap();
        }
        stop.store(true, Ordering::Relaxed);
        writer.join().unwrap();
        fs::remove_dir_all(&directory).unwrap();
    }
}
