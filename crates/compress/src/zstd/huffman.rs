// SPDX-License-Identifier: GPL-3.0-or-later

use super::bits::BackwardBits;
use super::fse::read_fse_table;
use super::{Result, ZstdError};

#[derive(Clone)]
pub(crate) struct HuffmanTable {
    max_bits: u8,
    // Indexed as [len][code], with len in 1..=11. This direct table keeps
    // decoding simple and bounded; the RFC limit is only 2048 prefix bits.
    lookup: Vec<Vec<Option<u8>>>,
}

impl HuffmanTable {
    pub(crate) fn parse(input: &[u8]) -> Result<(Self, usize)> {
        let header = *input.first().ok_or(ZstdError::Truncated)?;
        let mut weights = [0u8; 256];
        let count;
        let used = if header < 128 {
            let compressed_size = usize::from(header);
            if compressed_size == 0 {
                return Err(ZstdError::Corrupt);
            }
            let compressed = input
                .get(1..1 + compressed_size)
                .ok_or(ZstdError::Truncated)?;
            let decoded = decode_weight_fse(compressed)?;
            if decoded.is_empty() || decoded.len() > 255 {
                return Err(ZstdError::Corrupt);
            }
            count = decoded.len();
            weights[..decoded.len()].copy_from_slice(&decoded);
            1 + compressed_size
        } else {
            count = usize::from(header) - 127;
            if count == 0 || count > 128 {
                return Err(ZstdError::Corrupt);
            }
            let bytes = count.div_ceil(2);
            let payload = input.get(1..1 + bytes).ok_or(ZstdError::Truncated)?;
            for index in 0..count {
                let byte = payload[index / 2];
                weights[index] = if index % 2 == 0 { byte >> 4 } else { byte & 15 };
            }
            1 + bytes
        };
        let table = Self::from_weights(&mut weights, count + 1)?;
        Ok((table, used))
    }

    fn from_weights(weights: &mut [u8; 256], count: usize) -> Result<Self> {
        if count == 0 || count > 256 {
            return Err(ZstdError::Corrupt);
        }
        let mut sum = 0u32;
        for &weight in weights.iter().take(count - 1) {
            if weight > 12 {
                return Err(ZstdError::Corrupt);
            }
            if weight != 0 {
                sum = sum
                    .checked_add(1u32 << (weight - 1))
                    .ok_or(ZstdError::Corrupt)?;
            }
        }
        if sum == 0 {
            return Err(ZstdError::Corrupt);
        }
        // The complete tree depth is the bit width of the accumulated weight
        // sum. The omitted final weight is the positive power of two needed
        // to reach 2^depth exactly.
        let max_weight = 32 - sum.leading_zeros() as u8;
        if max_weight > 11 {
            return Err(ZstdError::Corrupt);
        }
        let left = (1u32 << max_weight)
            .checked_sub(sum)
            .ok_or(ZstdError::Corrupt)?;
        if left == 0 || !left.is_power_of_two() {
            return Err(ZstdError::Corrupt);
        }
        let last_weight = left.trailing_zeros() as u8 + 1;
        weights[count - 1] = last_weight;
        let mut weight_one_count = 0usize;
        for &weight in weights.iter().take(count) {
            if weight == 1 {
                weight_one_count += 1;
            }
        }
        if weight_one_count < 2 || !weight_one_count.is_multiple_of(2) {
            return Err(ZstdError::Corrupt);
        }
        let mut lengths = [(0u8, 0u8); 256];
        let mut present = Vec::new();
        let mut counts = [0usize; 12];
        for (symbol, &weight) in weights.iter().take(count).enumerate() {
            if weight > max_weight {
                return Err(ZstdError::Corrupt);
            }
            if weight != 0 {
                let len = max_weight + 1 - weight;
                if len == 0 || len > 11 {
                    return Err(ZstdError::Corrupt);
                }
                lengths[symbol] = (len, weight);
                counts[usize::from(len)] += 1;
                present.push((symbol as u8, len));
            }
        }
        if present.len() < 2 {
            return Err(ZstdError::Corrupt);
        }
        let kraft: u32 = (1..=11)
            .map(|len| counts[len] as u32 * (1u32 << (11 - len)))
            .sum();
        if kraft != 1 << 11 {
            return Err(ZstdError::Corrupt);
        }

        let mut next = [0u32; 12];
        for len in (1..usize::from(max_weight)).rev() {
            next[len] = (next[len + 1] + counts[len + 1] as u32) >> 1;
        }
        present.sort_by_key(|&(symbol, len)| (std::cmp::Reverse(len), symbol));
        let mut codes = Vec::with_capacity(present.len());
        for (symbol, len) in present {
            let len_index = usize::from(len);
            let code = next[len_index];
            if code >= (1u32 << len) {
                return Err(ZstdError::Corrupt);
            }
            next[len_index] += 1;
            codes.push((symbol, len, code));
        }
        let mut lookup = vec![vec![None; 1 << 11]; 12];
        for (symbol, len, code) in codes {
            lookup[usize::from(len)][code as usize] = Some(symbol);
        }
        Ok(Self {
            max_bits: max_weight,
            lookup,
        })
    }

    pub(crate) fn decode(&self, bits: &mut BackwardBits<'_>) -> Result<u8> {
        let mut code = 0usize;
        for codes in self
            .lookup
            .iter()
            .take(usize::from(self.max_bits) + 1)
            .skip(1)
        {
            code = (code << 1) | bits.read_bit()? as usize;
            if let Some(symbol) = codes[code] {
                return Ok(symbol);
            }
        }
        Err(ZstdError::Corrupt)
    }
}

fn decode_weight_fse(input: &[u8]) -> Result<Vec<u8>> {
    let (table, used) = read_fse_table(input, 6, 256)?;
    let stream = input.get(used..).ok_or(ZstdError::Truncated)?;
    let mut bits = BackwardBits::new(stream)?;
    let mut state1 = table.initial(&mut bits)?;
    let mut state2 = table.initial(&mut bits)?;
    let mut output = Vec::new();
    loop {
        let cell_bits1 = table.bits_needed(state1)?;
        if bits.remaining() < usize::from(cell_bits1) {
            if output.len() + 2 > 255 {
                return Err(ZstdError::Corrupt);
            }
            output.push(table.symbol(state1));
            output.push(table.symbol(state2));
            break;
        }
        let symbol1 = table.symbol(state1);
        state1 = table.update(state1, &mut bits)?;
        output.push(symbol1);

        let cell_bits2 = table.bits_needed(state2)?;
        if bits.remaining() < usize::from(cell_bits2) {
            if output.len() + 2 > 255 {
                return Err(ZstdError::Corrupt);
            }
            output.push(table.symbol(state2));
            output.push(table.symbol(state1));
            break;
        }
        let symbol2 = table.symbol(state2);
        state2 = table.update(state2, &mut bits)?;
        output.push(symbol2);
        if output.len() > 255 {
            return Err(ZstdError::Corrupt);
        }
    }
    Ok(output)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn incomplete_direct_weight_tree_is_rejected() {
        // Two direct weights [1,3] sum to five weight units. The omitted final
        // weight would need three units to reach eight, which is not a power
        // of two and therefore cannot form a complete canonical tree.
        assert!(matches!(
            HuffmanTable::parse(&[129, 0x13]),
            Err(ZstdError::Corrupt)
        ));
    }

    #[test]
    fn zero_backward_bitstream_padding_is_rejected() {
        assert!(matches!(BackwardBits::new(&[0]), Err(ZstdError::Corrupt)));
    }
}
