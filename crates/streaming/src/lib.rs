// SPDX-License-Identifier: GPL-3.0-or-later
//! Bounded host-side decompression of an original Xenora synthetic asset format.
//!
//! The archive is a byte stream containing an eight-byte `XSTRM01\0` magic,
//! a little-endian `u32` chunk count, and that many consecutive chunks. Each
//! chunk starts with a codec byte (0 stored, 1 zlib, 2 raw DEFLATE, 3 raw LZ4
//! block), three reserved zero bytes, a little-endian decoded length (`u32`),
//! a little-endian encoded length (`u32`), and exactly that many encoded bytes.
//! Each chunk is independent. Framing is original to Xenora and unrelated to
//! authentic Xbox archive or DirectStorage ABI formats.
//!
//! RFC 1950 and RFC 1951 define the wrapped zlib and raw DEFLATE formats.
//! The LZ4 block format is documented at
//! <https://github.com/lz4/lz4/blob/dev/doc/lz4_Block_format.md>.
//! Preset zlib dictionaries are unsupported: the archive supplies no dictionary.
//! Raw DEFLATE and LZ4 have no inherent checksum.

#[cfg(not(all(target_arch = "aarch64", target_os = "macos")))]
compile_error!("Xenora streaming requires native ARM64 macOS");

mod decode;

pub mod asset_file;
pub mod dstorage;
pub mod gdeflate;
pub mod lz4frame;
pub mod queue;
pub mod signal;

#[cfg(feature = "metal-io")]
pub mod metal_io;

#[cfg(feature = "metal-staging")]
pub mod staging;

#[cfg(feature = "metal-codecs")]
pub mod gpu_decode;

use std::fmt;

const MAGIC: &[u8; 8] = b"XSTRM01\0";
const MAX_CHUNKS: usize = 1024;
const MAX_DECODED_CHUNK: usize = 1024 * 1024;
const MAX_ENCODED_CHUNK: usize = 2 * 1024 * 1024;
const MAX_DECODED_BYTES: usize = 64 * 1024 * 1024;
const MAX_ARCHIVE_BYTES: usize = 128 * 1024 * 1024;

/// Reason a framed archive or its chunk data could not be decoded.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DecodeError {
    InvalidHeader,
    Truncated,
    TrailingData,
    SizeLimit,
    InvalidChunkHeader { chunk: usize },
    InvalidChunkData { chunk: usize },
    Allocation,
}

impl fmt::Display for DecodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidHeader => f.write_str("invalid synthetic archive header"),
            Self::Truncated => f.write_str("truncated synthetic archive"),
            Self::TrailingData => f.write_str("trailing bytes in synthetic archive"),
            Self::SizeLimit => f.write_str("synthetic archive exceeds a size or count limit"),
            Self::InvalidChunkHeader { chunk } => write!(f, "invalid header for chunk {chunk}"),
            Self::InvalidChunkData { chunk } => write!(f, "invalid data for chunk {chunk}"),
            Self::Allocation => f.write_str("could not allocate bounded archive buffers"),
        }
    }
}

impl std::error::Error for DecodeError {}

#[derive(Clone, Copy)]
enum Codec {
    Stored,
    Zlib,
    Deflate,
    Lz4,
}

struct Chunk<'a> {
    codec: Codec,
    encoded: &'a [u8],
    decoded_len: usize,
}

fn take<'a>(input: &mut &'a [u8], len: usize) -> Result<&'a [u8], DecodeError> {
    let (head, tail) = input.split_at_checked(len).ok_or(DecodeError::Truncated)?;
    *input = tail;
    Ok(head)
}

fn take_u32(input: &mut &[u8]) -> Result<u32, DecodeError> {
    let bytes = take(input, 4)?;
    Ok(u32::from_le_bytes(bytes.try_into().expect("four bytes")))
}

fn parse_chunk<'a>(input: &mut &'a [u8], index: usize) -> Result<Chunk<'a>, DecodeError> {
    let tag = take(input, 4)?;
    let codec = match tag {
        [0, 0, 0, 0] => Codec::Stored,
        [1, 0, 0, 0] => Codec::Zlib,
        [2, 0, 0, 0] => Codec::Deflate,
        [3, 0, 0, 0] => Codec::Lz4,
        _ => return Err(DecodeError::InvalidChunkHeader { chunk: index }),
    };
    let decoded_len = take_u32(input)? as usize;
    let encoded_len = take_u32(input)? as usize;
    if !(1..=MAX_DECODED_CHUNK).contains(&decoded_len)
        || !(1..=MAX_ENCODED_CHUNK).contains(&encoded_len)
    {
        return Err(DecodeError::SizeLimit);
    }
    let encoded = take(input, encoded_len)?;
    Ok(Chunk {
        codec,
        encoded,
        decoded_len,
    })
}

