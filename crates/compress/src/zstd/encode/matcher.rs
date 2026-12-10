// SPDX-License-Identifier: GPL-3.0-or-later
//! LZ77 hash-chain match finder and sequence parser, plus the repeat-offset
//! bookkeeping that turns match distances into RFC 8878 `Offset_Value`s.

pub(super) const MIN_MATCH: usize = 3;
const NONE: u32 = u32::MAX;

/// One Zstandard sequence: `literals` raw bytes, then a copy of `length` bytes
/// from `offset` bytes back. `offset` is the real distance, not the coded value.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Sequence {
    pub(super) literals: u32,
    pub(super) length: u32,
    pub(super) offset: u32,
}

/// The three most recent offsets, initially `[1, 4, 8]` (RFC 8878 section
/// 3.1.2.5.1).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Reps(pub(super) [u32; 3]);

impl Reps {
    pub(super) const INITIAL: Self = Self([1, 4, 8]);

    /// Distances selected by `Offset_Value` 1, 2 and 3 for a sequence with
    /// `literals` literals. With no literals the codes shift by one and code 3
    /// means "first repeat offset minus one". Zero marks an unusable code.
    pub(super) fn candidates(&self, literals: u32) -> [u32; 3] {
        let [first, second, third] = self.0;
        if literals > 0 {
            [first, second, third]
        } else {
            [second, third, first.saturating_sub(1)]
        }
    }

    /// Choose the `Offset_Value` for `offset` and return the repeat offsets
    /// the decoder will hold afterwards.
    pub(super) fn encode(&self, offset: u32, literals: u32) -> (u32, Self) {
        let [first, second, third] = self.0;
        let candidates = self.candidates(literals);
        if let Some(index) = candidates
            .iter()
            .position(|&candidate| candidate != 0 && candidate == offset)
        {
            let next = match (literals > 0, index) {
                (true, 0) => self.0,
                (true, 1) | (false, 0) => [second, first, third],
                (true, 2) | (false, 1) => [third, first, second],
                _ => [offset, first, second],
            };
            return (index as u32 + 1, Self(next));
        }
        (offset + 3, Self([offset, first, second]))
    }
}

#[derive(Clone, Copy)]
pub(super) struct Params {
    pub(super) window_log: u32,
    hash_log: u32,
    depth: usize,
    lazy: u8,
}

pub(super) fn params(level: u8) -> Option<Params> {
    let (window_log, hash_log, depth, lazy) = match level {
        1 => (17, 14, 4, 0),
        2 => (18, 15, 8, 0),
        3 => (19, 16, 16, 0),
        4 => (19, 16, 32, 1),
        5 => (20, 17, 64, 1),
        6 => (20, 17, 128, 1),
        7 => (21, 18, 256, 2),
        8 => (22, 18, 512, 2),
        9 => (22, 18, 1024, 2),
        _ => return None,
    };
    Some(Params {
        window_log,
        hash_log,
        depth,
        lazy,
    })
}

#[derive(Clone, Copy)]
struct Found {
    length: usize,
    offset: usize,
    repeat: bool,
}

impl Found {
    fn gain(&self) -> i64 {
        let cost = if self.repeat {
            1
        } else {
            i64::from(usize::BITS - (self.offset + 1).leading_zeros()) - 1
        };
        self.length as i64 * 4 - cost
    }
}

pub(super) struct Matcher<'a> {
    buffer: &'a [u8],
    dictionary_len: usize,
    window: usize,
    params: Params,
    head: Vec<u32>,
    chain: Vec<u32>,
    chain_mask: usize,
    inserted: usize,
}

