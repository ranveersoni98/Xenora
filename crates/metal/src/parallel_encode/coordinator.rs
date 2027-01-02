// SPDX-License-Identifier: GPL-3.0-or-later
//! Ordered submission for passes whose hazards and residency have been
//! resolved serially. Workers never commit or mutate the coordinator.

use std::thread;

const RING_BYTES: usize = 256 * 1024;
const MIN_PASSES: usize = 4;

/// CPU staging for one pass. Copy staged bytes into command-owned storage
/// before returning; this memory is reused on the next pass.
#[derive(Default)]
pub struct BufferRing(Vec<u8>);

impl BufferRing {
    /// No wrap within a pass: refuse overflow before changing the cursor.
    pub fn stage(&mut self, bytes: &[u8], alignment: usize) -> Option<usize> {
        if !alignment.is_power_of_two() {
            return None;
        }
        let start = self.0.len().checked_next_multiple_of(alignment)?;
        let end = start.checked_add(bytes.len())?;
        if end > RING_BYTES {
            return None;
        }
        self.0.resize(start, 0);
        self.0.extend_from_slice(bytes);
        Some(start)
    }

    pub fn bytes(&self) -> &[u8] {
        &self.0
    }
}

#[derive(Default)]
pub struct EncodeContext {
    pub vertex: BufferRing,
    pub fragment: BufferRing,
}

impl EncodeContext {
    fn reset(&mut self) {
        self.vertex.0.clear();
        self.fragment.0.clear();
    }
}

/// `prepare` establishes resource dependencies in input order. `encode`
/// produces owned, uncommitted work. Joining handles in issue order gates
/// commits even when later workers finish first. An error discards the
/// suffix; earlier commits cannot be rolled back. At most four passes and
/// their resources are outstanding.
pub fn submit_passes<P: Send, C: Send, E: Send>(
    count: usize,
    worker_limit: usize,
    mut prepare: impl FnMut(usize) -> Result<P, E>,
    encode: impl Fn(P, &mut EncodeContext) -> Result<C, E> + Sync,
    mut commit: impl FnMut(C) -> Result<(), E>,
) -> Result<(), E> {
    let width = if count < MIN_PASSES {
        1
    } else {
        worker_limit.clamp(1, 4)
    };
    let mut contexts: Vec<_> = (0..width).map(|_| EncodeContext::default()).collect();
    for first in (0..count).step_by(width) {
        let end = first.saturating_add(width).min(count);
        let passes = (first..end)
            .map(&mut prepare)
            .collect::<Result<Vec<_>, _>>()?;
        for context in &mut contexts {
            context.reset();
        }
        let mut jobs = passes.into_iter().zip(&mut contexts);
        let Some((pass, context)) = jobs.next() else {
            break;
        };
        let encode = &encode;
        thread::scope(|scope| {
            let handles: Vec<_> = jobs
                .map(|(pass, context)| scope.spawn(move || encode(pass, context)))
                .collect();
            commit(encode(pass, context)?)?;
            for handle in handles {
                let result = handle
                    .join()
                    .unwrap_or_else(|panic| std::panic::resume_unwind(panic));
                commit(result?)?;
            }
            Ok(())
        })?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn staging_refuses_wrap_and_invalid_alignment() {
        let mut ring = BufferRing::default();
        assert_eq!(ring.stage(&[3], 1), Some(0));
        assert_eq!(ring.stage(&[4], 4), Some(4));
        assert_eq!(ring.stage(&[5], 3), None);
        assert_eq!(ring.stage(&[6], RING_BYTES), None);
        assert_eq!(ring.bytes(), &[3, 0, 0, 0, 4]);
    }

    #[test]
    fn failure_stops_ordered_commits_across_windows() {
        let mut committed = Vec::new();
        let result = submit_passes(
            9,
            4,
            Ok,
            |i, context| {
                assert_eq!(context.vertex.stage(&[1], 1), Some(0));
                if i == 6 { Err(i) } else { Ok(i) }
            },
            |i| {
                committed.push(i);
                Ok(())
            },
        );
        assert_eq!(result, Err(6));
        assert_eq!(committed, [0, 1, 2, 3, 4, 5]);
    }
}
