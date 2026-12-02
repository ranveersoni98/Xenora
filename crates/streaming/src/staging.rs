// SPDX-License-Identifier: GPL-3.0-or-later

//! CPU archive decoding into the existing native Metal unified-memory buffer.
//!
//! The entire archive framing and decoded size are validated before a private
//! buffer is allocated. The buffer is returned only after successful decoding.
//! All chunks except a final zlib/DEFLATE chunk can decode directly into the
//! buffer; the final compressed chunk uses at most one chunk of bounded scratch
//! to check exact output without writing into the buffer's page padding.

use std::fmt;

use xenora_metal::{MetalError, NativeCompute, UmaSharedBuffer};

use crate::{DecodeError, parse_archive};

/// An archive validation/decoding failure or a native UMA allocation failure.
#[derive(Debug)]
pub enum StagingError {
    Archive(DecodeError),
    Metal(MetalError),
}

impl fmt::Display for StagingError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Archive(error) => error.fmt(f),
            Self::Metal(error) => error.fmt(f),
        }
    }
}

impl std::error::Error for StagingError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Archive(error) => Some(error),
            Self::Metal(error) => Some(error),
        }
    }
}

/// Decode an original synthetic archive directly into a private, exactly sized
/// logical UMA buffer. The native backend rounds its allocation to page size.
///
/// Any validation, allocation or decompression failure drops the private buffer.
/// A successful result can be used directly by native Metal commands through
/// `NativeCompute`; there is no full decoded host vector or upload copy.
/// Decompression itself runs on the CPU.
pub fn decode_archive_to_uma(
    compute: &NativeCompute,
    input: &[u8],
) -> Result<UmaSharedBuffer, StagingError> {
    let archive = parse_archive(input).map_err(StagingError::Archive)?;
    let mut buffer = compute
        .allocate_uma_buffer(archive.decoded_len)
        .map_err(StagingError::Metal)?;
    archive
        .decode_into(buffer.as_bytes_mut())
        .map_err(StagingError::Archive)?;
    Ok(buffer)
}
