// SPDX-License-Identifier: GPL-3.0-or-later

//! Bounded clean-room LZ4 frame decoding.
//!
//! The frame layout is the public LZ4 frame format description, and each
//! compressed block uses the public LZ4 block format. This decoder accepts one
//! frame exactly, including independent or linked blocks, uncompressed blocks,
//! block checksums, content size and the content checksum. Concatenated and
//! skippable frames are outside this bounded contract. Frames naming a
//! dictionary are rejected because this interface has no dictionary input.
//!
//! The implementation is original safe Rust. XXH32 is implemented from the
//! public xxHash specification for frame validation only; it is not a
//! cryptographic integrity check.

#![forbid(unsafe_code)]

use std::fmt;

/// Maximum encoded input accepted by this one-shot decoder.
pub const MAX_LZ4_FRAME_INPUT_BYTES: usize = 128 * 1024 * 1024;

/// Maximum decoded output accepted by this one-shot decoder.
pub const MAX_LZ4_FRAME_OUTPUT_BYTES: usize = 64 * 1024 * 1024;

const MAGIC: u32 = 0x184d_2204;
const BLOCK_SIZE_64KB: usize = 64 * 1024;
const BLOCK_SIZE_256KB: usize = 256 * 1024;
const BLOCK_SIZE_1MB: usize = 1024 * 1024;
const BLOCK_SIZE_4MB: usize = 4 * 1024 * 1024;

/// Reason an LZ4 frame could not be decoded exactly.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Lz4FrameError {
    /// The input is not long enough for the field being read.
    Truncated,
    /// The magic number does not start a modern LZ4 frame.
    InvalidMagic,
    /// The frame uses a version other than the public version-one layout.
    UnsupportedVersion,
    /// A reserved descriptor bit is set.
    ReservedBits,
    /// The frame names an external dictionary, which this interface cannot supply.
    UnsupportedDictionary,
    /// The block maximum code is not one of the four public values.
    UnsupportedBlockSize,
    /// The frame-descriptor checksum does not match the descriptor bytes.
    HeaderChecksum,
    /// A block length exceeds the advertised block maximum or a decoder bound.
    BlockSizeLimit,
    /// A block checksum does not match its encoded block bytes.
    BlockChecksum,
    /// A compressed block is malformed or violates the block end conditions.
    InvalidBlock,
    /// The frame exceeds the decoder's decoded-output budget.
    OutputSizeLimit,
    /// The decoded length differs from an advertised content size.
    ContentSizeMismatch,
    /// The content checksum does not match the decoded bytes.
    ContentChecksum,
    /// Bytes follow the single frame this decoder accepts.
    TrailingData,
    /// The encoded frame exceeds the decoder input budget.
    InputSizeLimit,
    /// A bounded output allocation could not be reserved.
    Allocation,
}

impl fmt::Display for Lz4FrameError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Truncated => f.write_str("truncated LZ4 frame"),
            Self::InvalidMagic => f.write_str("invalid LZ4 frame magic"),
            Self::UnsupportedVersion => f.write_str("unsupported LZ4 frame version"),
            Self::ReservedBits => f.write_str("reserved LZ4 frame descriptor bit is set"),
            Self::UnsupportedDictionary => {
                f.write_str("LZ4 frame dictionaries are not available to this decoder")
            }
            Self::UnsupportedBlockSize => f.write_str("unsupported LZ4 frame block size"),
            Self::HeaderChecksum => f.write_str("LZ4 frame header checksum mismatch"),
            Self::BlockSizeLimit => f.write_str("LZ4 frame block exceeds a size limit"),
            Self::BlockChecksum => f.write_str("LZ4 frame block checksum mismatch"),
            Self::InvalidBlock => f.write_str("invalid LZ4 compressed block"),
            Self::OutputSizeLimit => f.write_str("LZ4 frame output exceeds the size limit"),
            Self::ContentSizeMismatch => {
                f.write_str("LZ4 frame decoded length differs from its content size")
            }
            Self::ContentChecksum => f.write_str("LZ4 frame content checksum mismatch"),
            Self::TrailingData => f.write_str("trailing bytes after LZ4 frame"),
            Self::InputSizeLimit => f.write_str("LZ4 frame input exceeds the size limit"),
            Self::Allocation => f.write_str("could not allocate the bounded LZ4 frame output"),
        }
    }
}

impl std::error::Error for Lz4FrameError {}

