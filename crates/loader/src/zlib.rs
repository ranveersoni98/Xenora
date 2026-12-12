// SPDX-License-Identifier: GPL-3.0-or-later

//! Bounded RFC 1950 (zlib) and RFC 1951 (DEFLATE) decompressor.
//!
//! Validates header checksum, preset-dictionary absence, DEFLATE block
//! framing, Huffman tables, exact expected output length, Adler-32 trailer,
//! and absence of trailing bytes.

use std::fmt;

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ZlibError {
    Truncated,
    InvalidHeader,
    UnsupportedPresetDictionary,
    InvalidBlock,
    OutputExceedsLimit,
    OutputSizeMismatch,
    ChecksumMismatch,
    TrailingBytes,
}

impl fmt::Display for ZlibError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Truncated => write!(f, "zlib stream is truncated"),
            Self::InvalidHeader => write!(f, "invalid zlib header"),
            Self::UnsupportedPresetDictionary => write!(f, "zlib preset dictionary is unsupported"),
            Self::InvalidBlock => write!(f, "invalid DEFLATE block"),
            Self::OutputExceedsLimit => write!(f, "decompressed size exceeds limit"),
            Self::OutputSizeMismatch => write!(f, "decompressed size does not match declared size"),
            Self::ChecksumMismatch => write!(f, "zlib Adler-32 checksum mismatch"),
            Self::TrailingBytes => write!(f, "unexpected trailing bytes after zlib stream"),
        }
    }
}

struct BitReader<'a> {
    data: &'a [u8],
    pos: usize,
    bit_buf: u32,
    bit_count: u8,
}

impl<'a> BitReader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self {
            data,
            pos: 0,
            bit_buf: 0,
            bit_count: 0,
        }
    }

    fn ensure(&mut self, n: u8) -> Result<(), ZlibError> {
        while self.bit_count < n {
            let byte = *self.data.get(self.pos).ok_or(ZlibError::Truncated)?;
            self.pos += 1;
            self.bit_buf |= u32::from(byte) << self.bit_count;
            self.bit_count += 8;
        }
        Ok(())
    }

    fn read_bits(&mut self, n: u8) -> Result<u32, ZlibError> {
        if n == 0 {
            return Ok(0);
        }
        self.ensure(n)?;
        let mask = (1u32 << n) - 1;
        let val = self.bit_buf & mask;
        self.bit_buf >>= n;
        self.bit_count -= n;
        Ok(val)
    }

    fn align_byte(&mut self) {
        let discard = self.bit_count % 8;
        self.bit_buf >>= discard;
        self.bit_count -= discard;
    }

    fn read_u16_aligned(&mut self) -> Result<u16, ZlibError> {
        self.align_byte();
        let lo = self.read_bits(8)? as u16;
        let hi = self.read_bits(8)? as u16;
        Ok(lo | (hi << 8))
    }

    fn read_exact_aligned(&mut self, len: usize, out: &mut Vec<u8>) -> Result<(), ZlibError> {
        self.align_byte();
        while self.bit_count >= 8 && out.len() < len {
            let b = (self.bit_buf & 0xff) as u8;
            self.bit_buf >>= 8;
            self.bit_count -= 8;
            out.push(b);
        }
        let rem = len.saturating_sub(out.len());
        if rem > 0 {
            let end = self.pos.checked_add(rem).ok_or(ZlibError::Truncated)?;
            let slice = self.data.get(self.pos..end).ok_or(ZlibError::Truncated)?;
            out.extend_from_slice(slice);
            self.pos = end;
        }
        Ok(())
    }

    fn finish_remaining(mut self) -> Result<&'a [u8], ZlibError> {
        self.align_byte();
        let unread_bytes = usize::from(self.bit_count / 8);
        let start = self
            .pos
            .checked_sub(unread_bytes)
            .ok_or(ZlibError::Truncated)?;
        Ok(&self.data[start..])
    }
}

const MAX_BITS: usize = 15;

struct HuffmanTable {
    counts: [u16; MAX_BITS + 1],
    symbols: Vec<u16>,
}

impl HuffmanTable {
    fn from_lengths(lengths: &[u8]) -> Result<Self, ZlibError> {
        let mut counts = [0u16; MAX_BITS + 1];
        for &len in lengths {
            if usize::from(len) > MAX_BITS {
                return Err(ZlibError::InvalidBlock);
            }
            counts[usize::from(len)] += 1;
        }
        if counts[0] as usize == lengths.len() {
            return Ok(Self {
                counts,
                symbols: Vec::new(),
            });
        }
        let mut left = 1i32;
        for &c in &counts[1..=MAX_BITS] {
            left = (left << 1) - i32::from(c);
            if left < 0 {
                return Err(ZlibError::InvalidBlock);
            }
        }
        let mut offsets = [0u16; MAX_BITS + 1];
        for bits in 1..MAX_BITS {
            offsets[bits + 1] = offsets[bits] + counts[bits];
        }
        let mut symbols = vec![0u16; lengths.len()];
        for (sym, &len) in lengths.iter().enumerate() {
            if len != 0 {
                let idx = usize::from(offsets[usize::from(len)]);
                offsets[usize::from(len)] += 1;
                symbols[idx] = sym as u16;
            }
        }
        Ok(Self { counts, symbols })
    }

