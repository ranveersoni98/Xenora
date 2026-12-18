// SPDX-License-Identifier: GPL-3.0-or-later
//! LZ4 block and frame codecs, plus the xxHash32 checksum the frame format
//! uses.
//!
//! Written from the public format descriptions (`lz4_Block_format.md`,
//! `lz4_Frame_format.md`) and the xxHash algorithm description. No host
//! compression library is used.
//!
//! The decoder treats its input as hostile: every length is bounds-checked
//! before it is used, offsets may not reach before the available history, and
//! output is capped by a caller-supplied limit.
//!
//! The encoder offers a fast single-probe mode (level 1) and hash-chain modes
//! (levels 2 to 12) that search deeper as the level rises.

use crate::{CompressError, Result};

const MIN_MATCH: usize = 4;
/// The last match must start at least this many bytes before the block end.
const MF_LIMIT: usize = 12;
/// The last bytes of a block are always literals.
const LAST_LITERALS: usize = 5;
const MAX_OFFSET: usize = 65_535;
const NONE: u32 = u32::MAX;

// ---------------------------------------------------------------------------
// xxHash32
// ---------------------------------------------------------------------------

const P1: u32 = 0x9e37_79b1;
const P2: u32 = 0x85eb_ca77;
const P3: u32 = 0xc2b2_ae3d;
const P4: u32 = 0x27d4_eb2f;
const P5: u32 = 0x1656_67b1;

fn round(accumulator: u32, lane: u32) -> u32 {
    accumulator
        .wrapping_add(lane.wrapping_mul(P2))
        .rotate_left(13)
        .wrapping_mul(P1)
}

fn read_u32(bytes: &[u8]) -> u32 {
    u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])
}

/// Incremental xxHash32.
#[derive(Clone)]
pub struct Xxh32 {
    seed: u32,
    total: u64,
    lanes: [u32; 4],
    buffer: [u8; 16],
    buffered: usize,
}

impl Xxh32 {
    pub fn new(seed: u32) -> Self {
        Self {
            seed,
            total: 0,
            lanes: [
                seed.wrapping_add(P1).wrapping_add(P2),
                seed.wrapping_add(P2),
                seed,
                seed.wrapping_sub(P1),
            ],
            buffer: [0; 16],
            buffered: 0,
        }
    }

    fn stripe(lanes: &mut [u32; 4], bytes: &[u8; 16]) {
        for (lane, word) in lanes.iter_mut().zip(bytes.as_chunks::<4>().0) {
            *lane = round(*lane, u32::from_le_bytes(*word));
        }
    }

    pub fn update(&mut self, mut data: &[u8]) {
        self.total += data.len() as u64;
        if self.buffered > 0 {
            let take = (16 - self.buffered).min(data.len());
            self.buffer[self.buffered..self.buffered + take].copy_from_slice(&data[..take]);
            self.buffered += take;
            data = &data[take..];
            if self.buffered < 16 {
                return;
            }
            let block = self.buffer;
            Self::stripe(&mut self.lanes, &block);
            self.buffered = 0;
        }
        let (stripes, rest) = data.as_chunks::<16>();
        for stripe in stripes {
            Self::stripe(&mut self.lanes, stripe);
        }
        self.buffer[..rest.len()].copy_from_slice(rest);
        self.buffered = rest.len();
    }

    pub fn digest(&self) -> u32 {
        let mut hash = if self.total >= 16 {
            self.lanes[0]
                .rotate_left(1)
                .wrapping_add(self.lanes[1].rotate_left(7))
                .wrapping_add(self.lanes[2].rotate_left(12))
                .wrapping_add(self.lanes[3].rotate_left(18))
        } else {
            self.seed.wrapping_add(P5)
        };
        hash = hash.wrapping_add(self.total as u32);
        let tail = &self.buffer[..self.buffered];
        let (words, remainder) = tail.as_chunks::<4>();
        for word in words {
            hash = hash
                .wrapping_add(u32::from_le_bytes(*word).wrapping_mul(P3))
                .rotate_left(17)
                .wrapping_mul(P4);
        }
        for &byte in remainder {
            hash = hash
                .wrapping_add(u32::from(byte).wrapping_mul(P5))
                .rotate_left(11)
                .wrapping_mul(P1);
        }
        hash ^= hash >> 15;
        hash = hash.wrapping_mul(P2);
        hash ^= hash >> 13;
        hash = hash.wrapping_mul(P3);
        hash ^ (hash >> 16)
    }
}

/// One-shot xxHash32.
pub fn xxh32(data: &[u8], seed: u32) -> u32 {
    let mut state = Xxh32::new(seed);
    state.update(data);
    state.digest()
}

// ---------------------------------------------------------------------------
// Block encoder
// ---------------------------------------------------------------------------

/// Highest accepted compression level.
pub const MAX_LEVEL: u8 = 12;

/// Worst-case size of a compressed block for `len` input bytes.
pub fn compress_bound(len: usize) -> usize {
    len + len / 255 + 16
}

fn hash4(sequence: u32, bits: u32) -> usize {
    (sequence.wrapping_mul(2_654_435_761) >> (32 - bits)) as usize
}

/// Length of the common prefix of `a` and `b`, at most `limit`, compared a
/// word at a time.
fn common_prefix(a: &[u8], b: &[u8], limit: usize) -> usize {
    let end = a.len().min(b.len()).min(limit);
    let mut index = 0;
    while index + 8 <= end {
        let left = u64::from_le_bytes(a[index..index + 8].try_into().unwrap());
        let right = u64::from_le_bytes(b[index..index + 8].try_into().unwrap());
        if left != right {
            return index + ((left ^ right).trailing_zeros() / 8) as usize;
        }
        index += 8;
    }
    while index < end && a[index] == b[index] {
        index += 1;
    }
    index
}

/// Two adjacent slices read as one buffer: `history` followed by `chunk`.
/// Keeping them separate lets a block encoder borrow its history without
/// copying it in front of every chunk.
#[derive(Clone, Copy)]
struct Window<'a> {
    history: &'a [u8],
    chunk: &'a [u8],
}

impl<'a> Window<'a> {
    fn new(history: &'a [u8], chunk: &'a [u8]) -> Self {
        Self {
            history: &history[history.len().saturating_sub(MAX_OFFSET)..],
            chunk,
        }
    }

    fn len(&self) -> usize {
        self.history.len() + self.chunk.len()
    }

    #[inline]
    fn get(&self, index: usize) -> u8 {
        if index < self.history.len() {
            self.history[index]
        } else {
            self.chunk[index - self.history.len()]
        }
    }

    #[inline]
    fn read4(&self, index: usize) -> u32 {
        let start = self.history.len();
        if index >= start {
            let index = index - start;
            u32::from_le_bytes(self.chunk[index..index + 4].try_into().unwrap())
        } else if index + 4 <= start {
            u32::from_le_bytes(self.history[index..index + 4].try_into().unwrap())
        } else {
            u32::from_le_bytes([
                self.get(index),
                self.get(index + 1),
                self.get(index + 2),
                self.get(index + 3),
            ])
        }
    }

    fn common_length(&self, earlier: usize, later: usize, limit: usize) -> usize {
        let start = self.history.len();
        debug_assert!(later >= start);
        let mut length = 0;
        if earlier < start {
            let span = (start - earlier).min(limit);
            length = common_prefix(&self.history[earlier..], &self.chunk[later - start..], span);
            if length < span || length == limit {
                return length;
            }
        }
        length
            + common_prefix(
                &self.chunk[earlier + length - start..],
                &self.chunk[later + length - start..],
                limit - length,
            )
    }

    /// The slice between two positions that both lie in the chunk.
    fn range(&self, from: usize, to: usize) -> &'a [u8] {
        let start = self.history.len();
        debug_assert!(from >= start && to <= self.len());
        &self.chunk[from - start..to - start]
    }
}

fn put_length(out: &mut Vec<u8>, mut value: usize) {
    while value >= 255 {
        out.push(255);
        value -= 255;
    }
    out.push(value as u8);
}

/// Append one sequence: `literals`, then a match of `length` bytes at
/// `offset` when given.
fn emit(out: &mut Vec<u8>, literals: &[u8], matched: Option<(usize, usize)>) {
    let literal_nibble = literals.len().min(15) as u8;
    match matched {
        Some((offset, length)) => {
            let extra = length - MIN_MATCH;
            out.push(literal_nibble << 4 | extra.min(15) as u8);
            if literals.len() >= 15 {
                put_length(out, literals.len() - 15);
            }
            out.extend_from_slice(literals);
            out.extend_from_slice(&(offset as u16).to_le_bytes());
            if extra >= 15 {
                put_length(out, extra - 15);
            }
        }
        None => {
            out.push(literal_nibble << 4);
            if literals.len() >= 15 {
                put_length(out, literals.len() - 15);
            }
            out.extend_from_slice(literals);
        }
    }
}

fn chain_depth(level: u8) -> usize {
    match level {
        2 => 4,
        3 => 8,
        4 => 16,
        5 => 32,
        6 => 64,
        7 => 128,
        8 => 256,
        9 => 512,
        10 => 1024,
        11 => 2048,
        _ => 4096,
    }
}

/// Reusable encoder workspaces, so a multi-block frame does not allocate
/// its hash structures again for every block.
#[derive(Default)]
struct EncodeScratch {
    table: Vec<u32>,
    head: Vec<u32>,
    prev: Vec<u32>,
}

