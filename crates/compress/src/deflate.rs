// SPDX-License-Identifier: GPL-3.0-or-later
//! Streaming DEFLATE (RFC 1951) with zlib (RFC 1950) and gzip (RFC 1952)
//! containers.
//!
//! Written from the public RFC texts; no host zlib is used. The encoder emits
//! stored, fixed-Huffman and dynamic-Huffman blocks, choosing the smallest per
//! block from exact bit counts, over a 32 KiB sliding window that persists
//! between calls. The decoder is resumable: input may arrive in arbitrary
//! pieces, every table and length is validated before use, and output is
//! bounded by a caller-supplied limit.
//!
//! Both sides accept a preset dictionary, which is how MSZIP blocks in a
//! Cabinet folder see the previous 32 KiB of plaintext.

use crate::crc32::crc32_update;
use crate::length_limited::limited_lengths;
use crate::{CompressError, Result};

const WINDOW: usize = 32 * 1024;
const MIN_MATCH: usize = 3;
const MAX_MATCH: usize = 258;
const END_OF_BLOCK: usize = 256;
/// Input bytes gathered before a chunk is compressed.
const CHUNK: usize = 64 * 1024;
/// Symbols per block; dynamic tables adapt better to shorter blocks.
const BLOCK_TOKENS: usize = 32 * 1024;

const LENGTH_BASE: [u16; 29] = [
    3, 4, 5, 6, 7, 8, 9, 10, 11, 13, 15, 17, 19, 23, 27, 31, 35, 43, 51, 59, 67, 83, 99, 115, 131,
    163, 195, 227, 258,
];
const LENGTH_EXTRA: [u8; 29] = [
    0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 4, 5, 5, 5, 5, 0,
];
const DIST_BASE: [u16; 30] = [
    1, 2, 3, 4, 5, 7, 9, 13, 17, 25, 33, 49, 65, 97, 129, 193, 257, 385, 513, 769, 1025, 1537,
    2049, 3073, 4097, 6145, 8193, 12289, 16385, 24577,
];
const DIST_EXTRA: [u8; 30] = [
    0, 0, 0, 0, 1, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6, 6, 7, 7, 8, 8, 9, 9, 10, 10, 11, 11, 12, 12, 13,
    13,
];
const CODE_LENGTH_ORDER: [usize; 19] = [
    16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15,
];

/// Adler-32 update (RFC 1950 section 8.2); the empty checksum is `1`.
pub fn adler32_update(adler: u32, data: &[u8]) -> u32 {
    const MOD: u32 = 65_521;
    let mut a = adler & 0xffff;
    let mut b = adler >> 16;
    // 5552 is the largest block whose sums cannot overflow a u32.
    for chunk in data.chunks(5552) {
        for &byte in chunk {
            a += u32::from(byte);
            b += a;
        }
        a %= MOD;
        b %= MOD;
    }
    (b << 16) | a
}

pub fn adler32(data: &[u8]) -> u32 {
    adler32_update(1, data)
}

/// Stream framing around the DEFLATE data.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Container {
    /// Bare RFC 1951 stream.
    Raw,
    /// RFC 1950: two header bytes, optional dictionary id, Adler-32 trailer.
    Zlib,
    /// RFC 1952: one or more members, each with a CRC-32 and size trailer.
    Gzip,
}

/// Optional gzip header fields (RFC 1952 section 2.3).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GzipHeader {
    /// Modification time, seconds since the Unix epoch (0 = unavailable).
    pub modified: u32,
    /// Operating system code; 255 means unknown.
    pub os: u8,
    /// Extra flags as read from a member. The encoder derives XFL from the
    /// level and ignores this field.
    pub extra_flags: u8,
    pub extra: Option<Vec<u8>>,
    pub name: Option<Vec<u8>>,
    pub comment: Option<Vec<u8>>,
    /// Emit (or, when parsed, require) the 16-bit header checksum.
    pub header_crc: bool,
    /// The FTEXT hint.
    pub text: bool,
}

impl Default for GzipHeader {
    fn default() -> Self {
        Self {
            modified: 0,
            os: 255,
            extra_flags: 0,
            extra: None,
            name: None,
            comment: None,
            header_crc: false,
            text: false,
        }
    }
}

// ---------------------------------------------------------------------------
// Encoder
// ---------------------------------------------------------------------------

struct BitSink {
    bytes: Vec<u8>,
    accumulator: u64,
    count: u32,
}

impl BitSink {
    fn put(&mut self, value: u32, count: u32) {
        debug_assert!(count <= 32 && (count == 32 || value >> count == 0));
        self.accumulator |= u64::from(value) << self.count;
        self.count += count;
        while self.count >= 8 {
            self.bytes.push(self.accumulator as u8);
            self.accumulator >>= 8;
            self.count -= 8;
        }
    }

    fn align(&mut self) {
        if self.count > 0 {
            self.bytes.push(self.accumulator as u8);
            self.accumulator = 0;
            self.count = 0;
        }
    }
}

fn reverse_bits(mut code: u32, length: u32) -> u32 {
    let mut out = 0;
    for _ in 0..length {
        out = (out << 1) | (code & 1);
        code >>= 1;
    }
    out
}

/// Canonical code values (MSB-first) for `lengths` (RFC 1951 section 3.2.2).
fn canonical_codes(lengths: &[u8]) -> Vec<u16> {
    let mut counts = [0u32; 16];
    for &len in lengths {
        counts[usize::from(len)] += 1;
    }
    counts[0] = 0;
    let mut next = [0u32; 16];
    let mut code = 0u32;
    for len in 1..16 {
        code = (code + counts[len - 1]) << 1;
        next[len] = code;
    }
    lengths
        .iter()
        .map(|&len| {
            if len == 0 {
                0
            } else {
                let value = next[usize::from(len)];
                next[usize::from(len)] += 1;
                value as u16
            }
        })
        .collect()
}

#[derive(Clone, Copy)]
struct Token {
    /// Zero for a literal byte, otherwise the match length.
    length: u16,
    /// The literal byte, or the match distance.
    value: u16,
}

#[derive(Clone, Copy)]
struct Effort {
    chain: usize,
    nice: usize,
    lazy: usize,
}

fn effort(level: u8) -> Effort {
    let (chain, nice, lazy) = match level {
        1 => (4, 8, 0),
        2 => (8, 16, 0),
        3 => (32, 32, 0),
        4 => (16, 16, 4),
        5 => (32, 32, 16),
        6 => (128, 128, 16),
        7 => (256, 128, 32),
        8 => (1024, 258, 128),
        _ => (4096, 258, 258),
    };
    Effort { chain, nice, lazy }
}

fn length_symbol(length: usize) -> usize {
    LENGTH_BASE.partition_point(|&base| usize::from(base) <= length) - 1
}

fn distance_symbol(distance: usize) -> usize {
    DIST_BASE.partition_point(|&base| usize::from(base) <= distance) - 1
}

struct Matcher<'a> {
    buffer: &'a [u8],
    head: Vec<u32>,
    prev: Vec<u32>,
    inserted: usize,
    effort: Effort,
}

const NONE: u32 = u32::MAX;
const HASH_BITS: u32 = 15;

impl<'a> Matcher<'a> {
    fn new(buffer: &'a [u8], effort: Effort) -> Self {
        Self {
            buffer,
            head: vec![NONE; 1 << HASH_BITS],
            prev: vec![NONE; WINDOW],
            inserted: 0,
            effort,
        }
    }

    fn hash(&self, position: usize) -> usize {
        let word = u32::from(self.buffer[position])
            | u32::from(self.buffer[position + 1]) << 8
            | u32::from(self.buffer[position + 2]) << 16;
        (word.wrapping_mul(0x1e35_a7bd) >> (32 - HASH_BITS)) as usize
    }

    fn insert_until(&mut self, upto: usize) {
        let limit = self.buffer.len().saturating_sub(MIN_MATCH - 1);
        let mut position = self.inserted;
        while position < upto && position < limit {
            let slot = self.hash(position);
            self.prev[position & (WINDOW - 1)] = self.head[slot];
            self.head[slot] = position as u32;
            position += 1;
        }
        self.inserted = self.inserted.max(upto);
    }

    /// Longest match at `position` among earlier positions, as
    /// `(length, distance)`; length zero means none.
    fn find(&self, position: usize, previous_length: usize) -> (usize, usize) {
        let remaining = self.buffer.len() - position;
        if remaining < MIN_MATCH {
            return (0, 0);
        }
        let limit = remaining.min(MAX_MATCH);
        let mut best = (0usize, 0usize);
        let mut chain = self.effort.chain;
        if previous_length >= self.effort.nice {
            chain >>= 2;
        }
        let mut candidate = self.head[self.hash(position)];
        while chain > 0 && candidate != NONE && (candidate as usize) < position {
            let earlier = candidate as usize;
            let distance = position - earlier;
            if distance > WINDOW {
                break;
            }
            let mut length = 0;
            while length < limit && self.buffer[earlier + length] == self.buffer[position + length]
            {
                length += 1;
            }
            // A three-byte match far away costs more than three literals.
            if length >= MIN_MATCH && length > best.0 && !(length == MIN_MATCH && distance > 4096) {
                best = (length, distance);
                if length >= self.effort.nice || length == limit {
                    break;
                }
            }
            let next = self.prev[earlier & (WINDOW - 1)];
            if next == NONE || next >= candidate {
                break;
            }
            candidate = next;
            chain -= 1;
        }
        best
    }

    fn tokenize(&mut self, start: usize) -> Vec<Token> {
        let end = self.buffer.len();
        self.insert_until(start);
        let mut tokens = Vec::new();
        let mut position = start;
        while position < end {
            let (length, distance) = self.find(position, 0);
            self.insert_until(position + 1);
            if length >= MIN_MATCH {
                if self.effort.lazy > 0 && length < self.effort.lazy && position + 1 < end {
                    let (later, _) = self.find(position + 1, length);
                    if later > length {
                        tokens.push(Token {
                            length: 0,
                            value: u16::from(self.buffer[position]),
                        });
                        position += 1;
                        continue;
                    }
                }
                tokens.push(Token {
                    length: length as u16,
                    value: distance as u16,
                });
                position += length;
                self.insert_until(position);
            } else {
                tokens.push(Token {
                    length: 0,
                    value: u16::from(self.buffer[position]),
                });
                position += 1;
            }
        }
        tokens
    }
}

fn fixed_literal_lengths() -> [u8; 288] {
    let mut lengths = [8u8; 288];
    lengths[144..256].fill(9);
    lengths[256..280].fill(7);
    lengths
}

struct Frequencies {
    literal: [u32; 286],
    distance: [u32; 30],
    extra_bits: u64,
}

