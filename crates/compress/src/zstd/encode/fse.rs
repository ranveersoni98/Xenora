// SPDX-License-Identifier: GPL-3.0-or-later
//! Finite State Entropy encoding helpers: count normalization, the RFC 8878
//! normalized-count table description, and state transitions derived from the
//! unique decoding table.

use super::bits::BitWriter;
use crate::zstd::fse::FseTable;

/// `log2(value) * 256`, computed with integer arithmetic only so encoder
/// decisions (and therefore output bytes) do not depend on the host libm.
pub(super) fn log2_q8(value: u64) -> u64 {
    debug_assert!(value > 0);
    let integer = 63 - value.leading_zeros();
    // Mantissa in [1, 2) as Q1.63.
    let mut mantissa = u128::from(value << (63 - integer));
    let mut fraction = 0u64;
    for _ in 0..8 {
        mantissa = (mantissa * mantissa) >> 63;
        fraction <<= 1;
        if mantissa >= 1u128 << 64 {
            fraction |= 1;
            mantissa >>= 1;
        }
    }
    u64::from(integer) * 256 + fraction
}

/// Scale `counts` so the magnitudes sum to `1 << accuracy`. A symbol whose
/// share is below one table cell gets the RFC "less than one" probability
/// (`-1`); every other present symbol keeps at least one cell. Returns `None`
/// when fewer than two symbols are present or more than the table can hold.
pub(super) fn normalize(counts: &[u32], accuracy: u32) -> Option<Vec<i16>> {
    let size = 1u64 << accuracy;
    let total: u64 = counts.iter().map(|&count| u64::from(count)).sum();
    let distinct = counts.iter().filter(|&&count| count != 0).count() as u64;
    if distinct < 2 || distinct > size {
        return None;
    }
    let mut norm = vec![0i16; counts.len()];
    let mut assigned = 0u64;
    for (index, &count) in counts.iter().enumerate() {
        if count == 0 {
            continue;
        }
        let scaled = u64::from(count) * size / total;
        norm[index] = if scaled == 0 { -1 } else { scaled as i16 };
        assigned += u64::from(norm[index].unsigned_abs());
    }
    // Signed rounding error of each symbol: positive means under-assigned.
    let error = |index: usize, norm: &[i16]| -> i128 {
        i128::from(counts[index]) * i128::from(size)
            - i128::from(norm[index].unsigned_abs()) * i128::from(total)
    };
    while assigned < size {
        let pick = (0..counts.len())
            .filter(|&index| norm[index] > 0)
            .max_by_key(|&index| (error(index, &norm), std::cmp::Reverse(index)))?;
        norm[pick] += 1;
        assigned += 1;
    }
    while assigned > size {
        let pick = (0..counts.len())
            .filter(|&index| norm[index] > 1)
            .min_by_key(|&index| (error(index, &norm), index))?;
        norm[pick] -= 1;
        assigned -= 1;
    }
    Some(norm)
}

/// Serialize a normalized-count table description (RFC 8878 section 4.1.1).
pub(super) fn write_ncount(norm: &[i16], accuracy: u32) -> Vec<u8> {
    debug_assert!((5..=9).contains(&accuracy));
    let mut writer = BitWriter::new();
    writer.put(accuracy - 5, 4);
    let size = 1u32 << accuracy;
    // `remaining` is the unassigned probability plus one, as in the decoder.
    let mut remaining = size + 1;
    let mut threshold = size;
    let mut width = accuracy + 1;
    let alphabet = norm
        .iter()
        .rposition(|&count| count != 0)
        .map_or(0, |p| p + 1);
    let mut symbol = 0usize;
    let mut previous_zero = false;
    while symbol < alphabet && remaining > 1 {
        if previous_zero {
            let start = symbol;
            while symbol < alphabet && norm[symbol] == 0 {
                symbol += 1;
            }
            let mut run = symbol - start;
            while run >= 3 {
                writer.put(3, 2);
                run -= 3;
            }
            writer.put(run as u32, 2);
            if symbol == alphabet {
                break;
            }
        }
        let count = i32::from(norm[symbol]);
        symbol += 1;
        let max = 2 * threshold - 1 - remaining;
        remaining -= count.unsigned_abs();
        let mut value = (count + 1) as u32;
        if value >= threshold {
            value += max;
        }
        writer.put(value, if value < max { width - 1 } else { width });
        previous_zero = count == 0;
        while remaining < threshold {
            width -= 1;
            threshold >>= 1;
        }
    }
    debug_assert_eq!(remaining, 1, "normalized counts must fill the table");
    writer.finish_forward()
}

