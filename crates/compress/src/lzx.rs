// SPDX-License-Identifier: GPL-3.0-or-later
//! LZX decoder for Cabinet folders.
//!
//! LZX is an LZ77 scheme with three block types (verbatim, aligned offset and
//! uncompressed), Huffman-coded literals, lengths and match positions, three
//! remembered "repeat" offsets, and an optional x86 `CALL` (opcode `E8`)
//! address translation applied per 32 KiB frame. In a Cabinet one folder is
//! one LZX stream, and every CFDATA block is one 32 768-byte frame of it.
//!
//! Written from the public description of the format in Microsoft's
//! documentation (MS-PATCH, which includes the base LZX format used by CAB).
//! Window sizes 2^15 to 2^21 are supported, as used in Cabinets.
//!
//! The decoder keeps the whole decoded stream in one growing buffer owned by
//! the caller and treats it as the window, so a match offset is valid when it
//! is no larger than both the window size and the bytes produced so far.

use crate::{CompressError, Result};

/// Uncompressed bytes per frame (one CFDATA block).
pub const FRAME_SIZE: usize = 32 * 1024;

const MIN_MATCH: usize = 2;
const NUM_CHARS: usize = 256;
const LENGTH_SYMBOLS: usize = 249;
const PRETREE_SYMBOLS: usize = 20;
const ALIGNED_SYMBOLS: usize = 8;
const MAX_CODE_LENGTH: usize = 16;
const MAX_SLOTS: usize = 51;
/// Frames beyond this count are not E8-translated.
const E8_FRAME_LIMIT: u32 = 32_768;

/// Number of position slots for a window of `1 << bits` bytes.
fn position_slots(window_bits: u32) -> Option<usize> {
    match window_bits {
        15 => Some(30),
        16 => Some(32),
        17 => Some(34),
        18 => Some(36),
        19 => Some(38),
        20 => Some(42),
        21 => Some(50),
        _ => None,
    }
}

/// Footer bits of a position slot.
fn extra_bits(slot: usize) -> u32 {
    if slot < 4 {
        0
    } else {
        ((slot >> 1) - 1).min(17) as u32
    }
}

/// First "formatted offset" of each position slot.
fn position_bases() -> [u32; MAX_SLOTS] {
    let mut bases = [0u32; MAX_SLOTS];
    for slot in 1..MAX_SLOTS {
        bases[slot] = bases[slot - 1] + (1 << extra_bits(slot - 1));
    }
    bases
}

// ---------------------------------------------------------------------------
// Bit reader: 16-bit little-endian words, bits taken most significant first.
// ---------------------------------------------------------------------------

struct Bits<'a> {
    data: &'a [u8],
    /// Next unread byte (may run past the end once phantom words are used).
    pos: usize,
    /// The buffered bits, left-aligned: the next bit to read is bit 63 and
    /// the `count` valid bits occupy the top of the word. Bits below them are
    /// always zero, so consuming is a shift and peeking is a shift.
    acc: u64,
    count: u32,
    /// Phantom zero bits at the bottom of the buffer, loaded past the end of
    /// the data; consuming them is an error.
    phantom: u32,
}