struct Archive<'a> {
    chunks: Vec<Chunk<'a>>,
    decoded_len: usize,
}

fn parse_archive(mut input: &[u8]) -> Result<Archive<'_>, DecodeError> {
    if input.len() > MAX_ARCHIVE_BYTES {
        return Err(DecodeError::SizeLimit);
    }
    if take(&mut input, MAGIC.len())? != MAGIC {
        return Err(DecodeError::InvalidHeader);
    }
    let count = take_u32(&mut input)? as usize;
    if !(1..=MAX_CHUNKS).contains(&count) {
        return Err(DecodeError::SizeLimit);
    }

    let mut chunks = Vec::new();
    chunks
        .try_reserve_exact(count)
        .map_err(|_| DecodeError::Allocation)?;
    let mut total = 0usize;
    for index in 0..count {
        let chunk = parse_chunk(&mut input, index)?;
        total = total
            .checked_add(chunk.decoded_len)
            .ok_or(DecodeError::SizeLimit)?;
        if total > MAX_DECODED_BYTES {
            return Err(DecodeError::SizeLimit);
        }
        chunks.push(chunk);
    }
    if !input.is_empty() {
        return Err(DecodeError::TrailingData);
    }

    Ok(Archive {
        chunks,
        decoded_len: total,
    })
}

fn zeroed_bytes(len: usize) -> Result<Vec<u8>, DecodeError> {
    let mut bytes = Vec::new();
    bytes
        .try_reserve_exact(len)
        .map_err(|_| DecodeError::Allocation)?;
    bytes.resize(len, 0);
    Ok(bytes)
}

impl Archive<'_> {
    // Both callers own their output exclusively and discard it on failure. A
    // contiguous trailing byte is used as an inflation overflow guard whenever
    // possible. Exact-sized destinations need at most one chunk of scratch,
    // for a final DEFLATE chunk with no trailing byte.
    fn decode_into(self, output: &mut [u8]) -> Result<(), DecodeError> {
        debug_assert!(output.len() == self.decoded_len || output.len() == self.decoded_len + 1);
        let mut start = 0usize;
        for (index, chunk) in self.chunks.into_iter().enumerate() {
            let end = start + chunk.decoded_len;
            let valid = match chunk.codec {
                Codec::Stored => {
                    if chunk.encoded.len() != chunk.decoded_len {
                        false
                    } else {
                        output[start..end].copy_from_slice(chunk.encoded);
                        true
                    }
                }
                Codec::Zlib | Codec::Deflate => {
                    let wrapped = matches!(chunk.codec, Codec::Zlib);
                    if let Some(destination) = output.get_mut(start..=end) {
                        decode::inflate(chunk.encoded, destination, wrapped)
                    } else {
                        let mut scratch = zeroed_bytes(chunk.decoded_len + 1)?;
                        let valid = decode::inflate(chunk.encoded, &mut scratch, wrapped);
                        if valid {
                            output[start..end].copy_from_slice(&scratch[..chunk.decoded_len]);
                        }
                        valid
                    }
                }
                Codec::Lz4 => decode::lz4(chunk.encoded, &mut output[start..end]),
            };
            if !valid {
                return Err(DecodeError::InvalidChunkData { chunk: index });
            }
            start = end;
        }
        Ok(())
    }
}

/// Decode a complete synthetic archive into its concatenated payload.
///
/// Framing, chunk count and aggregate decoded size are checked before any
/// payload decoding or decoded-data allocation. Each codec must consume its
/// entire chunk and produce exactly the declared length. A failed archive
/// returns an error and discards any partially decoded output.
pub fn decode_archive(input: &[u8]) -> Result<Vec<u8>, DecodeError> {
    let archive = parse_archive(input)?;
    let total = archive.decoded_len;
    // One extra byte allows zlib to finish after producing exactly the expected
    // size, and exposes attempts to produce even one byte too many.
    let mut output = zeroed_bytes(total + 1)?;
    archive.decode_into(&mut output)?;
    output.truncate(total);
    Ok(output)
}
