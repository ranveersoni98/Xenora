// SPDX-License-Identifier: GPL-3.0-or-later
//! Deterministic sample data for the codec tests.

#![allow(dead_code)]

/// xorshift64*: small, deterministic and good enough for test data.
pub struct Rng(u64);

impl Rng {
    pub fn new(seed: u64) -> Self {
        Self(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1)
    }

    pub fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }

    pub fn below(&mut self, bound: u64) -> u64 {
        self.next() % bound
    }
}

pub fn noise(seed: u64, len: usize) -> Vec<u8> {
    let mut rng = Rng::new(seed);
    (0..len).map(|_| rng.next() as u8).collect()
}

const WORDS: [&str; 24] = [
    "the",
    "cabinet",
    "folder",
    "block",
    "compress",
    "window",
    "offset",
    "length",
    "literal",
    "match",
    "repeat",
    "stream",
    "frame",
    "header",
    "checksum",
    "data",
    "file",
    "name",
    "size",
    "type",
    "reserve",
    "next",
    "previous",
    "dictionary",
];

/// Word salad with punctuation: lots of short and medium matches.
pub fn text(seed: u64, len: usize) -> Vec<u8> {
    let mut rng = Rng::new(seed);
    let mut out = Vec::with_capacity(len + 16);
    while out.len() < len {
        out.extend_from_slice(WORDS[rng.below(WORDS.len() as u64) as usize].as_bytes());
        out.push(match rng.below(9) {
            0 => b'\n',
            1 => b',',
            _ => b' ',
        });
    }
    out.truncate(len);
    out
}

/// Pseudo machine code: `E8` calls with plausible relative targets mixed with
/// random bytes and short repeated sequences.
pub fn code(seed: u64, len: usize) -> Vec<u8> {
    let mut rng = Rng::new(seed);
    let mut out = Vec::with_capacity(len + 8);
    while out.len() < len {
        match rng.below(6) {
            0 | 1 => {
                out.push(0xe8);
                let target = (rng.below(len as u64 * 2) as i64 - len as i64) as i32;
                out.extend_from_slice(&target.to_le_bytes());
            }
            2 => out.extend_from_slice(&[0x55, 0x8b, 0xec, 0x83, 0xec]),
            3 => out.extend_from_slice(&[0x90; 3]),
            _ => out.push(rng.next() as u8),
        }
    }
    out.truncate(len);
    out
}
