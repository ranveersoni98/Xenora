// SPDX-License-Identifier: GPL-3.0-or-later
//! MSZIP block compression and RFC 1951 decoding.
//!
//! Compression currently emits valid stored DEFLATE blocks after the required
//! `CK` signature. Decompression implements stored, fixed-Huffman and dynamic
//! Huffman DEFLATE blocks. Cabinet extraction passes the preceding plaintext
//! as the sliding dictionary, as MSZIP requires.

use crate::{CompressError, Result};

const MAX_BLOCK: usize = 32 * 1024;

pub fn compress(input: &[u8]) -> Result<Vec<u8>> {
    let mut out = Vec::with_capacity(input.len() + input.len() / MAX_BLOCK * 7 + 2);
    if input.is_empty() {
        return Ok(out);
    }
    for chunk in input.chunks(MAX_BLOCK) {
        out.extend_from_slice(b"CK");
        deflate_store(chunk, &mut out);
    }
    Ok(out)
}

pub fn decompress(input: &[u8], expected: usize, dictionary: &[u8]) -> Result<Vec<u8>> {
    if input.len() < 2 || &input[..2] != b"CK" {
        return Err(CompressError::Corrupt);
    }
    let mut out = Vec::with_capacity(expected.min(crate::MAX_OUTPUT));
    let mut pos = 0;
    let mut history = dictionary.to_vec();
    while out.len() < expected {
        if input.get(pos..pos + 2) != Some(b"CK") {
            return Err(CompressError::Corrupt);
        }
        pos += 2;
        let remaining = expected - out.len();
        let target = remaining.min(MAX_BLOCK);
        let (chunk, used) = inflate(&input[pos..], target, &history)?;
        if chunk.len() != target || used == 0 {
            return Err(CompressError::Corrupt);
        }
        history.extend_from_slice(&chunk);
        if history.len() > MAX_BLOCK * 2 {
            let keep = history.split_off(history.len() - MAX_BLOCK);
            history = keep;
        }
        out.extend_from_slice(&chunk);
        pos += used;
    }
    Ok(out)
}

fn deflate_store(input: &[u8], out: &mut Vec<u8>) {
    let mut chunks: Vec<&[u8]> = input.chunks(65_535).collect();
    if chunks.is_empty() {
        chunks.push(&[]);
    }
    for (index, chunk) in chunks.iter().enumerate() {
        let last = index + 1 == chunks.len();
        // Stored block header: BFINAL and BTYPE=00 in the low bit positions,
        // then zero padding to the next byte boundary.
        out.push(u8::from(last));
        out.extend_from_slice(&(chunk.len() as u16).to_le_bytes());
        out.extend_from_slice(&(!(chunk.len() as u16)).to_le_bytes());
        out.extend_from_slice(chunk);
    }
}

struct Bits<'a> {
    input: &'a [u8],
    byte: usize,
    bit: u32,
}

impl<'a> Bits<'a> {
    fn new(input: &'a [u8]) -> Self {
        Self {
            input,
            byte: 0,
            bit: 0,
        }
    }
    fn bit(&mut self) -> Result<u32> {
        let byte = *self.input.get(self.byte).ok_or(CompressError::Truncated)?;
        let value = u32::from(byte >> self.bit) & 1;
        self.bit += 1;
        if self.bit == 8 {
            self.bit = 0;
            self.byte += 1;
        }
        Ok(value)
    }
    fn bits(&mut self, count: u32) -> Result<u32> {
        let mut value = 0u32;
        for shift in 0..count {
            value |= self.bit()? << shift;
        }
        Ok(value)
    }
    fn align(&mut self) {
        if self.bit != 0 {
            self.bit = 0;
            self.byte += 1;
        }
    }
    fn byte_pos(&self) -> usize {
        self.byte + usize::from(self.bit != 0)
    }
}

struct Huffman {
    counts: [u16; 16],
    symbols: Vec<u16>,
}

impl Huffman {
    fn build(lengths: &[u8]) -> Result<Self> {
        let mut counts = [0u16; 16];
        for &length in lengths {
            if length > 15 {
                return Err(CompressError::Corrupt);
            }
            counts[usize::from(length)] += 1;
        }
        if counts[0] as usize == lengths.len() {
            return Err(CompressError::Corrupt);
        }
        let mut offsets = [0usize; 16];
        for length in 1..15 {
            offsets[length + 1] = offsets[length] + usize::from(counts[length]);
        }
        let mut symbols = vec![0u16; lengths.len() - usize::from(counts[0])];
        for (symbol, &length) in lengths.iter().enumerate() {
            if length != 0 {
                symbols[offsets[usize::from(length)]] = symbol as u16;
                offsets[usize::from(length)] += 1;
            }
        }
        Ok(Self { counts, symbols })
    }

