// SPDX-License-Identifier: GPL-3.0-or-later
//! Canonical Huffman literal coding for Zstandard (RFC 8878 section 4.2):
//! length-limited code construction, the weight table description in both its
//! direct and FSE-compressed forms, and the one- and four-stream bitstreams.

use super::bits::BitWriter;
use super::fse::{FseEncoder, normalize, write_ncount};
use crate::length_limited::limited_lengths;
use crate::zstd::fse::FseTable;

pub(super) const MAX_CODE_LENGTH: u8 = 11;

#[derive(Clone)]
pub(super) struct HufTable {
    length: [u8; 256],
    code: [u16; 256],
}

impl HufTable {
    /// Build the table for a literal histogram. Returns `None` unless at least
    /// two distinct byte values are present.
    pub(super) fn build(histogram: &[u32; 256]) -> Option<Self> {
        let lengths = limited_lengths(histogram, u32::from(MAX_CODE_LENGTH))?;
        Self::from_lengths(lengths.try_into().ok()?)
    }

    /// Assign canonical codes. Symbols with the longest codes get the lowest
    /// code values; equal lengths are ordered by symbol value (RFC 8878
    /// section 4.2.1.1, mirrored by the decoder's table construction).
    pub(super) fn from_lengths(length: [u8; 256]) -> Option<Self> {
        let max = *length.iter().max()?;
        if max == 0 || max > MAX_CODE_LENGTH {
            return None;
        }
        let mut counts = [0u32; 13];
        for &len in &length {
            counts[usize::from(len)] += 1;
        }
        let kraft: u32 = (1..=usize::from(max))
            .map(|len| counts[len] << (max - len as u8))
            .sum();
        if kraft != 1 << max || counts[1..].iter().sum::<u32>() < 2 {
            return None;
        }
        let mut next = [0u32; 13];
        for len in (1..usize::from(max)).rev() {
            next[len] = (next[len + 1] + counts[len + 1]) >> 1;
        }
        let mut code = [0u16; 256];
        // Longest length first, then ascending symbol value.
        let mut order: Vec<usize> = (0..256).filter(|&symbol| length[symbol] != 0).collect();
        order.sort_by_key(|&symbol| (std::cmp::Reverse(length[symbol]), symbol));
        for symbol in order {
            let len = usize::from(length[symbol]);
            code[symbol] = next[len] as u16;
            next[len] += 1;
        }
        Some(Self { length, code })
    }

    pub(super) fn can_encode(&self, histogram: &[u32; 256]) -> bool {
        histogram
            .iter()
            .zip(&self.length)
            .all(|(&count, &len)| count == 0 || len != 0)
    }

    pub(super) fn max_length(&self) -> u8 {
        *self.length.iter().max().expect("non-empty table")
    }

    fn weights(&self) -> Vec<u8> {
        let max = self.max_length();
        self.length
            .iter()
            .map(|&len| if len == 0 { 0 } else { max + 1 - len })
            .collect()
    }

    /// Weight table description for the literals section: the direct nibble
    /// form or an FSE-compressed form, whichever is shorter and valid. The
    /// weight of the highest-numbered present symbol is never stored; the
    /// decoder reconstructs it from the requirement that the tree is complete.
    pub(super) fn description(&self) -> Option<Vec<u8>> {
        let weights = self.weights();
        let last = weights.iter().rposition(|&weight| weight != 0)?;
        let stored = &weights[..last];
        let mut best: Option<Vec<u8>> = None;
        if stored.len() <= 128 && !stored.is_empty() {
            let mut direct = Vec::with_capacity(1 + stored.len().div_ceil(2));
            direct.push(127 + stored.len() as u8);
            for pair in stored.chunks(2) {
                direct.push((pair[0] << 4) | pair.get(1).copied().unwrap_or(0));
            }
            best = Some(direct);
        }
        if let Some(compressed) = compress_weights(stored)
            && compressed.len() < 128
            && best
                .as_ref()
                .is_none_or(|direct| compressed.len() + 1 < direct.len())
        {
            let mut framed = Vec::with_capacity(1 + compressed.len());
            framed.push(compressed.len() as u8);
            framed.extend_from_slice(&compressed);
            best = Some(framed);
        }
        best
    }

    /// Encode `literals` as one backward bitstream. Symbols are written last to
    /// first so the decoder, which reads backward, sees them in order.
    fn encode_stream(&self, literals: &[u8]) -> Vec<u8> {
        let mut writer = BitWriter::new();
        for &symbol in literals.iter().rev() {
            writer.put(
                u32::from(self.code[usize::from(symbol)]),
                u32::from(self.length[usize::from(symbol)]),
            );
        }
        writer.finish_backward()
    }

    /// One stream, or four streams preceded by their three-entry jump table.
    /// The first three streams cover `ceil(len / 4)` symbols each.
    pub(super) fn encode_streams(&self, literals: &[u8], four: bool) -> Option<Vec<u8>> {
        if !four {
            return Some(self.encode_stream(literals));
        }
        let each = literals.len().div_ceil(4);
        if each == 0 || literals.len() < 4 || literals.len() <= each * 3 {
            return None;
        }
        let parts = [
            self.encode_stream(&literals[..each]),
            self.encode_stream(&literals[each..each * 2]),
            self.encode_stream(&literals[each * 2..each * 3]),
            self.encode_stream(&literals[each * 3..]),
        ];
        let mut out = Vec::new();
        for part in &parts[..3] {
            out.extend_from_slice(&u16::try_from(part.len()).ok()?.to_le_bytes());
        }
        for part in &parts {
            out.extend_from_slice(part);
        }
        Some(out)
    }
}