fn frequencies(tokens: &[Token]) -> Frequencies {
    let mut result = Frequencies {
        literal: [0; 286],
        distance: [0; 30],
        extra_bits: 0,
    };
    for token in tokens {
        if token.length == 0 {
            result.literal[usize::from(token.value)] += 1;
        } else {
            let symbol = length_symbol(usize::from(token.length));
            result.literal[257 + symbol] += 1;
            result.extra_bits += u64::from(LENGTH_EXTRA[symbol]);
            let dsymbol = distance_symbol(usize::from(token.value));
            result.distance[dsymbol] += 1;
            result.extra_bits += u64::from(DIST_EXTRA[dsymbol]);
        }
    }
    result.literal[END_OF_BLOCK] += 1;
    result
}

/// A prefix code needs two used symbols to be complete; add a harmless unused
/// one when fewer are present, as zlib does.
fn ensure_two(frequencies: &mut [u32]) {
    let used = frequencies.iter().filter(|&&count| count != 0).count();
    let mut missing = 2usize.saturating_sub(used);
    for slot in frequencies.iter_mut() {
        if missing == 0 {
            break;
        }
        if *slot == 0 {
            *slot = 1;
            missing -= 1;
        }
    }
}

enum Rle {
    Literal(u8),
    Repeat { symbol: u8, bits: u32, value: u32 },
}

fn run_length_encode(lengths: &[u8]) -> Vec<Rle> {
    let mut out = Vec::new();
    let mut index = 0;
    while index < lengths.len() {
        let value = lengths[index];
        let mut run = 1;
        while index + run < lengths.len() && lengths[index + run] == value {
            run += 1;
        }
        if value == 0 {
            if run >= 11 {
                let take = run.min(138);
                out.push(Rle::Repeat {
                    symbol: 18,
                    bits: 7,
                    value: (take - 11) as u32,
                });
                index += take;
            } else if run >= 3 {
                out.push(Rle::Repeat {
                    symbol: 17,
                    bits: 3,
                    value: (run - 3) as u32,
                });
                index += run;
            } else {
                out.push(Rle::Literal(0));
                index += 1;
            }
        } else {
            out.push(Rle::Literal(value));
            index += 1;
            let mut left = run - 1;
            while left >= 3 {
                let take = left.min(6);
                out.push(Rle::Repeat {
                    symbol: 16,
                    bits: 2,
                    value: (take - 3) as u32,
                });
                index += take;
                left -= take;
            }
            for _ in 0..left {
                out.push(Rle::Literal(value));
                index += 1;
            }
        }
    }
    out
}

struct DynamicPlan {
    literal_lengths: Vec<u8>,
    distance_lengths: Vec<u8>,
    code_lengths: Vec<u8>,
    rle: Vec<Rle>,
    hlit: usize,
    hdist: usize,
    hclen: usize,
    header_bits: u64,
}

fn plan_dynamic(stats: &Frequencies) -> Option<DynamicPlan> {
    let mut literal = stats.literal;
    let mut distance = stats.distance;
    ensure_two(&mut literal);
    ensure_two(&mut distance);
    let literal_lengths = limited_lengths(&literal, 15)?;
    let distance_lengths = limited_lengths(&distance, 15)?;
    let hlit = literal_lengths
        .iter()
        .rposition(|&len| len != 0)
        .map_or(257, |p| (p + 1).max(257));
    let hdist = distance_lengths
        .iter()
        .rposition(|&len| len != 0)
        .map_or(1, |p| p + 1);
    let mut all = literal_lengths[..hlit].to_vec();
    all.extend_from_slice(&distance_lengths[..hdist]);
    let rle = run_length_encode(&all);
    let mut code_frequencies = [0u32; 19];
    for item in &rle {
        match item {
            Rle::Literal(value) => code_frequencies[usize::from(*value)] += 1,
            Rle::Repeat { symbol, .. } => code_frequencies[usize::from(*symbol)] += 1,
        }
    }
    ensure_two(&mut code_frequencies);
    let code_lengths = limited_lengths(&code_frequencies, 7)?;
    let hclen = CODE_LENGTH_ORDER
        .iter()
        .rposition(|&symbol| code_lengths[symbol] != 0)
        .map_or(4, |p| (p + 1).max(4));
    let mut header_bits = 5 + 5 + 4 + 3 * hclen as u64;
    for item in &rle {
        match item {
            Rle::Literal(value) => header_bits += u64::from(code_lengths[usize::from(*value)]),
            Rle::Repeat { symbol, bits, .. } => {
                header_bits += u64::from(code_lengths[usize::from(*symbol)]) + u64::from(*bits);
            }
        }
    }
    Some(DynamicPlan {
        literal_lengths,
        distance_lengths,
        code_lengths,
        rle,
        hlit,
        hdist,
        hclen,
        header_bits,
    })
}

fn weighted_bits(frequencies: &[u32], lengths: &[u8]) -> u64 {
    frequencies
        .iter()
        .zip(lengths)
        .map(|(&count, &len)| u64::from(count) * u64::from(len))
        .sum()
}

/// A streaming DEFLATE encoder with optional zlib or gzip framing.
pub struct Deflater {
    level: u8,
    container: Container,
    sink: BitSink,
    history: Vec<u8>,
    pending: Vec<u8>,
    started: bool,
    finished: bool,
    adler: u32,
    crc: u32,
    total_in: u64,
    header: GzipHeader,
    dictionary_id: Option<u32>,
}

impl Deflater {
    /// `level` 0 stores, 1 is fastest and 9 searches hardest.
    pub fn new(level: u8, container: Container) -> Result<Self> {
        if level > 9 {
            return Err(CompressError::Unsupported);
        }
        Ok(Self {
            level,
            container,
            sink: BitSink {
                bytes: Vec::new(),
                accumulator: 0,
                count: 0,
            },
            history: Vec::new(),
            pending: Vec::new(),
            started: false,
            finished: false,
            adler: 1,
            crc: 0,
            total_in: 0,
            header: GzipHeader::default(),
            dictionary_id: None,
        })
    }

    /// Prime the window with `dictionary`. For zlib framing the header carries
    /// the dictionary's Adler-32. Must be called before any data is written.
    pub fn with_dictionary(mut self, dictionary: &[u8]) -> Result<Self> {
        if self.started || self.total_in != 0 || self.container == Container::Gzip {
            return Err(CompressError::Unsupported);
        }
        let keep = dictionary.len().saturating_sub(WINDOW);
        self.history = dictionary[keep..].to_vec();
        if self.container == Container::Zlib {
            self.dictionary_id = Some(adler32(dictionary));
        }
        Ok(self)
    }

    /// Set the gzip member header. Must be called before any data is written.
    pub fn with_gzip_header(mut self, header: GzipHeader) -> Result<Self> {
        let has_nul = |field: &Option<Vec<u8>>| field.as_ref().is_some_and(|b| b.contains(&0));
        if self.started
            || self.container != Container::Gzip
            || has_nul(&header.name)
            || has_nul(&header.comment)
            || header.extra.as_ref().is_some_and(|b| b.len() > 0xffff)
        {
            return Err(CompressError::Unsupported);
        }
        self.header = header;
        Ok(self)
    }

    fn start(&mut self) {
        if self.started {
            return;
        }
        self.started = true;
        match self.container {
            Container::Raw => {}
            Container::Zlib => {
                let flevel = match self.level {
                    0 | 1 => 0u16,
                    2..=5 => 1,
                    6 => 2,
                    _ => 3,
                };
                let mut flg = (flevel << 6) | (u16::from(self.dictionary_id.is_some()) << 5);
                let cmf = 0x78u16;
                flg += 31 - (cmf * 256 + flg) % 31;
                self.sink.bytes.push(cmf as u8);
                self.sink.bytes.push(flg as u8);
                if let Some(id) = self.dictionary_id {
                    self.sink.bytes.extend_from_slice(&id.to_be_bytes());
                }
            }
            Container::Gzip => {
                let header = &self.header;
                let mut flags = 0u8;
                flags |= u8::from(header.text);
                flags |= u8::from(header.header_crc) << 1;
                flags |= u8::from(header.extra.is_some()) << 2;
                flags |= u8::from(header.name.is_some()) << 3;
                flags |= u8::from(header.comment.is_some()) << 4;
                let xfl = match self.level {
                    9 => 2,
                    1 => 4,
                    _ => 0,
                };
                let mut bytes = vec![0x1f, 0x8b, 8, flags];
                bytes.extend_from_slice(&header.modified.to_le_bytes());
                bytes.push(xfl);
                bytes.push(header.os);
                if let Some(extra) = &header.extra {
                    bytes.extend_from_slice(&(extra.len() as u16).to_le_bytes());
                    bytes.extend_from_slice(extra);
                }
                for text in [&header.name, &header.comment].into_iter().flatten() {
                    bytes.extend_from_slice(text);
                    bytes.push(0);
                }
                if header.header_crc {
                    let crc = crc32_update(0, &bytes) as u16;
                    bytes.extend_from_slice(&crc.to_le_bytes());
                }
                self.sink.bytes.extend_from_slice(&bytes);
            }
        }
    }

    fn write_dynamic_header(&mut self, plan: &DynamicPlan) {
        self.sink.put((plan.hlit - 257) as u32, 5);
        self.sink.put((plan.hdist - 1) as u32, 5);
        self.sink.put((plan.hclen - 4) as u32, 4);
        for &symbol in &CODE_LENGTH_ORDER[..plan.hclen] {
            self.sink.put(u32::from(plan.code_lengths[symbol]), 3);
        }
        let codes = canonical_codes(&plan.code_lengths);
        for item in &plan.rle {
            match item {
                Rle::Literal(value) => {
                    let symbol = usize::from(*value);
                    let len = u32::from(plan.code_lengths[symbol]);
                    self.sink
                        .put(reverse_bits(u32::from(codes[symbol]), len), len);
                }
                Rle::Repeat {
                    symbol,
                    bits,
                    value,
                } => {
                    let symbol = usize::from(*symbol);
                    let len = u32::from(plan.code_lengths[symbol]);
                    self.sink
                        .put(reverse_bits(u32::from(codes[symbol]), len), len);
                    self.sink.put(*value, *bits);
                }
            }
        }
    }