impl<'a> Matcher<'a> {
    /// `buffer` is the dictionary content followed by the input.
    pub(super) fn new(
        buffer: &'a [u8],
        dictionary_len: usize,
        window: usize,
        params: Params,
    ) -> Self {
        let chain_len = window
            .min(buffer.len().max(1).next_power_of_two())
            .max(1 << 10)
            .next_power_of_two();
        let mut matcher = Self {
            buffer,
            dictionary_len,
            window,
            params,
            head: vec![NONE; 1 << params.hash_log],
            chain: vec![NONE; chain_len],
            chain_mask: chain_len - 1,
            inserted: 0,
        };
        matcher.insert_until(dictionary_len);
        matcher
    }

    fn hash(&self, position: usize) -> usize {
        let word = u32::from_le_bytes(
            self.buffer[position..position + 4]
                .try_into()
                .expect("four bytes"),
        );
        (word.wrapping_mul(2_654_435_761) >> (32 - self.params.hash_log)) as usize
    }

    /// Insert every position below `upto` that has four bytes of lookahead.
    fn insert_until(&mut self, upto: usize) {
        let limit = self.buffer.len().saturating_sub(3);
        let mut position = self.inserted;
        while position < upto && position < limit {
            let slot = self.hash(position);
            self.chain[position & self.chain_mask] = self.head[slot];
            self.head[slot] = position as u32;
            position += 1;
        }
        self.inserted = self.inserted.max(upto);
    }

    /// A distance is usable when it stays inside the history and either inside
    /// the window or, while the frame is still younger than the window, inside
    /// the dictionary prefix (RFC 8878 section 3.1.1.5).
    fn allowed(&self, offset: usize, position: usize) -> bool {
        offset >= 1
            && offset <= position
            && (offset <= self.window || position - self.dictionary_len <= self.window)
    }

    fn common(&self, earlier: usize, position: usize, end: usize) -> usize {
        let limit = end - position;
        let mut length = 0;
        while length + 8 <= limit {
            let a = u64::from_le_bytes(
                self.buffer[earlier + length..earlier + length + 8]
                    .try_into()
                    .expect("eight bytes"),
            );
            let b = u64::from_le_bytes(
                self.buffer[position + length..position + length + 8]
                    .try_into()
                    .expect("eight bytes"),
            );
            let diff = a ^ b;
            if diff != 0 {
                return length + (diff.trailing_zeros() / 8) as usize;
            }
            length += 8;
        }
        while length < limit && self.buffer[earlier + length] == self.buffer[position + length] {
            length += 1;
        }
        length
    }

    fn find(&self, position: usize, end: usize, reps: &Reps, literals: u32) -> Option<Found> {
        let mut best: Option<Found> = None;
        let mut consider = |candidate: Found| {
            if best.is_none_or(|current| {
                (candidate.gain(), candidate.length) > (current.gain(), current.length)
            }) {
                best = Some(candidate);
            }
        };
        for offset in reps.candidates(literals) {
            let offset = offset as usize;
            if offset != 0 && self.allowed(offset, position) {
                let length = self.common(position - offset, position, end);
                if length >= MIN_MATCH {
                    consider(Found {
                        length,
                        offset,
                        repeat: true,
                    });
                }
            }
        }
        if position + 4 <= self.buffer.len() {
            let mut candidate = self.head[self.hash(position)];
            for _ in 0..self.params.depth {
                if candidate == NONE || candidate as usize >= position {
                    break;
                }
                let earlier = candidate as usize;
                let offset = position - earlier;
                if !self.allowed(offset, position) {
                    break;
                }
                let length = self.common(earlier, position, end);
                if length >= 4 {
                    consider(Found {
                        length,
                        offset,
                        repeat: false,
                    });
                }
                let next = self.chain[earlier & self.chain_mask];
                if next == NONE || next >= candidate {
                    break;
                }
                candidate = next;
            }
        }
        best
    }

