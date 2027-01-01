// SPDX-License-Identifier: GPL-3.0-or-later

//! Directory ordering hints for recursive startup streams. Only indices into
//! the current enumeration are persisted; no cached path can open a file.

use sha2::{Digest, Sha256};
use std::fs::{self, DirEntry, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use xenora_loader::output_path::{OutputKind, macos_cache_directory, validate_output_paths};

const LIMIT: usize = 256 * 1024;
const NAME: &str = "asset-order.bin";
const STAGE: &str = "asset-order.tmp";
const VERSION: &[u8] = b"XAO1";

pub(super) struct DirectoryOrder {
    directory: PathBuf,
    previous: Vec<u8>,
    next: Vec<u8>,
    hits: usize,
    misses: usize,
}

impl DirectoryOrder {
    pub(super) fn open(root: &Path) -> Option<Self> {
        let home = std::env::var_os("HOME")?;
        let directory = macos_cache_directory(Path::new(&home)).ok()?;
        Self::load(root, &directory)
            .inspect_err(|e| eprintln!("asset order cache unavailable: {e}"))
            .ok()
    }

    fn load(root: &Path, directory: &Path) -> io::Result<Self> {
        let directory =
            validate_output_paths(directory, &[NAME, STAGE], OutputKind::PersistentCache)?;
        if directory.starts_with(root) {
            return Err(io::Error::other("cache inside asset tree"));
        }
        let mut previous = Vec::new();
        match File::open(directory.join(NAME)) {
            Ok(file) => {
                file.take(LIMIT as u64 + 1).read_to_end(&mut previous)?;
                if previous.len() > LIMIT || !previous.starts_with(VERSION) {
                    previous.clear();
                }
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
        Ok(Self {
            directory,
            previous,
            next: VERSION.to_vec(),
            hits: 0,
            misses: 0,
        })
    }

    // Records follow deterministic traversal order. A changed enumeration
    // can spoil later hits, but never changes which entries are visited.
    fn sort_entries<T, K: Ord + AsRef<std::ffi::OsStr>>(
        &mut self,
        dir: &Path,
        entries: &mut [T],
        key: impl Fn(&T) -> K,
    ) -> bool {
        let n = entries.len();
        if n < 2 {
            return false;
        }
        if n > u16::MAX as usize || self.next.len() + 32 + 2 * n > LIMIT {
            entries.sort_by_cached_key(key);
            return false;
        }
        let names: Vec<_> = entries.iter().map(key).collect();
        let mut digest = Sha256::new();
        for name in std::iter::once(dir.as_os_str()).chain(names.iter().map(AsRef::as_ref)) {
            let bytes = name.as_encoded_bytes();
            digest.update((bytes.len() as u64).to_le_bytes());
            digest.update(bytes);
        }
        let start = self.next.len();
        self.next.extend_from_slice(&digest.finalize());
        let indices = self.next.len();
        let mut order = Vec::with_capacity(n);
        if self.previous.get(start..indices) == Some(&self.next[start..indices])
            && let Some(bytes) = self.previous.get(indices..indices + 2 * n)
        {
            order.extend(
                bytes
                    .chunks_exact(2)
                    .map(|b| u16::from_le_bytes([b[0], b[1]]) as usize),
            );
        }
        // Strict ordering of n live names proves both uniqueness and
        // completeness, even if the entire record was fabricated.
        let hit = order.len() == n
            && order.iter().all(|&i| i < n)
            && order.windows(2).all(|w| names[w[0]] < names[w[1]]);
        if !hit {
            order.clear();
            order.extend(0..n);
            order.sort_unstable_by_key(|&i| &names[i]);
        }
        let mut destination = vec![0; n];
        for (rank, &i) in order.iter().enumerate() {
            self.next.extend_from_slice(&(i as u16).to_le_bytes());
            destination[i] = rank;
        }
        for i in 0..n {
            while destination[i] != i {
                let j = destination[i];
                entries.swap(i, j);
                destination.swap(i, j);
            }
        }
        hit
    }

    pub(super) fn sort(&mut self, dir: &Path, entries: &mut [DirEntry]) {
        if entries.len() < 2 {
            return;
        }
        if self.sort_entries(dir, entries, DirEntry::file_name) {
            self.hits += 1;
        } else {
            self.misses += 1;
        }
    }

    fn save(&self) -> io::Result<()> {
        if self.previous == self.next || self.next == VERSION {
            return Ok(());
        }
        fs::create_dir_all(&self.directory)?;
        let stage = self.directory.join(STAGE);
        let mut file = File::create_new(&stage)?;
        let result = file
            .write_all(&self.next)
            .and_then(|()| fs::rename(&stage, self.directory.join(NAME)));
        if result.is_err() {
            let _ = fs::remove_file(stage);
        }
        result
    }

    pub(super) fn publish(self) {
        if std::env::var_os("XENORA_ASSET_ORDER_TRACE").is_some() {
            eprintln!("[asset-order] reused={} sorted={}", self.hits, self.misses);
        }
        if let Err(e) = self.save() {
            eprintln!("asset order cache write failed: {e}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsString;

    #[test]
    fn warm_directory_reuses_order_but_observes_new_sizes() {
        let base = std::env::temp_dir().join(format!("asset-reuse-{}", std::process::id()));
        let root = base.join("assets");
        fs::create_dir_all(&root).unwrap();
        for name in ["b", "a"] {
            fs::write(root.join(name), [1]).unwrap();
        }
        let run = |expected_len| {
            let mut cache = DirectoryOrder::load(&root, &base).unwrap();
            // Fix enumeration order to isolate the cache from filesystem ordering.
            let mut entries = fs::read_dir(&root)
                .unwrap()
                .collect::<io::Result<Vec<_>>>()
                .unwrap();
            entries.sort_by_key(|entry| std::cmp::Reverse(entry.file_name()));
            cache.sort(&root, &mut entries);
            assert_eq!(entries[0].file_name(), "a");
            assert_eq!(entries[0].metadata().unwrap().len(), expected_len);
            let counts = (cache.hits, cache.misses);
            cache.save().unwrap();
            counts
        };
        assert_eq!(run(1), (0, 1));
        fs::write(root.join("a"), [1, 2, 3]).unwrap();
        assert_eq!(run(3), (1, 0));
        fs::write(root.join("c"), [4]).unwrap();
        assert_eq!(run(3), (0, 1));
        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn persisted_order_requires_current_names_version_and_a_sorted_permutation() {
        let base = std::env::temp_dir().join(format!("asset-order-{}", std::process::id()));
        fs::create_dir(&base).unwrap();
        let root = base.join("assets");
        let run = |dir: &Path, last: &str| {
            let mut cache = DirectoryOrder::load(&root, &base).unwrap();
            let mut names = ["c", "a", last];
            let hit = cache.sort_entries(dir, &mut names, |s| OsString::from(*s));
            assert!(names.is_sorted());
            (cache, hit)
        };
        let (cold, hit) = run(&root, "b");
        assert!(!hit);
        cold.save().unwrap();
        assert!(run(&root, "b").1);
        assert!(!run(&root, "d").1);
        assert!(!run(&base, "b").1);
        for index in [0, VERSION.len() + 32, cold.next.len() - 1] {
            let mut bad = cold.next.clone();
            bad[index] ^= 1;
            fs::write(base.join(NAME), bad).unwrap();
            assert!(!run(&root, "b").1);
        }
        fs::write(base.join(NAME), vec![0; LIMIT + 1]).unwrap();
        assert!(run(&root, "b").0.previous.is_empty());
        fs::remove_dir_all(base).unwrap();
    }
}