    fn decode(&self, bits: &mut Bits<'_>) -> Result<u16> {
        let mut code = 0u32;
        let mut first = 0u32;
        let mut index = 0usize;
        for length in 1..=15 {
            code |= bits.bit()?;
            let count = u32::from(self.counts[length]);
            if code >= first && code < first + count {
                return self
                    .symbols
                    .get(index + usize::try_from(code - first).unwrap())
                    .copied()
                    .ok_or(CompressError::Corrupt);
            }
            index += count as usize;
            first = (first + count) << 1;
            code <<= 1;
        }
        Err(CompressError::Corrupt)
    }
}

const LENGTH_BASE: [usize; 29] = [
    3, 4, 5, 6, 7, 8, 9, 10, 11, 13, 15, 17, 19, 23, 27, 31, 35, 43, 51, 59, 67, 83, 99, 115, 131,
    163, 195, 227, 258,
];
const LENGTH_EXTRA: [u32; 29] = [
    0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 4, 5, 5, 5, 5, 0,
];
const DIST_BASE: [usize; 30] = [
    1, 2, 3, 4, 5, 7, 9, 13, 17, 25, 33, 49, 65, 97, 129, 193, 257, 385, 513, 769, 1025, 1537,
    2049, 3073, 4097, 6145, 8193, 12289, 16385, 24577,
];
const DIST_EXTRA: [u32; 30] = [
    0, 0, 0, 0, 1, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6, 6, 7, 7, 8, 8, 9, 9, 10, 10, 11, 11, 12, 12, 13,
    13,
];

fn fixed_tables() -> Result<(&'static Huffman, &'static Huffman)> {
    static TABLES: std::sync::OnceLock<(Huffman, Huffman)> = std::sync::OnceLock::new();
    let tables = TABLES.get_or_init(|| {
        let (literal, distance) = build_fixed_tables().unwrap();
        (literal, distance)
    });
    Ok((&tables.0, &tables.1))
}

fn build_fixed_tables() -> Result<(Huffman, Huffman)> {
    let mut lit = [0u8; 288];
    for (index, item) in lit.iter_mut().enumerate() {
        *item = match index {
            0..=143 => 8,
            144..=255 => 9,
            256..=279 => 7,
            _ => 8,
        };
    }
    Ok((Huffman::build(&lit)?, Huffman::build(&[5u8; 32])?))
}

fn copy_match(out: &mut Vec<u8>, expected: usize, distance: usize, length: usize) -> Result<()> {
    if distance == 0 || distance > out.len() || length > expected - out.len() {
        return Err(CompressError::Corrupt);
    }
    let from = out.len() - distance;
    if distance >= length {
        out.extend_from_within(from..from + length);
    } else if distance == 1 {
        let byte = out[from];
        out.resize(out.len() + length, byte);
    } else {
        // An overlapping match repeats the pattern starting at `from`. Each
        // chunk doubles the already-written prefix that the next one may read,
        // so a long run costs a handful of memmoves instead of one push per
        // byte.
        let mut remaining = length;
        while remaining > 0 {
            let count = remaining.min(out.len() - from);
            out.extend_from_within(from..from + count);
            remaining -= count;
        }
    }
    Ok(())
}

fn inflate_codes(
    bits: &mut Bits<'_>,
    lit: &Huffman,
    dist: &Huffman,
    expected: usize,
    dictionary: &[u8],
    out: &mut Vec<u8>,
) -> Result<()> {
    loop {
        let symbol = lit.decode(bits)?;
        match symbol {
            0..=255 => {
                if out.len() == expected {
                    return Err(CompressError::Corrupt);
                }
                out.push(symbol as u8);
            }
            256 => {
                if out.len() == expected {
                    return Ok(());
                }
                return Err(CompressError::Corrupt);
            }
            257..=285 => {
                let index = usize::from(symbol - 257);
                let length = LENGTH_BASE[index] + bits.bits(LENGTH_EXTRA[index])? as usize;
                let dsym = usize::from(dist.decode(bits)?);
                if dsym >= DIST_BASE.len() {
                    return Err(CompressError::Corrupt);
                }
                let distance = DIST_BASE[dsym] + bits.bits(DIST_EXTRA[dsym])? as usize;
                if length > expected - out.len() {
                    return Err(CompressError::Corrupt);
                }
                if distance <= out.len() {
                    copy_match(out, expected, distance, length)?;
                } else {
                    // MSZIP permits the match to reach into the preceding
                    // block/dictionary. Resolve the virtual history
                    // (dictionary ++ out, growing with the match itself)
                    // through a stack buffer instead of allocating a
                    // concatenated copy per match.
                    let base = dictionary.len() + out.len();
                    if distance > base {
                        return Err(CompressError::Corrupt);
                    }
                    let mut staged = [0u8; 258];
                    for index in 0..length {
                        let virtual_pos = base - distance + index;
                        staged[index] = if virtual_pos < dictionary.len() {
                            dictionary[virtual_pos]
                        } else if virtual_pos < base {
                            out[virtual_pos - dictionary.len()]
                        } else {
                            staged[virtual_pos - base]
                        };
                    }
                    out.extend_from_slice(&staged[..length]);
                }
            }
            _ => return Err(CompressError::Corrupt),
        }
    }
}