    /// Parse `start..end` into sequences. Bytes after the last sequence are
    /// trailing literals. `reps` is the repeat-offset state at the start of the
    /// block; it is simulated here but the caller owns the committed state.
    pub(super) fn parse(&mut self, start: usize, end: usize, mut reps: Reps) -> Vec<Sequence> {
        let mut sequences = Vec::new();
        let mut anchor = start;
        let mut position = start;
        while position + MIN_MATCH <= end {
            self.insert_until(position);
            let literals = (position - anchor) as u32;
            let Some(mut chosen) = self.find(position, end, &reps, literals) else {
                position += 1 + ((position - anchor) >> 8);
                continue;
            };
            let mut at = position;
            for _ in 0..self.params.lazy {
                let next = at + 1;
                if next + MIN_MATCH > end {
                    break;
                }
                self.insert_until(next);
                match self.find(next, end, &reps, (next - anchor) as u32) {
                    Some(later) if later.gain() > chosen.gain() + 4 => {
                        chosen = later;
                        at = next;
                    }
                    _ => break,
                }
            }
            let literals = (at - anchor) as u32;
            let (_, next_reps) = reps.encode(chosen.offset as u32, literals);
            reps = next_reps;
            sequences.push(Sequence {
                literals,
                length: chosen.length as u32,
                offset: chosen.offset as u32,
            });
            position = at + chosen.length;
            anchor = position;
        }
        sequences
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Prng(u64);
    impl Prng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }
    }

    #[test]
    fn repeat_offsets_agree_with_the_decoder_for_every_small_case() {
        use crate::zstd::resolve_offset;
        let mut prng = Prng(0x0bad_5eed_1234_5678);
        for _ in 0..20_000 {
            let reps = Reps([
                1 + (prng.next() % 9) as u32,
                1 + (prng.next() % 9) as u32,
                1 + (prng.next() % 9) as u32,
            ]);
            let literals = (prng.next() % 3) as u32;
            let offset = 1 + (prng.next() % 12) as u32;
            let (value, next) = reps.encode(offset, literals);
            let mut decoder_reps = reps.0;
            let decoded = resolve_offset(&mut decoder_reps, value, literals as usize).unwrap();
            assert_eq!(
                decoded, offset as usize,
                "{reps:?} ll={literals} off={offset}"
            );
            assert_eq!(decoder_reps, next.0, "{reps:?} ll={literals} off={offset}");
        }
    }

    #[test]
    fn initial_repeat_offsets_are_one_four_eight() {
        assert_eq!(Reps::INITIAL.0, [1, 4, 8]);
        // Offset 4 with literals present is the second repeat offset.
        assert_eq!(Reps::INITIAL.encode(4, 3).0, 2);
        // Without literals, code 1 selects the second repeat offset and code 3
        // selects the first minus one.
        assert_eq!(Reps::INITIAL.encode(4, 0).0, 1);
        assert_eq!(Reps::INITIAL.encode(8, 0).0, 2);
        assert_eq!(Reps::INITIAL.encode(2, 0).0, 5);
        let reps = Reps([5, 4, 8]);
        assert_eq!(reps.encode(4, 0), (1, Reps([4, 5, 8])));
        assert_eq!(reps.encode(4, 1), (2, Reps([4, 5, 8])));
    }

    #[test]
    fn parser_covers_the_block_exactly_and_matches_are_real() {
        let mut data = Vec::new();
        for round in 0..200u32 {
            data.extend_from_slice(b"the quick brown fox ");
            data.extend_from_slice(&round.to_le_bytes());
            data.extend_from_slice(b" jumps over the lazy dog; ");
        }
        for level in 1..=9 {
            let params = params(level).unwrap();
            let mut matcher = Matcher::new(&data, 0, 1 << params.window_log, params);
            let sequences = matcher.parse(0, data.len(), Reps::INITIAL);
            assert!(!sequences.is_empty(), "level {level}");
            let mut position = 0usize;
            for sequence in &sequences {
                position += sequence.literals as usize;
                let offset = sequence.offset as usize;
                assert!(offset >= 1 && offset <= position);
                for index in 0..sequence.length as usize {
                    assert_eq!(data[position + index], data[position + index - offset]);
                }
                position += sequence.length as usize;
            }
            assert!(position <= data.len());
        }
    }
}
