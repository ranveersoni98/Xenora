// SPDX-License-Identifier: GPL-3.0-or-later
//! A small LZX encoder used only to exercise the decoder.
//!
//! It is deliberately simple (greedy matching, one block plan chosen by the
//! test) and it shares no code with the decoder: the position-slot tables are
//! the literal values from the format description, the Huffman code lengths
//! come from a plain heap-based construction and the E8 translation is the
//! forward direction of what the decoder undoes.

#![allow(dead_code)]

use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap};

pub const FRAME: usize = 32 * 1024;

/// Literal "formatted offset" of the first position of each slot.
pub const POSITION_BASE: [u32; 51] = [
    0, 1, 2, 3, 4, 6, 8, 12, 16, 24, 32, 48, 64, 96, 128, 192, 256, 384, 512, 768, 1024, 1536,
    2048, 3072, 4096, 6144, 8192, 12288, 16384, 24576, 32768, 49152, 65536, 98304, 131072, 196608,
    262144, 393216, 524288, 655360, 786432, 917504, 1048576, 1179648, 1310720, 1441792, 1572864,
    1703936, 1835008, 1966080, 2097152,
];

/// Literal number of footer bits of each position slot.
pub const EXTRA_BITS: [u32; 51] = [
    0, 0, 0, 0, 1, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6, 6, 7, 7, 8, 8, 9, 9, 10, 10, 11, 11, 12, 12, 13,
    13, 14, 14, 15, 15, 16, 16, 17, 17, 17, 17, 17, 17, 17, 17, 17, 17, 17, 17, 17, 17, 17,
];

