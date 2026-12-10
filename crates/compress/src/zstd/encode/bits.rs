// SPDX-License-Identifier: GPL-3.0-or-later
//! LSB-first bit writer shared by the forward (FSE table description) and
//! backward (sequence and Huffman literal) Zstandard bitstreams.
//!
//! Both stream kinds are written with the same LSB-first rule. A backward
//! stream is simply closed with a single `1` sentinel bit and zero padding; its
//! reader then walks the bits in the opposite order, so the value that was
//! written last is the first one read.

pub(super) struct BitWriter {
    bytes: Vec<u8>,
    accumulator: u64,
    pending: u32,
}

impl BitWriter {
    pub(super) fn new() -> Self {
        Self {
            bytes: Vec::new(),
            accumulator: 0,
            pending: 0,
        }
    }

    /// Append the low `count` bits of `value`, least significant bit first.
    pub(super) fn put(&mut self, value: u32, count: u32) {
        debug_assert!(count <= 32);
        debug_assert!(count == 32 || value >> count == 0, "value wider than count");
        self.accumulator |= u64::from(value) << self.pending;
        self.pending += count;
        while self.pending >= 8 {
            self.bytes.push(self.accumulator as u8);
            self.accumulator >>= 8;
            self.pending -= 8;
        }
    }

    /// Close a forward stream: pad the final byte with zero bits.
    pub(super) fn finish_forward(mut self) -> Vec<u8> {
        if self.pending > 0 {
            self.bytes.push(self.accumulator as u8);
        }
        self.bytes
    }

    /// Close a backward stream: a `1` sentinel bit followed by zero padding.
    pub(super) fn finish_backward(mut self) -> Vec<u8> {
        self.put(1, 1);
        self.finish_forward()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::zstd::bits::{BackwardBits, ForwardBits};

    #[test]
    fn forward_round_trip() {
        let mut writer = BitWriter::new();
        writer.put(0b101, 3);
        writer.put(0x1ff, 9);
        writer.put(0, 4);
        writer.put(0xdead_beef, 32);
        let bytes = writer.finish_forward();
        let mut reader = ForwardBits::new(&bytes);
        assert_eq!(reader.read(3).unwrap(), 0b101);
        assert_eq!(reader.read(9).unwrap(), 0x1ff);
        assert_eq!(reader.read(4).unwrap(), 0);
        assert_eq!(reader.read(32).unwrap(), 0xdead_beef);
    }

    #[test]
    fn backward_values_come_back_in_reverse_order() {
        let mut writer = BitWriter::new();
        writer.put(5, 3);
        writer.put(0x2a, 6);
        writer.put(1, 1);
        let bytes = writer.finish_backward();
        let mut reader = BackwardBits::new(&bytes).unwrap();
        assert_eq!(reader.read_bits_u32(1).unwrap(), 1);
        assert_eq!(reader.read_bits_u32(6).unwrap(), 0x2a);
        assert_eq!(reader.read_bits_u32(3).unwrap(), 5);
        assert!(reader.exhausted());
    }

    #[test]
    fn byte_aligned_backward_stream_gets_its_own_sentinel_byte() {
        let mut writer = BitWriter::new();
        writer.put(0xa5, 8);
        let bytes = writer.finish_backward();
        assert_eq!(bytes, [0xa5, 0x01]);
    }
}