#[derive(Clone, Copy)]
struct Candidate {
    baseline: u16,
    bits: u8,
    state: u16,
}

/// Encoder view of a decoding table: for each symbol the cells that decode to
/// it, ordered by baseline. The baseline ranges of one symbol partition the
/// state space, so every "next state" falls into exactly one of them.
#[derive(Clone)]
pub(super) struct FseEncoder {
    accuracy: u32,
    candidates: Vec<Vec<Candidate>>,
}

impl FseEncoder {
    pub(super) fn from_table(table: &FseTable) -> Self {
        let size = 1usize << table.accuracy();
        let mut candidates: Vec<Vec<Candidate>> = Vec::new();
        for state in 0..size {
            let (symbol, bits, baseline) = table.cell(state).expect("state inside table");
            let symbol = usize::from(symbol);
            if candidates.len() <= symbol {
                candidates.resize(symbol + 1, Vec::new());
            }
            candidates[symbol].push(Candidate {
                baseline,
                bits,
                state: state as u16,
            });
        }
        for list in &mut candidates {
            list.sort_by_key(|candidate| candidate.baseline);
        }
        Self {
            accuracy: table.accuracy(),
            candidates,
        }
    }

    pub(super) fn accuracy(&self) -> u32 {
        self.accuracy
    }

    /// Cells that decode to `symbol`: the symbol's probability in table cells.
    fn cells(&self, symbol: usize) -> u64 {
        self.candidates
            .get(symbol)
            .map_or(0, |list| list.len() as u64)
    }

    /// Estimated cost in bits times 256 of coding `symbol` once.
    pub(super) fn cost_q8(&self, symbol: usize) -> Option<u64> {
        let cells = self.cells(symbol);
        (cells != 0).then(|| u64::from(self.accuracy) * 256 - log2_q8(cells))
    }

    /// State chosen for the final symbol of a chain. The cell with the most
    /// bits is used so the decoder's "not enough bits left" test marks the end
    /// of the chain unambiguously.
    pub(super) fn head(&self, symbol: usize) -> usize {
        let list = &self.candidates[symbol];
        let best = list
            .iter()
            .max_by_key(|candidate| (candidate.bits, std::cmp::Reverse(candidate.state)))
            .expect("symbol is encodable");
        usize::from(best.state)
    }