/// FSE-compress a weight list (RFC 8878 section 4.2.1.2). Two states share one
/// bitstream; even-indexed weights use the first, odd-indexed the second.
fn compress_weights(weights: &[u8]) -> Option<Vec<u8>> {
    if weights.len() < 2 || weights.iter().any(|&weight| weight > 11) {
        return None;
    }
    let mut counts = [0u32; 12];
    for &weight in weights {
        counts[usize::from(weight)] += 1;
    }
    let mut best: Option<Vec<u8>> = None;
    for accuracy in 5..=6 {
        let Some(norm) = normalize(&counts, accuracy) else {
            continue;
        };
        let Ok(table) = FseTable::build(&norm, accuracy) else {
            continue;
        };
        let encoder = FseEncoder::from_table(&table);
        let mut out = write_ncount(&norm, accuracy);
        out.extend_from_slice(&encode_weight_stream(&encoder, weights));
        if best
            .as_ref()
            .is_none_or(|current| out.len() < current.len())
        {
            best = Some(out);
        }
    }
    best
}

fn encode_weight_stream(encoder: &FseEncoder, weights: &[u8]) -> Vec<u8> {
    let count = weights.len();
    let mut writer = BitWriter::new();
    // The last two weights only fix the chain heads and emit no bits.
    let mut states = [0usize; 2];
    states[(count - 1) % 2] = encoder.head(usize::from(weights[count - 1]));
    states[(count - 2) % 2] = encoder.head(usize::from(weights[count - 2]));
    for index in (0..count - 2).rev() {
        let chain = index % 2;
        let (state, value, width) = encoder.step(usize::from(weights[index]), states[chain]);
        writer.put(value, width);
        states[chain] = state;
    }
    // The decoder reads state one first, so it is written last.
    writer.put(states[1] as u32, encoder.accuracy());
    writer.put(states[0] as u32, encoder.accuracy());
    writer.finish_backward()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::zstd::huffman::HuffmanTable;

    fn round_trip(literals: &[u8]) -> (Vec<u8>, bool) {
        let mut histogram = [0u32; 256];
        for &byte in literals {
            histogram[usize::from(byte)] += 1;
        }
        let table = HufTable::build(&histogram).unwrap();
        let description = table.description().expect("description fits");
        let (decoder_table, used) = HuffmanTable::parse(&description).unwrap();
        assert_eq!(used, description.len());
        let streams = table.encode_streams(literals, false).unwrap();
        let mut bits = crate::zstd::bits::BackwardBits::new(&streams).unwrap();
        let mut decoded = Vec::new();
        for _ in 0..literals.len() {
            decoded.push(decoder_table.decode(&mut bits).unwrap());
        }
        assert!(bits.exhausted());
        (decoded, description[0] < 128)
    }

    #[test]
    fn small_alphabets_round_trip_through_the_decoder_tables() {
        let (decoded, _) = round_trip(b"abracadabra abracadabra");
        assert_eq!(decoded, b"abracadabra abracadabra");
        let (decoded, _) = round_trip(&[1, 2]);
        assert_eq!(decoded, [1, 2]);
    }

    #[test]
    fn direct_and_fse_weight_descriptions_are_both_produced() {
        // Few symbols, flat distribution: the 4-bit direct form wins.
        let flat: Vec<u8> = (0..16u8).cycle().take(512).collect();
        let (decoded, fse) = round_trip(&flat);
        assert_eq!(decoded, flat);
        assert!(!fse, "flat sixteen-symbol table should use the direct form");

        // A skewed byte-wide distribution has many weights with few distinct
        // values, which the FSE form describes in far fewer bytes.
        let mut skewed = Vec::new();
        let mut state = 0x9e37_79b9u32;
        for _ in 0..20_000 {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            let r = (state >> 8) % 1000;
            skewed.push(match r {
                0..=499 => 7,
                500..=699 => 99,
                700..=849 => 200,
                _ => ((r * 7) % 251) as u8,
            });
        }
        let (decoded, fse) = round_trip(&skewed);
        assert_eq!(decoded, skewed);
        assert!(fse, "wide skewed table should use the FSE-compressed form");
    }

    #[test]
    fn four_stream_layout_has_a_three_entry_jump_table() {
        let literals: Vec<u8> = (0..4097u32).map(|i| (i * i % 13) as u8).collect();
        let mut histogram = [0u32; 256];
        for &byte in &literals {
            histogram[usize::from(byte)] += 1;
        }
        let table = HufTable::build(&histogram).unwrap();
        let streams = table.encode_streams(&literals, true).unwrap();
        let sizes: Vec<usize> = (0..3)
            .map(|i| usize::from(u16::from_le_bytes([streams[i * 2], streams[i * 2 + 1]])))
            .collect();
        assert!(sizes.iter().all(|&size| size > 0));
        assert!(sizes.iter().sum::<usize>() < streams.len());
    }
}