pub fn slots_for_window(window_bits: u32) -> usize {
    match window_bits {
        15 => 30,
        16 => 32,
        17 => 34,
        18 => 36,
        19 => 38,
        20 => 42,
        21 => 50,
        other => panic!("window of 2^{other} bytes"),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Verbatim,
    Aligned,
    Stored,
}

#[derive(Clone, Debug)]
pub struct Options {
    pub window_bits: u32,
    /// The `filesize` of the E8 translation, or `None` for no translation.
    pub e8_size: Option<u32>,
    /// Block kinds and uncompressed lengths; they must add up to the input.
    /// An empty plan means one verbatim block.
    pub blocks: Vec<(Kind, usize)>,
    /// Let the matcher prefer the three repeated offsets.
    pub prefer_repeats: bool,
}

impl Options {
    pub fn new(window_bits: u32) -> Self {
        Self {
            window_bits,
            e8_size: None,
            blocks: Vec::new(),
            prefer_repeats: true,
        }
    }
}

pub struct Encoded {
    /// The whole compressed stream.
    pub stream: Vec<u8>,
    /// Byte offset in `stream` at which each frame's compressed data ends.
    pub frame_ends: Vec<usize>,
    /// Uncompressed size of each frame.
    pub frame_sizes: Vec<usize>,
}

impl Encoded {
    /// One CFDATA payload per frame.
    pub fn payloads(&self) -> Vec<&[u8]> {
        let mut start = 0;
        self.frame_ends
            .iter()
            .map(|&end| {
                let payload = &self.stream[start..end];
                start = end;
                payload
            })
            .collect()
    }
}

// ---------------------------------------------------------------------------
// Bits
// ---------------------------------------------------------------------------

struct BitWriter {
    out: Vec<u8>,
    word: u32,
    used: u32,
}

impl BitWriter {
    fn new() -> Self {
        Self {
            out: Vec::new(),
            word: 0,
            used: 0,
        }
    }

    fn write(&mut self, value: u32, bits: u32) {
        for shift in (0..bits).rev() {
            self.word = self.word << 1 | (value >> shift & 1);
            self.used += 1;
            if self.used == 16 {
                self.out.push(self.word as u8);
                self.out.push((self.word >> 8) as u8);
                self.word = 0;
                self.used = 0;
            }
        }
    }

    fn write_wide(&mut self, value: u32, bits: u32) {
        if bits > 16 {
            self.write(value >> 16, bits - 16);
            self.write(value & 0xffff, 16);
        } else {
            self.write(value, bits);
        }
    }

    fn align(&mut self) {
        if self.used > 0 {
            let pad = 16 - self.used;
            self.write(0, pad);
        }
    }
}

// ---------------------------------------------------------------------------
// Huffman codes
// ---------------------------------------------------------------------------

/// Code lengths no longer than `limit`. A code with fewer than two used
/// symbols is made complete by adding unused ones, so the result is always a
/// complete prefix code (or empty).
fn huffman_lengths(freq: &[u32], limit: u32, allow_empty: bool) -> Vec<u8> {
    let mut weights: Vec<u64> = freq.iter().map(|&f| u64::from(f)).collect();
    let used = weights.iter().filter(|&&w| w > 0).count();
    if used == 0 && allow_empty {
        return vec![0; freq.len()];
    }
    let mut index = 0;
    while weights.iter().filter(|&&w| w > 0).count() < 2 {
        if weights[index] == 0 {
            weights[index] = 1;
        }
        index += 1;
    }
    loop {
        let lengths = heap_lengths(&weights);
        if lengths.iter().all(|&l| u32::from(l) <= limit) {
            return lengths;
        }
        for weight in &mut weights {
            if *weight > 0 {
                *weight = (*weight).div_ceil(2);
            }
        }
    }
}

fn heap_lengths(weights: &[u64]) -> Vec<u8> {
    // Leaves are 0..n, internal nodes follow.
    let mut parent: Vec<usize> = vec![usize::MAX; weights.len()];
    let mut heap = BinaryHeap::new();
    for (symbol, &weight) in weights.iter().enumerate() {
        if weight > 0 {
            heap.push(Reverse((weight, symbol)));
        }
    }
    while heap.len() > 1 {
        let Reverse((wa, a)) = heap.pop().unwrap();
        let Reverse((wb, b)) = heap.pop().unwrap();
        let node = parent.len();
        parent.push(usize::MAX);
        parent[a] = node;
        parent[b] = node;
        heap.push(Reverse((wa + wb, node)));
    }
    (0..weights.len())
        .map(|symbol| {
            if weights[symbol] == 0 {
                return 0;
            }
            let mut depth = 0u8;
            let mut at = symbol;
            while parent[at] != usize::MAX {
                at = parent[at];
                depth += 1;
            }
            depth
        })
        .collect()
}

fn canonical_codes(lengths: &[u8]) -> Vec<u32> {
    let mut counts = [0u32; 18];
    for &length in lengths {
        counts[usize::from(length)] += 1;
    }
    counts[0] = 0;
    let mut next = [0u32; 18];
    let mut code = 0;
    for length in 1..=16 {
        code = (code + counts[length - 1]) << 1;
        next[length] = code;
    }
    lengths
        .iter()
        .map(|&length| {
            if length == 0 {
                return 0;
            }
            let code = next[usize::from(length)];
            next[usize::from(length)] += 1;
            code
        })
        .collect()
}

enum Item {
    /// A delta symbol 0..=16.
    Delta(u8),
    ShortZeros(u32),
    LongZeros(u32),
    /// A run of 4 or 5 equal lengths: extra bit and the delta symbol.
    Repeat(u32, u8),
}

fn delta(previous: u8, new: u8) -> u8 {
    ((u32::from(previous) + 17 - u32::from(new)) % 17) as u8
}

fn tree_items(previous: &[u8], new: &[u8]) -> Vec<Item> {
    let mut items = Vec::new();
    let mut at = 0;
    while at < new.len() {
        let value = new[at];
        let run = new[at..].iter().take_while(|&&v| v == value).count();
        if value == 0 && run >= 20 {
            let take = run.min(51);
            items.push(Item::LongZeros(take as u32 - 20));
            at += take;
        } else if value == 0 && run >= 4 {
            let take = run.min(19);
            items.push(Item::ShortZeros(take as u32 - 4));
            at += take;
        } else if value != 0 && run >= 4 {
            let take = run.min(5);
            items.push(Item::Repeat(take as u32 - 4, delta(previous[at], value)));
            at += take;
        } else {
            items.push(Item::Delta(delta(previous[at], value)));
            at += 1;
        }
    }
    items
}

/// Write `new` as differences from `previous` (which it then replaces).
fn write_tree(w: &mut BitWriter, previous: &mut [u8], new: &[u8]) {
    let items = tree_items(previous, new);
    let mut freq = [0u32; 20];
    for item in &items {
        match item {
            Item::Delta(z) => freq[usize::from(*z)] += 1,
            Item::ShortZeros(_) => freq[17] += 1,
            Item::LongZeros(_) => freq[18] += 1,
            Item::Repeat(_, z) => {
                freq[19] += 1;
                freq[usize::from(*z)] += 1;
            }
        }
    }
    let lengths = huffman_lengths(&freq, 15, false);
    let codes = canonical_codes(&lengths);
    for &length in &lengths {
        w.write(u32::from(length), 4);
    }
    let put = |w: &mut BitWriter, symbol: usize| w.write(codes[symbol], u32::from(lengths[symbol]));
    for item in &items {
        match item {
            Item::Delta(z) => put(w, usize::from(*z)),
            Item::ShortZeros(extra) => {
                put(w, 17);
                w.write(*extra, 4);
            }
            Item::LongZeros(extra) => {
                put(w, 18);
                w.write(*extra, 5);
            }
            Item::Repeat(extra, z) => {
                put(w, 19);
                w.write(*extra, 1);
                put(w, usize::from(*z));
            }
        }
    }
    previous.copy_from_slice(new);
}

// ---------------------------------------------------------------------------
// E8 translation (forward direction)
// ---------------------------------------------------------------------------

fn forward_e8(data: &[u8], size: u32) -> Vec<u8> {
    let size = i64::from(size);
    let mut out = data.to_vec();
    for (frame, chunk) in out.chunks_mut(FRAME).enumerate() {
        if frame >= 32768 || chunk.len() <= 10 {
            continue;
        }
        let start = (frame * FRAME) as i64;
        let end = chunk.len() - 10;
        let mut at = 0;
        while at < end {
            if chunk[at] != 0xe8 {
                at += 1;
                continue;
            }
            let current = start + at as i64;
            let relative = i64::from(i32::from_le_bytes(
                chunk[at + 1..at + 5].try_into().unwrap(),
            ));
            if relative >= -current && relative < size {
                let absolute = if relative < size - current {
                    relative + current
                } else {
                    relative - size
                };
                chunk[at + 1..at + 5].copy_from_slice(&(absolute as i32).to_le_bytes());
            }
            at += 5;
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Matching
// ---------------------------------------------------------------------------

#[derive(Clone, Copy)]
enum Token {
    Literal(u8),
    /// `slot` is the position slot; `footer` the extra bits value.
    Match {
        length: usize,
        slot: usize,
        footer: u32,
    },
}

struct Matcher<'a> {
    data: &'a [u8],
    chains: HashMap<[u8; 3], Vec<usize>>,
    inserted: usize,
    max_offset: usize,
    prefer_repeats: bool,
    reps: [usize; 3],
}

impl<'a> Matcher<'a> {
    fn insert_upto(&mut self, position: usize) {
        while self.inserted < position {
            if let Some(key) = self.data.get(self.inserted..self.inserted + 3) {
                self.chains
                    .entry(key.try_into().unwrap())
                    .or_default()
                    .push(self.inserted);
            }
            self.inserted += 1;
        }
    }

    fn common(&self, position: usize, offset: usize, limit: usize) -> usize {
        let mut length = 0;
        while length < limit
            && self.data[position + length] == self.data[position + length - offset]
        {
            length += 1;
        }
        length
    }

    fn tokenize(&mut self, start: usize, end: usize) -> Vec<Token> {
        let mut tokens = Vec::new();
        let mut at = start;
        while at < end {
            self.insert_upto(at);
            let limit = (end - at).min(257);
            let mut best: Option<(usize, usize)> = None;
            for &offset in &self.reps {
                if offset <= at && offset <= self.max_offset {
                    let length = self.common(at, offset, limit);
                    if length >= 2 && best.is_none_or(|(l, _)| length > l) {
                        best = Some((length, offset));
                    }
                }
            }
            let repeat_best = best;
            if let Some(key) = self.data.get(at..at + 3)
                && let Some(chain) = self.chains.get(key)
            {
                for &candidate in chain.iter().rev().take(48) {
                    let offset = at - candidate;
                    if offset > self.max_offset {
                        break;
                    }
                    let length = self.common(at, offset, limit);
                    // A far match costs many bits: do not spend them on a
                    // chance three-byte coincidence.
                    let shortest = match offset {
                        0..1024 => 3,
                        1024..65536 => 4,
                        _ => 5,
                    };
                    if length >= shortest && best.is_none_or(|(l, _)| length > l) {
                        best = Some((length, offset));
                    }
                }
            }
            if self.prefer_repeats
                && let (Some((rl, ro)), Some((bl, _))) = (repeat_best, best)
                && rl + 2 >= bl
            {
                best = Some((rl, ro));
            }
            match best {
                Some((length, offset)) => {
                    tokens.push(self.match_token(length, offset));
                    at += length;
                }
                None => {
                    tokens.push(Token::Literal(self.data[at]));
                    at += 1;
                }
            }
        }
        self.insert_upto(at);
        tokens
    }

    fn match_token(&mut self, length: usize, offset: usize) -> Token {
        if let Some(index) = self.reps.iter().position(|&r| r == offset) {
            self.reps.swap(0, index);
            return Token::Match {
                length,
                slot: index,
                footer: 0,
            };
        }
        let formatted = offset as u32 + 2;
        let slot = POSITION_BASE
            .iter()
            .rposition(|&base| base <= formatted)
            .unwrap();
        self.reps = [offset, self.reps[0], self.reps[1]];
        Token::Match {
            length,
            slot,
            footer: formatted - POSITION_BASE[slot],
        }
    }
}

// ---------------------------------------------------------------------------
// Encoder
// ---------------------------------------------------------------------------

struct Progress {
    total: usize,
    position: usize,
    next_target: usize,
    frame_ends: Vec<usize>,
    frame_sizes: Vec<usize>,
}

impl Progress {
    /// Note that the output reached `position`; the writer has been aligned
    /// if a frame ended inside a compressed block.
    fn frame_done(&self) -> bool {
        self.position >= self.next_target
    }

    fn finish_frame(&mut self, byte_length: usize) {
        let start = self.frame_sizes.iter().sum::<usize>();
        self.frame_sizes.push(self.next_target - start);
        self.frame_ends.push(byte_length);
        self.next_target = if self.next_target >= self.total {
            usize::MAX
        } else {
            (self.next_target + FRAME).min(self.total)
        };
    }
}

pub fn encode(data: &[u8], options: &Options) -> Encoded {
    assert!(!data.is_empty(), "nothing to encode");
    let slots = slots_for_window(options.window_bits);
    let translated = match options.e8_size {
        Some(size) => forward_e8(data, size),
        None => data.to_vec(),
    };
    let plan = if options.blocks.is_empty() {
        vec![(Kind::Verbatim, data.len())]
    } else {
        options.blocks.clone()
    };
    assert_eq!(plan.iter().map(|b| b.1).sum::<usize>(), data.len());

    let mut w = BitWriter::new();
    match options.e8_size {
        Some(size) => {
            w.write(1, 1);
            w.write(size >> 16, 16);
            w.write(size & 0xffff, 16);
        }
        None => w.write(0, 1),
    }
    let mut matcher = Matcher {
        data: &translated,
        chains: HashMap::new(),
        inserted: 0,
        max_offset: (1usize << options.window_bits) - 3,
        prefer_repeats: options.prefer_repeats,
        reps: [1, 1, 1],
    };
    let mut progress = Progress {
        total: data.len(),
        position: 0,
        next_target: FRAME.min(data.len()),
        frame_ends: Vec::new(),
        frame_sizes: Vec::new(),
    };
    let mut main_lengths = vec![0u8; 256 + 8 * slots];
    let mut length_lengths = vec![0u8; 249];

    for &(kind, size) in &plan {
        assert!(size > 0 && size < 1 << 24);
        let start = progress.position;
        let end = start + size;
        w.write(
            match kind {
                Kind::Verbatim => 1,
                Kind::Aligned => 2,
                Kind::Stored => 3,
            },
            3,
        );
        w.write((size >> 8) as u32, 16);
        w.write((size & 0xff) as u32, 8);

        if kind == Kind::Stored {
            if w.used == 0 {
                w.write(0, 16);
            } else {
                w.align();
            }
            for rep in matcher.reps {
                w.out.extend_from_slice(&(rep as u32).to_le_bytes());
            }
            let mut at = start;
            while at < end {
                let upto = progress.next_target.min(end);
                w.out.extend_from_slice(&translated[at..upto]);
                at = upto;
                progress.position = at;
                while progress.frame_done() {
                    progress.finish_frame(w.out.len());
                }
            }
            matcher.insert_upto(end);
            if size % 2 == 1 {
                w.out.push(0);
            }
            continue;
        }

        let tokens = matcher.tokenize(start, end);
        let mut main_freq = vec![0u32; 256 + 8 * slots];
        let mut length_freq = vec![0u32; 249];
        let mut aligned_freq = [0u32; 8];
        for token in &tokens {
            match *token {
                Token::Literal(byte) => main_freq[usize::from(byte)] += 1,
                Token::Match {
                    length,
                    slot,
                    footer,
                } => {
                    assert!(slot < slots, "offset beyond the window");
                    let header = (length - 2).min(7);
                    main_freq[256 + slot * 8 + header] += 1;
                    if length - 2 >= 7 {
                        length_freq[length - 2 - 7] += 1;
                    }
                    if kind == Kind::Aligned && EXTRA_BITS[slot] >= 3 {
                        aligned_freq[(footer & 7) as usize] += 1;
                    }
                }
            }
        }
        let new_main = huffman_lengths(&main_freq, 16, false);
        let new_length = huffman_lengths(&length_freq, 16, true);
        let aligned_lengths = huffman_lengths(&aligned_freq, 7, true);
        if kind == Kind::Aligned {
            for &length in &aligned_lengths {
                w.write(u32::from(length), 3);
            }
        }
        write_tree(&mut w, &mut main_lengths[..256], &new_main[..256]);
        write_tree(&mut w, &mut main_lengths[256..], &new_main[256..]);
        write_tree(&mut w, &mut length_lengths, &new_length);
        let main_codes = canonical_codes(&new_main);
        let length_codes = canonical_codes(&new_length);
        let aligned_codes = canonical_codes(&aligned_lengths);

        for token in &tokens {
            match *token {
                Token::Literal(byte) => {
                    let symbol = usize::from(byte);
                    w.write(main_codes[symbol], u32::from(new_main[symbol]));
                    progress.position += 1;
                }
                Token::Match {
                    length,
                    slot,
                    footer,
                } => {
                    let header = (length - 2).min(7);
                    let symbol = 256 + slot * 8 + header;
                    w.write(main_codes[symbol], u32::from(new_main[symbol]));
                    if length - 2 >= 7 {
                        let extra = length - 2 - 7;
                        w.write(length_codes[extra], u32::from(new_length[extra]));
                    }
                    let bits = EXTRA_BITS[slot];
                    if kind == Kind::Aligned && bits >= 3 {
                        w.write_wide(footer >> 3, bits - 3);
                        let low = (footer & 7) as usize;
                        w.write(aligned_codes[low], u32::from(aligned_lengths[low]));
                    } else {
                        w.write_wide(footer, bits);
                    }
                    progress.position += length;
                }
            }
            // A match can carry the output past the end of a short last frame
            // as well; that frame then has no compressed bytes of its own.
            while progress.frame_done() {
                w.align();
                progress.finish_frame(w.out.len());
            }
        }
        assert_eq!(progress.position, end);
    }
    w.align();
    let mut stream = w.out;
    if let Some(last) = progress.frame_ends.last_mut() {
        *last = stream.len();
    }
    stream.shrink_to_fit();
    Encoded {
        stream,
        frame_ends: progress.frame_ends,
        frame_sizes: progress.frame_sizes,
    }
}