    /// Choose the cell that decodes `symbol` and leads to `next_state`.
    /// Returns the cell's state plus the transition bits `(value, width)` that
    /// the decoder reads to move from that cell to `next_state`.
    pub(super) fn step(&self, symbol: usize, next_state: usize) -> (usize, u32, u32) {
        let list = &self.candidates[symbol];
        let index = list
            .partition_point(|candidate| usize::from(candidate.baseline) <= next_state)
            .checked_sub(1)
            .expect("a cell range covers every state");
        let candidate = list[index];
        let offset = next_state - usize::from(candidate.baseline);
        debug_assert!(offset < 1usize << candidate.bits);
        (
            usize::from(candidate.state),
            offset as u32,
            u32::from(candidate.bits),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::zstd::fse::read_fse_table;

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
    fn log2_fixed_point_matches_exact_powers_and_is_monotonic() {
        assert_eq!(log2_q8(1), 0);
        assert_eq!(log2_q8(2), 256);
        assert_eq!(log2_q8(512), 9 * 256);
        // log2(3) = 1.58496 -> 405.75 in Q8.
        assert!((405..=406).contains(&log2_q8(3)));
        let mut previous = 0;
        for value in 1..2000u64 {
            let current = log2_q8(value);
            assert!(current >= previous);
            previous = current;
        }
    }

    #[test]
    fn normalized_counts_fill_the_table_and_keep_present_symbols() {
        let mut prng = Prng(0x1234_5678_9abc_def1);
        for round in 0..400 {
            let symbols = 2 + (prng.next() % 40) as usize;
            let accuracy = 5 + (prng.next() % 5) as u32;
            let mut counts = vec![0u32; symbols + (prng.next() % 8) as usize];
            for count in counts.iter_mut().take(symbols) {
                *count = match prng.next() % 4 {
                    0 => 0,
                    1 => 1,
                    2 => (prng.next() % 50) as u32,
                    _ => (prng.next() % 100_000) as u32,
                };
            }
            counts[0] = counts[0].max(1);
            counts[symbols - 1] = counts[symbols - 1].max(1);
            let distinct = counts.iter().filter(|&&count| count != 0).count();
            let Some(norm) = normalize(&counts, accuracy) else {
                assert!(distinct > 1usize << accuracy, "round {round}");
                continue;
            };
            let sum: u32 = norm
                .iter()
                .map(|count| u32::from(count.unsigned_abs()))
                .sum();
            assert_eq!(sum, 1 << accuracy, "round {round}");
            for (count, normalized) in counts.iter().zip(&norm) {
                assert_eq!(*count == 0, *normalized == 0, "round {round}");
            }
        }
    }

    #[test]
    fn ncount_round_trips_through_the_decoder() {
        let mut prng = Prng(0xdead_beef_cafe_f00d);
        for round in 0..400 {
            let symbols = 2 + (prng.next() % 52) as usize;
            let accuracy = 5 + (prng.next() % 5) as u32;
            let mut counts = vec![0u32; symbols];
            for count in &mut counts {
                *count = match prng.next() % 5 {
                    0 | 1 => 0,
                    2 => 1,
                    3 => (prng.next() % 30) as u32,
                    _ => (prng.next() % 5000) as u32,
                };
            }
            counts[0] = counts[0].max(7);
            counts[symbols - 1] = counts[symbols - 1].max(3);
            let Some(norm) = normalize(&counts, accuracy) else {
                continue;
            };
            let bytes = write_ncount(&norm, accuracy);
            let (table, used) = read_fse_table(&bytes, 9, 256).unwrap_or_else(|error| {
                panic!("round {round}: decoder rejected {norm:?} at {accuracy}: {error:?}")
            });
            assert_eq!(used, bytes.len(), "round {round}");
            let rebuilt = FseTable::build(&norm, accuracy).unwrap();
            for state in 0..1usize << accuracy {
                assert_eq!(table.cell(state), rebuilt.cell(state), "round {round}");
            }
        }
    }

    #[test]
    fn rfc_predefined_literal_length_table_serializes_to_the_decoder_counts() {
        // The predefined literals-length distribution contains -1 and long
        // runs of equal values, so it exercises the low-probability path.
        const COUNTS: [i16; 36] = [
            4, 3, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 1, 1, 1, 2, 2, 2, 2, 2, 2, 2, 2, 2, 3, 2, 1, 1,
            1, 1, 1, -1, -1, -1, -1,
        ];
        let bytes = write_ncount(&COUNTS, 6);
        let (table, used) = read_fse_table(&bytes, 9, 36).unwrap();
        assert_eq!(used, bytes.len());
        let expected = FseTable::build(&COUNTS, 6).unwrap();
        for state in 0..64 {
            assert_eq!(table.cell(state), expected.cell(state));
        }
    }

    #[test]
    fn encoder_steps_invert_the_decoder_transitions() {
        let counts = [30u32, 20, 10, 3, 1, 1, 7];
        let norm = normalize(&counts, 6).unwrap();
        let table = FseTable::build(&norm, 6).unwrap();
        let encoder = FseEncoder::from_table(&table);
        for symbol in 0..counts.len() {
            for next in 0..64usize {
                let (state, value, width) = encoder.step(symbol, next);
                let (cell_symbol, bits, baseline) = table.cell(state).unwrap();
                assert_eq!(usize::from(cell_symbol), symbol);
                assert_eq!(u32::from(bits), width);
                assert_eq!(usize::from(baseline) + value as usize, next);
            }
        }
    }
}