    fn write_tokens(&mut self, tokens: &[Token], literal_lengths: &[u8], distance_lengths: &[u8]) {
        let literal_codes = canonical_codes(literal_lengths);
        let distance_codes = canonical_codes(distance_lengths);
        let put_literal = |sink: &mut BitSink, symbol: usize| {
            let len = u32::from(literal_lengths[symbol]);
            sink.put(reverse_bits(u32::from(literal_codes[symbol]), len), len);
        };
        for token in tokens {
            if token.length == 0 {
                put_literal(&mut self.sink, usize::from(token.value));
            } else {
                let symbol = length_symbol(usize::from(token.length));
                put_literal(&mut self.sink, 257 + symbol);
                self.sink.put(
                    u32::from(token.length - LENGTH_BASE[symbol]),
                    u32::from(LENGTH_EXTRA[symbol]),
                );
                let dsymbol = distance_symbol(usize::from(token.value));
                let len = u32::from(distance_lengths[dsymbol]);
                self.sink
                    .put(reverse_bits(u32::from(distance_codes[dsymbol]), len), len);
                self.sink.put(
                    u32::from(token.value - DIST_BASE[dsymbol]),
                    u32::from(DIST_EXTRA[dsymbol]),
                );
            }
        }
        put_literal(&mut self.sink, END_OF_BLOCK);
    }

    fn write_stored(&mut self, raw: &[u8], last: bool) {
        let mut chunks: Vec<&[u8]> = raw.chunks(0xffff).collect();
        if chunks.is_empty() {
            chunks.push(&[]);
        }
        let count = chunks.len();
        for (index, chunk) in chunks.into_iter().enumerate() {
            self.sink.put(u32::from(last && index + 1 == count), 1);
            self.sink.put(0, 2);
            self.sink.align();
            let len = chunk.len() as u16;
            self.sink.bytes.extend_from_slice(&len.to_le_bytes());
            self.sink.bytes.extend_from_slice(&(!len).to_le_bytes());
            self.sink.bytes.extend_from_slice(chunk);
        }
    }

    /// Write one block covering `raw`, choosing the cheapest representation.
    fn write_block(&mut self, tokens: &[Token], raw: &[u8], last: bool) {
        if self.level == 0 {
            self.write_stored(raw, last);
            return;
        }
        let stats = frequencies(tokens);
        let fixed_literals = fixed_literal_lengths();
        let fixed_distances = [5u8; 30];
        let fixed_bits = 3
            + weighted_bits(&stats.literal, &fixed_literals[..286])
            + weighted_bits(&stats.distance, &fixed_distances)
            + stats.extra_bits;
        let plan = plan_dynamic(&stats);
        let dynamic_bits = plan.as_ref().map_or(u64::MAX, |plan| {
            3 + plan.header_bits
                + weighted_bits(&stats.literal, &plan.literal_lengths)
                + weighted_bits(&stats.distance, &plan.distance_lengths)
                + stats.extra_bits
        });
        let stored_bits =
            raw.chunks(0xffff).count().max(1) as u64 * (3 + 7 + 32) + raw.len() as u64 * 8;
        if stored_bits < fixed_bits.min(dynamic_bits) {
            self.write_stored(raw, last);
        } else if let Some(plan) = plan.filter(|_| dynamic_bits < fixed_bits) {
            self.sink.put(u32::from(last), 1);
            self.sink.put(2, 2);
            self.write_dynamic_header(&plan);
            self.write_tokens(tokens, &plan.literal_lengths, &plan.distance_lengths);
        } else {
            self.sink.put(u32::from(last), 1);
            self.sink.put(1, 2);
            // The canonical codes depend on all 288 lengths, including the
            // two reserved symbols that are never emitted.
            self.write_tokens(tokens, &fixed_literals, &fixed_distances);
        }
    }

    /// Compress `chunk` (the next input bytes) against the stored history.
    fn compress_chunk(&mut self, chunk: &[u8], last: bool) {
        let mut buffer = std::mem::take(&mut self.history);
        let start = buffer.len();
        buffer.extend_from_slice(chunk);
        let tokens = if self.level == 0 {
            Vec::new()
        } else {
            Matcher::new(&buffer, effort(self.level)).tokenize(start)
        };
        if self.level == 0 {
            self.write_block(&[], chunk, last);
        } else if tokens.is_empty() {
            // Only an empty final chunk gets here: an empty fixed block.
            self.write_block(&[], &[], last);
        } else {
            let mut raw_at = start;
            let mut blocks = tokens.chunks(BLOCK_TOKENS).peekable();
            while let Some(block) = blocks.next() {
                let span: usize = block
                    .iter()
                    .map(|t| {
                        if t.length == 0 {
                            1
                        } else {
                            usize::from(t.length)
                        }
                    })
                    .sum();
                let raw = buffer[raw_at..raw_at + span].to_vec();
                self.write_block(block, &raw, last && blocks.peek().is_none());
                raw_at += span;
            }
        }
        let keep = buffer.len().saturating_sub(WINDOW);
        self.history = buffer[keep..].to_vec();
    }

    fn drain(&mut self, out: &mut Vec<u8>) {
        out.append(&mut self.sink.bytes);
    }

    /// Append `data` to the stream. Compressed bytes are appended to `out` as
    /// soon as a full chunk has been gathered.
    pub fn write(&mut self, data: &[u8], out: &mut Vec<u8>) -> Result<()> {
        if self.finished {
            return Err(CompressError::Unsupported);
        }
        self.start();
        match self.container {
            Container::Raw => {}
            Container::Zlib => self.adler = adler32_update(self.adler, data),
            Container::Gzip => self.crc = crc32_update(self.crc, data),
        }
        self.total_in += data.len() as u64;
        self.pending.extend_from_slice(data);
        while self.pending.len() >= CHUNK {
            let chunk: Vec<u8> = self.pending.drain(..CHUNK).collect();
            self.compress_chunk(&chunk, false);
        }
        self.drain(out);
        Ok(())
    }

    /// Z_SYNC_FLUSH: compress everything pending and end on a byte boundary
    /// with an empty stored block, so a decoder can emit all data so far.
    pub fn flush(&mut self, out: &mut Vec<u8>) -> Result<()> {
        if self.finished {
            return Err(CompressError::Unsupported);
        }
        self.start();
        if !self.pending.is_empty() {
            let chunk = std::mem::take(&mut self.pending);
            self.compress_chunk(&chunk, false);
        }
        self.write_stored(&[], false);
        self.drain(out);
        Ok(())
    }

    /// Finish the stream and append the trailer.
    pub fn finish(mut self, out: &mut Vec<u8>) -> Result<()> {
        self.start();
        let chunk = std::mem::take(&mut self.pending);
        self.compress_chunk(&chunk, true);
        self.sink.align();
        match self.container {
            Container::Raw => {}
            Container::Zlib => self.sink.bytes.extend_from_slice(&self.adler.to_be_bytes()),
            Container::Gzip => {
                self.sink.bytes.extend_from_slice(&self.crc.to_le_bytes());
                self.sink
                    .bytes
                    .extend_from_slice(&(self.total_in as u32).to_le_bytes());
            }
        }
        self.finished = true;
        self.drain(out);
        Ok(())
    }
}

/// Compress `input` as one raw DEFLATE stream.
pub fn deflate(input: &[u8], level: u8) -> Result<Vec<u8>> {
    one_shot(input, level, Container::Raw, &[])
}

/// Compress `input` as one raw DEFLATE stream whose window starts primed with
/// `dictionary`. This is the MSZIP block form: the decoder must be primed with
/// the same bytes.
pub fn deflate_with_dictionary(input: &[u8], dictionary: &[u8], level: u8) -> Result<Vec<u8>> {
    one_shot(input, level, Container::Raw, dictionary)
}

pub fn zlib_compress(input: &[u8], level: u8) -> Result<Vec<u8>> {
    one_shot(input, level, Container::Zlib, &[])
}

pub fn gzip_compress(input: &[u8], level: u8, header: &GzipHeader) -> Result<Vec<u8>> {
    let mut deflater = Deflater::new(level, Container::Gzip)?.with_gzip_header(header.clone())?;
    let mut out = Vec::new();
    deflater.write(input, &mut out)?;
    deflater.finish(&mut out)?;
    Ok(out)
}

fn one_shot(input: &[u8], level: u8, container: Container, dictionary: &[u8]) -> Result<Vec<u8>> {
    let mut deflater = Deflater::new(level, container)?;
    if !dictionary.is_empty() {
        deflater = deflater.with_dictionary(dictionary)?;
    }
    let mut out = Vec::new();
    deflater.write(input, &mut out)?;
    deflater.finish(&mut out)?;
    Ok(out)
}

// ---------------------------------------------------------------------------
// Decoder
// ---------------------------------------------------------------------------

enum Stop {
    NeedInput,
    Fail(CompressError),
}

type Step<T> = std::result::Result<T, Stop>;

fn corrupt<T>() -> Step<T> {
    Err(Stop::Fail(CompressError::Corrupt))
}

const FAST_BITS: u32 = 10;

struct Table {
    fast: Vec<u16>,
    counts: [u16; 16],
    symbols: Vec<u16>,
}

impl Table {
    /// Build a decoding table. Over-subscribed codes are rejected; incomplete
    /// codes only when `allow_incomplete` and at most one symbol is coded
    /// (RFC 1951 section 3.2.7 allows a lone distance code).
    fn build(lengths: &[u8], allow_incomplete: bool) -> Step<Self> {
        let mut counts = [0u16; 16];
        for &len in lengths {
            if len > 15 {
                return corrupt();
            }
            counts[usize::from(len)] += 1;
        }
        let used = lengths.len() - usize::from(counts[0]);
        let mut left = 1i32;
        for count in &counts[1..] {
            left = (left << 1) - i32::from(*count);
            if left < 0 {
                return corrupt();
            }
        }
        // zlib accepts an incomplete length or distance code only when it is
        // empty or a single one-bit code; a literal/length alphabet of just
        // the end-of-block symbol is the practical case.
        let lone = used == 0 || (used == 1 && counts[1] == 1);
        if left > 0 && !(allow_incomplete && lone) {
            return corrupt();
        }
        let mut offsets = [0usize; 17];
        for len in 1..16 {
            offsets[len + 1] = offsets[len] + usize::from(counts[len]);
        }
        let mut symbols = vec![0u16; used];
        let mut next_code = [0u32; 16];
        let mut code = 0u32;
        for len in 1..16 {
            code = (code + u32::from(counts[len - 1] * u16::from(len > 1))) << 1;
            next_code[len] = code;
        }
        let mut fast = vec![0u16; 1 << FAST_BITS];
        for (symbol, &len) in lengths.iter().enumerate() {
            if len == 0 {
                continue;
            }
            let len = usize::from(len);
            symbols[offsets[len]] = symbol as u16;
            offsets[len] += 1;
            let value = next_code[len];
            next_code[len] += 1;
            if len as u32 <= FAST_BITS {
                let reversed = reverse_bits(value, len as u32) as usize;
                let entry = ((len as u16) << 9) | symbol as u16;
                let mut index = reversed;
                while index < fast.len() {
                    fast[index] = entry;
                    index += 1 << len;
                }
            }
        }
        Ok(Self {
            fast,
            counts,
            symbols,
        })
    }
}

