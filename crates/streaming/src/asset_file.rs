// SPDX-License-Identifier: GPL-3.0-or-later

//! Bounded positioned reads from an explicitly opened host asset file.
//!
//! The caller selects and opens the file. This module never resolves a host
//! path, accepts a non-regular file, or exposes the owned handle for mutation.

use std::fmt;
use std::fs::File;
use std::io::ErrorKind;
use std::os::unix::fs::FileExt;

/// Maximum number of bytes returned by one asset read.
pub const MAX_ASSET_READ_BYTES: usize = 128 * 1024 * 1024;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AssetReadError {
    Io(ErrorKind),
    NotRegular,
    Range,
    SizeLimit,
    Allocation,
}

impl fmt::Display for AssetReadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(kind) => write!(f, "asset file I/O error: {kind}"),
            Self::NotRegular => f.write_str("asset handle does not refer to a regular file"),
            Self::Range => f.write_str("asset read outside the captured file length"),
            Self::SizeLimit => f.write_str("asset read exceeds the byte limit"),
            Self::Allocation => f.write_str("could not allocate the bounded asset buffer"),
        }
    }
}

impl std::error::Error for AssetReadError {}

/// An owned regular file and its length when admitted.
///
/// Positioned reads leave the underlying seek position untouched and may be
/// performed concurrently. File growth does not extend the admitted length.
/// Contents are live file bytes, so the caller must arrange for immutability
/// when it needs a consistent snapshot. A short read, including a range lost
/// to concurrent truncation, returns an I/O error without a partial buffer.
pub struct AssetFile {
    file: File,
    length: u64,
}

impl AssetFile {
    pub fn from_file(file: File) -> Result<Self, AssetReadError> {
        let metadata = file
            .metadata()
            .map_err(|error| AssetReadError::Io(error.kind()))?;
        if !metadata.is_file() {
            return Err(AssetReadError::NotRegular);
        }
        Ok(Self {
            file,
            length: metadata.len(),
        })
    }

    pub const fn len(&self) -> u64 {
        self.length
    }

    pub const fn is_empty(&self) -> bool {
        self.length == 0
    }

    /// Check the range and allocation budget against the admitted length.
    pub fn validate_range(&self, offset: u64, len: usize) -> Result<(), AssetReadError> {
        if len > MAX_ASSET_READ_BYTES {
            return Err(AssetReadError::SizeLimit);
        }
        let length = u64::try_from(len).map_err(|_| AssetReadError::Range)?;
        if offset
            .checked_add(length)
            .is_none_or(|end| end > self.length)
        {
            return Err(AssetReadError::Range);
        }
        Ok(())
    }

    /// Read the exact requested bytes without altering the file's seek position.
    pub fn read_range(&self, offset: u64, len: usize) -> Result<Vec<u8>, AssetReadError> {
        self.validate_range(offset, len)?;
        let mut bytes = Vec::new();
        bytes
            .try_reserve_exact(len)
            .map_err(|_| AssetReadError::Allocation)?;
        bytes.resize(len, 0);
        self.file
            .read_exact_at(&mut bytes, offset)
            .map_err(|error| AssetReadError::Io(error.kind()))?;
        Ok(bytes)
    }
}
