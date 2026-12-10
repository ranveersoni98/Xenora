// SPDX-License-Identifier: GPL-3.0-or-later

use super::{Result, ZstdError};

/// Backward bit reader used by both FSE sequence streams and Huffman literal
/// streams. Bits are modelled in their original LSB-first write order; the
/// reader starts immediately below the final sentinel bit and walks backwards.
pub(crate) struct BackwardBits<'a> {
    bytes: &'a [u8],
    /// Number of unread useful bits. Bit zero of the write-order stream is at
    /// bit index zero of byte zero.
    remaining: usize,
}

impl<'a> BackwardBits<'a> {
    pub(crate) fn new(bytes: &'a [u8]) -> Result<Self> {
        let last_index = bytes.len().checked_sub(1).ok_or(ZstdError::Truncated)?;
        let last = bytes[last_index];
        if last == 0 {
            return Err(ZstdError::Corrupt);
        }
        let highest = 7 - last.leading_zeros() as usize;
        let prior_bits = last_index * 8;
        // The sentinel itself is not useful payload. Its zero-based index in
        // the byte is `highest`, so exactly `highest` bits precede it there.
        Ok(Self {
            bytes,
            remaining: prior_bits + highest,
        })
    }

    fn bit_at(&self, index: usize) -> u32 {
        u32::from((self.bytes[index / 8] >> (index % 8)) & 1)
    }

    pub(crate) fn read_bit(&mut self) -> Result<u32> {
        if self.remaining == 0 {
            return Err(ZstdError::Corrupt);
        }
        self.remaining -= 1;
        Ok(self.bit_at(self.remaining))
    }

    /// Read a backward bit field. The encoder wrote multi-bit values
    /// LSB-first in forward order; consequently the backward reader encounters
    /// their most significant bit first. Assembling in encounter order yields
    /// the original integer value.
    pub(crate) fn read_bits_u32(&mut self, count: usize) -> Result<u32> {
        if count > 32 || count > self.remaining {
            return Err(ZstdError::Corrupt);
        }
        let mut value = 0u32;
        for _ in 0..count {
            value = (value << 1) | self.read_bit()?;
        }
        Ok(value)
    }

    pub(crate) fn remaining(&self) -> usize {
        self.remaining
    }

    pub(crate) fn exhausted(&self) -> bool {
        self.remaining == 0
    }
}

/// Forward LSB-first bit reader used for FSE table descriptions.
pub(crate) struct ForwardBits<'a> {
    bytes: &'a [u8],
    position: usize,
}

impl<'a> ForwardBits<'a> {
    pub(crate) fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, position: 0 }
    }

    pub(crate) fn peek(&self, count: usize) -> u32 {
        let mut value = 0u32;
        for bit in 0..count.min(32) {
            let index = self.position + bit;
            if let Some(byte) = self.bytes.get(index / 8) {
                value |= u32::from((byte >> (index % 8)) & 1) << bit;
            }
        }
        value
    }

    pub(crate) fn consume(&mut self, count: usize) {
        self.position += count;
    }

    pub(crate) fn read(&mut self, count: usize) -> Result<u32> {
        if count > 32 || self.position + count > self.bytes.len() * 8 {
            return Err(ZstdError::Truncated);
        }
        let value = self.peek(count);
        self.consume(count);
        Ok(value)
    }

    pub(crate) fn bytes_consumed(&self) -> usize {
        self.position.div_ceil(8)
    }
}