impl<'a> Bits<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self {
            data,
            pos: 0,
            acc: 0,
            count: 0,
            phantom: 0,
        }
    }

    fn fill(&mut self, need: u32) {
        while self.count < need {
            let word = match self.data.get(self.pos..self.pos + 2) {
                Some(pair) => u16::from_le_bytes([pair[0], pair[1]]),
                None => {
                    let low = self.data.get(self.pos).copied();
                    let high = self.data.get(self.pos + 1).copied();
                    if low.is_none() {
                        self.phantom += 16;
                    }
                    u16::from(low.unwrap_or(0)) | u16::from(high.unwrap_or(0)) << 8
                }
            };
            self.pos += 2;
            self.acc |= u64::from(word) << (48 - self.count);
            self.count += 16;
        }
    }

    /// The next `n` (1 to 16) bits without consuming them.
    fn peek(&mut self, n: u32) -> u32 {
        self.fill(n);
        (self.acc >> (64 - n)) as u32
    }

    fn consume(&mut self, n: u32) -> Result<()> {
        self.acc <<= n;
        self.count -= n;
        if self.count < self.phantom {
            return Err(CompressError::Truncated);
        }
        Ok(())
    }

    fn read(&mut self, n: u32) -> Result<u32> {
        if n == 0 {
            return Ok(0);
        }
        let value = self.peek(n);
        self.consume(n)?;
        Ok(value)
    }

    /// Read up to 32 bits.
    fn read_wide(&mut self, n: u32) -> Result<u32> {
        if n <= 16 {
            return self.read(n);
        }
        let high = self.read(n - 16)?;
        Ok(high << 16 | self.read(16)?)
    }

    /// Drop the bits that complete the current 16-bit word.
    fn align_word(&mut self) -> Result<()> {
        self.consume(self.count % 16)
    }

    /// Byte offset of the next unread bit; only meaningful on a word boundary.
    fn byte_position(&self) -> usize {
        self.pos - (self.count / 8) as usize
    }

    /// Resume reading bits at `byte`.
    fn reset_to(&mut self, byte: usize) {
        self.pos = byte;
        self.acc = 0;
        self.count = 0;
        self.phantom = 0;
    }
}

// ---------------------------------------------------------------------------
// Canonical Huffman tables, codes read most significant bit first.
// ---------------------------------------------------------------------------

const FAST_BITS: u32 = 10;

struct Huffman {
    fast: Vec<u16>,
    counts: [u16; MAX_CODE_LENGTH + 1],
    symbols: Vec<u16>,
}

impl Huffman {
    /// Over-subscribed code lengths are rejected. Incomplete (including
    /// empty) codes are accepted; reaching an unassigned code while decoding
    /// is an error.
    fn build(lengths: &[u8]) -> Result<Self> {
        let mut counts = [0u16; MAX_CODE_LENGTH + 1];
        for &length in lengths {
            if usize::from(length) > MAX_CODE_LENGTH {
                return Err(CompressError::Corrupt);
            }
            counts[usize::from(length)] += 1;
        }
        counts[0] = 0;
        let mut left = 1i32;
        for count in &counts[1..] {
            left = (left << 1) - i32::from(*count);
            if left < 0 {
                return Err(CompressError::Corrupt);
            }
        }
        let mut offsets = [0usize; MAX_CODE_LENGTH + 2];
        for length in 1..=MAX_CODE_LENGTH {
            offsets[length + 1] = offsets[length] + usize::from(counts[length]);
        }
        let mut symbols = vec![0u16; offsets[MAX_CODE_LENGTH + 1]];
        let mut next_code = [0u32; MAX_CODE_LENGTH + 2];
        let mut code = 0u32;
        for length in 1..=MAX_CODE_LENGTH {
            code = (code + u32::from(counts[length - 1])) << 1;
            next_code[length] = code;
        }
        let mut fast = vec![0u16; 1 << FAST_BITS];
        for (symbol, &length) in lengths.iter().enumerate() {
            if length == 0 {
                continue;
            }
            let length = usize::from(length);
            symbols[offsets[length]] = symbol as u16;
            offsets[length] += 1;
            let code = next_code[length];
            next_code[length] += 1;
            if length as u32 <= FAST_BITS {
                let shift = FAST_BITS - length as u32;
                let first = (code << shift) as usize;
                let entry = ((length as u16) << 11) | symbol as u16;
                fast[first..first + (1 << shift)].fill(entry);
            }
        }
        Ok(Self {
            fast,
            counts,
            symbols,
        })
    }

    fn decode(&self, bits: &mut Bits<'_>) -> Result<usize> {
        let window = bits.peek(16);
        let entry = self.fast[(window >> (16 - FAST_BITS)) as usize];
        if entry != 0 {
            bits.consume(u32::from(entry >> 11))?;
            return Ok(usize::from(entry & 0x7ff));
        }
        let mut code = 0u32;
        let mut first = 0u32;
        let mut index = 0usize;
        for length in 1..=MAX_CODE_LENGTH {
            code = (code << 1) | ((window >> (16 - length)) & 1);
            let count = u32::from(self.counts[length]);
            if code < first + count {
                bits.consume(length as u32)?;
                return Ok(usize::from(self.symbols[index + (code - first) as usize]));
            }
            index += count as usize;
            first = (first + count) << 1;
        }
        Err(CompressError::Corrupt)
    }
}