enum State {
    Header,
    BlockHeader,
    Stored {
        remaining: usize,
        last: bool,
    },
    Codes {
        literal: Table,
        distance: Table,
        last: bool,
    },
    Trailer,
    Boundary,
    Done,
}

/// A resumable DEFLATE decoder with optional zlib or gzip framing.
pub struct Inflater {
    container: Container,
    max_output: usize,
    input: Vec<u8>,
    /// Bit position within `input`.
    position: usize,
    state: State,
    window: Vec<u8>,
    window_at: usize,
    filled: usize,
    total_out: u64,
    member_out: u64,
    adler: u32,
    crc: u32,
    dictionary: Vec<u8>,
    members: Vec<GzipHeader>,
    members_done: usize,
    /// Total output length at the end of each completed member.
    member_ends: Vec<u64>,
}

impl Inflater {
    pub fn new(container: Container, max_output: usize) -> Self {
        Self {
            container,
            max_output,
            input: Vec::new(),
            position: 0,
            state: match container {
                Container::Raw => State::BlockHeader,
                _ => State::Header,
            },
            window: vec![0; WINDOW],
            window_at: 0,
            filled: 0,
            total_out: 0,
            member_out: 0,
            adler: 1,
            crc: 0,
            dictionary: Vec::new(),
            members: Vec::new(),
            members_done: 0,
            member_ends: Vec::new(),
        }
    }

    /// Prime the window with `dictionary` (the last 32 KiB are used). For zlib
    /// framing the stream's dictionary id must match its Adler-32.
    pub fn with_dictionary(mut self, dictionary: &[u8]) -> Self {
        let keep = dictionary.len().saturating_sub(WINDOW);
        self.dictionary = dictionary.to_vec();
        for &byte in &dictionary[keep..] {
            self.window[self.window_at] = byte;
            self.window_at = (self.window_at + 1) & (WINDOW - 1);
            self.filled = (self.filled + 1).min(WINDOW);
        }
        self
    }

    /// Headers of the gzip members whose header has been parsed so far.
    pub fn gzip_members(&self) -> &[GzipHeader] {
        &self.members
    }

    /// Whether the stream (all gzip members, if any) ended cleanly.
    pub fn is_complete(&self) -> bool {
        match self.state {
            State::Done => true,
            State::Boundary => self.members_done > 0 && self.input_is_padding(),
            _ => false,
        }
    }

    /// Input bytes that follow the end of a raw or zlib stream.
    pub fn unused_input(&self) -> &[u8] {
        match self.state {
            State::Done => &self.input[self.position.div_ceil(8)..],
            _ => &[],
        }
    }

    fn input_is_padding(&self) -> bool {
        self.input[self.position / 8..].iter().all(|&b| b == 0)
    }

    fn available(&self) -> usize {
        self.input.len() * 8 - self.position
    }

    fn peek(&self, count: u32) -> u32 {
        let byte = self.position >> 3;
        let mut accumulator = 0u64;
        for index in 0..5 {
            accumulator |=
                u64::from(self.input.get(byte + index).copied().unwrap_or(0)) << (8 * index);
        }
        ((accumulator >> (self.position & 7)) & ((1u64 << count) - 1)) as u32
    }

    fn take(&mut self, count: u32) -> Step<u32> {
        if (count as usize) > self.available() {
            return Err(Stop::NeedInput);
        }
        let value = self.peek(count);
        self.position += count as usize;
        Ok(value)
    }

    fn take_byte(&mut self) -> Step<u8> {
        self.take(8).map(|value| value as u8)
    }

    fn align(&mut self) {
        self.position = (self.position + 7) & !7;
    }

    fn decode_symbol(&mut self, table: &Table) -> Step<u16> {
        let available = self.available();
        let entry = table.fast[self.peek(FAST_BITS) as usize];
        if entry != 0 {
            let len = usize::from(entry >> 9);
            if len > available {
                return Err(Stop::NeedInput);
            }
            self.position += len;
            return Ok(entry & 0x1ff);
        }
        // Canonical decoding one bit at a time for codes longer than the fast
        // table (and for invalid prefixes).
        let mut code = 0u32;
        let mut first = 0u32;
        let mut index = 0usize;
        for len in 1..=15usize {
            if len > available {
                return Err(Stop::NeedInput);
            }
            let bit =
                (self.input[(self.position + len - 1) >> 3] >> ((self.position + len - 1) & 7)) & 1;
            code |= u32::from(bit);
            let count = u32::from(table.counts[len]);
            if code < first + count {
                self.position += len;
                return Ok(table.symbols[index + (code - first) as usize]);
            }
            index += count as usize;
            first = (first + count) << 1;
            code <<= 1;
        }
        corrupt()
    }

    fn push_byte(&mut self, out: &mut Vec<u8>, byte: u8) {
        out.push(byte);
        self.window[self.window_at] = byte;
        self.window_at = (self.window_at + 1) & (WINDOW - 1);
        self.filled = (self.filled + 1).min(WINDOW);
    }

    fn account(&mut self, count: usize) -> Step<()> {
        self.total_out += count as u64;
        self.member_out += count as u64;
        if self.total_out > self.max_output as u64 {
            return Err(Stop::Fail(CompressError::OutputTooLarge));
        }
        Ok(())
    }

    fn parse_header(&mut self) -> Step<()> {
        match self.container {
            Container::Raw => Ok(()),
            Container::Zlib => {
                let cmf = self.take_byte()?;
                let flg = self.take_byte()?;
                if cmf & 0x0f != 8
                    || cmf >> 4 > 7
                    || (u16::from(cmf) * 256 + u16::from(flg)) % 31 != 0
                {
                    return corrupt();
                }
                if flg & 0x20 != 0 {
                    let mut id = 0u32;
                    for _ in 0..4 {
                        id = (id << 8) | u32::from(self.take_byte()?);
                    }
                    if self.dictionary.is_empty() {
                        return Err(Stop::Fail(CompressError::Unsupported));
                    }
                    if adler32(&self.dictionary) != id {
                        return corrupt();
                    }
                }
                Ok(())
            }
            Container::Gzip => self.parse_gzip_header(),
        }
    }

    fn parse_gzip_header(&mut self) -> Step<()> {
        // Members start byte-aligned, so the header's raw bytes are exactly
        // the input between the starting and current positions.
        let start = self.position / 8;
        if self.take_byte()? != 0x1f || self.take_byte()? != 0x8b || self.take_byte()? != 8 {
            return corrupt();
        }
        let flags = self.take_byte()?;
        if flags & 0xe0 != 0 {
            return corrupt();
        }
        let mut modified = 0u32;
        for shift in 0..4 {
            modified |= u32::from(self.take_byte()?) << (8 * shift);
        }
        let extra_flags = self.take_byte()?;
        let os = self.take_byte()?;
        let mut header = GzipHeader {
            modified,
            os,
            extra_flags,
            text: flags & 1 != 0,
            header_crc: flags & 2 != 0,
            ..GzipHeader::default()
        };
        if flags & 4 != 0 {
            let low = usize::from(self.take_byte()?);
            let len = low | usize::from(self.take_byte()?) << 8;
            let mut extra = Vec::with_capacity(len);
            for _ in 0..len {
                extra.push(self.take_byte()?);
            }
            header.extra = Some(extra);
        }
        for (flag, name) in [(8u8, true), (16u8, false)] {
            if flags & flag == 0 {
                continue;
            }
            let mut text = Vec::new();
            loop {
                let value = self.take_byte()?;
                if value == 0 {
                    break;
                }
                text.push(value);
                if text.len() > 1 << 20 {
                    return corrupt();
                }
            }
            if name {
                header.name = Some(text);
            } else {
                header.comment = Some(text);
            }
        }
        if flags & 2 != 0 {
            let expected = crc32_update(0, &self.input[start..self.position / 8]) as u16;
            let low = u16::from(self.take_byte()?);
            let stored = low | u16::from(self.take_byte()?) << 8;
            if stored != expected {
                return Err(Stop::Fail(CompressError::CrcMismatch));
            }
        }
        self.members.push(header);
        Ok(())
    }

    fn parse_dynamic(&mut self) -> Step<(Table, Table)> {
        let hlit = self.take(5)? as usize + 257;
        let hdist = self.take(5)? as usize + 1;
        let hclen = self.take(4)? as usize + 4;
        if hlit > 286 || hdist > 30 {
            return corrupt();
        }
        let mut code_lengths = [0u8; 19];
        for &symbol in &CODE_LENGTH_ORDER[..hclen] {
            code_lengths[symbol] = self.take(3)? as u8;
        }
        let code_table = Table::build(&code_lengths, false)?;
        let mut lengths = vec![0u8; hlit + hdist];
        let mut index = 0;
        while index < lengths.len() {
            let symbol = self.decode_symbol(&code_table)?;
            match symbol {
                0..=15 => {
                    lengths[index] = symbol as u8;
                    index += 1;
                }
                16 => {
                    if index == 0 {
                        return corrupt();
                    }
                    let repeat = 3 + self.take(2)? as usize;
                    let value = lengths[index - 1];
                    if index + repeat > lengths.len() {
                        return corrupt();
                    }
                    lengths[index..index + repeat].fill(value);
                    index += repeat;
                }
                17 | 18 => {
                    let repeat = if symbol == 17 {
                        3 + self.take(3)? as usize
                    } else {
                        11 + self.take(7)? as usize
                    };
                    if index + repeat > lengths.len() {
                        return corrupt();
                    }
                    index += repeat;
                }
                _ => return corrupt(),
            }
        }
        if lengths[END_OF_BLOCK] == 0 {
            return corrupt();
        }
        let literal = Table::build(&lengths[..hlit], true)?;
        let distance = Table::build(&lengths[hlit..], true)?;
        Ok((literal, distance))
    }

    /// Decode symbols until the block ends or input runs out. Returns whether
    /// the block ended.
    fn decode_codes(&mut self, literal: &Table, distance: &Table, out: &mut Vec<u8>) -> Step<bool> {
        loop {
            let checkpoint = self.position;
            let result = self.decode_one(literal, distance, out);
            match result {
                Ok(true) => return Ok(true),
                Ok(false) => {}
                Err(Stop::NeedInput) => {
                    self.position = checkpoint;
                    return Err(Stop::NeedInput);
                }
                Err(other) => return Err(other),
            }
        }
    }