struct Chain<'a, 's> {
    buffer: Window<'a>,
    head: &'s mut [u32],
    prev: &'s mut [u32],
    inserted: usize,
    depth: usize,
    /// No match may end after this position.
    match_end: usize,
}

const CHAIN_BITS: u32 = 15;

impl<'a, 's> Chain<'a, 's> {
    fn new(buffer: Window<'a>, depth: usize, scratch: &'s mut EncodeScratch) -> Self {
        scratch.head.clear();
        scratch.head.resize(1 << CHAIN_BITS, NONE);
        scratch.prev.clear();
        scratch.prev.resize(1 << 16, NONE);
        let EncodeScratch { head, prev, .. } = scratch;
        Self {
            buffer,
            head: &mut head[..],
            prev: &mut prev[..],
            inserted: 0,
            depth,
            match_end: buffer.len().saturating_sub(LAST_LITERALS),
        }
    }

    /// Index every position below `upto`.
    fn insert_until(&mut self, upto: usize) {
        let limit = self.buffer.len().saturating_sub(MIN_MATCH - 1);
        let mut position = self.inserted;
        while position < upto && position < limit {
            let slot = hash4(self.buffer.read4(position), CHAIN_BITS);
            self.prev[position & 0xffff] = self.head[slot];
            self.head[slot] = position as u32;
            position += 1;
        }
        self.inserted = self.inserted.max(upto);
    }

    /// Longest match for `position` among indexed earlier positions, as
    /// `(length, offset)`.
    fn find(&self, position: usize) -> (usize, usize) {
        if position + MIN_MATCH > self.match_end {
            return (0, 0);
        }
        let limit = self.match_end - position;
        let sequence = self.buffer.read4(position);
        let mut candidate = self.head[hash4(sequence, CHAIN_BITS)];
        let mut best = (0, 0);
        let mut depth = self.depth;
        while candidate != NONE && depth > 0 {
            let earlier = candidate as usize;
            if earlier >= position || position - earlier > MAX_OFFSET {
                break;
            }
            if self.buffer.read4(earlier) == sequence {
                let length = self.buffer.common_length(earlier, position, limit);
                if length > best.0 {
                    best = (length, position - earlier);
                    if length == limit {
                        break;
                    }
                }
            }
            let next = self.prev[earlier & 0xffff];
            if next == NONE || next >= candidate {
                break;
            }
            candidate = next;
            depth -= 1;
        }
        best
    }
}

/// Compress `chunk` as one block whose matches may also reach into
/// `history`, appending to `out`.
fn encode_block(
    history: &[u8],
    chunk: &[u8],
    level: u8,
    out: &mut Vec<u8>,
    scratch: &mut EncodeScratch,
) {
    let buffer = Window::new(history, chunk);
    let start = buffer.history.len();
    let end = buffer.len();
    let last_start = end.saturating_sub(MF_LIMIT);
    let match_end = end.saturating_sub(LAST_LITERALS);
    let mut anchor = start;
    let mut ip = start;

    if chunk.len() > MF_LIMIT {
        if level <= 1 {
            let bits = if chunk.len() < 4096 { 12 } else { 16 };
            let table_size = 1usize << bits;
            scratch.table.clear();
            scratch.table.resize(table_size, NONE);
            let table = &mut scratch.table[..];
            for position in 0..start.min(end.saturating_sub(MIN_MATCH - 1)) {
                table[hash4(buffer.read4(position), bits)] = position as u32;
            }
            let mut misses = 0usize;
            while ip <= last_start {
                let sequence = buffer.read4(ip);
                let slot = hash4(sequence, bits);
                let candidate = table[slot];
                table[slot] = ip as u32;
                let usable = candidate != NONE
                    && ip - (candidate as usize) <= MAX_OFFSET
                    && buffer.read4(candidate as usize) == sequence;
                if !usable {
                    misses += 1;
                    ip += 1 + (misses >> 6);
                    continue;
                }
                let mut earlier = candidate as usize;
                let mut later = ip;
                while later > anchor
                    && earlier > 0
                    && buffer.get(later - 1) == buffer.get(earlier - 1)
                {
                    later -= 1;
                    earlier -= 1;
                }
                let length = buffer.common_length(earlier, later, match_end - later);
                emit(
                    out,
                    buffer.range(anchor, later),
                    Some((later - earlier, length)),
                );
                ip = later + length;
                anchor = ip;
                misses = 0;
                if ip >= 2 && ip - 2 + MIN_MATCH <= end {
                    table[hash4(buffer.read4(ip - 2), bits)] = (ip - 2) as u32;
                }
            }
        } else {
            let lazy = level >= 4;
            let mut chain = Chain::new(buffer, chain_depth(level), scratch);
            chain.insert_until(start);
            while ip <= last_start {
                chain.insert_until(ip);
                let (mut length, mut offset) = chain.find(ip);
                if length < MIN_MATCH {
                    ip += 1;
                    continue;
                }
                if lazy && ip < last_start {
                    chain.insert_until(ip + 1);
                    let (later, _) = chain.find(ip + 1);
                    if later > length {
                        ip += 1;
                        continue;
                    }
                }
                let mut earlier = ip - offset;
                let mut later = ip;
                while later > anchor
                    && earlier > 0
                    && buffer.get(later - 1) == buffer.get(earlier - 1)
                {
                    later -= 1;
                    earlier -= 1;
                    length += 1;
                }
                offset = later - earlier;
                emit(out, buffer.range(anchor, later), Some((offset, length)));
                ip = later + length;
                anchor = ip;
                chain.insert_until(ip);
            }
        }
    }
    emit(out, buffer.range(anchor, end), None);
}

/// Compress `input` into one LZ4 block. Level 1 is the fast mode; 2 to 12
/// search progressively harder.
pub fn compress_block(input: &[u8], level: u8) -> Result<Vec<u8>> {
    compress_block_with_dictionary(input, &[], level)
}

/// Compress `input` into one LZ4 block whose matches may also reference the
/// last 64 KiB of `dictionary`. The decoder must be given the same bytes.
pub fn compress_block_with_dictionary(
    input: &[u8],
    dictionary: &[u8],
    level: u8,
) -> Result<Vec<u8>> {
    if level == 0 || level > MAX_LEVEL {
        return Err(CompressError::Unsupported);
    }
    let mut out = Vec::with_capacity(compress_bound(input.len()));
    encode_block(
        dictionary,
        input,
        level,
        &mut out,
        &mut EncodeScratch::default(),
    );
    Ok(out)
}

// ---------------------------------------------------------------------------
// Block decoder
// ---------------------------------------------------------------------------

fn read_extended(
    input: &[u8],
    position: &mut usize,
    mut value: usize,
    limit: usize,
) -> Result<usize> {
    loop {
        let byte = *input.get(*position).ok_or(CompressError::Truncated)?;
        *position += 1;
        value = value
            .checked_add(usize::from(byte))
            .ok_or(CompressError::Corrupt)?;
        // A length that already exceeds the permitted output can only be
        // followed by more continuation bytes; stop early.
        if value > limit {
            return Err(CompressError::OutputTooLarge);
        }
        if byte != 255 {
            return Ok(value);
        }
    }
}

/// Decode one block, appending to `out`. `dictionary` supplies bytes a match
/// may reach before `frame_start`, the position in `out` where the current
/// frame's output begins; a block that must not reference earlier blocks
/// passes its own start instead. At most `limit` bytes are produced.
fn decode_block(
    input: &[u8],
    dictionary: &[u8],
    frame_start: usize,
    out: &mut Vec<u8>,
    limit: usize,
) -> Result<()> {
    let base = out.len();
    let dictionary = &dictionary[dictionary.len().saturating_sub(MAX_OFFSET)..];
    let mut position = 0;
    let mut last_match_end = None;
    loop {
        let token = *input.get(position).ok_or(CompressError::Truncated)?;
        position += 1;
        let mut literals = usize::from(token >> 4);
        if literals == 15 {
            literals = read_extended(input, &mut position, literals, limit)?;
        }
        let end = position
            .checked_add(literals)
            .filter(|&end| end <= input.len())
            .ok_or(CompressError::Truncated)?;
        if out.len() - base + literals > limit {
            return Err(CompressError::OutputTooLarge);
        }
        out.extend_from_slice(&input[position..end]);
        position = end;
        if position == input.len() {
            // The last sequence carries literals only. The format requires
            // the final five bytes to be literals, so a match may not end
            // closer than that to the end of the block. (The reference
            // decoder enforces this; the rule that a match must also start
            // 12 bytes before the end is left to encoders, as there.)
            if last_match_end.is_some_and(|end| out.len() - base - end < LAST_LITERALS) {
                return Err(CompressError::Corrupt);
            }
            return Ok(());
        }
        if input.len() - position < 2 {
            return Err(CompressError::Truncated);
        }
        let offset = usize::from(u16::from_le_bytes([input[position], input[position + 1]]));
        position += 2;
        if offset == 0 {
            return Err(CompressError::Corrupt);
        }
        let mut length = usize::from(token & 15);
        if length == 15 {
            length = read_extended(input, &mut position, length, limit)?;
        }
        length += MIN_MATCH;
        let produced = out.len() - base;
        if produced + length > limit {
            return Err(CompressError::OutputTooLarge);
        }
        // The dictionary stays visible only until 64 KiB of frame output has
        // displaced it; then the window is pure output.
        let frame_produced = out.len() - frame_start;
        let dict_in_window = dictionary
            .len()
            .min(MAX_OFFSET.saturating_sub(frame_produced));
        if offset > dict_in_window + frame_produced.min(MAX_OFFSET) {
            return Err(CompressError::Corrupt);
        }
        copy_match(out, frame_start, dictionary, offset, length);
        last_match_end = Some(out.len() - base);
    }
}

