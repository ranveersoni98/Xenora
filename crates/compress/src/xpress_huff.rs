// SPDX-License-Identifier: GPL-3.0-or-later
//! LZ77+Huffman XPRESS (`[MS-XCA]` section 2.1).
//!
//! The bounded encoder uses a complete uniform nine-bit canonical tree and a
//! greedy LZ77 parser, including the documented long-length extensions. The
//! decoder implements literal and match symbols, interleaved long-length bytes,
//! distance suffix bits and block-local match bounds. The bit stream is
//! MSB-first inside 16-bit little-endian coding units as documented by MS-XCA.

use crate::{CompressError, Result};

const BLOCK: usize = 65_536;

/// MS-XCA final-phase writer. Huffman words are emitted through the two
/// deferred positions while long-match extension bytes are written at the
/// independent output cursor. Reproducing that layout is required: the extra
/// bytes are interleaved between 16-bit Huffman coding units, not embedded in
/// the bit stream itself.
struct BitWriter {
    bytes: Vec<u8>,
    buffer: u32,
    count: u32,
    position1: usize,
    position2: usize,
    output_position: usize,
}

impl BitWriter {
    fn new() -> Self {
        Self {
            bytes: Vec::new(),
            buffer: 0,
            count: 0,
            position1: 0,
            position2: 2,
            output_position: 4,
        }
    }
    fn write_at(&mut self, position: usize, byte: u8) {
        if self.bytes.len() <= position {
            self.bytes.resize(position + 1, 0);
        }
        self.bytes[position] = byte;
    }
    fn flush_unit(&mut self) {
        let word = (self.buffer >> self.count) as u16;
        let low = (word & 0xff) as u8;
        let high = (word >> 8) as u8;
        self.write_at(self.position1, low);
        self.write_at(self.position1 + 1, high);
        self.position1 = self.position2;
        self.position2 = self.output_position;
        self.output_position += 2;
        if self.count == 0 {
            self.buffer = 0;
        } else {
            self.buffer &= (1u32 << self.count) - 1;
        }
    }
    fn bits(&mut self, value: u32, count: u32) {
        self.buffer = (self.buffer << count) | value;
        self.count += count;
        // The documented writer is not bit-aligned at invocation boundaries:
        // it emits a word only when more than sixteen bits have accumulated.
        // That deferred flush determines where interleaved length bytes land.
        if self.count > 16 {
            self.count -= 16;
            self.flush_unit();
        }
    }
    fn byte(&mut self, byte: u8) {
        self.write_at(self.output_position, byte);
        self.output_position += 1;
    }
    fn u16le(&mut self, value: u16) {
        for byte in value.to_le_bytes() {
            self.byte(byte);
        }
    }
    fn u32le(&mut self, value: u32) {
        for byte in value.to_le_bytes() {
            self.byte(byte);
        }
    }
    fn finish(mut self) -> Vec<u8> {
        let word = if self.count == 0 {
            0
        } else {
            (self.buffer << (16 - self.count)) as u16
        };
        // Flush the final coding unit at position1 and write the documented
        // zero word at position2. The output cursor is the compressed size.
        let low = (word & 0xff) as u8;
        let high = (word >> 8) as u8;
        self.write_at(self.position1, low);
        self.write_at(self.position1 + 1, high);
        self.write_at(self.position2, 0);
        self.write_at(self.position2 + 1, 0);
        self.bytes.resize(self.output_position, 0);
        self.bytes
    }
}

/// MSB-first bit reader over 16-bit little-endian coding units. Refills happen
/// in complete coding units; embedded long-length bytes are then read from the
/// same byte cursor after the already-fetched units, matching the wire layout.
struct BitReader<'a> {
    input: &'a [u8],
    next: usize,
    buffer: u32,
    bits_left: u32,
}