    fn decode_one(&mut self, literal: &Table, distance: &Table, out: &mut Vec<u8>) -> Step<bool> {
        let symbol = usize::from(self.decode_symbol(literal)?);
        match symbol {
            0..=255 => {
                self.account(1)?;
                self.push_byte(out, symbol as u8);
                Ok(false)
            }
            END_OF_BLOCK => Ok(true),
            257..=285 => {
                let index = symbol - 257;
                let length = usize::from(LENGTH_BASE[index])
                    + self.take(u32::from(LENGTH_EXTRA[index]))? as usize;
                let dsymbol = usize::from(self.decode_symbol(distance)?);
                if dsymbol >= DIST_BASE.len() {
                    return corrupt();
                }
                let dist = usize::from(DIST_BASE[dsymbol])
                    + self.take(u32::from(DIST_EXTRA[dsymbol]))? as usize;
                if dist > self.filled {
                    return corrupt();
                }
                self.account(length)?;
                for _ in 0..length {
                    let byte = self.window[(self.window_at + WINDOW - dist) & (WINDOW - 1)];
                    self.push_byte(out, byte);
                }
                Ok(false)
            }
            _ => corrupt(),
        }
    }

    fn hash_output(&mut self, out: &[u8], from: usize) {
        match self.container {
            Container::Raw => {}
            Container::Zlib => self.adler = adler32_update(self.adler, &out[from..]),
            Container::Gzip => self.crc = crc32_update(self.crc, &out[from..]),
        }
    }

    fn run(&mut self, out: &mut Vec<u8>) -> Step<()> {
        let mut hashed = out.len();
        let result = self.run_states(out, &mut hashed);
        // Everything produced so far has been hashed before any trailer check
        // consumed it; hash the remainder for the next trailer.
        self.hash_output(out, hashed);
        result
    }

    fn run_states(&mut self, out: &mut Vec<u8>, hashed: &mut usize) -> Step<()> {
        loop {
            let state = std::mem::replace(&mut self.state, State::Done);
            let checkpoint = self.position;
            match state {
                State::Header => match self.parse_header() {
                    Ok(()) => self.state = State::BlockHeader,
                    Err(Stop::NeedInput) => {
                        self.position = checkpoint;
                        self.state = State::Header;
                        return Err(Stop::NeedInput);
                    }
                    Err(other) => return Err(other),
                },
                State::BlockHeader => {
                    let header = (|| -> Step<State> {
                        let last = self.take(1)? == 1;
                        match self.take(2)? {
                            0 => {
                                self.align();
                                let len = self.take(16)? as usize;
                                let nlen = self.take(16)? as usize;
                                if len ^ nlen != 0xffff {
                                    return corrupt();
                                }
                                Ok(State::Stored {
                                    remaining: len,
                                    last,
                                })
                            }
                            1 => {
                                let literal = Table::build(&fixed_literal_lengths(), false)?;
                                // Codes 30 and 31 exist in the fixed code but
                                // are rejected when decoded.
                                let distance = Table::build(&[5u8; 32], false)?;
                                Ok(State::Codes {
                                    literal,
                                    distance,
                                    last,
                                })
                            }
                            2 => {
                                let (literal, distance) = self.parse_dynamic()?;
                                Ok(State::Codes {
                                    literal,
                                    distance,
                                    last,
                                })
                            }
                            _ => corrupt(),
                        }
                    })();
                    match header {
                        Ok(next) => self.state = next,
                        Err(Stop::NeedInput) => {
                            self.position = checkpoint;
                            self.state = State::BlockHeader;
                            return Err(Stop::NeedInput);
                        }
                        Err(other) => return Err(other),
                    }
                }
                State::Stored { remaining, last } => {
                    let bytes = self.available() / 8;
                    let take = remaining.min(bytes);
                    self.account(take)?;
                    for _ in 0..take {
                        let byte = self.take_byte()?;
                        self.push_byte(out, byte);
                    }
                    if take < remaining {
                        self.state = State::Stored {
                            remaining: remaining - take,
                            last,
                        };
                        return Err(Stop::NeedInput);
                    }
                    self.state = if last {
                        self.end_of_deflate()
                    } else {
                        State::BlockHeader
                    };
                }
                State::Codes {
                    literal,
                    distance,
                    last,
                } => match self.decode_codes(&literal, &distance, out) {
                    Ok(_) => {
                        self.state = if last {
                            self.end_of_deflate()
                        } else {
                            State::BlockHeader
                        };
                    }
                    Err(Stop::NeedInput) => {
                        self.state = State::Codes {
                            literal,
                            distance,
                            last,
                        };
                        return Err(Stop::NeedInput);
                    }
                    Err(other) => return Err(other),
                },
                State::Trailer => {
                    self.hash_output(out, *hashed);
                    *hashed = out.len();
                    let result = self.check_trailer();
                    match result {
                        Ok(()) => {
                            self.members_done += 1;
                            self.member_ends.push(self.total_out);
                            self.reset_member();
                            self.state = if self.container == Container::Gzip {
                                State::Boundary
                            } else {
                                State::Done
                            };
                        }
                        Err(Stop::NeedInput) => {
                            self.position = checkpoint;
                            self.state = State::Trailer;
                            return Err(Stop::NeedInput);
                        }
                        Err(other) => return Err(other),
                    }
                }
                State::Boundary => {
                    let rest = &self.input[self.position / 8..];
                    if rest.is_empty() || rest.iter().all(|&b| b == 0) {
                        self.state = State::Boundary;
                        return Ok(());
                    }
                    if rest.len() < 2 {
                        self.state = State::Boundary;
                        return Err(Stop::NeedInput);
                    }
                    if rest[0] != 0x1f || rest[1] != 0x8b {
                        return corrupt();
                    }
                    self.state = State::Header;
                }
                State::Done => {
                    self.state = State::Done;
                    return Ok(());
                }
            }
        }
    }

    fn end_of_deflate(&mut self) -> State {
        match self.container {
            Container::Raw => {
                self.align();
                State::Done
            }
            _ => {
                self.align();
                State::Trailer
            }
        }
    }

    fn reset_member(&mut self) {
        self.adler = 1;
        self.crc = 0;
        self.member_out = 0;
    }

    fn check_trailer(&mut self) -> Step<()> {
        match self.container {
            Container::Raw => Ok(()),
            Container::Zlib => {
                let mut stored = 0u32;
                for _ in 0..4 {
                    stored = (stored << 8) | u32::from(self.take_byte()?);
                }
                if stored != self.adler {
                    return Err(Stop::Fail(CompressError::CrcMismatch));
                }
                Ok(())
            }
            Container::Gzip => {
                let mut crc = 0u32;
                let mut size = 0u32;
                for shift in 0..4 {
                    crc |= u32::from(self.take_byte()?) << (8 * shift);
                }
                for shift in 0..4 {
                    size |= u32::from(self.take_byte()?) << (8 * shift);
                }
                if crc != self.crc || u64::from(size) != self.member_out & 0xffff_ffff {
                    return Err(Stop::Fail(CompressError::CrcMismatch));
                }
                Ok(())
            }
        }
    }

    /// Feed more compressed bytes; decoded bytes are appended to `out`.
    pub fn feed(&mut self, data: &[u8], out: &mut Vec<u8>) -> Result<()> {
        self.input.extend_from_slice(data);
        let result = self.run(out);
        // Drop fully consumed bytes, keeping the partial byte.
        let consumed = self.position / 8;
        self.input.drain(..consumed);
        self.position -= consumed * 8;
        match result {
            Ok(()) | Err(Stop::NeedInput) => Ok(()),
            Err(Stop::Fail(error)) => {
                self.state = State::Done;
                self.input.clear();
                self.position = 0;
                Err(error)
            }
        }
    }

    /// Declare the end of input: errors with `Truncated` unless the stream
    /// ended cleanly.
    pub fn finish(&mut self) -> Result<()> {
        if self.is_complete() {
            Ok(())
        } else {
            Err(CompressError::Truncated)
        }
    }
}

/// Decompress a raw DEFLATE stream, producing at most `max_output` bytes.
pub fn inflate(input: &[u8], max_output: usize) -> Result<Vec<u8>> {
    inflate_with_dictionary(input, &[], max_output)
}

/// Decompress a raw DEFLATE stream primed with `dictionary`.
pub fn inflate_with_dictionary(
    input: &[u8],
    dictionary: &[u8],
    max_output: usize,
) -> Result<Vec<u8>> {
    one_shot_decode(Container::Raw, input, dictionary, max_output)
}

pub fn zlib_decompress(input: &[u8], max_output: usize) -> Result<Vec<u8>> {
    one_shot_decode(Container::Zlib, input, &[], max_output)
}

pub fn zlib_decompress_with_dictionary(
    input: &[u8],
    dictionary: &[u8],
    max_output: usize,
) -> Result<Vec<u8>> {
    one_shot_decode(Container::Zlib, input, dictionary, max_output)
}

/// Decompress every gzip member in `input` and concatenate their contents.
pub fn gzip_decompress(input: &[u8], max_output: usize) -> Result<Vec<u8>> {
    one_shot_decode(Container::Gzip, input, &[], max_output)
}

/// Decompress a gzip file and return each member's header and content.
pub fn gzip_members(input: &[u8], max_output: usize) -> Result<Vec<(GzipHeader, Vec<u8>)>> {
    let mut decoder = Inflater::new(Container::Gzip, max_output);
    let mut out = Vec::new();
    decoder.feed(input, &mut out)?;
    decoder.finish()?;
    let mut result = Vec::new();
    let mut start = 0usize;
    for (header, &end) in decoder.members.iter().zip(&decoder.member_ends) {
        let end = end as usize;
        result.push((header.clone(), out[start..end].to_vec()));
        start = end;
    }
    Ok(result)
}