/// Inflate one raw DEFLATE stream until exactly `expected` bytes are produced.
/// Returns the plaintext and the consumed byte count rounded up from the final
/// bit position.
pub fn inflate(input: &[u8], expected: usize, dictionary: &[u8]) -> Result<(Vec<u8>, usize)> {
    if expected > crate::MAX_OUTPUT {
        return Err(CompressError::OutputTooLarge);
    }
    let mut bits = Bits::new(input);
    let mut out = Vec::with_capacity(expected);
    loop {
        if out.len() == expected {
            return Ok((out, bits.byte_pos()));
        }
        let final_block = bits.bit()?;
        let kind = bits.bits(2)?;
        match kind {
            0 => {
                bits.align();
                let len = bits.bits(16)? as usize;
                let nlen = bits.bits(16)? as usize;
                if len ^ nlen != 0xffff {
                    return Err(CompressError::Corrupt);
                }
                if len > expected - out.len() {
                    return Err(CompressError::Corrupt);
                }
                let start = bits.byte;
                let bytes = input
                    .get(start..start + len)
                    .ok_or(CompressError::Truncated)?;
                out.extend_from_slice(bytes);
                bits.byte += len;
            }
            1 => {
                let (lit, dist) = fixed_tables()?;
                inflate_codes(&mut bits, lit, dist, expected, dictionary, &mut out)?;
            }
            2 => {
                let hlit = bits.bits(5)? as usize + 257;
                let hdist = bits.bits(5)? as usize + 1;
                let hclen = bits.bits(4)? as usize + 4;
                if hlit > 286 || hdist > 32 {
                    return Err(CompressError::Corrupt);
                }
                const ORDER: [usize; 19] = [
                    16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15,
                ];
                let mut code_lengths = [0u8; 19];
                for index in 0..hclen {
                    code_lengths[ORDER[index]] = bits.bits(3)? as u8;
                }
                let code_table = Huffman::build(&code_lengths)?;
                let mut lengths = vec![0u8; hlit + hdist];
                let mut index = 0usize;
                while index < lengths.len() {
                    let symbol = code_table.decode(&mut bits)?;
                    match symbol {
                        0..=15 => {
                            lengths[index] = symbol as u8;
                            index += 1;
                        }
                        16 => {
                            if index == 0 {
                                return Err(CompressError::Corrupt);
                            }
                            let repeat = 3 + bits.bits(2)? as usize;
                            let value = lengths[index - 1];
                            if index + repeat > lengths.len() {
                                return Err(CompressError::Corrupt);
                            }
                            for _ in 0..repeat {
                                lengths[index] = value;
                                index += 1;
                            }
                        }
                        17 | 18 => {
                            let repeat = if symbol == 17 {
                                3 + bits.bits(3)? as usize
                            } else {
                                11 + bits.bits(7)? as usize
                            };
                            if index + repeat > lengths.len() {
                                return Err(CompressError::Corrupt);
                            }
                            index += repeat;
                        }
                        _ => return Err(CompressError::Corrupt),
                    }
                }
                let lit = Huffman::build(&lengths[..hlit])?;
                let dist = Huffman::build(&lengths[hlit..])?;
                inflate_codes(&mut bits, &lit, &dist, expected, dictionary, &mut out)?;
            }
            _ => return Err(CompressError::Corrupt),
        }
        if final_block != 0 && out.len() != expected {
            return Err(CompressError::Corrupt);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{compress, decompress, inflate};

    #[test]
    fn stored_round_trip() {
        let input = b"abcabcabcabc";
        let compressed = compress(input).unwrap();
        assert_eq!(decompress(&compressed, input.len(), b"").unwrap(), input);
    }

    /// The original byte-at-a-time match copy, kept as the independent
    /// reference the chunked implementation must agree with exactly.
    fn copy_match_byte_at_a_time(out: &mut Vec<u8>, distance: usize, length: usize) {
        for _ in 0..length {
            let byte = out[out.len() - distance];
            out.push(byte);
        }
    }

    #[test]
    fn match_copy_is_byte_identical_for_every_distance_and_length() {
        for distance in 1..=64 {
            for length in 1..=300 {
                let seed: Vec<u8> = (0..200u32).map(|index| (index * 7 + 3) as u8).collect();
                let mut chunked = seed.clone();
                let mut reference = seed;
                let expected = chunked.len() + length;
                super::copy_match(&mut chunked, expected, distance, length).unwrap();
                copy_match_byte_at_a_time(&mut reference, distance, length);
                assert_eq!(chunked, reference, "distance {distance} length {length}");
            }
        }
    }

    #[test]
    fn fixed_deflate_vector() {
        // `printf abc | zlib-flate -compress` style fixed/raw stream generated
        // independently as a deterministic fixture: deflate stored form would
        // differ, so this exercises the Huffman path.
        let compressed = [0x4b, 0x4c, 0x4a, 0x06, 0x00];
        let (out, _) = inflate(&compressed, 3, b"").unwrap();
        assert_eq!(out, b"abc");
    }
}
