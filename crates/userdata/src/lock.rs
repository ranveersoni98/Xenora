// SPDX-License-Identifier: GPL-3.0-or-later

//! Advisory exclusive locks with bounded retry.
//!
//! `flock`-style locks are advisory: every writer in this workspace takes the
//! same lock file, readers rely on atomic rename instead. The lock is never
//! held while parsing a large guest body or showing a notification.

use std::fs::{File, TryLockError};
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::paths::open_private_rw;

/// How long a writer waits for a peer process before giving up.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(2);
const RETRY_INTERVAL: Duration = Duration::from_millis(10);

/// An exclusive lock held for as long as this guard lives.
#[derive(Debug)]
pub struct FileLock {
    file: File,
    path: PathBuf,
}

impl FileLock {
    /// Acquire the lock, retrying every 10 ms for at most `timeout`.
    pub fn acquire(path: &Path, timeout: Duration) -> io::Result<Self> {
        let deadline = Instant::now() + timeout;
        loop {
            match Self::try_acquire(path)? {
                Some(lock) => return Ok(lock),
                None if Instant::now() >= deadline => {
                    return Err(io::Error::new(
                        io::ErrorKind::WouldBlock,
                        format!("timed out waiting for lock {}", path.display()),
                    ));
                }
                None => std::thread::sleep(RETRY_INTERVAL),
            }
        }
    }

    /// One non-blocking attempt.
    pub fn try_acquire(path: &Path) -> io::Result<Option<Self>> {
        let file = open_private_rw(path)?;
        match file.try_lock() {
            Ok(()) => Ok(Some(Self {
                file,
                path: path.to_path_buf(),
            })),
            Err(TryLockError::WouldBlock) => Ok(None),
            Err(TryLockError::Error(error)) => Err(error),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The underlying handle. It stays locked until dropped.
    pub fn file(&self) -> &File {
        &self.file
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::io::{Read, Seek, SeekFrom, Write};
    use std::sync::Arc;

    fn temp_dir(tag: &str) -> PathBuf {
        let path = std::env::temp_dir()
            .canonicalize()
            .unwrap()
            .join(format!("xenora-userdata-lock-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).unwrap();
        path
    }

    #[test]
    fn a_second_attempt_blocks_until_the_first_is_dropped() {
        let directory = temp_dir("basic");
        let path = directory.join("achievements.lock");
        let held = FileLock::acquire(&path, DEFAULT_TIMEOUT).unwrap();
        assert!(FileLock::try_acquire(&path).unwrap().is_none());
        drop(held);
        assert!(FileLock::try_acquire(&path).unwrap().is_some());
        fs::remove_dir_all(&directory).unwrap();
    }

    #[test]
    fn a_short_timeout_reports_would_block() {
        let directory = temp_dir("timeout");
        let path = directory.join("config.lock");
        let _held = FileLock::acquire(&path, DEFAULT_TIMEOUT).unwrap();
        let error = FileLock::acquire(&path, Duration::from_millis(30)).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::WouldBlock);
        fs::remove_dir_all(&directory).unwrap();
    }

    #[test]
    fn concurrent_writers_lose_no_increment() {
        let directory = temp_dir("increment");
        let lock_path = directory.join("achievements.lock");
        let counter_path = directory.join("counter");
        fs::write(&counter_path, b"0").unwrap();
        let mut workers = Vec::new();
        for _ in 0..2 {
            let lock_path = lock_path.clone();
            let counter_path = counter_path.clone();
            workers.push(std::thread::spawn(move || {
                for _ in 0..100 {
                    let _guard = FileLock::acquire(&lock_path, DEFAULT_TIMEOUT).unwrap();
                    let mut file = fs::OpenOptions::new()
                        .read(true)
                        .write(true)
                        .open(&counter_path)
                        .unwrap();
                    let mut text = String::new();
                    file.read_to_string(&mut text).unwrap();
                    let value: u64 = text.parse().unwrap();
                    file.seek(SeekFrom::Start(0)).unwrap();
                    file.set_len(0).unwrap();
                    file.write_all((value + 1).to_string().as_bytes()).unwrap();
                    file.sync_all().unwrap();
                }
            }));
        }
        for worker in workers {
            worker.join().unwrap();
        }
        assert_eq!(fs::read_to_string(&counter_path).unwrap(), "200");
        fs::remove_dir_all(&directory).unwrap();
    }

    #[test]
    fn lock_guard_is_send_when_shared_behind_arc() {
        fn assert_send<T: Send>() {}
        assert_send::<Arc<FileLock>>();
    }
}