    fn decode(&self, reader: &mut BitReader<'_>) -> Result<u16, ZlibError> {
        let mut code = 0i32;
        let mut first = 0i32;
        let mut index = 0i32;
        for len in 1..=MAX_BITS {
            code |= reader.read_bits(1)? as i32;
            let count = i32::from(self.counts[len]);
            if code - count < first {
                let sym_idx = (index + (code - first)) as usize;
                return self
                    .symbols
                    .get(sym_idx)
                    .copied()
                    .ok_or(ZlibError::InvalidBlock);
            }
            index += count;
            first += count;
            first <<= 1;
            code <<= 1;
        }
        Err(ZlibError::InvalidBlock)
    }
}

fn fixed_tables() -> Result<(HuffmanTable, HuffmanTable), ZlibError> {
    let mut lit_lengths = [0u8; 288];
    lit_lengths[..144].fill(8);
    lit_lengths[144..256].fill(9);
    lit_lengths[256..280].fill(7);
    lit_lengths[280..288].fill(8);
    let dist_lengths = [5u8; 32];
    Ok((
        HuffmanTable::from_lengths(&lit_lengths)?,
        HuffmanTable::from_lengths(&dist_lengths)?,
    ))
}

fn dynamic_tables(reader: &mut BitReader<'_>) -> Result<(HuffmanTable, HuffmanTable), ZlibError> {
    const ORDER: [usize; 19] = [
        16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15,
    ];
    let hlit = reader.read_bits(5)? as usize + 257;
    let hdist = reader.read_bits(5)? as usize + 1;
    let hclen = reader.read_bits(4)? as usize + 4;
    if hlit > 286 || hdist > 30 {
        return Err(ZlibError::InvalidBlock);
    }
    let mut cl_lengths = [0u8; 19];
    for i in 0..hclen {
        cl_lengths[ORDER[i]] = reader.read_bits(3)? as u8;
    }
    let cl_table = HuffmanTable::from_lengths(&cl_lengths)?;
    let total = hlit + hdist;
    let mut lengths = Vec::with_capacity(total);
    while lengths.len() < total {
        let sym = cl_table.decode(reader)?;
        match sym {
            0..=15 => lengths.push(sym as u8),
            16 => {
                let prev = *lengths.last().ok_or(ZlibError::InvalidBlock)?;
                let repeat = reader.read_bits(2)? as usize + 3;
                if lengths.len() + repeat > total {
                    return Err(ZlibError::InvalidBlock);
                }
                lengths.resize(lengths.len() + repeat, prev);
            }
            17 => {
                let repeat = reader.read_bits(3)? as usize + 3;
                if lengths.len() + repeat > total {
                    return Err(ZlibError::InvalidBlock);
                }
                lengths.resize(lengths.len() + repeat, 0);
            }
            18 => {
                let repeat = reader.read_bits(7)? as usize + 11;
                if lengths.len() + repeat > total {
                    return Err(ZlibError::InvalidBlock);
                }
                lengths.resize(lengths.len() + repeat, 0);
            }
            _ => return Err(ZlibError::InvalidBlock),
        }
    }
    Ok((
        HuffmanTable::from_lengths(&lengths[..hlit])?,
        HuffmanTable::from_lengths(&lengths[hlit..])?,
    ))
}

fn adler32(data: &[u8]) -> u32 {
    const MOD: u32 = 65521;
    let mut s1 = 1u32;
    let mut s2 = 0u32;
    for &b in data {
        s1 = (s1 + u32::from(b)) % MOD;
        s2 = (s2 + s1) % MOD;
    }
    (s2 << 16) | s1
}

/// Decompress a bounded RFC 1950 zlib stream, verifying its exact expected
/// decompressed byte count (`expected_len`), `max_len` cap, and Adler-32.
pub fn decompress_zlib_exact(
    input: &[u8],
    expected_len: usize,
    max_len: usize,
) -> Result<Vec<u8>, ZlibError> {
    decompress_zlib_inner(input, expected_len, max_len, true)
}

/// Decompress a bounded RFC 1950 zlib stream whose output may end short
/// of `max_len`: a stream that reaches its end (verified Adler-32
/// included) with at most `max_len` bytes written is a success, and the
/// returned vector holds exactly the bytes written. Producing more than
/// `max_len` bytes is `OutputExceedsLimit`.
pub fn decompress_zlib_at_most(input: &[u8], max_len: usize) -> Result<Vec<u8>, ZlibError> {
    decompress_zlib_inner(input, max_len, max_len, false)
}