fn read_u32(input: &[u8], position: &mut usize) -> Result<u32, Lz4FrameError> {
    let end = position.checked_add(4).ok_or(Lz4FrameError::Truncated)?;
    let bytes = input.get(*position..end).ok_or(Lz4FrameError::Truncated)?;
    *position = end;
    Ok(u32::from_le_bytes(
        bytes.try_into().expect("four input bytes"),
    ))
}

fn read_u64(input: &[u8], position: &mut usize) -> Result<u64, Lz4FrameError> {
    let end = position.checked_add(8).ok_or(Lz4FrameError::Truncated)?;
    let bytes = input.get(*position..end).ok_or(Lz4FrameError::Truncated)?;
    *position = end;
    Ok(u64::from_le_bytes(
        bytes.try_into().expect("eight input bytes"),
    ))
}

fn round(mut accumulator: u32, lane: u32) -> u32 {
    const PRIME32_1: u32 = 0x9e37_79b1;
    const PRIME32_2: u32 = 0x85eb_ca77;
    accumulator = accumulator.wrapping_add(lane.wrapping_mul(PRIME32_2));
    accumulator = accumulator.rotate_left(13);
    accumulator.wrapping_mul(PRIME32_1)
}

/// One-shot XXH32 from the public specification. The LZ4 frame format uses
/// seed zero for header, block and content checksums.
fn xxh32(input: &[u8], seed: u32) -> u32 {
    const PRIME32_1: u32 = 0x9e37_79b1;
    const PRIME32_2: u32 = 0x85eb_ca77;
    const PRIME32_3: u32 = 0xc2b2_ae3d;
    const PRIME32_4: u32 = 0x27d4_eb2f;
    const PRIME32_5: u32 = 0x1656_67b1;

    let mut position = 0usize;
    let mut hash = if input.len() >= 16 {
        let mut acc1 = seed.wrapping_add(PRIME32_1).wrapping_add(PRIME32_2);
        let mut acc2 = seed.wrapping_add(PRIME32_2);
        let mut acc3 = seed;
        let mut acc4 = seed.wrapping_sub(PRIME32_1);
        while position + 16 <= input.len() {
            let stripe = &input[position..position + 16];
            for (index, accumulator) in [&mut acc1, &mut acc2, &mut acc3, &mut acc4]
                .into_iter()
                .enumerate()
            {
                let lane = u32::from_le_bytes(
                    stripe[index * 4..index * 4 + 4]
                        .try_into()
                        .expect("four stripe bytes"),
                );
                *accumulator = round(*accumulator, lane);
            }
            position += 16;
        }
        acc1.rotate_left(1)
            .wrapping_add(acc2.rotate_left(7))
            .wrapping_add(acc3.rotate_left(12))
            .wrapping_add(acc4.rotate_left(18))
    } else {
        seed.wrapping_add(PRIME32_5)
    };

    hash = hash.wrapping_add(input.len() as u32);
    while position + 4 <= input.len() {
        let lane = u32::from_le_bytes(
            input[position..position + 4]
                .try_into()
                .expect("four tail bytes"),
        );
        hash = hash.wrapping_add(lane.wrapping_mul(PRIME32_3));
        hash = hash.rotate_left(17).wrapping_mul(PRIME32_4);
        position += 4;
    }
    while position < input.len() {
        hash = hash.wrapping_add(u32::from(input[position]).wrapping_mul(PRIME32_5));
        hash = hash.rotate_left(11).wrapping_mul(PRIME32_1);
        position += 1;
    }

    hash ^= hash >> 15;
    hash = hash.wrapping_mul(PRIME32_2);
    hash ^= hash >> 13;
    hash = hash.wrapping_mul(PRIME32_3);
    hash ^ (hash >> 16)
}

/// Read an LZ4 extended length without allowing arithmetic or output overflow.
fn lz4_length(input: &mut &[u8], nibble: usize, limit: usize) -> Option<usize> {
    let mut length = nibble;
    if length > limit {
        return None;
    }
    if nibble == 15 {
        loop {
            let (&extra, rest) = input.split_first()?;
            *input = rest;
            length = length.checked_add(usize::from(extra))?;
            if length > limit {
                return None;
            }
            if extra != 255 {
                break;
            }
        }
    }
    Some(length)
}

