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

include!("deflate_parts/encoder_matcher.rs");
include!("deflate_parts/encoder_plan.rs");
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

include!("deflate_parts/deflater_setup.rs");
include!("deflate_parts/deflater_blocks.rs");
include!("deflate_parts/deflater_stream.rs");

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

include!("deflate_parts/decoder_table.rs");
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

include!("deflate_parts/inflater_core.rs");
include!("deflate_parts/inflater_headers.rs");
include!("deflate_parts/inflater_decode.rs");
include!("deflate_parts/inflater_finish.rs");
include!("deflate_parts/inflater_fast.rs");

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
    if container != Container::Gzip {
        // Allocation-light fast path: read the input in place and reserve
        // once, sized by the input rather than the (often loose) cap.
        let capacity = max_output.min(input.len().saturating_mul(3));
        let mut out = Vec::with_capacity(capacity);
        let mut sink = VecSink {
            vec: &mut out,
            limit: max_output,
        };
        decode_fast(container, input, dictionary, &mut sink)?;
        return Ok(out);
    }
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
    include!("deflate_parts/tests_helpers.rs");
    include!("deflate_parts/tests_blocks.rs");
    include!("deflate_parts/tests_dynamic.rs");
}