fn decompress_zlib_inner(
    input: &[u8],
    expected_len: usize,
    max_len: usize,
    exact: bool,
) -> Result<Vec<u8>, ZlibError> {
    if expected_len > max_len {
        return Err(ZlibError::OutputExceedsLimit);
    }
    if input.len() < 6 {
        return Err(ZlibError::Truncated);
    }
    let cmf = input[0];
    let flg = input[1];
    if (u16::from(cmf) * 256 + u16::from(flg)) % 31 != 0 {
        return Err(ZlibError::InvalidHeader);
    }
    if cmf & 0x0f != 8 || (cmf >> 4) > 7 {
        return Err(ZlibError::InvalidHeader);
    }
    if flg & 0x20 != 0 {
        return Err(ZlibError::UnsupportedPresetDictionary);
    }

    let mut reader = BitReader::new(&input[2..]);
    let mut out = Vec::with_capacity(expected_len);

    const LEN_BASE: [u16; 29] = [
        3, 4, 5, 6, 7, 8, 9, 10, 11, 13, 15, 17, 19, 23, 27, 31, 35, 43, 51, 59, 67, 83, 99, 115,
        131, 163, 195, 227, 258,
    ];
    const LEN_EXTRA: [u8; 29] = [
        0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 4, 5, 5, 5, 5, 0,
    ];
    const DIST_BASE: [u16; 30] = [
        1, 2, 3, 4, 5, 7, 9, 13, 17, 25, 33, 49, 65, 97, 129, 193, 257, 385, 513, 769, 1025, 1537,
        2049, 3073, 4097, 6145, 8193, 12289, 16385, 24577,
    ];
    const DIST_EXTRA: [u8; 30] = [
        0, 0, 0, 0, 1, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6, 6, 7, 7, 8, 8, 9, 9, 10, 10, 11, 11, 12, 12,
        13, 13,
    ];

    loop {
        let bfinal = reader.read_bits(1)?;
        let btype = reader.read_bits(2)?;
        match btype {
            0 => {
                let len = reader.read_u16_aligned()?;
                let nlen = reader.read_u16_aligned()?;
                if len != !nlen {
                    return Err(ZlibError::InvalidBlock);
                }
                let target = out
                    .len()
                    .checked_add(usize::from(len))
                    .ok_or(ZlibError::OutputExceedsLimit)?;
                if target > expected_len {
                    return Err(ZlibError::OutputExceedsLimit);
                }
                reader.read_exact_aligned(target, &mut out)?;
            }
            1 | 2 => {
                let (lit_table, dist_table) = if btype == 1 {
                    fixed_tables()?
                } else {
                    dynamic_tables(&mut reader)?
                };
                loop {
                    let sym = lit_table.decode(&mut reader)?;
                    if sym < 256 {
                        if out.len() >= expected_len {
                            return Err(ZlibError::OutputExceedsLimit);
                        }
                        out.push(sym as u8);
                    } else if sym == 256 {
                        break;
                    } else {
                        let lidx = usize::from(sym - 257);
                        if lidx >= LEN_BASE.len() {
                            return Err(ZlibError::InvalidBlock);
                        }
                        let length = usize::from(LEN_BASE[lidx])
                            + reader.read_bits(LEN_EXTRA[lidx])? as usize;
                        let dsym = dist_table.decode(&mut reader)? as usize;
                        if dsym >= DIST_BASE.len() {
                            return Err(ZlibError::InvalidBlock);
                        }
                        let dist = usize::from(DIST_BASE[dsym])
                            + reader.read_bits(DIST_EXTRA[dsym])? as usize;
                        if dist == 0 || dist > out.len() {
                            return Err(ZlibError::InvalidBlock);
                        }
                        if out.len() + length > expected_len {
                            return Err(ZlibError::OutputExceedsLimit);
                        }
                        for _ in 0..length {
                            let b = out[out.len() - dist];
                            out.push(b);
                        }
                    }
                }
            }
            _ => return Err(ZlibError::InvalidBlock),
        }
        if bfinal != 0 {
            break;
        }
    }

    if exact && out.len() != expected_len {
        return Err(ZlibError::OutputSizeMismatch);
    }

    let trailer = reader.finish_remaining()?;
    if trailer.len() < 4 {
        return Err(ZlibError::Truncated);
    }
    if trailer.len() > 4 {
        return Err(ZlibError::TrailingBytes);
    }
    let expected_adler = u32::from_be_bytes([trailer[0], trailer[1], trailer[2], trailer[3]]);
    if adler32(&out) != expected_adler {
        return Err(ZlibError::ChecksumMismatch);
    }
    Ok(out)
}

