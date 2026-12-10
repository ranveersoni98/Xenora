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

