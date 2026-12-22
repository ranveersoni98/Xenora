// SPDX-License-Identifier: GPL-3.0-or-later

//! Atomic file replacement: write a sibling temporary file, `fsync` it, rename
//! it over the target, then `fsync` the directory.
//!
//! A reader that takes no lock always sees either the previous complete file or
//! the new complete file, never a partial one.

use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::paths::O_NOFOLLOW;

static SEQUENCE: AtomicU64 = AtomicU64::new(0);

/// Replace `path` with `bytes`, creating it with mode 0600 if absent.
pub fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    write_atomic_with(path, bytes, 0o600, |_| Ok(()))
}

/// [`write_atomic`] with an injection point before the rename, for tests.
fn write_atomic_with(
    path: &Path,
    bytes: &[u8],
    mode: u32,
    before_rename: impl FnOnce(&Path) -> io::Result<()>,
) -> io::Result<()> {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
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
    result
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

/// Best-effort removal of leftover temporary siblings older than this
/// process's own writes. Only files matching the exact generated shape are
/// touched.
pub fn clean_stale_temporaries(directory: &Path, target_name: &str) -> io::Result<usize> {
    let prefix = format!(".{target_name}.");
    let mut removed = 0;
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if name.starts_with(&prefix)
            && name.ends_with(".tmp")
            && fs::remove_file(entry.path()).is_ok()
        {
            removed += 1;
        }
    }
    Ok(removed)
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
    fn failure_before_rename_keeps_the_old_file_and_cleans_up() {
        let directory = std::env::temp_dir().canonicalize().unwrap().join(format!(
            "xenora-userdata-atomic-fail-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&directory);
        fs::create_dir_all(&directory).unwrap();
        let path = directory.join("config.json");
        write_atomic(&path, b"{\"old\":true}").unwrap();
        let result = write_atomic_with(&path, b"{\"new\":true}", 0o600, |_| {
            Err(io::Error::other("injected failure"))
        });
        assert!(result.is_err());
        assert_eq!(fs::read(&path).unwrap(), b"{\"old\":true}");
        assert_eq!(fs::read_dir(&directory).unwrap().count(), 1);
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
