// SPDX-License-Identifier: GPL-3.0-or-later

//! A usage hint never supplies shader code or authorizes a pipeline. A stale
//! or colliding hint can only move compilation of a validated descriptor earlier.

use std::collections::HashSet;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use xenora_frame::PipelineDesc;

const MAX_HINTS: usize = 4096;
const HEADER: &[u8] = b"XFRM0001";

fn hint(desc: PipelineDesc) -> u64 {
    // Debug spelling may change with a new build. A miss is always safe.
    crate::archive::fnv1a_64(&[format!("{desc:?}").as_bytes()])
}

pub(super) struct History {
    path: PathBuf,
    previous: HashSet<u64>,
    used: HashSet<PipelineDesc>,
}

impl History {
    pub(super) fn load(path: PathBuf) -> io::Result<Self> {
        let previous = match File::open(&path) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => HashSet::new(),
            Err(error) => return Err(error),
            Ok(file) => {
                let mut data = Vec::new();
                let limit = HEADER.len() + MAX_HINTS * 8;
                file.take(limit as u64 + 1).read_to_end(&mut data)?;
                if data.len() > limit || !data.starts_with(HEADER) || !data.len().is_multiple_of(8)
                {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "invalid frame pipeline history",
                    ));
                }
                data[HEADER.len()..]
                    .as_chunks::<8>()
                    .0
                    .iter()
                    .copied()
                    .map(u64::from_le_bytes)
                    .collect()
            }
        };
        Ok(Self {
            path,
            previous,
            used: HashSet::new(),
        })
    }

    pub(super) fn should_prepare(&self, desc: PipelineDesc) -> bool {
        !self.previous.is_empty() && self.previous.contains(&hint(desc))
    }

    pub(super) fn record(&mut self, desc: PipelineDesc) {
        if self.used.len() < MAX_HINTS {
            self.used.insert(desc);
        }
    }

    fn save(&self) -> io::Result<()> {
        static SEQUENCE: AtomicU64 = AtomicU64::new(0);
        let mut hashes: Vec<_> = self.used.iter().copied().map(hint).collect();
        hashes.sort_unstable();
        let mut data = HEADER.to_vec();
        for hash in hashes {
            data.extend_from_slice(&hash.to_le_bytes());
        }
        let serial = SEQUENCE.fetch_add(1, Ordering::Relaxed);
        let temp = self
            .path
            .with_extension(format!("{}.{}.tmp", std::process::id(), serial));
        let mut file = File::create_new(&temp)?;
        let result = file
            .write_all(&data)
            .and_then(|()| fs::rename(&temp, &self.path));
        if result.is_err() {
            let _ = fs::remove_file(temp);
        }
        result
    }
}

impl Drop for History {
    fn drop(&mut self) {
        if !self.used.is_empty()
            && let Err(error) = self.save()
        {
            eprintln!("frame pipeline history write failed: {error}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use xenora_frame::{Format, Program};

    #[test]
    fn usage_survives_restart_and_rejects_truncated_history() {
        let dir = std::env::temp_dir().join(format!("xenora-frame-history-{}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        let path = dir.join("used.bin");
        let desc = PipelineDesc::color(Program::Color, Format::Rgba8Unorm);
        let other = PipelineDesc::color(Program::Textured, Format::Rgba8Unorm);
        let mut first = History::load(path.clone()).unwrap();
        assert!(!first.should_prepare(desc));
        first.record(desc);
        first.record(desc);
        drop(first);
        assert_eq!(fs::metadata(&path).unwrap().len(), 16);
        let next = History::load(path.clone()).unwrap();
        assert!(next.should_prepare(desc));
        assert!(!next.should_prepare(other));
        drop(next);
        fs::write(&path, b"XFRM0001x").unwrap();
        assert!(History::load(path.clone()).is_err());
        fs::remove_file(path).unwrap();
        fs::remove_dir(dir).unwrap();
    }
}