fn copy_match(
    out: &mut Vec<u8>,
    frame_start: usize,
    dictionary: &[u8],
    offset: usize,
    length: usize,
) {
    let frame_produced = out.len() - frame_start;
    if offset <= frame_produced {
        let from = out.len() - offset;
        if offset >= length {
            out.extend_from_within(from..from + length);
        } else if offset == 1 {
            let byte = out[from];
            out.resize(out.len() + length, byte);
        } else {
            // An overlapping match repeats the pattern that starts at
            // `from`; each copy doubles the bytes available to read.
            let mut remaining = length;
            while remaining > 0 {
                let count = remaining.min(out.len() - from);
                out.extend_from_within(from..from + count);
                remaining -= count;
            }
        }
        return;
    }
    // The match starts in the dictionary and may run on into the output.
    for index in frame_produced..frame_produced + length {
        let byte = if index >= offset {
            out[frame_start + index - offset]
        } else {
            dictionary[dictionary.len() - (offset - index)]
        };
        out.push(byte);
    }
}

/// Decompress one LZ4 block, producing at most `max_output` bytes.
pub fn decompress_block(input: &[u8], max_output: usize) -> Result<Vec<u8>> {
    decompress_block_with_dictionary(input, &[], max_output)
}

/// Decompress one LZ4 block whose matches may reference `dictionary`.
pub fn decompress_block_with_dictionary(
    input: &[u8],
    dictionary: &[u8],
    max_output: usize,
) -> Result<Vec<u8>> {
    // A block usually expands two to four times; reserving that (bounded by
    // the cap) avoids regrowing the output from zero for every match.
    let hint = input.len().saturating_mul(4).min(max_output);
    let mut out = Vec::with_capacity(hint);
    decode_block(input, dictionary, 0, &mut out, max_output)?;
    Ok(out)
}

// ---------------------------------------------------------------------------
// Frames
// ---------------------------------------------------------------------------

const FRAME_MAGIC: u32 = 0x184d_2204;
const SKIPPABLE_FIRST: u32 = 0x184d_2a50;
const SKIPPABLE_LAST: u32 = 0x184d_2a5f;
const LEGACY_MAGIC: u32 = 0x184c_2102;

/// Maximum uncompressed size of one frame block.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BlockSize {
    K64,
    K256,
    M1,
    M4,
}

impl BlockSize {
    pub fn bytes(self) -> usize {
        match self {
            Self::K64 => 64 * 1024,
            Self::K256 => 256 * 1024,
            Self::M1 => 1024 * 1024,
            Self::M4 => 4 * 1024 * 1024,
        }
    }

    fn id(self) -> u8 {
        match self {
            Self::K64 => 4,
            Self::K256 => 5,
            Self::M1 => 6,
            Self::M4 => 7,
        }
    }

    fn from_id(id: u8) -> Option<Self> {
        match id {
            4 => Some(Self::K64),
            5 => Some(Self::K256),
            6 => Some(Self::M1),
            7 => Some(Self::M4),
            _ => None,
        }
    }
}

/// Frame encoder settings.
#[derive(Clone, Debug)]
pub struct FrameOptions<'a> {
    /// 1 (fast) to 12 (deepest search).
    pub level: u8,
    pub block_size: BlockSize,
    /// Independent blocks never reference earlier blocks of the frame.
    pub independent: bool,
    pub block_checksum: bool,
    pub content_checksum: bool,
    /// Record the uncompressed size in the header.
    pub content_size: bool,
    /// A dictionary that the decoder must be given. Matches may reach into
    /// its last 64 KiB.
    pub dictionary: Option<&'a [u8]>,
    /// The dictionary identifier written to the header; requires
    /// `dictionary`.
    pub dictionary_id: Option<u32>,
}

impl Default for FrameOptions<'_> {
    fn default() -> Self {
        Self {
            level: 1,
            block_size: BlockSize::M4,
            independent: true,
            block_checksum: false,
            content_checksum: true,
            content_size: false,
            dictionary: None,
            dictionary_id: None,
        }
    }
}

/// Parsed frame descriptor.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FrameInfo {
    pub block_size: BlockSize,
    pub independent: bool,
    pub block_checksum: bool,
    pub content_checksum: bool,
    pub content_size: Option<u64>,
    pub dictionary_id: Option<u32>,
    /// Bytes taken by the magic number and descriptor.
    pub header_len: usize,
}

fn header_checksum(descriptor: &[u8]) -> u8 {
    (xxh32(descriptor, 0) >> 8) as u8
}

/// Compress `input` as one LZ4 frame.
pub fn compress_frame(input: &[u8], options: &FrameOptions<'_>) -> Result<Vec<u8>> {
    if options.level == 0 || options.level > MAX_LEVEL {
        return Err(CompressError::Unsupported);
    }
    if options.dictionary_id.is_some() && options.dictionary.is_none() {
        return Err(CompressError::Unsupported);
    }
    let mut out = Vec::with_capacity(compress_bound(input.len()) + 32);
    out.extend_from_slice(&FRAME_MAGIC.to_le_bytes());
    let mut flags = 0x40u8;
    flags |= u8::from(options.independent) << 5;
    flags |= u8::from(options.block_checksum) << 4;
    flags |= u8::from(options.content_size) << 3;
    flags |= u8::from(options.content_checksum) << 2;
    flags |= u8::from(options.dictionary_id.is_some());
    let mut descriptor = vec![flags, options.block_size.id() << 4];
    if options.content_size {
        descriptor.extend_from_slice(&(input.len() as u64).to_le_bytes());
    }
    if let Some(id) = options.dictionary_id {
        descriptor.extend_from_slice(&id.to_le_bytes());
    }
    let checksum = header_checksum(&descriptor);
    out.extend_from_slice(&descriptor);
    out.push(checksum);

    let dictionary = options.dictionary.unwrap_or(&[]);
    let dictionary = &dictionary[dictionary.len().saturating_sub(MAX_OFFSET)..];
    let mut content = Xxh32::new(0);
    let mut block = Vec::new();
    let mut scratch = EncodeScratch::default();
    let block_size = options.block_size.bytes();
    for (index, chunk) in input.chunks(block_size).enumerate() {
        block.clear();
        let start = index * block_size;
        // Linked blocks may reach into the previous 64 KiB of input, which
        // is already contiguous there; the dictionary only covers the first
        // block. No sliding-window copy is needed.
        let history = if options.independent || start == 0 {
            dictionary
        } else {
            &input[start.saturating_sub(MAX_OFFSET)..start]
        };
        encode_block(history, chunk, options.level, &mut block, &mut scratch);
        let stored = block.len() >= chunk.len();
        let body: &[u8] = if stored { chunk } else { &block };
        let size = body.len() as u32 | if stored { 0x8000_0000 } else { 0 };
        out.extend_from_slice(&size.to_le_bytes());
        out.extend_from_slice(body);
        if options.block_checksum {
            out.extend_from_slice(&xxh32(body, 0).to_le_bytes());
        }
        content.update(chunk);
    }
    out.extend_from_slice(&0u32.to_le_bytes());
    if options.content_checksum {
        out.extend_from_slice(&content.digest().to_le_bytes());
    }
    Ok(out)
}

/// Build a skippable frame (magic `0x184D2A50 + nibble`) around `payload`.
pub fn skippable_frame(nibble: u8, payload: &[u8]) -> Result<Vec<u8>> {
    if nibble > 15 || payload.len() > u32::MAX as usize {
        return Err(CompressError::Unsupported);
    }
    let mut out = Vec::with_capacity(payload.len() + 8);
    out.extend_from_slice(&(SKIPPABLE_FIRST + u32::from(nibble)).to_le_bytes());
    out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    out.extend_from_slice(payload);
    Ok(out)
}

fn take<'a>(input: &'a [u8], position: &mut usize, count: usize) -> Result<&'a [u8]> {
    let end = position
        .checked_add(count)
        .filter(|&end| end <= input.len())
        .ok_or(CompressError::Truncated)?;
    let bytes = &input[*position..end];
    *position = end;
    Ok(bytes)
}

fn take_u32(input: &[u8], position: &mut usize) -> Result<u32> {
    Ok(read_u32(take(input, position, 4)?))
}

