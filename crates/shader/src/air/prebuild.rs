// SPDX-License-Identifier: GPL-3.0-or-later
//! Prebuild compute programs in bounded windows from caller-validated package
//! spans. Discovery of guest container boundaries belongs to the loader.
use super::{Architecture, Error, Kernel, Target};
use std::cmp::Reverse;
use std::collections::BTreeMap;
use std::io::{self, Read, Seek, SeekFrom};
use std::sync::atomic::{AtomicUsize, Ordering};

const WINDOW: u64 = 1 << 20;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Program {
    pub offset: u64,
    pub length: usize,
    pub early: bool,
}

#[derive(Debug)]
pub enum Failure {
    InvalidSpan(Program),
    Read(io::Error),
    Target(Error),
    Worker(io::Error),
    WorkerPanicked,
}

/// Prebuild distinct cache misses. The owner decides where to persist each
/// result. `cached` must only accept validated artifacts. Worker completion
/// order is independent of delivery order. A shader refusal is delivered to
/// `receive` and does not cancel unrelated work. I/O errors stop the stream.
pub fn run(
    source: &mut (impl Read + Seek),
    arch: Architecture,
    target: Target,
    spans: &[Program],
    mut cached: impl FnMut(&[u8; 32]) -> bool,
    mut receive: impl FnMut(Program, Result<Kernel, Error>),
) -> Result<(), Failure> {
    // Reject before issuing reads, even if every requested entry is cached.
    target.cache_key(arch, &[]).map_err(Failure::Target)?;
    let mut spans = spans.to_vec();
    for &span in &spans {
        if span.length == 0
            || span.length > crate::MAX_CODE_BYTES
            || !span.length.is_multiple_of(4)
            || span.offset.checked_add(span.length as u64).is_none()
        {
            return Err(Failure::InvalidSpan(span));
        }
    }
    // Prioritise early bindings globally, then read monotonically within each
    // tier. A boundary-straddling program starts a new window if needed.
    spans.sort_unstable_by_key(|p| (!p.early, p.offset, p.length));
    let mut seen = BTreeMap::new();
    let mut pending = spans.as_slice();
    let mut data = Vec::new();
    while let Some(first) = pending.first() {
        let base = first.offset;
        let count = pending
            .iter()
            .take_while(|p| p.early == first.early && p.offset - base + p.length as u64 <= WINDOW)
            .count();
        let (window, rest) = pending.split_at(count);
        pending = rest;
        let range = |p: &Program| {
            let start = (p.offset - base) as usize;
            start..start + p.length
        };
        let end = window
            .iter()
            .map(|p| range(p).end)
            .max()
            .unwrap_or_default();
        data.resize(end, 0);
        source.seek(SeekFrom::Start(base)).map_err(Failure::Read)?;
        source.read_exact(&mut data).map_err(Failure::Read)?;
        let mut jobs = Vec::new();
        for &p in window {
            let bytes = &data[range(&p)];
            let key = target.cache_key(arch, bytes).map_err(Failure::Target)?;
            // Sorted offsets make the first occurrence the deterministic
            // representative even for duplicate programs in later windows.
            if let std::collections::btree_map::Entry::Vacant(entry) = seen.entry(key) {
                entry.insert(p.offset);
                if !cached(&key) {
                    jobs.push((p, bytes));
                }
            }
        }
        jobs.sort_unstable_by_key(|(p, _)| (Reverse(p.length), p.offset));
        // Limit the number of live reference texts and AIR libraries as well
        // as the size of the input window.
        for batch in jobs.chunks(16) {
            let next = AtomicUsize::new(0);
            let mut results = std::thread::scope(|scope| {
                let mut workers = Vec::new();
                for _ in 0..batch.len().min(4) {
                    workers.push(
                        std::thread::Builder::new()
                            .spawn_scoped(scope, || {
                                let mut local = Vec::new();
                                loop {
                                    let i = next.fetch_add(1, Ordering::Relaxed);
                                    let Some((_, bytes)) = batch.get(i) else {
                                        break;
                                    };
                                    local.push((i, target.compile(arch, bytes)));
                                }
                                local
                            })
                            .map_err(Failure::Worker)?,
                    );
                }
                let mut results = Vec::new();
                for worker in workers {
                    results.extend(worker.join().map_err(|_| Failure::WorkerPanicked)?);
                }
                Ok::<_, Failure>(results)
            })?;
            results.sort_unstable_by_key(|(i, _)| *i);
            for (i, result) in results {
                receive(batch[i].0, result);
            }
        }
    }
    Ok(())
}