/// Decode one compressed block into up to `output.len()` bytes. `prefix` is
/// the already decoded history available to a linked block; independent blocks
/// pass an empty slice. The prefix and the beginning of `output` form one
/// logical history window. The function returns the exact byte count produced.
fn lz4_block_bounded(mut input: &[u8], output: &mut [u8], prefix: &[u8]) -> Option<usize> {
    let mut written = 0usize;
    let mut last_match_write_start = None;
    while let Some((&token, rest)) = input.split_first() {
        input = rest;
        let literal_limit = output.len().checked_sub(written)?;
        let literals = lz4_length(&mut input, usize::from(token >> 4), literal_limit)?;
        let (literal_bytes, rest) = input.split_at_checked(literals)?;
        input = rest;
        output[written..written + literals].copy_from_slice(literal_bytes);
        written += literals;

        if input.is_empty() {
            // The final sequence is literal-only. Blocks of five or more
            // decoded bytes end with at least five literals. Smaller blocks
            // are valid only when the whole block is that one literal sequence.
            let final_literals = literals >= 5 || written == literals;
            let match_end = last_match_write_start.is_none_or(|start| written - start >= 12);
            return (final_literals && match_end).then_some(written);
        }

        let (offset, rest) = input.split_at_checked(2)?;
        input = rest;
        let distance = usize::from(u16::from_le_bytes(
            offset.try_into().expect("two offset bytes"),
        ));
        if distance == 0 || distance > prefix.len() + written {
            return None;
        }
        let remaining = output.len().checked_sub(written)?;
        if remaining < 4 {
            return None;
        }
        let extra = lz4_length(&mut input, usize::from(token & 15), remaining - 4)?;
        let length = 4 + extra;
        let match_write_start = written;
        if distance <= written {
            // Copy the existing period first; subsequently copied bytes can
            // extend the source, matching LZ4's forward overlap semantics.
            let mut copied = distance.min(length);
            output.copy_within(written - distance..written - distance + copied, written);
            while copied < length {
                let count = copied.min(length - copied);
                output.copy_within(written..written + count, written + copied);
                copied += count;
            }
        } else {
            // Copy the part sourced from the preceding block first. If the
            // match continues, its source then starts at this block's byte 0.
            let prefix_available = distance - written;
            let prefix_start = prefix.len() - prefix_available;
            let mut copied = prefix_available.min(length);
            output[written..written + copied]
                .copy_from_slice(&prefix[prefix_start..prefix_start + copied]);
            if copied < length {
                // Finish the first period using bytes that preceded this
                // match in the current block; doubling starts only once a
                // whole period is available.
                let count = written.min(length - copied);
                output.copy_within(0..count, written + copied);
                copied += count;
                while copied < length {
                    let count = copied.min(length - copied);
                    output.copy_within(written..written + count, written + copied);
                    copied += count;
                }
            }
        }
        written += length;
        last_match_write_start = Some(match_write_start);
    }
    None
}

fn reserve_bytes(bytes: &mut Vec<u8>, additional: usize) -> Result<(), Lz4FrameError> {
    bytes
        .try_reserve_exact(additional)
        .map_err(|_| Lz4FrameError::Allocation)
}

fn block_maximum(code: u8) -> Option<usize> {
    match code {
        4 => Some(BLOCK_SIZE_64KB),
        5 => Some(BLOCK_SIZE_256KB),
        6 => Some(BLOCK_SIZE_1MB),
        7 => Some(BLOCK_SIZE_4MB),
        _ => None,
    }
}