/// Encode `data` into a valid RFC 1950 zlib stream using stored DEFLATE blocks.
#[cfg(test)]
pub fn compress_zlib_stored(data: &[u8]) -> Vec<u8> {
    let mut out = vec![0x78, 0x01]; // CM=8, CINFO=7, FCHECK=1
    let mut offset = 0;
    loop {
        let remaining = data.len() - offset;
        let chunk_len = remaining.min(65535);
        let is_final = offset + chunk_len == data.len();
        out.push(u8::from(is_final)); // BFINAL | BTYPE=00
        let len16 = chunk_len as u16;
        out.extend_from_slice(&len16.to_le_bytes());
        out.extend_from_slice(&(!len16).to_le_bytes());
        out.extend_from_slice(&data[offset..offset + chunk_len]);
        offset += chunk_len;
        if is_final {
            break;
        }
    }
    out.extend_from_slice(&adler32(data).to_be_bytes());
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decode_hex(s: &str) -> Vec<u8> {
        (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
            .collect()
    }

    #[test]
    fn decompresses_independent_fixed_huffman_vector() {
        // Independently compressed with standard zlib Z_FIXED (BTYPE=1).
        let compressed = decode_hex("78018b08320a666480001630d9b81f0018020275");
        assert_eq!((compressed[2] >> 1) & 3, 1);
        let expected = b"XR2S\x01\x00\x00\x00\x00\x00\x00\x00\x04\x00\x00\x00\x00\x00\x81\xbf";
        let out = decompress_zlib_exact(&compressed, expected.len(), 1024).unwrap();
        assert_eq!(out, expected);
    }

    #[test]
    fn decompresses_independent_dynamic_huffman_vector() {
        // Independently compressed with standard zlib Z_HUFFMAN_ONLY (BTYPE=2).
        let compressed = decode_hex(
            "780105c1037220000000b1dabadabeda7627fbff4735010000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000080aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa81c1a1e191d1b1f189c9a9e999d9b9f9857f8b4bcb2bab6beb1b9b5bdb3bbb7bfb078747c7ff4f4ecfce2f2eafae6f6eefee1f1e9f9e5f5edfde3f3ebfbe7f7eff0005f5ba65",
        );
        assert_eq!((compressed[2] >> 1) & 3, 2);
        let mut expected = Vec::with_capacity(764);
        expected.extend(std::iter::repeat_n(b'A', 500));
        expected.extend(std::iter::repeat_n(b'B', 200));
        expected.extend(0u8..64);
        let out = decompress_zlib_exact(&compressed, expected.len(), 4096).unwrap();
        assert_eq!(out, expected);
    }

    #[test]
    fn rejects_corrupt_headers_limits_checksums_and_trailing_bytes() {
        let compressed = decode_hex("78018b08320a666480001630d9b81f0018020275");
        assert_eq!(
            decompress_zlib_exact(&compressed, 20, 16),
            Err(ZlibError::OutputExceedsLimit)
        );
        assert_eq!(
            decompress_zlib_exact(&compressed, 21, 1024),
            Err(ZlibError::OutputSizeMismatch)
        );
        assert_eq!(
            decompress_zlib_exact(&compressed[..compressed.len() - 1], 20, 1024),
            Err(ZlibError::Truncated)
        );
        let mut bad_hdr = compressed.clone();
        bad_hdr[1] ^= 1;
        assert_eq!(
            decompress_zlib_exact(&bad_hdr, 20, 1024),
            Err(ZlibError::InvalidHeader)
        );
        let mut bad_crc = compressed.clone();
        *bad_crc.last_mut().unwrap() ^= 1;
        assert_eq!(
            decompress_zlib_exact(&bad_crc, 20, 1024),
            Err(ZlibError::ChecksumMismatch)
        );
        let mut trailing = compressed;
        trailing.push(0);
        assert_eq!(
            decompress_zlib_exact(&trailing, 20, 1024),
            Err(ZlibError::TrailingBytes)
        );
    }

    #[test]
    fn short_stream_is_success_at_most_but_mismatch_exact() {
        let packed = compress_zlib_stored(b"abc");
        // StreamEnd with fewer bytes than the allowance: success, and
        // the tail is simply not produced.
        assert_eq!(decompress_zlib_at_most(&packed, 16).unwrap(), b"abc");
        assert_eq!(
            decompress_zlib_exact(&packed, 16, 1024),
            Err(ZlibError::OutputSizeMismatch)
        );
        // More bytes than the allowance is still a limit failure.
        assert_eq!(
            decompress_zlib_at_most(&packed, 2),
            Err(ZlibError::OutputExceedsLimit)
        );
        // An empty stream at a zero allowance is a success.
        let empty = compress_zlib_stored(b"");
        assert_eq!(decompress_zlib_at_most(&empty, 0).unwrap(), b"");
    }
}
