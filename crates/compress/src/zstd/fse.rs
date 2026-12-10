// SPDX-License-Identifier: GPL-3.0-or-later

use super::bits::{BackwardBits, ForwardBits};
use super::{Result, ZstdError};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Cell {
    symbol: u8,
    bits: u8,
    baseline: u16,
}

#[derive(Clone)]
pub(crate) struct FseTable {
    accuracy: u32,
    cells: Vec<Cell>,
}

impl FseTable {
    /// Build the unique decoding table assigned by RFC 8878 section 4.1.1.
    pub(crate) fn build(counts: &[i16], accuracy: u32) -> Result<Self> {
        if !(5..=9).contains(&accuracy) || counts.len() > 256 {
            return Err(ZstdError::Corrupt);
        }
        let size = 1usize << accuracy;
        let mut total = 0usize;
        for &count in counts {
            if count < -1 {
                return Err(ZstdError::Corrupt);
            }
            total += usize::from(count.unsigned_abs());
        }
        if total != size || counts.iter().filter(|&&v| v != 0).count() < 2 {
            return Err(ZstdError::Corrupt);
        }

        let mut cells = vec![Cell::default(); size];
        let mut high = size;
        let mut low_prob = vec![false; size];
        for (symbol, &count) in counts.iter().enumerate() {
            if count == -1 {
                high = high.checked_sub(1).ok_or(ZstdError::Corrupt)?;
                cells[high] = Cell {
                    symbol: symbol as u8,
                    bits: accuracy as u8,
                    baseline: 0,
                };
                low_prob[high] = true;
            }
        }

        let step = (size >> 1) + (size >> 3) + 3;
        let mask = size - 1;
        let mut position = 0usize;
        for (symbol, &count) in counts.iter().enumerate() {
            if count <= 0 {
                continue;
            }
            for _ in 0..count {
                while low_prob[position] {
                    position = (position + step) & mask;
                }
                cells[position].symbol = symbol as u8;
                position = (position + step) & mask;
            }
        }
        // The walk visits every cell that is not a "less than 1" cell exactly
        // once. After the last allocation the position steps on past any such
        // cells (RFC 8878 section 4.1.1: they are skipped) and must be back at
        // the start; stopping on a skipped cell is not a defect.
        for _ in 0..size {
            if !low_prob[position] {
                break;
            }
            position = (position + step) & mask;
        }
        if position != 0 {
            return Err(ZstdError::Corrupt);
        }

        for (symbol, &count) in counts.iter().enumerate() {
            if count <= 0 {
                continue;
            }
            let n = usize::from(count as u16);
            let mut states: Vec<usize> = cells
                .iter()
                .enumerate()
                .filter_map(|(index, cell)| (usize::from(cell.symbol) == symbol).then_some(index))
                .collect();
            states.sort_unstable();
            if states.len() != n {
                return Err(ZstdError::Corrupt);
            }
            let next_power = n.next_power_of_two();
            let width = size / next_power;
            if width == 0 {
                return Err(ZstdError::Corrupt);
            }
            let low_bits = accuracy - next_power.trailing_zeros();
            let doubled = next_power - n;
            let mut baseline = 0usize;
            // States using fewer bits are the higher natural states and are
            // assigned first, then assignment wraps to the low states.
            for state in states.iter().skip(doubled) {
                cells[*state].bits = low_bits as u8;
                cells[*state].baseline = baseline as u16;
                baseline += width;
            }
            for state in states.iter().take(doubled) {
                cells[*state].bits = low_bits as u8 + 1;
                cells[*state].baseline = baseline as u16;
                baseline += width * 2;
            }
            if baseline != size {
                return Err(ZstdError::Corrupt);
            }
        }
        Ok(Self { accuracy, cells })
    }

    /// Table accuracy log: the table has `1 << accuracy` states.
    pub(crate) fn accuracy(&self) -> u32 {
        self.accuracy
    }

    /// Decoding cell for `state` as `(symbol, bits, baseline)`. The encoder
    /// derives its transitions from the same unique table the decoder uses.
    pub(crate) fn cell(&self, state: usize) -> Option<(u8, u8, u16)> {
        self.cells
            .get(state)
            .map(|cell| (cell.symbol, cell.bits, cell.baseline))
    }

    pub(crate) fn initial(&self, bits: &mut BackwardBits<'_>) -> Result<usize> {
        let state = bits.read_bits_u32(self.accuracy as usize)? as usize;
        if state >= self.cells.len() {
            return Err(ZstdError::Corrupt);
        }
        Ok(state)
    }

    pub(crate) fn symbol(&self, state: usize) -> u8 {
        self.cells.get(state).map(|cell| cell.symbol).unwrap_or(0)
    }

    pub(crate) fn bits_needed(&self, state: usize) -> Result<u8> {
        self.cells
            .get(state)
            .map(|cell| cell.bits)
            .ok_or(ZstdError::Corrupt)
    }

    pub(crate) fn update(&self, state: usize, bits: &mut BackwardBits<'_>) -> Result<usize> {
        let cell = *self.cells.get(state).ok_or(ZstdError::Corrupt)?;
        let low = bits.read_bits_u32(usize::from(cell.bits))?;
        let next = usize::from(cell.baseline) + low as usize;
        if next >= self.cells.len() {
            return Err(ZstdError::Corrupt);
        }
        Ok(next)
    }
}

