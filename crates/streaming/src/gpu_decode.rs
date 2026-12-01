// SPDX-License-Identifier: GPL-3.0-or-later

//! Independent per-chunk Metal compute decoding of the synthetic archive.
//!
//! Framing is parsed on the host. An invocation decodes each compressed chunk
//! directly into a disjoint, word-aligned range of a private shared GPU buffer.
//! The host validates all status words before copying the exact logical payload
//! in archive order. No CPU decompression fallback is used.

use std::fmt;

use xenora_metal::{MetalError, NativeCompute};

use crate::{Codec, DecodeError, parse_archive, zeroed_bytes};

/// Maximum encoded archive length accepted by the compute path, including framing.
pub const MAX_GPU_ARCHIVE_BYTES: usize = 16 * 1024 * 1024;
/// Maximum logical decoded archive length accepted by the compute path.
pub const MAX_GPU_DECODED_BYTES: usize = 16 * 1024 * 1024;
/// Maximum independently decoded chunk in a compute invocation.
pub const MAX_GPU_DECODED_CHUNK: usize = 256 * 1024;
/// Maximum encoded chunk supplied to one compute invocation.
pub const MAX_GPU_ENCODED_CHUNK: usize = 512 * 1024;
/// Maximum DEFLATE blocks in a single compute chunk, including empty blocks.
pub const MAX_GPU_DEFLATE_BLOCKS: usize = 4096;

const DESCRIPTOR_WORDS: usize = 5;
const WORD_BYTES: usize = std::mem::size_of::<u32>();
const KERNEL: &str = concat!(
    include_str!("gpu_common.metal"),
    "\n",
    include_str!("gpu_lz4.metal"),
    "\n",
    include_str!("gpu_deflate.metal"),
    "\n",
    include_str!("gpu_kernel.metal"),
);

#[derive(Debug)]
pub enum GpuDecodeError {
    Archive(DecodeError),
    Metal(MetalError),
    InvalidStatus { chunk: usize, status: u32 },
}

impl fmt::Display for GpuDecodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Archive(error) => error.fmt(f),
            Self::Metal(error) => error.fmt(f),
            Self::InvalidStatus { chunk, status } => {
                write!(
                    f,
                    "unexpected Metal codec status {status} for chunk {chunk}"
                )
            }
        }
    }
}

impl std::error::Error for GpuDecodeError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Archive(error) => Some(error),
            Self::Metal(error) => Some(error),
            Self::InvalidStatus { .. } => None,
        }
    }
}

/// Decode a bounded synthetic archive by executing the chunk codecs on Metal.
///
/// The original archive's framing, count and size limits apply, with smaller
/// per-invocation input/output and DEFLATE block-count limits for the compute
/// implementation. The distance alphabet and length-258 compatibility follow
/// the macOS system zlib decoder. No
/// decoded bytes are returned if a chunk is invalid or Metal fails. The
/// returned vector contains the CPU-visible readback of GPU-produced bytes.
pub fn decode_archive_on_gpu(
    compute: &NativeCompute,
    input: &[u8],
) -> Result<Vec<u8>, GpuDecodeError> {
    if input.len() > MAX_GPU_ARCHIVE_BYTES {
        return Err(GpuDecodeError::Archive(DecodeError::SizeLimit));
    }
    let archive = parse_archive(input).map_err(GpuDecodeError::Archive)?;
    if archive.decoded_len > MAX_GPU_DECODED_BYTES
        || archive.chunks.iter().any(|chunk| {
            chunk.decoded_len > MAX_GPU_DECODED_CHUNK || chunk.encoded.len() > MAX_GPU_ENCODED_CHUNK
        })
    {
        return Err(GpuDecodeError::Archive(DecodeError::SizeLimit));
    }

    // The validated archive has <=1024 chunks, <=16 MiB encoded input and <=16
    // MiB logical output. Descriptor/status overhead and at most 3 padding
    // bytes per chunk fit within the native UMA allocation's 64 MiB limit.
    let count = archive.chunks.len();
    let descriptor_bytes = count * DESCRIPTOR_WORDS * WORD_BYTES;
    let encoded_bytes: usize = archive.chunks.iter().map(|chunk| chunk.encoded.len()).sum();
    let output_words = count
        + archive
            .chunks
            .iter()
            .map(|chunk| chunk.decoded_len.div_ceil(WORD_BYTES))
            .sum::<usize>();
    let mut packed_input = compute
        .allocate_uma_buffer((descriptor_bytes + encoded_bytes).next_multiple_of(WORD_BYTES))
        .map_err(GpuDecodeError::Metal)?;
    let mut packed_output = compute
        .allocate_uma_buffer(output_words * WORD_BYTES)
        .map_err(GpuDecodeError::Metal)?;

    let mut input_offset = descriptor_bytes;
    let mut output_offset = count;
    for (index, chunk) in archive.chunks.iter().enumerate() {
        let codec = match chunk.codec {
            Codec::Stored => 0,
            Codec::Zlib => 1,
            Codec::Deflate => 2,
            Codec::Lz4 => 3,
        };
        // These sizes/offsets are bounded above by the two allocations, both
        // well below u32::MAX on the native ARM64 host.
        let descriptor = [
            codec,
            input_offset as u32,
            chunk.encoded.len() as u32,
            output_offset as u32,
            chunk.decoded_len as u32,
        ];
        let input_bytes = packed_input.as_bytes_mut();
        let descriptor_offset = index * DESCRIPTOR_WORDS * WORD_BYTES;
        for (word, value) in descriptor.into_iter().enumerate() {
            let offset = descriptor_offset + word * WORD_BYTES;
            input_bytes[offset..offset + WORD_BYTES].copy_from_slice(&value.to_le_bytes());
        }
        input_bytes[input_offset..input_offset + chunk.encoded.len()]
            .copy_from_slice(chunk.encoded);
        input_offset += chunk.encoded.len();
        output_offset += chunk.decoded_len.div_ceil(WORD_BYTES);
    }

    compute
        .dispatch_uma_words(
            KERNEL,
            "decode_archive_chunks",
            &packed_input,
            &mut packed_output,
            count,
        )
        .map_err(GpuDecodeError::Metal)?;

    let words = packed_output
        .as_u32_slice()
        .map_err(GpuDecodeError::Metal)?;
    for (chunk, &status) in words[..count].iter().enumerate() {
        match status {
            1 => {}
            2 => {
                return Err(GpuDecodeError::Archive(DecodeError::InvalidChunkData {
                    chunk,
                }));
            }
            _ => return Err(GpuDecodeError::InvalidStatus { chunk, status }),
        }
    }

    let mut result = zeroed_bytes(archive.decoded_len).map_err(GpuDecodeError::Archive)?;
    let mut logical_offset = 0;
    let mut output_offset = count * WORD_BYTES;
    for chunk in archive.chunks {
        let end = logical_offset + chunk.decoded_len;
        result[logical_offset..end].copy_from_slice(
            &packed_output.as_bytes()[output_offset..output_offset + chunk.decoded_len],
        );
        logical_offset = end;
        output_offset += chunk.decoded_len.next_multiple_of(WORD_BYTES);
    }
    Ok(result)
}
