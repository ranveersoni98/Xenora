// SPDX-License-Identifier: GPL-3.0-or-later
//! Bounded pure-Rust Microsoft compression primitives used by Xenora's
//! synthetic `cabinet.dll` implementation.
//!
//! The codec implementations are independent code written from public
//! Microsoft documentation. No host compression library is used.

#![forbid(unsafe_code)]

pub mod cab;
pub mod crc32;
pub mod deflate;
mod length_limited;
pub mod lz4;
pub mod lzms;
pub mod lzx;
mod match_compare;
mod memory;
pub mod mszip;
pub mod xpress;
pub mod xpress_huff;
pub mod zstd;

/// Compression API algorithm numbers documented in `compressapi.h`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Algorithm {
    Mszip,
    Xpress,
    XpressHuff,
    Lzms,
}

impl Algorithm {
    pub fn from_raw(raw: u32) -> Option<Self> {
        match raw {
            2 => Some(Self::Mszip),
            3 => Some(Self::Xpress),
            4 => Some(Self::XpressHuff),
            5 => Some(Self::Lzms),
            _ => None,
        }
    }

    pub fn raw(self) -> u32 {
        match self {
            Self::Mszip => 2,
            Self::Xpress => 3,
            Self::XpressHuff => 4,
            Self::Lzms => 5,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CompressError {
    Truncated,
    Corrupt,
    OutputTooLarge,
    InputTooLarge,
    Unsupported,
    CrcMismatch,
}

pub type Result<T> = std::result::Result<T, CompressError>;

pub(crate) fn copy_lz_match(output: &mut [u8], position: usize, offset: usize, length: usize) {
    for index in position..position + length {
        output[index] = output[index - offset];
    }
}

/// Compression API buffer-mode header. The first four bytes are the observed
/// public container magic; byte six is a checksum of the remaining fixed
/// header bytes, byte seven is the algorithm and byte eight is the final
/// uncompressed size. The remaining fields are zero in Xenora's bounded model.
pub const BUFFER_MAGIC: [u8; 4] = [0x0a, 0x51, 0xe5, 0xc0];
pub const BUFFER_HEADER_SIZE: usize = 24;
pub const MAX_INPUT: usize = 64 * 1024 * 1024;
pub const MAX_OUTPUT: usize = 64 * 1024 * 1024;

fn read_u16le(input: &[u8], offset: usize) -> Result<u16> {
    let bytes = input
        .get(offset..offset + 2)
        .ok_or(CompressError::Truncated)?;
    Ok(u16::from_le_bytes(bytes.try_into().unwrap()))
}

fn read_u32le(input: &[u8], offset: usize) -> Result<u32> {
    let bytes = input
        .get(offset..offset + 4)
        .ok_or(CompressError::Truncated)?;
    Ok(u32::from_le_bytes(bytes.try_into().unwrap()))
}

fn write_u32le(out: &mut Vec<u8>, value: u32) {
    out.extend_from_slice(&value.to_le_bytes());
}

/// Encode one buffer-mode payload. Xenora emits one final stored chunk when
/// the algorithm has no smaller representation yet. This is valid container
/// data even when it does not improve the ratio.
pub fn compress_buffer(algorithm: Algorithm, input: &[u8]) -> Result<Vec<u8>> {
    if input.len() > MAX_INPUT || u32::try_from(input.len()).is_err() {
        return Err(CompressError::InputTooLarge);
    }
    let raw = match algorithm {
        Algorithm::Mszip => mszip::compress(input)?,
        Algorithm::Xpress => xpress::compress(input)?,
        Algorithm::XpressHuff => xpress_huff::compress(input)?,
        Algorithm::Lzms => lzms::compress(input)?,
    };
    let mut header = Vec::with_capacity(BUFFER_HEADER_SIZE);
    header.extend_from_slice(&BUFFER_MAGIC);
    header.extend_from_slice(&(BUFFER_HEADER_SIZE as u16).to_le_bytes());
    header.push(0); // checksum patched below
    header.push(algorithm.raw() as u8);
    header.extend_from_slice(&(input.len() as u32).to_le_bytes());
    header.extend_from_slice(&0u32.to_le_bytes());
    header.extend_from_slice(&(input.len() as u32).to_le_bytes());
    header.extend_from_slice(&0u32.to_le_bytes());
    let mut crc = crc32::crc32(&header[..6]);
    crc = crc32::crc32_update(crc, &header[7..]);
    header[6] = (crc & 0xff) as u8;

    let mut out = header;
    // A compressed chunk is emitted only when it is smaller than its source.
    // Otherwise the chunk is stored verbatim; the decoder recognizes that
    // documented final-chunk representation from its size. Do not append both:
    // a compressed block already accounts for the whole uncompressed payload.
    if raw.len() < input.len() && u32::try_from(raw.len()).is_ok() {
        write_u32le(&mut out, raw.len() as u32);
        out.extend_from_slice(&raw);
    } else {
        write_u32le(&mut out, input.len() as u32);
        out.extend_from_slice(input);
    }
    Ok(out)
}

/// Validate the fixed buffer-mode header and return the advertised final
/// uncompressed size without requiring an output allocation.
pub fn buffer_uncompressed_size(algorithm: Algorithm, input: &[u8]) -> Result<usize> {
    if input.len() < BUFFER_HEADER_SIZE || input[..4] != BUFFER_MAGIC {
        return Err(CompressError::Corrupt);
    }
    if read_u16le(input, 4)? as usize != BUFFER_HEADER_SIZE {
        return Err(CompressError::Corrupt);
    }
    let mut crc = crc32::crc32(&input[..6]);
    crc = crc32::crc32_update(crc, &input[7..BUFFER_HEADER_SIZE]);
    if input[6] != (crc & 0xff) as u8 || input[7] != algorithm.raw() as u8 {
        return Err(CompressError::Corrupt);
    }
    let size = read_u32le(input, 8)? as usize;
    if size > MAX_OUTPUT {
        return Err(CompressError::OutputTooLarge);
    }
    Ok(size)
}

/// Decode a Compression API buffer-mode payload produced in the documented
/// public container form. A final chunk whose compressed size plus the bytes
/// already decoded equals the advertised final size is stored verbatim, as in
/// the public format description used by downstream tooling.
pub fn decompress_buffer(algorithm: Algorithm, input: &[u8], max_output: usize) -> Result<Vec<u8>> {
    if input.len() < BUFFER_HEADER_SIZE || input[..4] != BUFFER_MAGIC {
        return Err(CompressError::Corrupt);
    }
    if read_u16le(input, 4)? as usize != BUFFER_HEADER_SIZE {
        return Err(CompressError::Corrupt);
    }
    let mut crc = crc32::crc32(&input[..6]);
    crc = crc32::crc32_update(crc, &input[7..BUFFER_HEADER_SIZE]);
    if input[6] != (crc & 0xff) as u8 || input[7] != algorithm.raw() as u8 {
        return Err(CompressError::Corrupt);
    }
    let final_size = read_u32le(input, 8)? as usize;
    let chunk_size = read_u32le(input, 16)? as usize;
    if final_size > max_output || final_size > MAX_OUTPUT || chunk_size > final_size {
        return Err(CompressError::OutputTooLarge);
    }
    let mut pos = BUFFER_HEADER_SIZE;
    let mut out = Vec::with_capacity(final_size.min(max_output));
    while out.len() < final_size {
        let size = read_u32le(input, pos)? as usize;
        pos = pos.checked_add(4).ok_or(CompressError::Corrupt)?;
        let data = input
            .get(pos..pos.checked_add(size).ok_or(CompressError::Corrupt)?)
            .ok_or(CompressError::Truncated)?;
        pos = pos.checked_add(size).ok_or(CompressError::Corrupt)?;
        let remaining = final_size - out.len();
        if size == remaining {
            out.extend_from_slice(data);
            break;
        }
        let target = remaining.min(chunk_size);
        match algorithm {
            Algorithm::Mszip => {
                let decoded = mszip::decompress(data, target, &out)?;
                if decoded.len() != target {
                    return Err(CompressError::Corrupt);
                }
                out.extend_from_slice(&decoded);
            }
            Algorithm::Xpress => {
                let decoded = xpress::decompress(data, target)?;
                if decoded.len() != target {
                    return Err(CompressError::Corrupt);
                }
                out.extend_from_slice(&decoded);
            }
            Algorithm::XpressHuff => {
                let decoded = xpress_huff::decompress(data, target)?;
                if decoded.len() != target {
                    return Err(CompressError::Corrupt);
                }
                out.extend_from_slice(&decoded);
            }
            Algorithm::Lzms => {
                // The bounded LZMS decoder writes into a caller slice, so the
                // chunk is decoded directly into the reserved region of `out`
                // instead of a fresh Vec that is then copied. Exact-size input
                // is the documented stored representation (as in
                // `lzms::decompress`). A failed decode rolls the region back.
                if data.len() == target {
                    out.extend_from_slice(data);
                    continue;
                }
                let start = out.len();
                out.resize(start + target, 0);
                if lzms::decompress_lzms(data, &mut out[start..]).is_err() {
                    out.truncate(start);
                    return Err(CompressError::Corrupt);
                }
            }
        }
    }
    if out.len() != final_size {
        return Err(CompressError::Corrupt);
    }
    Ok(out)
}

/// Raw/block-mode compression. Valid unexpanded representations are emitted
/// when no benefit is available; the format-specific modules document them.
pub fn compress_raw(algorithm: Algorithm, input: &[u8]) -> Result<Vec<u8>> {
    match algorithm {
        Algorithm::Mszip => mszip::compress(input),
        Algorithm::Xpress => xpress::compress(input),
        Algorithm::XpressHuff => xpress_huff::compress(input),
        Algorithm::Lzms => lzms::compress(input),
    }
}

pub fn decompress_raw(
    algorithm: Algorithm,
    input: &[u8],
    expected: usize,
    dictionary: &[u8],
) -> Result<Vec<u8>> {
    if expected > MAX_OUTPUT {
        return Err(CompressError::OutputTooLarge);
    }
    // Compression API block mode permits a stored, unexpanded block when its
    // compressed size is exactly the original size. This fast path is also the
    // representation emitted for LZMS by the bounded compressor below.
    if input.len() == expected {
        return Ok(input.to_vec());
    }
    match algorithm {
        Algorithm::Mszip => mszip::decompress(input, expected, dictionary),
        Algorithm::Xpress => xpress::decompress(input, expected),
        Algorithm::XpressHuff => xpress_huff::decompress(input, expected),
        Algorithm::Lzms => lzms::decompress(input, expected),
    }
}