/// Parse an RFC 8878 normalized-count table description and return the table
/// plus its byte length. The description itself is a forward bitstream.
pub(crate) fn read_fse_table(
    input: &[u8],
    max_accuracy: u32,
    max_symbols: usize,
) -> Result<(FseTable, usize)> {
    if input.is_empty() || max_symbols == 0 || max_symbols > 256 {
        return Err(ZstdError::Truncated);
    }
    let mut bits = ForwardBits::new(input);
    let accuracy = bits.read(4)? + 5;
    if accuracy > max_accuracy || accuracy > 9 {
        return Err(ZstdError::Corrupt);
    }
    let table_size = 1usize << accuracy;
    // `remaining` is the number of unallocated probability points plus one.
    // `threshold` is the current power-of-two scale used by the compact
    // variable-width representation mandated by RFC 8878 section 4.1.1.
    let mut remaining = table_size + 1;
    let mut threshold = table_size;
    let mut bits_needed = accuracy as usize + 1;
    let mut counts = vec![0i16; max_symbols];
    let mut symbol = 0usize;
    let mut previous_zero = false;

    while remaining > 1 && symbol < max_symbols {
        if previous_zero {
            loop {
                let repeat = bits.read(2)? as usize;
                symbol = symbol.checked_add(repeat).ok_or(ZstdError::Corrupt)?;
                if symbol > max_symbols {
                    return Err(ZstdError::Corrupt);
                }
                if repeat != 3 {
                    break;
                }
            }
            previous_zero = false;
            continue;
        }

        let max = (2 * threshold - 1)
            .checked_sub(remaining)
            .ok_or(ZstdError::Corrupt)?;
        let low_mask = threshold - 1;
        let wide_mask = 2 * threshold - 1;
        let mut value = bits.peek(bits_needed) as usize & wide_mask;
        let used = if (value & low_mask) < max {
            value &= low_mask;
            bits_needed - 1
        } else {
            if value >= threshold {
                value = value.checked_sub(max).ok_or(ZstdError::Corrupt)?;
            }
            bits_needed
        };
        bits.consume(used);
        if value > remaining {
            return Err(ZstdError::Corrupt);
        }
        let count = value as isize - 1;
        if count >= 0 {
            remaining = remaining
                .checked_sub(count as usize)
                .ok_or(ZstdError::Corrupt)?;
        } else {
            remaining = remaining.checked_sub(1).ok_or(ZstdError::Corrupt)?;
        }
        counts[symbol] = count as i16;
        symbol += 1;
        previous_zero = count == 0;
        while remaining < threshold {
            bits_needed -= 1;
            threshold >>= 1;
        }
    }
    if remaining != 1 {
        return Err(ZstdError::Corrupt);
    }
    let used = bits.bytes_consumed();
    if used > input.len() {
        return Err(ZstdError::Truncated);
    }
    let present = counts.iter().filter(|&&v| v != 0).count();
    if present < 2 {
        return Err(ZstdError::Corrupt);
    }
    let built = FseTable::build(&counts, accuracy);
    Ok((built?, used))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalized_counts_must_sum_to_table_size() {
        assert!(matches!(
            FseTable::build(&[30, 1], 5),
            Err(ZstdError::Corrupt)
        ));
        assert!(matches!(
            FseTable::build(&[31, 2], 5),
            Err(ZstdError::Corrupt)
        ));
    }

    #[test]
    fn many_less_than_one_cells_are_not_mistaken_for_an_incomplete_walk() {
        // Twenty-three "less than 1" cells and nine single-cell symbols fill a
        // 32-cell table. The final allocation lands on a position whose
        // successor is one of the reserved cells; the table is still complete.
        const COUNTS: [i16; 51] = [
            -1, 0, 0, 0, -1, -1, -1, -1, 1, 0, -1, 0, 1, -1, 0, -1, 1, -1, 0, -1, 1, -1, -1, -1,
            -1, -1, 0, 0, 0, 0, 1, 0, -1, 0, 0, -1, 0, 0, 0, -1, -1, 1, -1, -1, -1, 1, 1, 0, 1, 0,
            -1,
        ];
        let table = FseTable::build(&COUNTS, 5).unwrap();
        // Every cell must decode a present symbol.
        for state in 0..32 {
            let (symbol, _, _) = table.cell(state).unwrap();
            assert_ne!(COUNTS[usize::from(symbol)], 0, "state {state}");
        }
        // A table whose counts do not fill it is still rejected.
        let mut short = COUNTS;
        short[8] = 0;
        assert!(FseTable::build(&short, 5).is_err());
    }

    #[test]
    fn predefined_literals_table_matches_rfc_examples() {
        const COUNTS: [i16; 36] = [
            4, 3, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 1, 1, 1, 2, 2, 2, 2, 2, 2, 2, 2, 2, 3, 2, 1, 1,
            1, 1, 1, -1, -1, -1, -1,
        ];
        let table = FseTable::build(&COUNTS, 6).unwrap();
        let rows = [
            (0, 0, 4, 0),
            (1, 0, 4, 16),
            (2, 1, 5, 32),
            (3, 3, 5, 0),
            (22, 0, 4, 32),
            (38, 25, 4, 0),
            (39, 25, 4, 16),
            (43, 0, 4, 48),
            (60, 35, 6, 0),
            (63, 32, 6, 0),
        ];
        for (state, symbol, bits, base) in rows {
            assert_eq!(
                table.cells[state],
                Cell {
                    symbol,
                    bits,
                    baseline: base
                },
                "state {state}"
            );
        }
    }
}