fn one_shot_decode(
    container: Container,
    input: &[u8],
    dictionary: &[u8],
    max_output: usize,
) -> Result<Vec<u8>> {
    let mut decoder = Inflater::new(container, max_output);
    if !dictionary.is_empty() {
        decoder = decoder.with_dictionary(dictionary);
    }
    let mut out = Vec::new();
    decoder.feed(input, &mut out)?;
    decoder.finish()?;
    if !decoder.unused_input().is_empty() {
        return Err(CompressError::Corrupt);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crc32::crc32;

    const LIMIT: usize = 16 * 1024 * 1024;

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
        let mut far = noise(3, 100);
        far.extend(noise(4, WINDOW - 100));
        far.extend_from_slice(&noise(3, 100));
        let mut mixed = words(5, 20_000);
        mixed.extend(noise(6, 5_000));
        mixed.extend(vec![0u8; 30_000]);
        mixed.extend(words(5, 20_000));
        vec![
            ("empty", Vec::new()),
            ("one", vec![7]),
            ("three-equal", vec![9, 9, 9]),
            ("ab-odd", b"ab".repeat(1001)),
            ("zeros", vec![0; 100_000]),
            ("words", words(1, 90_000)),
            ("noise", noise(2, 70_000)),
            ("window-edge", far),
            ("mixed", mixed),
        ]
    }

    #[test]
    fn adler32_known_values() {
        assert_eq!(adler32(b""), 1);
        assert_eq!(adler32(b"Wikipedia"), 0x11e6_0398);
        // Long enough to need the periodic modulo reduction.
        assert_eq!(adler32(&[0xff; 100_000]), 0x149a_302c);
        let mut state = 1;
        for piece in [&b"Wiki"[..], b"pe", b"dia"] {
            state = adler32_update(state, piece);
        }
        assert_eq!(state, 0x11e6_0398);
    }

    fn compress_with(container: Container, input: &[u8], level: u8) -> Vec<u8> {
        let mut deflater = Deflater::new(level, container).unwrap();
        let mut out = Vec::new();
        deflater.write(input, &mut out).unwrap();
        deflater.finish(&mut out).unwrap();
        out
    }

    fn decompress_with(container: Container, input: &[u8]) -> Result<Vec<u8>> {
        match container {
            Container::Raw => inflate(input, LIMIT),
            Container::Zlib => zlib_decompress(input, LIMIT),
            Container::Gzip => gzip_decompress(input, LIMIT),
        }
    }

    #[test]
    fn round_trips_every_level_and_container() {
        for (name, data) in samples() {
            let big = data.len() > 40_000;
            for level in 0..=9u8 {
                if big && !matches!(level, 0 | 1 | 5 | 9) {
                    continue;
                }
                for container in [Container::Raw, Container::Zlib, Container::Gzip] {
                    let packed = compress_with(container, &data, level);
                    let unpacked = decompress_with(container, &packed)
                        .unwrap_or_else(|e| panic!("{name} level {level} {container:?}: {e:?}"));
                    assert!(unpacked == data, "{name} level {level} {container:?}");
                }
            }
        }
    }

    #[test]
    fn random_structures_round_trip() {
        let mut next = xorshift(0x5eed);
        for round in 0..150 {
            let len = (next() % 6000) as usize;
            let mut data = Vec::new();
            while data.len() < len {
                let piece = (next() % 700) as usize + 1;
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
            let level = (next() % 10) as u8;
            let container =
                [Container::Raw, Container::Zlib, Container::Gzip][(next() % 3) as usize];
            let packed = compress_with(container, &data, level);
            let unpacked = decompress_with(container, &packed).unwrap_or_else(|e| {
                panic!(
                    "round {round} level {level} {container:?} len {}: {e:?}",
                    data.len()
                )
            });
            assert_eq!(unpacked, data, "round {round} level {level} {container:?}");
        }
    }

    #[test]
    fn level_out_of_range_is_rejected() {
        assert!(matches!(
            Deflater::new(10, Container::Raw),
            Err(CompressError::Unsupported)
        ));
    }

    // Vectors produced by CPython's zlib module (`zlib.compress`,
    // `zlib.compressobj(.., -15)` and `gzip.GzipFile`), an implementation
    // independent of this one.
    const ZLIB_STORED: &[u8] = &[
        0x78, 0x01, 0x01, 0x05, 0x00, 0xfa, 0xff, 0x68, 0x65, 0x6c, 0x6c, 0x6f, 0x06, 0x2c, 0x02,
        0x15,
    ];
    const ZLIB_FIXED: &[u8] = &[
        0x78, 0xda, 0xcb, 0x48, 0xcd, 0xc9, 0xc9, 0x57, 0xc8, 0x40, 0x27, 0x01, 0x68, 0x03, 0x08,
        0xb1,
    ];
    const GZIP_NAMED: &[u8] = &[
        0x1f, 0x8b, 0x08, 0x08, 0xd2, 0x02, 0x96, 0x49, 0x02, 0xff, 0x61, 0x2e, 0x74, 0x78, 0x74,
        0x00, 0xcb, 0x48, 0xcd, 0xc9, 0xc9, 0x57, 0xc8, 0x40, 0x27, 0x01, 0xe3, 0x51, 0x3d, 0x8d,
        0x17, 0x00, 0x00, 0x00,
    ];
    const RAW_DYNAMIC: &[u8] = &[
        0x6d, 0x52, 0x5b, 0x0e, 0x80, 0x30, 0x08, 0xbb, 0x8a, 0x57, 0xdb, 0x22, 0x51, 0x93, 0xf9,
        0x48, 0xf4, 0x8b, 0xd3, 0xab, 0xc1, 0xd1, 0x8e, 0xf9, 0x21, 0x61, 0x5d, 0x07, 0xa5, 0x28,
        0x57, 0x1a, 0xae, 0x59, 0x9e, 0x28, 0xc7, 0xb9, 0x94, 0x7d, 0x1b, 0x38, 0x9f, 0xd2, 0xba,
        0xd6, 0x7b, 0x15, 0xa7, 0x8e, 0x52, 0x88, 0x64, 0x98, 0x51, 0xdf, 0x2c, 0x7b, 0xf8, 0x78,
        0xcf, 0x97, 0xca, 0x31, 0xc7, 0x46, 0x86, 0xf5, 0xed, 0x08, 0xf7, 0x97, 0xa8, 0xce, 0x0a,
        0x32, 0x08, 0x06, 0xb0, 0x14, 0xba, 0xb4, 0x98, 0x7d, 0x0a, 0xae, 0xc9, 0x23, 0x32, 0xfb,
        0x53, 0x51, 0x4d, 0x69, 0x66, 0x65, 0x46, 0xe3, 0x08, 0xcc, 0x6c, 0xb2, 0xfa, 0x5a, 0xa3,
        0x33, 0x8d, 0x13, 0x86, 0x99, 0x1e, 0xcb, 0x19, 0xa1, 0x25, 0xc0, 0xe0, 0xb0, 0x17, 0x0d,
        0xd3, 0x67, 0x9c, 0xfb, 0x16, 0xff, 0xa3, 0x71, 0x64, 0x29, 0xfc, 0x77, 0x40, 0x84, 0x56,
        0x11, 0xd8, 0x0f, 0xa6, 0xd3, 0x3f, 0x49, 0xa1, 0x77, 0x67, 0x85, 0x57, 0x84, 0xcf, 0x5e,
        0xe7, 0x06,
    ];

    fn dynamic_plaintext() -> Vec<u8> {
        const LIST: [&str; 8] = [
            "alpha", "beta", "gamma", "delta", "epsilon", "zeta", "eta", "theta",
        ];
        let mut state = 12_345u64;
        let mut parts = Vec::new();
        for _ in 0..120 {
            state = (state * 1_103_515_245 + 12_345) & 0x7fff_ffff;
            parts.push(LIST[((state >> 8) % 8) as usize]);
        }
        parts.join(" ").into_bytes()
    }

    #[test]
    fn decodes_vectors_from_an_independent_zlib() {
        assert_eq!(zlib_decompress(ZLIB_STORED, LIMIT).unwrap(), b"hello");
        assert_eq!(
            zlib_decompress(ZLIB_FIXED, LIMIT).unwrap(),
            b"hello hello hello hello"
        );
        assert_eq!(
            gzip_decompress(GZIP_NAMED, LIMIT).unwrap(),
            b"hello hello hello hello"
        );
        let text = dynamic_plaintext();
        assert_eq!(crc32(&text), 0x513a_4112);
        assert_eq!(RAW_DYNAMIC[0] >> 1 & 3, 2, "vector is a dynamic block");
        assert_eq!(inflate(RAW_DYNAMIC, LIMIT).unwrap(), text);
        let members = gzip_members(GZIP_NAMED, LIMIT).unwrap();
        assert_eq!(members.len(), 1);
        assert_eq!(members[0].0.name.as_deref(), Some(&b"a.txt"[..]));
        assert_eq!(members[0].0.modified, 1_234_567_890);
        assert_eq!(members[0].0.os, 255);
        assert_eq!(members[0].0.extra_flags, 2);
    }

    #[test]
    fn streaming_in_tiny_pieces_matches_one_shot() {
        let text = dynamic_plaintext();
        let mut cases: Vec<(Container, Vec<u8>, Vec<u8>)> = vec![
            (Container::Zlib, ZLIB_STORED.to_vec(), b"hello".to_vec()),
            (
                Container::Zlib,
                ZLIB_FIXED.to_vec(),
                b"hello hello hello hello".to_vec(),
            ),
            (
                Container::Gzip,
                GZIP_NAMED.to_vec(),
                b"hello hello hello hello".to_vec(),
            ),
            (Container::Raw, RAW_DYNAMIC.to_vec(), text.clone()),
        ];
        for (name, data) in samples().into_iter().filter(|(_, d)| d.len() < 30_000) {
            for container in [Container::Raw, Container::Zlib, Container::Gzip] {
                let _ = name;
                cases.push((container, compress_with(container, &data, 6), data.clone()));
            }
        }
        for (container, packed, expected) in cases {
            for step in [1usize, 2, 3, 7, 1000] {
                let mut decoder = Inflater::new(container, LIMIT);
                let mut out = Vec::new();
                for piece in packed.chunks(step) {
                    decoder.feed(piece, &mut out).unwrap();
                }
                decoder.finish().unwrap();
                assert!(out == expected, "{container:?} step {step}");
            }
        }
    }

    #[test]
    fn chooses_block_types_by_cost() {
        // Incompressible data falls back to stored blocks: five bytes of
        // overhead for one block.
        let random = noise(11, 1000);
        let packed = deflate(&random, 6).unwrap();
        assert_eq!(packed[0] & 7, 0b001, "final stored block");
        assert_eq!(packed.len(), random.len() + 5);
        // A long run is tiny.
        let zeros = deflate(&vec![0u8; 10_000], 6).unwrap();
        assert!(zeros.len() < 40, "{}", zeros.len());
        // Natural text uses dynamic Huffman codes.
        let text = deflate(&words(8, 30_000), 6).unwrap();
        assert_eq!(text[0] >> 1 & 3, 2);
        assert!(text.len() < 30_000 / 3);
        // A handful of bytes is cheaper with the fixed code.
        let tiny = deflate(b"hello hello hello hello", 6).unwrap();
        assert_eq!(tiny[0] >> 1 & 3, 1);
        // Level 0 always stores.
        let stored = deflate(&words(8, 1000), 0).unwrap();
        assert_eq!(stored[0] & 7, 0b001);
        assert_eq!(stored.len(), 1005);
    }

    /// Distances of the long matches; short accidental ones occur in noise.
    fn match_distances(data: &[u8]) -> Vec<u16> {
        Matcher::new(data, effort(9))
            .tokenize(0)
            .iter()
            .filter(|token| token.length >= 50)
            .map(|token| token.value)
            .collect()
    }

    #[test]
    fn window_distance_boundary() {
        let mut at_limit = noise(3, 100);
        at_limit.extend(noise(4, WINDOW - 100));
        at_limit.extend_from_slice(&noise(3, 100));
        assert_eq!(match_distances(&at_limit), [32768]);
        let packed = deflate(&at_limit, 9).unwrap();
        assert_eq!(inflate(&packed, LIMIT).unwrap(), at_limit);

        let mut beyond = noise(3, 100);
        beyond.extend(noise(4, WINDOW - 99));
        beyond.extend_from_slice(&noise(3, 100));
        assert_eq!(match_distances(&beyond), [] as [u16; 0]);
        let packed = deflate(&beyond, 9).unwrap();
        assert_eq!(inflate(&packed, LIMIT).unwrap(), beyond);
    }

    #[test]
    fn fixed_block_codes_use_all_288_lengths() {
        // Regression: canonical fixed codes for literals 144..=255 depend on
        // the reserved symbols 286 and 287, so the table must have 288
        // entries. 128 high-valued literals plus a match select a fixed block.
        let mut data: Vec<u8> = (0..128u32).map(|i| (i * 37 % 251) as u8 ^ 0x5a).collect();
        assert!(data.iter().any(|&b| b >= 144));
        let head = data[..12].to_vec();
        data.extend_from_slice(&head);
        let packed = deflate(&data, 6).unwrap();
        assert_eq!(packed[0] >> 1 & 3, 1, "a fixed block");
        assert_eq!(inflate(&packed, LIMIT).unwrap(), data);
    }

    #[test]
    fn preset_dictionary() {
        let dictionary = noise(21, 20_000);
        let data = dictionary[5_000..9_000].to_vec();
        let primed = deflate_with_dictionary(&data, &dictionary, 6).unwrap();
        let plain = deflate(&data, 6).unwrap();
        // Sixteen long matches into the dictionary versus stored noise.
        assert!(primed.len() < 100, "{}", primed.len());
        assert!(primed.len() < plain.len() / 20);
        assert_eq!(
            inflate_with_dictionary(&primed, &dictionary, LIMIT).unwrap(),
            data
        );
        // Without the dictionary the back references reach before the start.
        assert_eq!(inflate(&primed, LIMIT), Err(CompressError::Corrupt));
        // Only the last 32 KiB of a longer dictionary is visible.
        let long = noise(22, 100_000);
        let tail = long[long.len() - 3000..].to_vec();
        let packed = deflate_with_dictionary(&tail, &long, 6).unwrap();
        assert!(packed.len() < 100, "{}", packed.len());
        assert_eq!(
            inflate_with_dictionary(&packed, &long[long.len() - WINDOW..], LIMIT).unwrap(),
            tail
        );
        // A dictionary use that reaches beyond the 32 KiB window is not found.
        let early = long[..3000].to_vec();
        let packed = deflate_with_dictionary(&early, &long, 6).unwrap();
        assert!(packed.len() > early.len());
    }

    #[test]
    fn zlib_dictionary_id() {
        let dictionary = words(31, 5000);
        let data = dictionary[100..2000].to_vec();
        let mut deflater = Deflater::new(6, Container::Zlib)
            .unwrap()
            .with_dictionary(&dictionary)
            .unwrap();
        let mut packed = Vec::new();
        deflater.write(&data, &mut packed).unwrap();
        deflater.finish(&mut packed).unwrap();
        assert_eq!(packed[1] & 0x20, 0x20, "FDICT set");
        assert_eq!(&packed[2..6], &adler32(&dictionary).to_be_bytes());
        assert_eq!(
            zlib_decompress_with_dictionary(&packed, &dictionary, LIMIT).unwrap(),
            data
        );
        assert_eq!(
            zlib_decompress(&packed, LIMIT),
            Err(CompressError::Unsupported)
        );
        let mut wrong = dictionary.clone();
        wrong[0] ^= 1;
        assert_eq!(
            zlib_decompress_with_dictionary(&packed, &wrong, LIMIT),
            Err(CompressError::Corrupt)
        );
    }

    #[test]
    fn sync_flush_makes_data_available() {
        let mut deflater = Deflater::new(6, Container::Raw).unwrap();
        let mut packed = Vec::new();
        deflater.write(b"first part, ", &mut packed).unwrap();
        deflater.flush(&mut packed).unwrap();
        let mut decoder = Inflater::new(Container::Raw, LIMIT);
        let mut out = Vec::new();
        decoder.feed(&packed, &mut out).unwrap();
        assert_eq!(out, b"first part, ");
        let mark = packed.len();
        deflater.write(b"second part", &mut packed).unwrap();
        deflater.finish(&mut packed).unwrap();
        decoder.feed(&packed[mark..], &mut out).unwrap();
        decoder.finish().unwrap();
        assert_eq!(out, b"first part, second part");
    }

    #[test]
    fn output_limit_is_enforced() {
        let packed = deflate(&vec![0u8; 100_000], 6).unwrap();
        assert_eq!(inflate(&packed, 99_999), Err(CompressError::OutputTooLarge));
        assert_eq!(inflate(&packed, 100_000).unwrap().len(), 100_000);
        let stored = deflate(&noise(1, 5000), 0).unwrap();
        assert_eq!(inflate(&stored, 4999), Err(CompressError::OutputTooLarge));
    }

    #[test]
    fn every_truncation_is_reported() {
        for container in [Container::Raw, Container::Zlib, Container::Gzip] {
            let data = words(41, 3000);
            let packed = compress_with(container, &data, 6);
            for cut in 0..packed.len() {
                assert_eq!(
                    decompress_with(container, &packed[..cut]),
                    Err(CompressError::Truncated),
                    "{container:?} cut at {cut}"
                );
            }
            assert_eq!(decompress_with(container, &packed).unwrap(), data);
        }
    }

    #[test]
    fn bit_flips_never_yield_wrong_output() {
        let data = words(51, 1500);
        for container in [Container::Zlib, Container::Gzip] {
            let packed = compress_with(container, &data, 6);
            for byte in 0..packed.len() {
                for bit in 0..8 {
                    let mut damaged = packed.clone();
                    damaged[byte] ^= 1 << bit;
                    if let Ok(out) = decompress_with(container, &damaged) {
                        // Only bits no decoder looks at (padding, XFL, OS,
                        // mtime) may flip without detection.
                        assert_eq!(out, data, "{container:?} byte {byte} bit {bit}");
                    }
                }
            }
        }
    }

    struct Fixed {
        sink: BitSink,
    }

    fn sink() -> BitSink {
        BitSink {
            bytes: Vec::new(),
            accumulator: 0,
            count: 0,
        }
    }

    fn huffman(sink: &mut BitSink, code: u32, length: u32) {
        sink.put(reverse_bits(code, length), length);
    }

    impl Fixed {
        fn new() -> Self {
            let mut sink = sink();
            sink.put(1, 1);
            sink.put(1, 2);
            Self { sink }
        }

        fn symbol(&mut self, symbol: usize) {
            match symbol {
                0..=143 => huffman(&mut self.sink, 0x30 + symbol as u32, 8),
                144..=255 => huffman(&mut self.sink, 0x190 + (symbol - 144) as u32, 9),
                256..=279 => huffman(&mut self.sink, (symbol - 256) as u32, 7),
                _ => huffman(&mut self.sink, 0xc0 + (symbol - 280) as u32, 8),
            }
        }

        fn copy(&mut self, length: usize, distance: usize) {
            let ls = length_symbol(length);
            self.symbol(257 + ls);
            self.sink.put(
                (length - usize::from(LENGTH_BASE[ls])) as u32,
                u32::from(LENGTH_EXTRA[ls]),
            );
            let ds = distance_symbol(distance);
            huffman(&mut self.sink, ds as u32, 5);
            self.sink.put(
                (distance - usize::from(DIST_BASE[ds])) as u32,
                u32::from(DIST_EXTRA[ds]),
            );
        }

        fn finish(mut self) -> Vec<u8> {
            self.symbol(END_OF_BLOCK);
            self.sink.align();
            self.sink.bytes
        }
    }

    #[test]
    fn hand_built_fixed_blocks() {
        let mut block = Fixed::new();
        block.symbol(usize::from(b'a'));
        block.symbol(usize::from(b'b'));
        block.copy(10, 2);
        block.copy(258, 1);
        let out = inflate(&block.finish(), LIMIT).unwrap();
        let mut expected = b"ab".repeat(6);
        expected.extend(std::iter::repeat_n(b'b', 258));
        assert_eq!(out, expected);
    }

    #[test]
    fn rejects_invalid_fixed_block_symbols() {
        // Distance reaching before the start of the output.
        let mut block = Fixed::new();
        block.symbol(usize::from(b'a'));
        block.copy(3, 2);
        assert_eq!(inflate(&block.finish(), LIMIT), Err(CompressError::Corrupt));
        // Length symbols 286 and 287 are reserved.
        for symbol in [286, 287] {
            let mut block = Fixed::new();
            block.symbol(usize::from(b'a'));
            block.symbol(symbol);
            assert_eq!(inflate(&block.finish(), LIMIT), Err(CompressError::Corrupt));
        }
        // Distance codes 30 and 31 are reserved.
        for code in [30, 31] {
            let mut block = Fixed::new();
            block.symbol(usize::from(b'a'));
            block.symbol(257);
            huffman(&mut block.sink, code, 5);
            assert_eq!(inflate(&block.finish(), LIMIT), Err(CompressError::Corrupt));
        }
    }

    #[test]
    fn rejects_bad_stored_and_reserved_blocks() {
        // BTYPE 3 is reserved.
        assert_eq!(inflate(&[0x07], LIMIT), Err(CompressError::Corrupt));
        // LEN and NLEN must be complements.
        assert_eq!(
            inflate(&[0x01, 0x05, 0x00, 0x05, 0x00, 1, 2, 3, 4, 5], LIMIT),
            Err(CompressError::Corrupt)
        );
        // A valid empty stored block.
        assert_eq!(
            inflate(&[0x01, 0x00, 0x00, 0xff, 0xff], LIMIT).unwrap(),
            b""
        );
    }

    /// A final dynamic block whose code-length code gives symbols 0..=3 two
    /// bits each, so literal and distance lengths up to 3 can be written.
    fn dynamic_block(lit: &[u8], dist: &[u8], data: impl FnOnce(&mut BitSink)) -> Vec<u8> {
        let mut lit = lit.to_vec();
        lit.resize(lit.len().max(257), 0);
        let mut dist = dist.to_vec();
        dist.resize(dist.len().max(1), 0);
        let mut out = sink();
        out.put(1, 1);
        out.put(2, 2);
        out.put((lit.len() - 257) as u32, 5);
        out.put((dist.len() - 1) as u32, 5);
        out.put(18 - 4, 4);
        for &symbol in &CODE_LENGTH_ORDER[..18] {
            out.put(if symbol <= 3 { 2 } else { 0 }, 3);
        }
        for &length in lit.iter().chain(&dist) {
            huffman(&mut out, u32::from(length), 2);
        }
        data(&mut out);
        out.align();
        out.bytes
    }

    #[test]
    fn dynamic_table_validation() {
        let eob = |lit: &mut [u8]| lit[END_OF_BLOCK] = 1;
        // Missing end-of-block code.
        let mut lit = vec![0u8; 257];
        lit[0] = 1;
        lit[1] = 1;
        let stream = dynamic_block(&lit, &[0], |_| {});
        assert_eq!(inflate(&stream, LIMIT), Err(CompressError::Corrupt));
        // Three one-bit codes are over-subscribed.
        let mut lit = vec![0u8; 257];
        lit[0] = 1;
        lit[1] = 1;
        eob(&mut lit);
        let stream = dynamic_block(&lit, &[0], |_| {});
        assert_eq!(inflate(&stream, LIMIT), Err(CompressError::Corrupt));
        // Three two-bit codes leave a quarter of the space unused.
        let mut lit = vec![0u8; 257];
        lit[0] = 2;
        lit[1] = 2;
        lit[END_OF_BLOCK] = 2;
        let stream = dynamic_block(&lit, &[0], |_| {});
        assert_eq!(inflate(&stream, LIMIT), Err(CompressError::Corrupt));
        // Complete literal code: 'a' and end-of-block, one bit each.
        let mut lit = vec![0u8; 257];
        lit[usize::from(b'a')] = 1;
        eob(&mut lit);
        let stream = dynamic_block(&lit, &[0], |out| {
            out.put(0, 1); // 'a'
            out.put(0, 1); // 'a'
            out.put(1, 1); // end-of-block
        });
        assert_eq!(inflate(&stream, LIMIT).unwrap(), b"aa");
        // A literal code of only the end-of-block symbol is accepted, as zlib
        // does for a lone one-bit code.
        let mut lit = vec![0u8; 257];
        eob(&mut lit);
        let stream = dynamic_block(&lit, &[0], |out| out.put(0, 1));
        assert_eq!(inflate(&stream, LIMIT).unwrap(), b"");
        // A reference with an empty distance code cannot be decoded.
        let mut lit = vec![0u8; 258];
        lit[usize::from(b'a')] = 1;
        lit[257] = 1;
        let stream = dynamic_block(&lit, &[0], |out| {
            out.put(0, 1); // 'a'
            out.put(1, 1); // length symbol 257
        });
        assert_eq!(inflate(&stream, LIMIT), Err(CompressError::Corrupt));
    }

    #[test]
    fn dynamic_header_field_limits() {
        // HLIT = 31 would mean 288 literal/length codes.
        assert_eq!(
            inflate(&[0xfd, 0xff, 0xff, 0xff], LIMIT),
            Err(CompressError::Corrupt)
        );
        // First code-length symbol is a repeat of the previous length, but
        // there is none.
        let mut out = sink();
        out.put(1, 1);
        out.put(2, 2);
        out.put(0, 5);
        out.put(0, 5);
        out.put(0, 4);
        // Order 16, 17, 18, 0: symbols 16 and 0 get one bit each.
        for length in [1, 0, 0, 1] {
            out.put(length, 3);
        }
        huffman(&mut out, 1, 1); // symbol 16
        out.put(0, 2);
        out.align();
        assert_eq!(inflate(&out.bytes, LIMIT), Err(CompressError::Corrupt));
        // Incomplete code-length code (one symbol only).
        let mut out = sink();
        out.put(1, 1);
        out.put(2, 2);
        out.put(0, 5);
        out.put(0, 5);
        out.put(0, 4);
        for length in [1, 0, 0, 0] {
            out.put(length, 3);
        }
        out.put(0, 8);
        out.align();
        assert_eq!(inflate(&out.bytes, LIMIT), Err(CompressError::Corrupt));
    }

    #[test]
    fn zlib_header_checks() {
        let good = zlib_compress(b"payload payload payload", 6).unwrap();
        assert_eq!(
            zlib_decompress(&good, LIMIT).unwrap(),
            b"payload payload payload"
        );
        // Compression method 7.
        let mut bad = good.clone();
        bad[0] = 0x77;
        assert_eq!(zlib_decompress(&bad, LIMIT), Err(CompressError::Corrupt));
        // Window size above 32 KiB.
        let mut bad = good.clone();
        bad[0] = 0x88;
        assert_eq!(zlib_decompress(&bad, LIMIT), Err(CompressError::Corrupt));
        // FCHECK wrong.
        let mut bad = good.clone();
        bad[1] ^= 1;
        assert_eq!(zlib_decompress(&bad, LIMIT), Err(CompressError::Corrupt));
        // Adler-32 wrong.
        let mut bad = good.clone();
        let last = bad.len() - 1;
        bad[last] ^= 1;
        assert_eq!(
            zlib_decompress(&bad, LIMIT),
            Err(CompressError::CrcMismatch)
        );
        // Bytes after the trailer.
        let mut bad = good;
        bad.push(0);
        assert_eq!(zlib_decompress(&bad, LIMIT), Err(CompressError::Corrupt));
    }

    #[test]
    fn gzip_header_fields_round_trip() {
        let header = GzipHeader {
            modified: 0x6000_0000,
            os: 3,
            extra_flags: 0,
            extra: Some(vec![b'A', b'b', 2, 0, 9, 9]),
            name: Some(b"report.txt".to_vec()),
            comment: Some(b"made by a test".to_vec()),
            header_crc: true,
            text: true,
        };
        let data = words(61, 5000);
        let packed = gzip_compress(&data, 9, &header).unwrap();
        assert_eq!(&packed[..4], &[0x1f, 0x8b, 8, 0x1f]);
        assert_eq!(packed[8], 2, "XFL for the best level");
        let members = gzip_members(&packed, LIMIT).unwrap();
        assert_eq!(members.len(), 1);
        let parsed = &members[0].0;
        assert_eq!(parsed.modified, header.modified);
        assert_eq!(parsed.os, 3);
        assert_eq!(parsed.extra, header.extra);
        assert_eq!(parsed.name, header.name);
        assert_eq!(parsed.comment, header.comment);
        assert!(parsed.header_crc && parsed.text);
        assert_eq!(members[0].1, data);
        // A damaged header checksum is caught.
        let name_end = 10 + 2 + 6 + 11 + 15;
        let mut bad = packed.clone();
        bad[name_end] ^= 1;
        assert_eq!(
            gzip_decompress(&bad, LIMIT),
            Err(CompressError::CrcMismatch)
        );
        // Name and comment may not contain NUL.
        let nul = GzipHeader {
            name: Some(b"a\0b".to_vec()),
            ..GzipHeader::default()
        };
        assert!(gzip_compress(b"x", 6, &nul).is_err());
    }

    #[test]
    fn gzip_members_padding_and_errors() {
        let one = gzip_compress(b"first member ", 6, &GzipHeader::default()).unwrap();
        let named = GzipHeader {
            name: Some(b"two".to_vec()),
            ..GzipHeader::default()
        };
        let two = gzip_compress(b"second member", 1, &named).unwrap();
        let mut both = one.clone();
        both.extend_from_slice(&two);
        assert_eq!(
            gzip_decompress(&both, LIMIT).unwrap(),
            b"first member second member"
        );
        let members = gzip_members(&both, LIMIT).unwrap();
        assert_eq!(members.len(), 2);
        assert_eq!(members[0].1, b"first member ");
        assert_eq!(members[1].1, b"second member");
        assert_eq!(members[1].0.name.as_deref(), Some(&b"two"[..]));
        // Zero padding after the last member is tolerated (tape blocks).
        let mut padded = both.clone();
        padded.extend_from_slice(&[0; 17]);
        assert_eq!(
            gzip_decompress(&padded, LIMIT).unwrap(),
            b"first member second member"
        );
        // Other trailing bytes are not.
        let mut junk = both.clone();
        junk.extend_from_slice(b"junk");
        assert_eq!(gzip_decompress(&junk, LIMIT), Err(CompressError::Corrupt));
        // A member cut short.
        let mut cut = both.clone();
        cut.truncate(one.len() + 5);
        assert_eq!(gzip_decompress(&cut, LIMIT), Err(CompressError::Truncated));
        // Wrong CRC and wrong ISIZE.
        let mut bad = one.clone();
        let n = bad.len();
        bad[n - 8] ^= 1;
        assert_eq!(
            gzip_decompress(&bad, LIMIT),
            Err(CompressError::CrcMismatch)
        );
        let mut bad = one.clone();
        bad[n - 1] ^= 1;
        assert_eq!(
            gzip_decompress(&bad, LIMIT),
            Err(CompressError::CrcMismatch)
        );
        // Wrong magic, wrong method, reserved flag bits.
        let mut bad = one.clone();
        bad[1] = 0x8c;
        assert_eq!(gzip_decompress(&bad, LIMIT), Err(CompressError::Corrupt));
        let mut bad = one.clone();
        bad[2] = 7;
        assert_eq!(gzip_decompress(&bad, LIMIT), Err(CompressError::Corrupt));
        let mut bad = one;
        bad[3] |= 0x20;
        assert_eq!(gzip_decompress(&bad, LIMIT), Err(CompressError::Corrupt));
        assert_eq!(gzip_decompress(&[], LIMIT), Err(CompressError::Truncated));
    }

    #[test]
    fn deflater_rejects_misuse() {
        let mut deflater = Deflater::new(6, Container::Raw).unwrap();
        let mut out = Vec::new();
        deflater.write(b"x", &mut out).unwrap();
        assert!(deflater.with_dictionary(b"late").is_err());
        let gzip = Deflater::new(6, Container::Gzip).unwrap();
        assert!(gzip.with_dictionary(b"dict").is_err());
        let raw = Deflater::new(6, Container::Raw).unwrap();
        assert!(raw.with_gzip_header(GzipHeader::default()).is_err());
    }

    #[test]
    fn dynamic_sizes_stay_close_to_the_reference() {
        // Python's zlib at level 9 packs the 684-byte word list into 152
        // bytes. Ours need not match, but must be in the same ballpark.
        let text = dynamic_plaintext();
        let packed = deflate(&text, 9).unwrap();
        assert!(packed.len() <= 170, "{}", packed.len());
        assert_eq!(inflate(&packed, LIMIT).unwrap(), text);
    }
}