/// Decode exactly one LZ4 frame and return its complete decoded contents.
///
/// The decoder enforces exact input consumption, declared output limits and
/// every enabled checksum. It accepts both independent and linked blocks. A
/// frame with a dictionary identifier is rejected rather than silently using
/// an empty dictionary. Concatenated frames are reported as trailing data.
pub fn decode_lz4_frame(input: &[u8]) -> Result<Vec<u8>, Lz4FrameError> {
    if input.len() > MAX_LZ4_FRAME_INPUT_BYTES {
        return Err(Lz4FrameError::InputSizeLimit);
    }
    let mut position = 0usize;
    if read_u32(input, &mut position)? != MAGIC {
        return Err(Lz4FrameError::InvalidMagic);
    }

    let descriptor_start = position;
    let flags = *input.get(position).ok_or(Lz4FrameError::Truncated)?;
    position += 1;
    let block_descriptor = *input.get(position).ok_or(Lz4FrameError::Truncated)?;
    position += 1;

    if flags >> 6 != 1 {
        return Err(Lz4FrameError::UnsupportedVersion);
    }
    if flags & 0x02 != 0 || block_descriptor & 0x8f != 0 {
        return Err(Lz4FrameError::ReservedBits);
    }
    if flags & 0x01 != 0 {
        return Err(Lz4FrameError::UnsupportedDictionary);
    }

    let block_independent = flags & 0x20 != 0;
    let block_checksum = flags & 0x10 != 0;
    let has_content_size = flags & 0x08 != 0;
    let content_checksum = flags & 0x04 != 0;
    let block_maximum =
        block_maximum((block_descriptor >> 4) & 7).ok_or(Lz4FrameError::UnsupportedBlockSize)?;

    let content_size = if has_content_size {
        let size = read_u64(input, &mut position)?;
        if size > MAX_LZ4_FRAME_OUTPUT_BYTES as u64 {
            return Err(Lz4FrameError::OutputSizeLimit);
        }
        Some(size as usize)
    } else {
        None
    };

    let descriptor_end = position;
    let expected_header_checksum = *input.get(position).ok_or(Lz4FrameError::Truncated)?;
    position += 1;
    let header_checksum = ((xxh32(&input[descriptor_start..descriptor_end], 0) >> 8) & 0xff) as u8;
    if header_checksum != expected_header_checksum {
        return Err(Lz4FrameError::HeaderChecksum);
    }

    let output_limit = content_size.unwrap_or(MAX_LZ4_FRAME_OUTPUT_BYTES);
    let mut output = Vec::new();
    if let Some(size) = content_size {
        reserve_bytes(&mut output, size)?;
    }

    loop {
        let block_header = read_u32(input, &mut position)?;
        if block_header == 0 {
            break;
        }
        let uncompressed = block_header & 0x8000_0000 != 0;
        let block_len = (block_header & 0x7fff_ffff) as usize;
        if block_len > block_maximum {
            return Err(Lz4FrameError::BlockSizeLimit);
        }
        let end = position
            .checked_add(block_len)
            .ok_or(Lz4FrameError::Truncated)?;
        let encoded = input.get(position..end).ok_or(Lz4FrameError::Truncated)?;
        position = end;
        if block_checksum {
            let expected = read_u32(input, &mut position)?;
            if xxh32(encoded, 0) != expected {
                return Err(Lz4FrameError::BlockChecksum);
            }
        }

        let remaining = output_limit
            .checked_sub(output.len())
            .ok_or(Lz4FrameError::OutputSizeLimit)?;
        if uncompressed {
            if block_len > remaining {
                return Err(Lz4FrameError::OutputSizeLimit);
            }
            reserve_bytes(&mut output, block_len)?;
            output.extend_from_slice(encoded);
            continue;
        }

        let capacity = block_maximum.min(remaining);
        let prefix_len = if block_independent {
            0
        } else {
            output.len().min(65_535)
        };
        let old_len = output.len();
        reserve_bytes(&mut output, capacity)?;
        output.resize(old_len + capacity, 0);
        let (history, destination) = output.split_at_mut(old_len);
        let prefix = &history[old_len - prefix_len..];
        let decoded_len =
            lz4_block_bounded(encoded, destination, prefix).ok_or(Lz4FrameError::InvalidBlock)?;
        output.truncate(old_len + decoded_len);
    }

    if content_checksum {
        let expected = read_u32(input, &mut position)?;
        if xxh32(&output, 0) != expected {
            return Err(Lz4FrameError::ContentChecksum);
        }
    }
    if position != input.len() {
        return Err(Lz4FrameError::TrailingData);
    }
    if content_size.is_some_and(|size| size != output.len()) {
        return Err(Lz4FrameError::ContentSizeMismatch);
    }
    Ok(output)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn xxh32_public_known_answers() {
        assert_eq!(xxh32(b"", 0), 0x02cc_5d05);
        assert_eq!(xxh32(b"a", 0), 0x550d_7456);
        assert_eq!(xxh32(b"abc", 0), 0x32d1_53ff);
        assert_eq!(
            xxh32(b"The quick brown fox jumps over the lazy dog", 0),
            0xe85e_a4de
        );
        assert_eq!(xxh32(b"", 42), 0xd5be_6eb8);
    }

    #[test]
    fn xxh32_stripe_boundaries_match_independent_reference() {
        // Generated by the upstream XXH32 v0.8.3 reference, not this decoder.
        let vectors = [
            (0, 0, 0x02cc_5d05),
            (0, 15, 0x57c0_1ece),
            (0, 16, 0xb728_37f4),
            (0, 17, 0x7c77_adc2),
            (0, 31, 0xef24_f709),
            (0, 32, 0x8307_41c1),
            (0, 33, 0xf1e6_a545),
            (0, 256, 0x5944_1253),
            (42, 15, 0x7ad5_ae4e),
            (42, 16, 0x2883_aa82),
            (42, 17, 0x4dd5_cea4),
            (42, 31, 0xf17f_c0e8),
            (42, 32, 0xf32f_487b),
            (42, 33, 0x0f86_588d),
            (42, 256, 0x4eb3_1697),
            (u32::MAX, 15, 0xb8e0_5d5a),
            (u32::MAX, 16, 0x19bb_218d),
            (u32::MAX, 17, 0xe6cb_4d35),
            (u32::MAX, 31, 0x7f42_9ea8),
            (u32::MAX, 32, 0xf64b_0c63),
            (u32::MAX, 33, 0x1684_b66d),
            (u32::MAX, 256, 0x3ee6_48a9),
        ];
        for (seed, length, expected) in vectors {
            for offset in 0..16 {
                let mut storage = vec![0; offset];
                storage.extend((0..length).map(|value| value as u8));
                assert_eq!(
                    xxh32(&storage[offset..], seed),
                    expected,
                    "seed={seed} length={length} offset={offset}"
                );
            }
        }
    }

    #[test]
    fn block_matches_preserve_period_and_history_boundaries() {
        let cases: &[(&[u8], &[u8], &[u8])] = &[
            (b"\x14A\x01\x00\x50BCDEF", b"", b"AAAAAAAAABCDEF"),
            (b"\x24AB\x02\x00\x50CDEFG", b"", b"ABABABABABCDEFG"),
            (b"\x04\x03\x00\x5012345", b"abc", b"abcabcab12345"),
            (b"\x04\x08\x00\x5012345", b"abcdefgh", b"abcdefgh12345"),
            (b"\x14d\x04\x00\x5012345", b"abc", b"dabcdabcd12345"),
            (
                b"\x1fd\x04\x00\x00\x5012345",
                b"abc",
                b"dabcdabcdabcdabcdabc12345",
            ),
            (
                b"\x84abcdefgh\x08\x00\x50IJKLM",
                b"",
                b"abcdefghabcdefghIJKLM",
            ),
            (
                b"\xf4\x01abcdefghijklmnop\x10\x00\x50QRSTU",
                b"",
                b"abcdefghijklmnopabcdefghQRSTU",
            ),
        ];
        for &(encoded, prefix, expected) in cases {
            let mut output = vec![0; expected.len()];
            assert_eq!(
                lz4_block_bounded(encoded, &mut output, prefix),
                Some(expected.len())
            );
            assert_eq!(output, expected);
        }
        for encoded in [
            b"\x14A\x00\x00\x50BCDEF".as_slice(),
            b"\x04\x01\x00\x5012345".as_slice(),
        ] {
            assert_eq!(lz4_block_bounded(encoded, &mut [0; 20], b""), None);
        }
        // A match cannot reach before linked history, exceed the destination,
        // or consume a truncated offset or length extension.
        assert_eq!(
            lz4_block_bounded(b"\x04\x04\x00\x5012345", &mut [0; 20], b"abc"),
            None
        );
        assert_eq!(
            lz4_block_bounded(b"\x14A\x01\x00\x50BCDEF", &mut [0; 13], b""),
            None
        );
        assert_eq!(lz4_block_bounded(b"\x10A\x01", &mut [0; 20], b""), None);
        assert_eq!(lz4_block_bounded(b"\x1fA\x01\x00", &mut [0; 30], b""), None);
    }

    #[test]
    fn linked_block_reads_maximum_offset_from_history() {
        let history: Vec<u8> = (0..65_535).map(|i| (i % 251) as u8).collect();
        let mut output = [0u8; 13];
        assert_eq!(
            lz4_block_bounded(b"\x04\xff\xff\x5012345", &mut output, &history),
            Some(13)
        );
        assert_eq!(&output[..8], &history[..8]);
        assert_eq!(&output[8..], b"12345");
        assert_eq!(
            lz4_block_bounded(b"\x04\xff\xff\x5012345", &mut output, &history[1..]),
            None
        );
    }

    #[test]
    fn block_decoder_accepts_overlap_and_linked_history() {
        // Three literals, an eight-byte overlapping match at distance three,
        // then the mandatory five final literals.
        let compressed = b"\x34abc\x03\x00\x50ABCDE";
        let mut output = [0u8; 16];
        assert_eq!(lz4_block_bounded(compressed, &mut output, b""), Some(16));
        assert_eq!(&output, b"abcabcabcabABCDE");

        // In a linked block the first match reaches two bytes into the prior
        // block's history, then the block finishes with eight literals so
        // the match start is exactly twelve bytes before the end.
        let linked = b"\x00\x02\x00\x80VWXYZ123";
        let mut linked_output = [0u8; 12];
        assert_eq!(
            lz4_block_bounded(linked, &mut linked_output, b"ab"),
            Some(12)
        );
        assert_eq!(&linked_output, b"ababVWXYZ123");
    }
}