/// Parse the descriptor of the frame that starts at the beginning of `input`.
pub fn frame_info(input: &[u8]) -> Result<FrameInfo> {
    let mut position = 0;
    if take_u32(input, &mut position)? != FRAME_MAGIC {
        return Err(CompressError::Corrupt);
    }
    let descriptor_start = position;
    let flags = take(input, &mut position, 2)?;
    let (flg, bd) = (flags[0], flags[1]);
    if flg >> 6 != 1 {
        return Err(CompressError::Unsupported);
    }
    if flg & 0x02 != 0 || bd & 0x8f != 0 {
        return Err(CompressError::Corrupt);
    }
    let block_size = BlockSize::from_id(bd >> 4 & 7).ok_or(CompressError::Corrupt)?;
    let content_size = if flg & 0x08 != 0 {
        let bytes = take(input, &mut position, 8)?;
        Some(u64::from_le_bytes(bytes.try_into().unwrap()))
    } else {
        None
    };
    let dictionary_id = if flg & 0x01 != 0 {
        Some(take_u32(input, &mut position)?)
    } else {
        None
    };
    let expected = take(input, &mut position, 1)?[0];
    if header_checksum(&input[descriptor_start..position - 1]) != expected {
        return Err(CompressError::CrcMismatch);
    }
    Ok(FrameInfo {
        block_size,
        independent: flg & 0x20 != 0,
        block_checksum: flg & 0x10 != 0,
        content_checksum: flg & 0x04 != 0,
        content_size,
        dictionary_id,
        header_len: position,
    })
}

/// Limits and inputs for frame decoding.
#[derive(Clone, Debug)]
pub struct DecodeOptions<'a> {
    /// Total output cap across all frames.
    pub max_output: usize,
    /// The dictionary the frames were compressed with, if any.
    pub dictionary: Option<&'a [u8]>,
}

impl Default for DecodeOptions<'_> {
    fn default() -> Self {
        Self {
            max_output: crate::MAX_OUTPUT,
            dictionary: None,
        }
    }
}

/// Decompress every frame in `input`, in order, skipping skippable frames.
/// The input must be exactly a sequence of whole frames.
pub fn decompress_frames(input: &[u8], options: &DecodeOptions<'_>) -> Result<Vec<u8>> {
    if input.is_empty() {
        return Err(CompressError::Truncated);
    }
    let dictionary = options.dictionary.unwrap_or(&[]);
    let dictionary = &dictionary[dictionary.len().saturating_sub(MAX_OFFSET)..];
    // The compressed size is a conservative first hint; frame headers add
    // their declared content size below when they carry one.
    let mut out = Vec::with_capacity(input.len().min(options.max_output));
    let mut position = 0;
    while position < input.len() {
        let mut peek = position;
        let magic = take_u32(input, &mut peek)?;
        match magic {
            FRAME_MAGIC => {
                let info = frame_info(&input[position..])?;
                position += info.header_len;
                decode_frame_body(input, &mut position, &info, dictionary, options, &mut out)?;
            }
            SKIPPABLE_FIRST..=SKIPPABLE_LAST => {
                position = peek;
                let size = take_u32(input, &mut position)? as usize;
                take(input, &mut position, size)?;
            }
            LEGACY_MAGIC => return Err(CompressError::Unsupported),
            _ => return Err(CompressError::Corrupt),
        }
    }
    Ok(out)
}

fn decode_frame_body(
    input: &[u8],
    position: &mut usize,
    info: &FrameInfo,
    dictionary: &[u8],
    options: &DecodeOptions<'_>,
    out: &mut Vec<u8>,
) -> Result<()> {
    let block_max = info.block_size.bytes();
    let frame_start = out.len();
    let mut content = Xxh32::new(0);
    // Reserve once for the frame: a declared content size bounds it exactly,
    // and the 255x expansion bound keeps a hostile header from requesting the
    // whole cap. Without a size, one block's maximum is the useful bound.
    let budget = options.max_output.saturating_sub(out.len());
    let expansion = input.len().saturating_mul(255);
    let hint = match info.content_size {
        Some(size) => usize::try_from(size)
            .unwrap_or(usize::MAX)
            .min(budget)
            .min(expansion),
        None => block_max.min(budget),
    };
    out.reserve(hint);
    loop {
        let word = take_u32(input, position)?;
        if word == 0 {
            break;
        }
        let stored = word & 0x8000_0000 != 0;
        let size = (word & 0x7fff_ffff) as usize;
        if size > block_max {
            return Err(CompressError::Corrupt);
        }
        let body = take(input, position, size)?;
        if info.block_checksum && take_u32(input, position)? != xxh32(body, 0) {
            return Err(CompressError::CrcMismatch);
        }
        let budget = options.max_output.saturating_sub(out.len());
        let before = out.len();
        if stored {
            if size > budget {
                return Err(CompressError::OutputTooLarge);
            }
            out.extend_from_slice(body);
        } else {
            let limit = block_max.min(budget);
            // Independent blocks may reach only into the dictionary;
            // linked ones also into earlier blocks of this frame.
            let history_start = if info.independent {
                before
            } else {
                frame_start
            };
            match decode_block(body, dictionary, history_start, out, limit) {
                // A block that exceeds the frame's block size is malformed;
                // exceeding only the caller's cap is a limit error.
                Err(CompressError::OutputTooLarge) if limit == block_max && budget >= block_max => {
                    return Err(CompressError::Corrupt);
                }
                other => other?,
            }
        }
        let block = &out[before..];
        content.update(block);
    }
    let produced = (out.len() - frame_start) as u64;
    if info.content_checksum && take_u32(input, position)? != content.digest() {
        return Err(CompressError::CrcMismatch);
    }
    if info
        .content_size
        .is_some_and(|declared| declared != produced)
    {
        return Err(CompressError::Corrupt);
    }
    Ok(())
}