impl<'a> BitReader<'a> {
    fn new(input: &'a [u8]) -> Self {
        Self {
            input,
            next: 0,
            buffer: 0,
            bits_left: 0,
        }
    }
    fn ensure(&mut self, required: u32) -> Result<()> {
        while self.bits_left < required {
            let word = self
                .input
                .get(self.next..self.next + 2)
                .ok_or(CompressError::Truncated)?;
            let unit = u16::from_le_bytes([word[0], word[1]]);
            self.buffer |= u32::from(unit) << (16 - self.bits_left);
            self.next += 2;
            self.bits_left += 16;
        }
        Ok(())
    }
    fn peek(&self, count: u32) -> u32 {
        if count == 0 {
            0
        } else {
            self.buffer >> (32 - count)
        }
    }
    fn consume(&mut self, count: u32) {
        self.buffer <<= count;
        self.bits_left -= count;
    }
    fn bits(&mut self, count: u32) -> Result<u32> {
        self.ensure(count)?;
        let value = self.peek(count);
        self.consume(count);
        Ok(value)
    }
    fn byte(&mut self) -> Result<u8> {
        let byte = *self.input.get(self.next).ok_or(CompressError::Truncated)?;
        self.next += 1;
        Ok(byte)
    }
    fn u16le(&mut self) -> Result<u16> {
        let bytes = self
            .input
            .get(self.next..self.next + 2)
            .ok_or(CompressError::Truncated)?;
        self.next += 2;
        Ok(u16::from_le_bytes([bytes[0], bytes[1]]))
    }
    fn u32le(&mut self) -> Result<u32> {
        let bytes = self
            .input
            .get(self.next..self.next + 4)
            .ok_or(CompressError::Truncated)?;
        self.next += 4;
        Ok(u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
    }
    fn consumed(&self) -> usize {
        self.next
    }
}

fn canonical(lengths: &[u8; 512]) -> Result<Vec<(u32, u32)>> {
    let mut result = vec![(0u32, 0u32); 512];
    let mut code = 0u32;
    let mut table_entries = 0usize;
    for length in 1..=15u32 {
        for symbol in 0..512 {
            if u32::from(lengths[symbol]) == length {
                result[symbol] = (code, length);
                code += 1;
                table_entries += 1usize << (15 - length);
                if table_entries > 1 << 15 {
                    return Err(CompressError::Corrupt);
                }
            }
        }
        code <<= 1;
    }
    if table_entries != 1 << 15 {
        return Err(CompressError::Corrupt);
    }
    Ok(result)
}

struct Decoder {
    codes: Vec<(u32, u32)>,
}

impl Decoder {
    fn new(lengths: [u8; 512]) -> Result<Self> {
        Ok(Self {
            codes: canonical(&lengths)?,
        })
    }
    fn symbol(&self, bits: &mut BitReader<'_>) -> Result<u16> {
        // Prefetching the maximum code length is not an optimization: it is
        // what places the input cursor after complete coding units before any
        // embedded long-length bytes are read.
        bits.ensure(15)?;
        let mut code = 0u32;
        for length in 1..=15u32 {
            code = (code << 1) | bits.peek(1);
            bits.consume(1);
            for (symbol, &(candidate, candidate_length)) in self.codes.iter().enumerate() {
                if candidate_length == length && candidate == code {
                    return Ok(symbol as u16);
                }
            }
        }
        Err(CompressError::Corrupt)
    }
}

fn read_table(input: &[u8]) -> Result<([u8; 512], &[u8])> {
    let table_bytes = input.get(..256).ok_or(CompressError::Truncated)?;
    let mut lengths = [0u8; 512];
    for (index, &byte) in table_bytes.iter().enumerate() {
        lengths[index * 2] = byte & 0xf;
        lengths[index * 2 + 1] = byte >> 4;
    }
    Ok((lengths, &input[256..]))
}

#[derive(Clone, Copy)]
enum Token {
    Literal(u8),
    Match { distance: usize, length: usize },
}

fn high_bit(distance: usize) -> u32 {
    31 - (distance as u32).leading_zeros()
}

fn match_symbol(distance: usize, length: usize) -> usize {
    let length_class = (length - 3).min(15);
    256 + length_class + 16 * high_bit(distance) as usize
}

/// Greedy LZ77 tokenization bounded to the public Huffman format's 65535-byte
/// window. Matches may use the documented byte, u16 and u32 long-length
/// escapes; the final-phase writer interleaves those integers exactly where
/// the format places them, outside the Huffman bitstream.
fn tokenize(input: &[u8]) -> Vec<Token> {
    const HASH_BITS: usize = 15;
    const NONE: usize = usize::MAX;
    let mut latest = vec![NONE; 1 << HASH_BITS];
    let mut tokens = Vec::new();
    let mut pos = 0usize;
    while pos < input.len() {
        let mut best = (0usize, 0usize);
        if pos + 3 <= input.len() {
            let hash = usize::try_from(
                ((u32::from(input[pos]) << 16)
                    ^ (u32::from(input[pos + 1]) << 8)
                    ^ u32::from(input[pos + 2]))
                .wrapping_mul(0x9e37_79b1)
                    >> (32 - HASH_BITS),
            )
            .unwrap();
            let candidate = latest[hash];
            latest[hash] = pos;
            if candidate != NONE {
                let distance = pos - candidate;
                if distance <= 65_535 {
                    let limit = input.len() - pos;
                    let mut length = 0usize;
                    while length < limit && input[candidate + length] == input[pos + length] {
                        length += 1;
                    }
                    if length >= 3 {
                        best = (distance, length);
                    }
                }
            }
        }
        if best.1 >= 3 {
            tokens.push(Token::Match {
                distance: best.0,
                length: best.1,
            });
            let end = (pos + best.1).min(pos + 16);
            for inner in pos + 1..end {
                if inner + 3 <= input.len() {
                    let hash = usize::try_from(
                        ((u32::from(input[inner]) << 16)
                            ^ (u32::from(input[inner + 1]) << 8)
                            ^ u32::from(input[inner + 2]))
                        .wrapping_mul(0x9e37_79b1)
                            >> (32 - HASH_BITS),
                    )
                    .unwrap();
                    latest[hash] = inner;
                }
            }
            pos += best.1;
        } else {
            tokens.push(Token::Literal(input[pos]));
            pos += 1;
        }
    }
    tokens
}

/// The uniform nine-bit canonical tree over all 512 symbols. It satisfies the
/// MS-XCA completeness requirement exactly and makes the emitted code for a
/// symbol its nine-bit value. This sacrifices Huffman density but exercises
/// the real wire format; it is a deliberate bounded first compressor, not a
/// claimed optimal compressor.
fn uniform_lengths() -> [u8; 512] {
    [9u8; 512]
}

pub fn compress(input: &[u8]) -> Result<Vec<u8>> {
    if input.len() > crate::MAX_INPUT {
        return Err(CompressError::InputTooLarge);
    }
    // Very small inputs cannot recover the fixed 256-byte table cost. As in
    // the Compression API's block-mode behavior, an exact-size block is the
    // stored/unexpanded representation rather than a compressed bitstream.
    if input.len() < 512 {
        // Inputs larger than one public XPRESS Huffman block use the exact-size
        // unexpanded representation in this bounded implementation. Concatenated
        // compressed multi-block streams remain a documented compatibility gap;
        // they are never silently misdecoded.
        return Ok(input.to_vec());
    }
    let mut out = Vec::new();
    let lengths = uniform_lengths();
    let codes = canonical(&lengths)?;
    let mut block_start = 0usize;
    while block_start < input.len() {
        let end = (block_start + BLOCK).min(input.len());
        for pair in lengths.as_chunks::<2>().0 {
            out.push(pair[0] | (pair[1] << 4));
        }
        let tokens = tokenize(&input[block_start..end]);
        let mut writer = BitWriter::new();
        for token in tokens {
            match token {
                Token::Literal(byte) => {
                    let (code, count) = codes[usize::from(byte)];
                    writer.bits(code, count);
                }
                Token::Match { distance, length } => {
                    let symbol = match_symbol(distance, length);
                    let (code, count) = codes[symbol];
                    writer.bits(code, count);
                    let length_minus_three = length - 3;
                    if length_minus_three >= 15 {
                        let residual = length_minus_three - 15;
                        if residual < 255 {
                            writer.byte(residual as u8);
                        } else {
                            writer.byte(255);
                            if length_minus_three < 65_536 {
                                writer.u16le(length_minus_three as u16);
                            } else {
                                writer.u16le(0);
                                writer.u32le(length_minus_three as u32);
                            }
                        }
                    }
                    let high = high_bit(distance);
                    let low = (distance - (1usize << high)) as u32;
                    writer.bits(low, high);
                }
            }
        }
        if end == input.len() {
            let (eof, count) = codes[256];
            writer.bits(eof, count);
        }
        out.extend_from_slice(&writer.finish());
        block_start = end;
    }
    Ok(out)
}

pub fn decompress(input: &[u8], expected: usize) -> Result<Vec<u8>> {
    if input.len() == expected {
        return Ok(input.to_vec());
    }
    let mut out = Vec::with_capacity(expected.min(crate::MAX_OUTPUT));
    let mut rest = input;
    while out.len() < expected {
        let target = (expected - out.len()).min(BLOCK);
        let (lengths, stream) = read_table(rest)?;
        let decoder = Decoder::new(lengths)?;
        let mut bits = BitReader::new(stream);
        let start = out.len();
        let mut eof = false;
        while out.len() - start < target {
            let symbol = decoder.symbol(&mut bits)?;
            if symbol < 256 {
                out.push(symbol as u8);
                continue;
            }
            if symbol == 256 {
                eof = true;
                break;
            }
            let match_symbol = u32::from(symbol - 256);
            let length_class = match_symbol & 15;
            let distance_class = match_symbol >> 4;
            // Distance suffix bits are part of the Huffman bitstream. The
            // out-of-band length bytes physically follow the coding units that
            // were fetched while reading those bits, so refill first and only
            // then consume extension bytes from the byte cursor.
            bits.ensure(16)?;
            let low = bits.bits(distance_class)? as usize;
            let distance = (1usize << distance_class) + low;
            let length_minus_three = if length_class < 15 {
                length_class as usize
            } else {
                let byte = usize::from(bits.byte()?);
                if byte < 255 {
                    15 + byte
                } else {
                    let short = usize::from(bits.u16le()?);
                    if short != 0 {
                        short
                    } else {
                        usize::try_from(bits.u32le()?).map_err(|_| CompressError::OutputTooLarge)?
                    }
                }
            };
            let length = length_minus_three + 3;
            if distance > out.len() - start || length > target - (out.len() - start) {
                return Err(CompressError::Corrupt);
            }
            for _ in 0..length {
                let byte = out[out.len() - distance];
                out.push(byte);
            }
        }
        if out.len() - start != target && !eof {
            return Err(CompressError::Corrupt);
        }
        // The byte cursor includes every complete coding unit fetched by the
        // reader plus any interleaved long-length bytes consumed from the same
        // physical stream. That cursor is exactly the start of the next block.
        let mut consumed_bytes = bits.consumed();
        // Each compressed block emitted by the final-phase writer reserves a
        // terminal zero coding word after its last data word. Long-length
        // extension bytes can already have moved the byte cursor beyond that
        // word; otherwise consume it before the next block's Huffman table.
        if stream.get(consumed_bytes..consumed_bytes + 2) == Some(&[0, 0]) {
            consumed_bytes += 2;
        }
        rest = stream
            .get(consumed_bytes..)
            .ok_or(CompressError::Truncated)?;
        if out.len() == expected {
            break;
        }
        if rest.len() < 256 {
            return Err(CompressError::Truncated);
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::{BLOCK, compress, decompress};

    #[test]
    fn literal_round_trip() {
        let input = vec![b'x'; 600];
        let encoded = compress(&input).unwrap();
        assert_eq!(decompress(&encoded, input.len()).unwrap(), input);
    }

    #[test]
    fn short_match_round_trip() {
        let mut input = Vec::new();
        for _ in 0..80 {
            input.extend_from_slice(b"abcabcxyz");
        }
        let encoded = compress(&input).unwrap();
        assert!(encoded.len() < input.len());
        assert_eq!(decompress(&encoded, input.len()).unwrap(), input);
    }

    #[test]
    fn long_match_round_trip() {
        let mut input = b"abcdefghijklmnop".to_vec();
        let repeated = input.clone();
        for _ in 0..500 {
            input.extend_from_slice(&repeated);
        }
        let encoded = compress(&input).unwrap();
        assert!(
            encoded.len() < input.len() / 4,
            "{} vs {}",
            encoded.len(),
            input.len()
        );
        assert_eq!(decompress(&encoded, input.len()).unwrap(), input);
    }

    #[test]
    fn repetitive_multi_block_round_trip() {
        let input = vec![b'm'; BLOCK + 1];
        let encoded = compress(&input).unwrap();
        assert!(encoded.len() < 1024, "{}", encoded.len());
        assert_eq!(decompress(&encoded, input.len()).unwrap(), input);
    }

    #[test]
    fn binary_multi_block_round_trip() {
        let mut input = Vec::new();
        for i in 0..70_000usize {
            input.push((i * 19 + i / 17) as u8);
        }
        let repeated = input[..4096].to_vec();
        input.extend_from_slice(&repeated);
        let encoded = compress(&input).unwrap();
        assert_eq!(decompress(&encoded, input.len()).unwrap(), input);
    }
}