/// Read `lengths[first..last]` as deltas against their previous values, using
/// a freshly transmitted pre-tree.
fn read_lengths(bits: &mut Bits<'_>, lengths: &mut [u8], first: usize, last: usize) -> Result<()> {
    let mut pretree_lengths = [0u8; PRETREE_SYMBOLS];
    for length in &mut pretree_lengths {
        *length = bits.read(4)? as u8;
    }
    let pretree = Huffman::build(&pretree_lengths)?;
    let mut index = first;
    while index < last {
        let symbol = pretree.decode(bits)?;
        match symbol {
            0..=16 => {
                lengths[index] = ((u32::from(lengths[index]) + 17 - symbol as u32) % 17) as u8;
                index += 1;
            }
            17 | 18 => {
                let run = if symbol == 17 {
                    bits.read(4)? as usize + 4
                } else {
                    bits.read(5)? as usize + 20
                };
                if index + run > last {
                    return Err(CompressError::Corrupt);
                }
                lengths[index..index + run].fill(0);
                index += run;
            }
            19 => {
                let run = bits.read(1)? as usize + 4;
                let delta = pretree.decode(bits)?;
                if delta > 16 || index + run > last {
                    return Err(CompressError::Corrupt);
                }
                let value = ((u32::from(lengths[index]) + 17 - delta as u32) % 17) as u8;
                lengths[index..index + run].fill(value);
                index += run;
            }
            _ => return Err(CompressError::Corrupt),
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Decoder
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Verbatim,
    Aligned,
    Uncompressed,
}

struct Block {
    kind: Kind,
    /// Uncompressed bytes of this block still to be produced.
    remaining: usize,
    /// Size of the block, for the odd-length pad of uncompressed blocks.
    size: usize,
    main: Option<Huffman>,
    length: Option<Huffman>,
    aligned: Option<Huffman>,
}

/// An LZX stream decoder. Create one per folder with the whole compressed
/// folder (every CFDATA payload concatenated) and call
/// [`decode_frame`](Self::decode_frame) once per CFDATA block.
pub struct LzxDecoder<'a> {
    bits: Bits<'a>,
    window_size: usize,
    bases: [u32; MAX_SLOTS],
    main_lengths: Vec<u8>,
    length_lengths: Vec<u8>,
    repeats: [usize; 3],
    header_read: bool,
    /// Zero disables the E8 translation.
    translation_size: u32,
    frame: u32,
    /// The decoded stream before the E8 translation. Matches copy from this,
    /// never from the translated output.
    raw: Vec<u8>,
    /// Length of `raw` that completes the frames decoded so far.
    target: usize,
    block: Option<Block>,
    /// The previous block was an uncompressed block of odd length, so one
    /// pad byte precedes the next block header.
    pad_pending: bool,
}

impl<'a> LzxDecoder<'a> {
    /// `window_bits` is 15 to 21; in a Cabinet it is the high byte of the
    /// folder's compression type word.
    pub fn new(window_bits: u32, stream: &'a [u8]) -> Result<Self> {
        let slots = position_slots(window_bits).ok_or(CompressError::Unsupported)?;
        Ok(Self {
            bits: Bits::new(stream),
            window_size: 1 << window_bits,
            bases: position_bases(),
            main_lengths: vec![0; NUM_CHARS + 8 * slots],
            length_lengths: vec![0; LENGTH_SYMBOLS],
            repeats: [1; 3],
            header_read: false,
            translation_size: 0,
            frame: 0,
            raw: Vec::new(),
            target: 0,
            block: None,
            pad_pending: false,
        })
    }

    /// Decode the next frame of `frame_len` uncompressed bytes (1 to 32 768)
    /// and append them, after the E8 translation, to `out`.
    pub fn decode_frame(&mut self, frame_len: usize, out: &mut Vec<u8>) -> Result<()> {
        if frame_len == 0 || frame_len > FRAME_SIZE {
            return Err(CompressError::Corrupt);
        }
        let frame_start = self.target;
        // A match may run a few bytes into the next frame; those bytes are
        // already in `raw` and count towards the next frame.
        self.target = frame_start + frame_len;
        if !self.header_read {
            if self.bits.read(1)? == 1 {
                let high = self.bits.read(16)?;
                self.translation_size = high << 16 | self.bits.read(16)?;
            }
            self.header_read = true;
        }
        while self.raw.len() < self.target {
            if self.block.is_none() {
                self.start_block()?;
            }
            self.run_block()?;
        }
        // Every frame ends on a 16-bit boundary of the compressed stream.
        self.bits.align_word()?;
        let start = out.len();
        out.extend_from_slice(&self.raw[frame_start..frame_start + frame_len]);
        if self.translation_size != 0 && self.frame < E8_FRAME_LIMIT && frame_len > 10 {
            undo_e8(
                &mut out[start..],
                frame_start as i64,
                i64::from(self.translation_size),
            );
        }
        self.frame += 1;
        Ok(())
    }

    /// Bytes decoded so far, including any that a match carried past the end
    /// of the last frame.
    pub fn decoded_len(&self) -> usize {
        self.raw.len()
    }

    fn start_block(&mut self) -> Result<()> {
        if self.pad_pending {
            // The bit buffer is empty after a stored block's bytes.
            let at = self.bits.byte_position();
            if at >= self.bits.data.len() {
                return Err(CompressError::Truncated);
            }
            self.bits.reset_to(at + 1);
            self.pad_pending = false;
        }
        let kind = match self.bits.read(3)? {
            1 => Kind::Verbatim,
            2 => Kind::Aligned,
            3 => Kind::Uncompressed,
            _ => return Err(CompressError::Corrupt),
        };
        let high = self.bits.read(16)? as usize;
        let size = high << 8 | self.bits.read(8)? as usize;
        if size == 0 {
            return Err(CompressError::Corrupt);
        }
        let mut block = Block {
            kind,
            remaining: size,
            size,
            main: None,
            length: None,
            aligned: None,
        };
        match kind {
            Kind::Uncompressed => {
                // One to sixteen bits of padding reach a 16-bit boundary; a
                // stream already on one still skips a whole word.
                let padding = match self.bits.count % 16 {
                    0 => 16,
                    partial => partial,
                };
                self.bits.fill(padding);
                self.bits.consume(padding)?;
                let mut at = self.bits.byte_position();
                let mut repeats = [0usize; 3];
                for repeat in &mut repeats {
                    let bytes = self
                        .bits
                        .data
                        .get(at..at + 4)
                        .ok_or(CompressError::Truncated)?;
                    *repeat = u32::from_le_bytes(bytes.try_into().unwrap()) as usize;
                    at += 4;
                }
                self.repeats = repeats;
                self.bits.reset_to(at);
            }
            Kind::Verbatim | Kind::Aligned => {
                if kind == Kind::Aligned {
                    let mut lengths = [0u8; ALIGNED_SYMBOLS];
                    for length in &mut lengths {
                        *length = self.bits.read(3)? as u8;
                    }
                    block.aligned = Some(Huffman::build(&lengths)?);
                }
                read_lengths(&mut self.bits, &mut self.main_lengths, 0, NUM_CHARS)?;
                let end = self.main_lengths.len();
                read_lengths(&mut self.bits, &mut self.main_lengths, NUM_CHARS, end)?;
                read_lengths(&mut self.bits, &mut self.length_lengths, 0, LENGTH_SYMBOLS)?;
                block.main = Some(Huffman::build(&self.main_lengths)?);
                block.length = Some(Huffman::build(&self.length_lengths)?);
            }
        }
        self.block = Some(block);
        Ok(())
    }

    fn run_block(&mut self) -> Result<()> {
        let mut block = self.block.take().expect("a block is active");
        match block.kind {
            Kind::Uncompressed => self.run_uncompressed(&mut block)?,
            _ => self.run_compressed(&mut block)?,
        }
        if block.remaining > 0 {
            self.block = Some(block);
        } else if block.kind == Kind::Uncompressed && block.size % 2 == 1 {
            self.pad_pending = true;
        }
        Ok(())
    }

    fn run_uncompressed(&mut self, block: &mut Block) -> Result<()> {
        let wanted = block.remaining.min(self.target - self.raw.len());
        let at = self.bits.pos;
        let bytes = self
            .bits
            .data
            .get(at..at + wanted)
            .ok_or(CompressError::Truncated)?;
        self.raw.extend_from_slice(bytes);
        self.bits.reset_to(at + wanted);
        block.remaining -= wanted;
        Ok(())
    }

    fn run_compressed(&mut self, block: &mut Block) -> Result<()> {
        let main = block.main.as_ref().expect("compressed block has trees");
        let length_tree = block.length.as_ref().expect("compressed block has trees");
        while block.remaining > 0 && self.raw.len() < self.target {
            let symbol = main.decode(&mut self.bits)?;
            if symbol < NUM_CHARS {
                self.raw.push(symbol as u8);
                block.remaining -= 1;
                continue;
            }
            let rest = symbol - NUM_CHARS;
            let slot = rest >> 3;
            let mut length = (rest & 7) + MIN_MATCH;
            if rest & 7 == 7 {
                length += length_tree.decode(&mut self.bits)?;
            }
            let offset = match slot {
                0 => self.repeats[0],
                1 => {
                    self.repeats.swap(0, 1);
                    self.repeats[0]
                }
                2 => {
                    self.repeats.swap(0, 2);
                    self.repeats[0]
                }
                _ => {
                    let extra = extra_bits(slot);
                    let footer = if block.kind == Kind::Aligned && extra >= 3 {
                        let verbatim = self.bits.read_wide(extra - 3)?;
                        let aligned = block
                            .aligned
                            .as_ref()
                            .expect("aligned block has an aligned tree")
                            .decode(&mut self.bits)? as u32;
                        verbatim << 3 | aligned
                    } else {
                        self.bits.read_wide(extra)?
                    };
                    let offset = (self.bases[slot] + footer) as usize - 2;
                    self.repeats = [offset, self.repeats[0], self.repeats[1]];
                    offset
                }
            };
            if offset == 0 || offset > self.raw.len() || offset > self.window_size {
                return Err(CompressError::Corrupt);
            }
            if length > block.remaining {
                return Err(CompressError::Corrupt);
            }
            let from = self.raw.len() - offset;
            if offset >= length {
                self.raw.extend_from_within(from..from + length);
            } else {
                for index in 0..length {
                    let byte = self.raw[from + index];
                    self.raw.push(byte);
                }
            }
            block.remaining -= length;
        }
        Ok(())
    }
}

/// Convert absolute call targets back to relative ones in one frame.
/// `position` is the stream offset of the frame's first byte.
fn undo_e8(frame: &mut [u8], position: i64, size: i64) {
    let end = frame.len() - 10;
    let mut index = 0;
    while index < end {
        if frame[index] != 0xe8 {
            index += 1;
            continue;
        }
        let current = position + index as i64;
        let absolute = i64::from(i32::from_le_bytes(
            frame[index + 1..index + 5].try_into().unwrap(),
        ));
        if absolute >= -current && absolute < size {
            let relative = if absolute >= 0 {
                absolute - current
            } else {
                absolute + size
            };
            frame[index + 1..index + 5].copy_from_slice(&(relative as i32).to_le_bytes());
        }
        index += 5;
    }
}

/// Decode a whole LZX stream: `stream` is every compressed payload of the
/// folder joined, `frame_sizes` the uncompressed size of each CFDATA block.
pub fn decode_stream(window_bits: u32, stream: &[u8], frame_sizes: &[usize]) -> Result<Vec<u8>> {
    let total: usize = frame_sizes.iter().sum();
    if total > crate::MAX_OUTPUT {
        return Err(CompressError::OutputTooLarge);
    }
    for (index, &size) in frame_sizes.iter().enumerate() {
        if size == 0 || size > FRAME_SIZE || (size != FRAME_SIZE && index + 1 != frame_sizes.len())
        {
            return Err(CompressError::Corrupt);
        }
    }
    let mut decoder = LzxDecoder::new(window_bits, stream)?;
    let mut out = Vec::with_capacity(total);
    for &size in frame_sizes {
        decoder.decode_frame(size, &mut out)?;
    }
    // A match that ran past the end of the last frame has no place to go.
    if decoder.decoded_len() != total {
        return Err(CompressError::Corrupt);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The slot tables, written out as literal values from the format
    /// description so that the formulas in the decoder are checked against
    /// something that is not derived from them.
    #[test]
    fn position_tables_match_the_published_values() {
        const BASE: [u32; 51] = [
            0, 1, 2, 3, 4, 6, 8, 12, 16, 24, 32, 48, 64, 96, 128, 192, 256, 384, 512, 768, 1024,
            1536, 2048, 3072, 4096, 6144, 8192, 12288, 16384, 24576, 32768, 49152, 65536, 98304,
            131072, 196608, 262144, 393216, 524288, 655360, 786432, 917504, 1048576, 1179648,
            1310720, 1441792, 1572864, 1703936, 1835008, 1966080, 2097152,
        ];
        const EXTRA: [u32; 51] = [
            0, 0, 0, 0, 1, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6, 6, 7, 7, 8, 8, 9, 9, 10, 10, 11, 11, 12,
            12, 13, 13, 14, 14, 15, 15, 16, 16, 17, 17, 17, 17, 17, 17, 17, 17, 17, 17, 17, 17, 17,
            17, 17,
        ];
        assert_eq!(position_bases(), BASE);
        for (slot, &bits) in EXTRA.iter().enumerate() {
            assert_eq!(extra_bits(slot), bits, "slot {slot}");
        }
        for (bits, slots) in [
            (15, 30),
            (16, 32),
            (17, 34),
            (18, 36),
            (19, 38),
            (20, 42),
            (21, 50),
        ] {
            assert_eq!(position_slots(bits), Some(slots));
        }
        assert_eq!(position_slots(14), None);
        assert_eq!(position_slots(22), None);
    }

    #[test]
    fn e8_inverse_follows_the_documented_rule() {
        // absolute 0x100 at stream position 0x20 with a large filesize becomes
        // relative 0xe0; a target outside [-position, filesize) is untouched.
        let mut frame = vec![0u8; 32];
        frame[0] = 0xe8;
        frame[1..5].copy_from_slice(&0x100i32.to_le_bytes());
        frame[6] = 0xe8;
        frame[7..11].copy_from_slice(&0x7fff_0000i32.to_le_bytes());
        frame[12] = 0xe8;
        frame[13..17].copy_from_slice(&(-3i32).to_le_bytes());
        undo_e8(&mut frame, 0x20, 0x1000);
        assert_eq!(i32::from_le_bytes(frame[1..5].try_into().unwrap()), 0xe0);
        assert_eq!(
            i32::from_le_bytes(frame[7..11].try_into().unwrap()),
            0x7fff_0000
        );
        // -3 is >= -0x2c (position of this opcode) and negative: + filesize.
        assert_eq!(i32::from_le_bytes(frame[13..17].try_into().unwrap()), 0xffd);
        // The ten trailing bytes of a frame are never examined.
        let mut tail = vec![0u8; 16];
        tail[8] = 0xe8;
        tail[9..13].copy_from_slice(&5i32.to_le_bytes());
        let before = tail.clone();
        undo_e8(&mut tail, 0, 0x1000);
        assert_eq!(tail, before);
    }

    #[test]
    fn huffman_rejects_oversubscribed_codes_and_accepts_incomplete_ones() {
        assert!(Huffman::build(&[1, 1, 1]).is_err());
        assert!(Huffman::build(&[1, 2, 2]).is_ok());
        assert!(Huffman::build(&[0, 0, 0]).is_ok());
        let one = Huffman::build(&[0, 1]).unwrap();
        // The first bit of the stream is the top bit of the second byte: a
        // clear bit selects the only symbol, a set bit is an unassigned code.
        assert_eq!(one.decode(&mut Bits::new(&[0x00, 0x00])).unwrap(), 1);
        assert!(one.decode(&mut Bits::new(&[0x00, 0x80])).is_err());
        let empty = Huffman::build(&[0, 0]).unwrap();
        assert!(empty.decode(&mut Bits::new(&[0x00, 0x00])).is_err());
    }
}