/// Decompress a buffer of LZ4 frames with default options and the given cap.
pub fn decompress(input: &[u8], max_output: usize) -> Result<Vec<u8>> {
    decompress_frames(
        input,
        &DecodeOptions {
            max_output,
            dictionary: None,
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const LIMIT: usize = 64 * 1024 * 1024;

    fn xorshift(seed: u64) -> impl FnMut() -> u64 {
        let mut state = seed.max(1);
        move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        }
    }

    fn noise(seed: u64, len: usize) -> Vec<u8> {
        let mut next = xorshift(seed);
        (0..len).map(|_| (next() >> 24) as u8).collect()
    }

    fn words(seed: u64, len: usize) -> Vec<u8> {
        const LIST: [&str; 12] = [
            "alpha", "beta", "gamma", "delta", "epsilon", "zeta", "eta", "theta", "iota", "kappa",
            "lambda", "mu",
        ];
        let mut next = xorshift(seed);
        let mut out = Vec::new();
        while out.len() < len {
            out.extend_from_slice(LIST[(next() >> 20) as usize % LIST.len()].as_bytes());
            out.push(b' ');
        }
        out.truncate(len);
        out
    }

    fn samples() -> Vec<(&'static str, Vec<u8>)> {
        let mut mixed = words(5, 30_000);
        mixed.extend(noise(6, 5_000));
        mixed.extend(vec![0u8; 40_000]);
        mixed.extend(words(5, 30_000));
        vec![
            ("empty", Vec::new()),
            ("one", vec![7]),
            ("eleven", b"abcabcabcab".to_vec()),
            ("twelve", b"aaaaaaaaaaaa".to_vec()),
            ("thirteen", b"aaaaaaaaaaaaa".to_vec()),
            ("zeros", vec![0; 300_000]),
            ("ab-odd", b"ab".repeat(2001)),
            ("words", words(1, 150_000)),
            ("noise", noise(2, 70_000)),
            ("mixed", mixed),
        ]
    }

    #[test]
    fn xxh32_known_values() {
        assert_eq!(xxh32(b"", 0), 0x02cc_5d05);
        assert_eq!(xxh32(b"", P1), 0x36b7_8ae7);
        assert_eq!(xxh32(b"a", 0), 0x550d_7456);
        assert_eq!(xxh32(b"abc", 0), 0x32d1_53ff);
        assert_eq!(
            xxh32(b"Nobody inspects the spammish repetition", 0),
            0xe229_3b2f
        );
        // The content checksum the lz4 command line tool wrote for this text.
        assert_eq!(xxh32(b"hello hello hello hello", 0), 0x0b94_6bf2);
    }

    #[test]
    fn xxh32_incremental_matches_one_shot() {
        let data = noise(9, 200);
        for len in 0..data.len() {
            let whole = xxh32(&data[..len], 0x1234_5678);
            for split in [0, 1, 3, 4, 15, 16, 17, 33] {
                let split = split.min(len);
                let mut state = Xxh32::new(0x1234_5678);
                state.update(&data[..split]);
                state.update(&data[split..len]);
                assert_eq!(state.digest(), whole, "len {len} split {split}");
            }
            let mut bytewise = Xxh32::new(0x1234_5678);
            for byte in &data[..len] {
                bytewise.update(std::slice::from_ref(byte));
            }
            assert_eq!(bytewise.digest(), whole, "len {len} bytewise");
        }
    }

    /// Walk the sequences of a block and check the end-of-block rules:
    /// the last match starts 12 or more bytes before the end and ends 5 or
    /// more bytes before it.
    fn check_block_rules(block: &[u8], decoded_len: usize) {
        let mut position = 0;
        let mut produced = 0usize;
        loop {
            let token = block[position];
            position += 1;
            let mut literals = usize::from(token >> 4);
            if literals == 15 {
                loop {
                    let byte = block[position];
                    position += 1;
                    literals += usize::from(byte);
                    if byte != 255 {
                        break;
                    }
                }
            }
            position += literals;
            produced += literals;
            if position == block.len() {
                break;
            }
            position += 2;
            let mut length = usize::from(token & 15);
            if length == 15 {
                loop {
                    let byte = block[position];
                    position += 1;
                    length += usize::from(byte);
                    if byte != 255 {
                        break;
                    }
                }
            }
            length += MIN_MATCH;
            assert!(
                produced + MF_LIMIT <= decoded_len,
                "match starts too late: {produced} of {decoded_len}"
            );
            produced += length;
            assert!(
                produced + LAST_LITERALS <= decoded_len,
                "match ends too late: {produced} of {decoded_len}"
            );
        }
        assert_eq!(produced, decoded_len);
    }

    #[test]
    fn block_round_trips_at_every_level() {
        for (name, data) in samples() {
            for level in 1..=MAX_LEVEL {
                if data.len() > 100_000 && !matches!(level, 1 | 2 | 6 | 12) {
                    continue;
                }
                let block = compress_block(&data, level).unwrap();
                assert!(block.len() <= compress_bound(data.len()), "{name} {level}");
                check_block_rules(&block, data.len());
                let back = decompress_block(&block, data.len())
                    .unwrap_or_else(|e| panic!("{name} level {level}: {e:?}"));
                assert!(back == data, "{name} level {level}");
            }
        }
    }

    #[test]
    fn small_inputs_are_a_single_literal_run() {
        assert_eq!(compress_block(b"", 1).unwrap(), [0x00]);
        assert_eq!(compress_block(b"a", 1).unwrap(), [0x10, b'a']);
        // A block shorter than 13 bytes cannot contain a match.
        let twelve = compress_block(b"aaaaaaaaaaaa", 9).unwrap();
        assert_eq!(twelve[0], 0xc0);
        assert_eq!(twelve.len(), 13);
        // Thirteen equal bytes are the first length where a match is legal:
        // it starts at 0 (12 before the end) and stops 5 before the end.
        // Even so, it must leave the final five bytes as literals.
        let thirteen = compress_block(b"aaaaaaaaaaaaa", 9).unwrap();
        check_block_rules(&thirteen, 13);
    }

    #[test]
    fn compression_ratio_sanity() {
        let words = words(1, 150_000);
        let fast = compress_block(&words, 1).unwrap().len();
        let deep = compress_block(&words, 12).unwrap().len();
        assert!(fast < words.len() / 2, "{fast}");
        assert!(deep <= fast, "{deep} vs {fast}");
        let zeros = compress_block(&vec![0u8; 100_000], 1).unwrap();
        assert!(zeros.len() < 500, "{}", zeros.len());
        let random = compress_block(&noise(3, 50_000), 1).unwrap();
        assert!(random.len() <= compress_bound(50_000));
    }

    #[test]
    fn levels_out_of_range_are_rejected() {
        assert_eq!(compress_block(b"x", 0), Err(CompressError::Unsupported));
        assert_eq!(
            compress_block(b"x", MAX_LEVEL + 1),
            Err(CompressError::Unsupported)
        );
    }

    #[test]
    fn block_dictionary_round_trip() {
        let dictionary = noise(21, 40_000);
        let data = dictionary[10_000..14_000].to_vec();
        for level in [1u8, 3, 9, 12] {
            let primed = compress_block_with_dictionary(&data, &dictionary, level).unwrap();
            assert!(primed.len() < 100, "level {level}: {}", primed.len());
            assert_eq!(
                decompress_block_with_dictionary(&primed, &dictionary, LIMIT).unwrap(),
                data
            );
            // Without it the offsets reach before the output.
            assert_eq!(
                decompress_block(&primed, LIMIT),
                Err(CompressError::Corrupt)
            );
        }
        // Only the last 64 KiB of a dictionary is addressable.
        let long = noise(22, 200_000);
        let tail = long[long.len() - 5000..].to_vec();
        let packed = compress_block_with_dictionary(&tail, &long, 6).unwrap();
        assert!(packed.len() < 100);
        let visible = &long[long.len() - MAX_OFFSET..];
        assert_eq!(
            decompress_block_with_dictionary(&packed, visible, LIMIT).unwrap(),
            tail
        );
    }

    /// `(offset, length)` of every match in a block.
    fn block_matches(block: &[u8]) -> Vec<(usize, usize)> {
        let mut matches = Vec::new();
        let mut position = 0;
        loop {
            let token = block[position];
            position += 1;
            let mut literals = usize::from(token >> 4);
            if literals == 15 {
                loop {
                    let byte = block[position];
                    position += 1;
                    literals += usize::from(byte);
                    if byte != 255 {
                        break;
                    }
                }
            }
            position += literals;
            if position == block.len() {
                return matches;
            }
            let offset = usize::from(u16::from_le_bytes([block[position], block[position + 1]]));
            position += 2;
            let mut length = usize::from(token & 15);
            if length == 15 {
                loop {
                    let byte = block[position];
                    position += 1;
                    length += usize::from(byte);
                    if byte != 255 {
                        break;
                    }
                }
            }
            matches.push((offset, length + MIN_MATCH));
        }
    }

    #[test]
    fn offset_limit_is_65535() {
        // The 100-byte head recurs exactly 65535 bytes later.
        let mut data = noise(31, 100);
        data.extend(noise(32, MAX_OFFSET - 100));
        let head = data[..100].to_vec();
        data.extend_from_slice(&head);
        for level in [1u8, 6, 12] {
            let block = compress_block(&data, level).unwrap();
            assert!(
                block_matches(&block)
                    .iter()
                    .any(|&(offset, length)| offset == MAX_OFFSET && length >= 90),
                "level {level}: offset 65535 is usable"
            );
            assert_eq!(decompress_block(&block, LIMIT).unwrap(), data);
        }
        // One byte further is out of reach.
        let mut far = noise(31, 100);
        far.extend(noise(32, MAX_OFFSET - 99));
        let head = far[..100].to_vec();
        far.extend_from_slice(&head);
        for level in [1u8, 6, 12] {
            let block = compress_block(&far, level).unwrap();
            assert!(
                block_matches(&block).iter().all(|&(_, length)| length < 50),
                "level {level}: offset 65536 is not encodable"
            );
            assert_eq!(decompress_block(&block, LIMIT).unwrap(), far);
        }
    }

    #[test]
    fn hand_built_blocks() {
        assert_eq!(decompress_block(&[0x00], LIMIT).unwrap(), b"");
        assert_eq!(
            decompress_block(&[0x50, b'h', b'e', b'l', b'l', b'o'], LIMIT).unwrap(),
            b"hello"
        );
        // One literal then an overlapping match of 30 at offset 1, then the
        // mandatory literal tail.
        let block = [
            0x1f, b'a', 0x01, 0x00, 0x0b, 0x50, b'a', b'a', b'a', b'a', b'a',
        ];
        assert_eq!(decompress_block(&block, LIMIT).unwrap(), vec![b'a'; 36]);
        // A literal run of 15 + 255 + 3 bytes uses two length extension bytes.
        let mut long = vec![0xf0, 255, 3];
        long.extend(std::iter::repeat_n(b'z', 273));
        assert_eq!(decompress_block(&long, LIMIT).unwrap(), vec![b'z'; 273]);
        // A match length of 4 + 15 + 255 + 255 + 1.
        let mut matched = vec![0x1f, b'q', 0x01, 0x00, 255, 255, 1, 0x50];
        matched.extend_from_slice(b"qqqqq");
        let out = decompress_block(&matched, LIMIT).unwrap();
        assert_eq!(out.len(), 1 + 4 + 15 + 255 + 255 + 1 + 5);
        assert!(out.iter().all(|&b| b == b'q'));
    }

    #[test]
    fn hostile_blocks() {
        // Empty input has no token.
        assert_eq!(decompress_block(&[], LIMIT), Err(CompressError::Truncated));
        // Literal run longer than the input.
        assert_eq!(
            decompress_block(&[0x50, 1, 2], LIMIT),
            Err(CompressError::Truncated)
        );
        // Length extension bytes run off the end.
        assert_eq!(
            decompress_block(&[0xf0, 255, 255], LIMIT),
            Err(CompressError::Truncated)
        );
        // Offset of zero.
        assert_eq!(
            decompress_block(&[0x10, b'a', 0, 0, 0x50, 1, 2, 3, 4, 5], LIMIT),
            Err(CompressError::Corrupt)
        );
        // Offset before the start of the output.
        assert_eq!(
            decompress_block(&[0x10, b'a', 2, 0, 0x50, 1, 2, 3, 4, 5], LIMIT),
            Err(CompressError::Corrupt)
        );
        // Offset field cut in half.
        assert_eq!(
            decompress_block(&[0x10, b'a', 1], LIMIT),
            Err(CompressError::Truncated)
        );
        // The block stops after a match with no final literal sequence.
        assert_eq!(
            decompress_block(&[0x10, b'a', 1, 0], LIMIT),
            Err(CompressError::Truncated)
        );
        // A huge run of length extension bytes hits the output cap quickly
        // instead of allocating.
        let mut bomb = vec![0xff];
        bomb.extend(std::iter::repeat_n(255u8, 4 * 1024 * 1024));
        assert_eq!(
            decompress_block(&bomb, 1000),
            Err(CompressError::OutputTooLarge)
        );
        let mut bomb = vec![0x1f, b'a', 1, 0];
        bomb.extend(std::iter::repeat_n(255u8, 4 * 1024 * 1024));
        assert_eq!(
            decompress_block(&bomb, 1000),
            Err(CompressError::OutputTooLarge)
        );
        // Output cap on plain literals and on an expanding match.
        assert_eq!(
            decompress_block(&[0x50, 1, 2, 3, 4, 5], 4),
            Err(CompressError::OutputTooLarge)
        );
        let rle = [0x1f, b'a', 1, 0, 0xf0, 0x50, 1, 2, 3, 4, 5];
        assert_eq!(
            decompress_block(&rle, 20),
            Err(CompressError::OutputTooLarge)
        );
    }

    #[test]
    fn the_final_five_bytes_must_be_literals() {
        // The same four cases the lz4 1.11.1 tool was run on: it rejects a
        // match that reaches into the last five bytes, and accepts one that
        // merely starts within the last twelve.
        // Match runs to the very end.
        assert_eq!(
            decompress_block(&[0x1f, b'a', 1, 0, 0, 0x00], LIMIT),
            Err(CompressError::Corrupt)
        );
        // Match ends four bytes before the end.
        assert_eq!(
            decompress_block(&[0x1f, b'a', 1, 0, 0, 0x40, b'b', b'b', b'b', b'b'], LIMIT),
            Err(CompressError::Corrupt)
        );
        // Exactly five literals after the match is legal.
        let legal = [0x1f, b'a', 1, 0, 0, 0x50, b'b', b'b', b'b', b'b', b'b'];
        let mut expected = vec![b'a'; 20];
        expected.extend_from_slice(b"bbbbb");
        assert_eq!(decompress_block(&legal, LIMIT).unwrap(), expected);
        // A match that starts in the last twelve bytes is tolerated.
        let late = [0x10, b'a', 1, 0, 0x50, b'b', b'b', b'b', b'b', b'b'];
        assert_eq!(decompress_block(&late, LIMIT).unwrap(), b"aaaaabbbbb");
    }

    #[test]
    fn block_truncations_never_panic() {
        for (_, data) in samples().into_iter().filter(|(_, d)| d.len() < 80_000) {
            let block = compress_block(&data, 6).unwrap();
            for cut in 0..block.len().min(400) {
                let _ = decompress_block(&block[..cut], LIMIT);
            }
            for cut in block.len().saturating_sub(400)..block.len() {
                let _ = decompress_block(&block[..cut], LIMIT);
            }
        }
        let mut next = xorshift(0xbad);
        for _ in 0..2000 {
            let len = (next() % 200) as usize;
            let junk: Vec<u8> = (0..len).map(|_| next() as u8).collect();
            let _ = decompress_block(&junk, 4096);
        }
    }

    #[test]
    fn random_structures_round_trip() {
        let mut next = xorshift(0x1234);
        for round in 0..200 {
            let len = (next() % 8000) as usize;
            let mut data = Vec::new();
            while data.len() < len {
                let piece = (next() % 900) as usize + 1;
                match next() % 4 {
                    0 => data.extend(std::iter::repeat_n((next() >> 8) as u8, piece)),
                    1 => data.extend(noise(next(), piece)),
                    2 => data.extend(words(next(), piece)),
                    _ => {
                        if !data.is_empty() {
                            let back = 1 + (next() as usize % data.len());
                            let start = data.len() - back;
                            for index in 0..piece {
                                data.push(data[start + index % back]);
                            }
                        }
                    }
                }
            }
            data.truncate(len);
            let level = 1 + (next() % u64::from(MAX_LEVEL)) as u8;
            let block = compress_block(&data, level).unwrap();
            check_block_rules(&block, data.len());
            assert_eq!(
                decompress_block(&block, data.len()).unwrap(),
                data,
                "round {round} level {level} len {len}"
            );
        }
    }

    // Frames written by `lz4` 1.11.1, an implementation independent of this
    // one, for the text "hello hello hello hello".
    const CLI_DEFAULT: &[u8] = &[
        0x04, 0x22, 0x4d, 0x18, 0x64, 0x40, 0xa7, 0x0f, 0x00, 0x00, 0x00, 0x68, 0x68, 0x65, 0x6c,
        0x6c, 0x6f, 0x20, 0x06, 0x00, 0x50, 0x68, 0x65, 0x6c, 0x6c, 0x6f, 0x00, 0x00, 0x00, 0x00,
        0xf2, 0x6b, 0x94, 0x0b,
    ];
    const CLI_NO_CONTENT_CRC: &[u8] = &[
        0x04, 0x22, 0x4d, 0x18, 0x60, 0x40, 0x82, 0x0f, 0x00, 0x00, 0x00, 0x68, 0x68, 0x65, 0x6c,
        0x6c, 0x6f, 0x20, 0x06, 0x00, 0x50, 0x68, 0x65, 0x6c, 0x6c, 0x6f, 0x00, 0x00, 0x00, 0x00,
    ];
    const CLI_BLOCK_CRC: &[u8] = &[
        0x04, 0x22, 0x4d, 0x18, 0x74, 0x40, 0xbd, 0x0f, 0x00, 0x00, 0x00, 0x68, 0x68, 0x65, 0x6c,
        0x6c, 0x6f, 0x20, 0x06, 0x00, 0x50, 0x68, 0x65, 0x6c, 0x6c, 0x6f, 0xa9, 0x0f, 0x8a, 0x37,
        0x00, 0x00, 0x00, 0x00, 0xf2, 0x6b, 0x94, 0x0b,
    ];
    const CLI_CONTENT_SIZE: &[u8] = &[
        0x04, 0x22, 0x4d, 0x18, 0x6c, 0x40, 0x17, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x07,
        0x0f, 0x00, 0x00, 0x00, 0x68, 0x68, 0x65, 0x6c, 0x6c, 0x6f, 0x20, 0x06, 0x00, 0x50, 0x68,
        0x65, 0x6c, 0x6c, 0x6f, 0x00, 0x00, 0x00, 0x00, 0xf2, 0x6b, 0x94, 0x0b,
    ];
    const CLI_HC9_WORDS: &[u8] = &[
        0x04, 0x22, 0x4d, 0x18, 0x64, 0x40, 0xa7, 0x85, 0x00, 0x00, 0x00, 0x70, 0x62, 0x65, 0x74,
        0x61, 0x20, 0x74, 0x68, 0x06, 0x00, 0x01, 0x0b, 0x00, 0x00, 0x04, 0x00, 0x44, 0x61, 0x6c,
        0x70, 0x68, 0x15, 0x00, 0x10, 0x7a, 0x05, 0x00, 0x94, 0x67, 0x61, 0x6d, 0x6d, 0x61, 0x20,
        0x64, 0x65, 0x6c, 0x11, 0x00, 0x02, 0x0b, 0x00, 0x16, 0x62, 0x2d, 0x00, 0x78, 0x65, 0x70,
        0x73, 0x69, 0x6c, 0x6f, 0x6e, 0x13, 0x00, 0x16, 0x62, 0x3a, 0x00, 0x16, 0x62, 0x34, 0x00,
        0x0d, 0x3a, 0x00, 0x07, 0x61, 0x00, 0x0c, 0x6b, 0x00, 0x03, 0x16, 0x00, 0x03, 0x5b, 0x00,
        0x07, 0x4b, 0x00, 0x05, 0xae, 0x00, 0x1c, 0x7a, 0x59, 0x00, 0x02, 0xb5, 0x00, 0x07, 0xbb,
        0x00, 0x07, 0x22, 0x00, 0x0a, 0x49, 0x00, 0x2c, 0x74, 0x68, 0xeb, 0x00, 0x08, 0x06, 0x00,
        0x07, 0xec, 0x00, 0x08, 0x23, 0x00, 0x07, 0xd4, 0x00, 0x02, 0x17, 0x00, 0x08, 0x7c, 0x00,
        0x04, 0xaf, 0x00, 0x50, 0x73, 0x69, 0x6c, 0x6f, 0x6e, 0x00, 0x00, 0x00, 0x00, 0x0c, 0x1e,
        0x45, 0x87,
    ];

    fn cli_words() -> Vec<u8> {
        const LIST: [&str; 8] = [
            "alpha", "beta", "gamma", "delta", "epsilon", "zeta", "eta", "theta",
        ];
        let mut state = 777u64;
        let mut parts = Vec::new();
        for _ in 0..60 {
            state = (state * 1_103_515_245 + 12_345) & 0x7fff_ffff;
            parts.push(LIST[((state >> 8) % 8) as usize]);
        }
        parts.join(" ").into_bytes()
    }

    #[test]
    fn decodes_frames_written_by_the_lz4_tool() {
        let hello = b"hello hello hello hello";
        for (name, frame) in [
            ("default", CLI_DEFAULT),
            ("no content crc", CLI_NO_CONTENT_CRC),
            ("block crc", CLI_BLOCK_CRC),
            ("content size", CLI_CONTENT_SIZE),
        ] {
            assert_eq!(decompress(frame, LIMIT).unwrap(), hello, "{name}");
        }
        assert_eq!(decompress(CLI_HC9_WORDS, LIMIT).unwrap(), cli_words());
        let info = frame_info(CLI_CONTENT_SIZE).unwrap();
        assert_eq!(info.content_size, Some(23));
        assert!(info.independent && info.content_checksum && !info.block_checksum);
        // The tool picks a block size to fit the input.
        assert_eq!(info.block_size, BlockSize::K64);
        let info = frame_info(CLI_BLOCK_CRC).unwrap();
        assert!(info.block_checksum);
        assert!(!frame_info(CLI_NO_CONTENT_CRC).unwrap().content_checksum);
    }

    #[test]
    fn our_header_bytes_match_the_lz4_tool() {
        // The tool's default frame for the same input differs only in block
        // contents; the descriptor and trailer must be identical.
        let input = b"hello hello hello hello";
        let base = FrameOptions {
            block_size: BlockSize::K64,
            ..FrameOptions::default()
        };
        let ours = compress_frame(input, &base).unwrap();
        assert_eq!(&ours[..7], &CLI_DEFAULT[..7]);
        assert_eq!(
            &ours[ours.len() - 8..],
            &CLI_DEFAULT[CLI_DEFAULT.len() - 8..]
        );
        let sized = compress_frame(
            input,
            &FrameOptions {
                content_size: true,
                ..base.clone()
            },
        )
        .unwrap();
        assert_eq!(&sized[..15], &CLI_CONTENT_SIZE[..15]);
        let no_crc = compress_frame(
            input,
            &FrameOptions {
                content_checksum: false,
                ..base.clone()
            },
        )
        .unwrap();
        assert_eq!(&no_crc[..7], &CLI_NO_CONTENT_CRC[..7]);
        let block_crc = compress_frame(
            input,
            &FrameOptions {
                block_checksum: true,
                ..base
            },
        )
        .unwrap();
        assert_eq!(&block_crc[..7], &CLI_BLOCK_CRC[..7]);
    }

    fn frame_round_trip(data: &[u8], options: &FrameOptions<'_>) -> Vec<u8> {
        let frame = compress_frame(data, options).unwrap();
        let decode = DecodeOptions {
            max_output: LIMIT,
            dictionary: options.dictionary,
        };
        let back = decompress_frames(&frame, &decode)
            .unwrap_or_else(|e| panic!("{options:?} len {}: {e:?}", data.len()));
        assert!(back == data, "{options:?} len {}", data.len());
        frame
    }

    #[test]
    fn frame_option_matrix_round_trips() {
        let mut data = words(41, 40_000);
        data.extend(noise(42, 10_000));
        data.extend(words(41, 40_000));
        for independent in [true, false] {
            for block_checksum in [false, true] {
                for content_checksum in [false, true] {
                    for content_size in [false, true] {
                        for block_size in [BlockSize::K64, BlockSize::M4] {
                            for level in [1u8, 12] {
                                frame_round_trip(
                                    &data,
                                    &FrameOptions {
                                        level,
                                        block_size,
                                        independent,
                                        block_checksum,
                                        content_checksum,
                                        content_size,
                                        dictionary: None,
                                        dictionary_id: None,
                                    },
                                );
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn frames_cover_edge_sizes() {
        for (_, data) in samples() {
            for independent in [true, false] {
                frame_round_trip(
                    &data,
                    &FrameOptions {
                        independent,
                        block_size: BlockSize::K64,
                        block_checksum: true,
                        content_size: true,
                        ..FrameOptions::default()
                    },
                );
            }
        }
        // Exactly one block, exactly two blocks, one byte over.
        for len in [65_535usize, 65_536, 65_537, 131_072] {
            frame_round_trip(
                &words(77, len),
                &FrameOptions {
                    block_size: BlockSize::K64,
                    ..FrameOptions::default()
                },
            );
        }
    }

    #[test]
    fn incompressible_blocks_are_stored() {
        let data = noise(51, 70_000);
        let frame = frame_round_trip(
            &data,
            &FrameOptions {
                block_size: BlockSize::K64,
                content_checksum: false,
                ..FrameOptions::default()
            },
        );
        // Header (7) + two blocks each with a 4-byte size + EndMark.
        assert_eq!(frame.len(), 7 + 4 + 65_536 + 4 + (70_000 - 65_536) + 4);
        let first = u32::from_le_bytes(frame[7..11].try_into().unwrap());
        assert_eq!(first, 0x8000_0000 | 65_536);
    }

    #[test]
    fn empty_input_frame() {
        let frame = frame_round_trip(b"", &FrameOptions::default());
        // magic, FLG, BD, HC, EndMark, content checksum of nothing.
        assert_eq!(frame.len(), 4 + 3 + 4 + 4);
        assert_eq!(&frame[frame.len() - 4..], &0x02cc_5d05u32.to_le_bytes());
    }

    #[test]
    fn linked_blocks_share_history() {
        let block = words(61, 60_000);
        let mut data = block.clone();
        data.extend_from_slice(&block);
        let size = BlockSize::K64;
        let independent = compress_frame(
            &data,
            &FrameOptions {
                block_size: size,
                independent: true,
                ..FrameOptions::default()
            },
        )
        .unwrap();
        let linked = frame_round_trip(
            &data,
            &FrameOptions {
                block_size: size,
                independent: false,
                ..FrameOptions::default()
            },
        );
        // With 60 000-byte inputs the second 64 KiB block holds the tail of
        // the first copy plus the second; linked blocks collapse it.
        assert!(
            linked.len() < independent.len(),
            "{} vs {}",
            linked.len(),
            independent.len()
        );
    }

    #[test]
    fn frame_dictionaries() {
        let dictionary = noise(71, 30_000);
        let data = dictionary[2_000..9_000].to_vec();
        for independent in [true, false] {
            let options = FrameOptions {
                independent,
                dictionary: Some(&dictionary),
                dictionary_id: Some(0xfeed_beef),
                ..FrameOptions::default()
            };
            let frame = frame_round_trip(&data, &options);
            assert!(
                frame.len() < 200,
                "independent={independent}: {}",
                frame.len()
            );
            let info = frame_info(&frame).unwrap();
            assert_eq!(info.dictionary_id, Some(0xfeed_beef));
            // Without the dictionary the matches cannot be resolved.
            assert_eq!(decompress(&frame, LIMIT), Err(CompressError::Corrupt));
        }
        assert_eq!(
            compress_frame(
                b"x",
                &FrameOptions {
                    dictionary_id: Some(1),
                    ..FrameOptions::default()
                }
            ),
            Err(CompressError::Unsupported)
        );
    }

    #[test]
    fn dictionary_linked_multiblock_round_trip() {
        // A linked frame over several 64 KiB blocks whose first block also
        // reaches into a dictionary: every history source is exercised.
        let dictionary = noise(73, 50_000);
        let mut data = dictionary[20_000..28_000].to_vec();
        data.extend(words(74, 200_000));
        let earlier = data[10_000..30_000].to_vec();
        data.extend_from_slice(&earlier);
        let options = FrameOptions {
            block_size: BlockSize::K64,
            independent: false,
            dictionary: Some(&dictionary),
            dictionary_id: Some(0x1234_5678),
            content_size: true,
            block_checksum: true,
            ..FrameOptions::default()
        };
        let frame = frame_round_trip(&data, &options);
        assert!(frame.len() < data.len());
        let info = frame_info(&frame).unwrap();
        assert_eq!(info.content_size, Some(data.len() as u64));
        assert!(!info.independent);
    }

    #[test]
    fn linked_history_does_not_cross_frames() {
        // The first frame leaves plenty of output behind; a linked block in
        // the second frame must not be allowed to reach into it.
        let mut stream = compress_frame(&vec![b'a'; 4096], &FrameOptions::default()).unwrap();
        stream.extend_from_slice(&FRAME_MAGIC.to_le_bytes());
        let descriptor = [0x40u8, 0x40]; // version 1, linked blocks, 64 KiB
        stream.extend_from_slice(&descriptor);
        stream.push(header_checksum(&descriptor));
        // Token 0: a match of four at offset four before any output, then
        // the mandatory literal tail.
        let body = [0x00u8, 0x04, 0x00, 0x50, b'a', b'a', b'a', b'a', b'a'];
        stream.extend_from_slice(&(body.len() as u32).to_le_bytes());
        stream.extend_from_slice(&body);
        stream.extend_from_slice(&0u32.to_le_bytes());
        assert_eq!(decompress(&stream, LIMIT), Err(CompressError::Corrupt));
    }

    #[test]
    fn frame_header_validation() {
        let good = compress_frame(
            b"payload payload payload payload",
            &FrameOptions {
                content_size: true,
                ..FrameOptions::default()
            },
        )
        .unwrap();
        assert!(decompress(&good, LIMIT).is_ok());
        let patch = |index: usize, value: u8| {
            let mut bad = good.clone();
            bad[index] = value;
            bad
        };
        // Wrong magic.
        assert_eq!(
            decompress(&patch(0, 0x05), LIMIT),
            Err(CompressError::Corrupt)
        );
        // Version 2.
        assert_eq!(
            decompress(&patch(4, good[4] & 0x3f | 0x80), LIMIT),
            Err(CompressError::Unsupported)
        );
        // Reserved FLG bit.
        assert_eq!(
            decompress(&patch(4, good[4] | 0x02), LIMIT),
            Err(CompressError::Corrupt)
        );
        // Reserved BD bits, and an undefined block size id.
        assert_eq!(
            decompress(&patch(5, good[5] | 0x01), LIMIT),
            Err(CompressError::Corrupt)
        );
        assert_eq!(
            decompress(&patch(5, 0x30), LIMIT),
            Err(CompressError::Corrupt)
        );
        // Damaged descriptor checksum.
        let hc = 4 + 2 + 8;
        assert_eq!(
            decompress(&patch(hc, good[hc] ^ 1), LIMIT),
            Err(CompressError::CrcMismatch)
        );
        // Damaged content size is caught by the header checksum.
        assert_eq!(
            decompress(&patch(6, good[6] ^ 1), LIMIT),
            Err(CompressError::CrcMismatch)
        );
        // The legacy frame format is recognised but unsupported.
        assert_eq!(
            decompress(&0x184c_2102u32.to_le_bytes(), LIMIT),
            Err(CompressError::Unsupported)
        );
        assert_eq!(decompress(&[], LIMIT), Err(CompressError::Truncated));
    }

    #[test]
    fn frame_integrity_checks() {
        let data = words(81, 5_000);
        let options = FrameOptions {
            block_checksum: true,
            ..FrameOptions::default()
        };
        let frame = compress_frame(&data, &options).unwrap();
        // Content checksum.
        let mut bad = frame.clone();
        let last = bad.len() - 1;
        bad[last] ^= 1;
        assert_eq!(decompress(&bad, LIMIT), Err(CompressError::CrcMismatch));
        // Block checksum (the four bytes after the block, before EndMark).
        let mut bad = frame.clone();
        let index = frame.len() - 4 - 4 - 4;
        bad[index] ^= 1;
        assert_eq!(decompress(&bad, LIMIT), Err(CompressError::CrcMismatch));
        // Wrong declared content size with otherwise valid checksums.
        let mut sized = compress_frame(
            &data,
            &FrameOptions {
                content_size: true,
                ..FrameOptions::default()
            },
        )
        .unwrap();
        let mut descriptor = sized[4..4 + 2 + 8].to_vec();
        descriptor[2] ^= 1;
        sized[4 + 2] ^= 1;
        sized[4 + 2 + 8] = header_checksum(&descriptor);
        assert_eq!(decompress(&sized, LIMIT), Err(CompressError::Corrupt));
        // A block bigger than the frame's maximum.
        let mut oversized = Vec::new();
        oversized.extend_from_slice(&FRAME_MAGIC.to_le_bytes());
        let descriptor = [0x60u8, 0x40];
        oversized.extend_from_slice(&descriptor);
        oversized.push(header_checksum(&descriptor));
        oversized.extend_from_slice(&(65_537u32 | 0x8000_0000).to_le_bytes());
        oversized.extend(std::iter::repeat_n(0u8, 65_537));
        oversized.extend_from_slice(&0u32.to_le_bytes());
        assert_eq!(decompress(&oversized, LIMIT), Err(CompressError::Corrupt));
        // A compressed block that expands past the frame's maximum.
        let mut expanding = Vec::new();
        expanding.extend_from_slice(&FRAME_MAGIC.to_le_bytes());
        expanding.extend_from_slice(&descriptor);
        expanding.push(header_checksum(&descriptor));
        let mut body = vec![0x1f, b'a', 1, 0];
        // 4 + 15 + 255 * 257 + ... > 65 536 decoded bytes.
        body.extend(std::iter::repeat_n(255u8, 258));
        body.push(0);
        body.push(0x50);
        body.extend_from_slice(b"aaaaa");
        expanding.extend_from_slice(&(body.len() as u32).to_le_bytes());
        expanding.extend_from_slice(&body);
        expanding.extend_from_slice(&0u32.to_le_bytes());
        assert_eq!(decompress(&expanding, LIMIT), Err(CompressError::Corrupt));
        // The caller's cap applies independently.
        let frame = compress_frame(&vec![0u8; 100_000], &FrameOptions::default()).unwrap();
        assert_eq!(
            decompress(&frame, 99_999),
            Err(CompressError::OutputTooLarge)
        );
        assert_eq!(decompress(&frame, 100_000).unwrap().len(), 100_000);
        let stored = compress_frame(&noise(5, 5_000), &FrameOptions::default()).unwrap();
        assert_eq!(
            decompress(&stored, 4_999),
            Err(CompressError::OutputTooLarge)
        );
    }

    #[test]
    fn declared_content_size_is_not_trusted_for_allocation() {
        let mut frame = Vec::new();
        frame.extend_from_slice(&FRAME_MAGIC.to_le_bytes());
        let mut descriptor = vec![0x68u8, 0x40];
        descriptor.extend_from_slice(&u64::MAX.to_le_bytes());
        frame.extend_from_slice(&descriptor);
        frame.push(header_checksum(&descriptor));
        frame.extend_from_slice(&0u32.to_le_bytes());
        assert_eq!(decompress(&frame, LIMIT), Err(CompressError::Corrupt));
    }

    #[test]
    fn every_truncation_is_reported() {
        let data = words(91, 150_000);
        for options in [
            FrameOptions {
                block_size: BlockSize::K64,
                block_checksum: true,
                ..FrameOptions::default()
            },
            FrameOptions {
                block_size: BlockSize::K64,
                content_checksum: false,
                independent: false,
                content_size: true,
                ..FrameOptions::default()
            },
        ] {
            let frame = compress_frame(&data, &options).unwrap();
            let step = (frame.len() / 600).max(1);
            let mut cuts: Vec<usize> = (0..frame.len()).step_by(step).collect();
            cuts.extend(frame.len().saturating_sub(40)..frame.len());
            cuts.extend(0..30);
            for cut in cuts {
                assert_eq!(
                    decompress(&frame[..cut], LIMIT),
                    Err(CompressError::Truncated),
                    "cut {cut} of {}",
                    frame.len()
                );
            }
        }
    }

    #[test]
    fn bit_flips_never_yield_wrong_output() {
        let data = words(101, 3_000);
        let frame = compress_frame(
            &data,
            &FrameOptions {
                block_checksum: true,
                content_size: true,
                ..FrameOptions::default()
            },
        )
        .unwrap();
        for byte in 0..frame.len() {
            for bit in 0..8 {
                let mut damaged = frame.clone();
                damaged[byte] ^= 1 << bit;
                if let Ok(out) = decompress(&damaged, LIMIT) {
                    assert_eq!(out, data, "byte {byte} bit {bit}");
                }
            }
        }
    }

    #[test]
    fn concatenated_and_skippable_frames() {
        let one = compress_frame(b"first ", &FrameOptions::default()).unwrap();
        let two = compress_frame(
            b"second",
            &FrameOptions {
                independent: false,
                block_checksum: true,
                ..FrameOptions::default()
            },
        )
        .unwrap();
        let skip = skippable_frame(7, b"metadata that is ignored").unwrap();
        assert_eq!(&skip[..4], &0x184d_2a57u32.to_le_bytes());
        let mut stream = skip.clone();
        stream.extend_from_slice(&one);
        stream.extend_from_slice(&skippable_frame(0, b"").unwrap());
        stream.extend_from_slice(&two);
        stream.extend_from_slice(&skippable_frame(15, &[1, 2, 3]).unwrap());
        assert_eq!(decompress(&stream, LIMIT).unwrap(), b"first second");
        // Only skippable frames: valid, and empty.
        assert_eq!(decompress(&skip, LIMIT).unwrap(), b"");
        // The cap spans frames.
        assert_eq!(decompress(&stream, 11), Err(CompressError::OutputTooLarge));
        // Anything after the last frame must be a whole frame.
        let mut junk = stream.clone();
        junk.extend_from_slice(b"junk");
        assert_eq!(decompress(&junk, LIMIT), Err(CompressError::Corrupt));
        let mut short = stream.clone();
        short.extend_from_slice(&[1, 2]);
        assert_eq!(decompress(&short, LIMIT), Err(CompressError::Truncated));
        let mut padded = stream.clone();
        padded.extend_from_slice(&[0; 8]);
        assert_eq!(decompress(&padded, LIMIT), Err(CompressError::Corrupt));
        // A skippable frame whose payload is cut off.
        assert_eq!(
            decompress(&skip[..skip.len() - 1], LIMIT),
            Err(CompressError::Truncated)
        );
        assert_eq!(skippable_frame(16, b""), Err(CompressError::Unsupported));
    }

    #[test]
    fn frame_options_are_validated() {
        for level in [0u8, MAX_LEVEL + 1] {
            assert_eq!(
                compress_frame(
                    b"x",
                    &FrameOptions {
                        level,
                        ..FrameOptions::default()
                    }
                ),
                Err(CompressError::Unsupported)
            );
        }
    }

    #[test]
    fn random_frames_round_trip() {
        let mut next = xorshift(0xf4a3);
        for round in 0..60 {
            let len = (next() % 200_000) as usize;
            let mut data = words(next(), len / 2);
            data.extend(noise(next(), len / 4));
            let copy = data[..data.len() / 3].to_vec();
            data.extend_from_slice(&copy);
            let options = FrameOptions {
                level: 1 + (next() % u64::from(MAX_LEVEL)) as u8,
                block_size: [
                    BlockSize::K64,
                    BlockSize::K256,
                    BlockSize::M1,
                    BlockSize::M4,
                ][(next() % 4) as usize],
                independent: next().is_multiple_of(2),
                block_checksum: next().is_multiple_of(2),
                content_checksum: next().is_multiple_of(2),
                content_size: next().is_multiple_of(2),
                dictionary: None,
                dictionary_id: None,
            };
            let frame = compress_frame(&data, &options).unwrap();
            assert_eq!(
                decompress(&frame, LIMIT).unwrap(),
                data,
                "round {round} {options:?}"
            );
        }
    }
}
