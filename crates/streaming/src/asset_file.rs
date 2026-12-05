// SPDX-License-Identifier: GPL-3.0-or-later

//! Bounded positioned reads from an explicitly opened host asset file.
//!
//! The caller selects and opens the file. This module never resolves a host
//! path, accepts a non-regular file, or exposes the owned handle for mutation.

use std::fmt;
use std::fs::File;
use std::io::ErrorKind;
use std::os::unix::fs::FileExt;
use std::sync::Arc;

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

enum AssetSource {
    Host(File),
    /// An immutable snapshot supplied by a caller that already owns the
    /// bytes, such as the synthetic guest virtual drive. It never names or
    /// resolves a host path.
    Memory(Arc<[u8]>),
}

/// An owned regular file or immutable byte snapshot and its admitted length.
///
/// Positioned reads leave the underlying seek position untouched and may be
/// performed concurrently. File growth does not extend the admitted length.
/// Host-file contents are live file bytes, so the caller must arrange for
/// immutability when it needs a consistent snapshot. A short host read,
/// including a range lost to concurrent truncation, returns an I/O error
/// without a partial buffer. A memory snapshot is immutable for the lifetime
/// of this value.
pub struct AssetFile {
    source: AssetSource,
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
            source: AssetSource::Host(file),
            length: metadata.len(),
        })
    }

    /// Admit an immutable snapshot without touching the host filesystem.
    /// The same 128 MiB read bound applies to every range and to the snapshot
    /// itself, so a caller cannot present more bytes than one read may return.
    pub fn from_bytes(bytes: Arc<[u8]>) -> Result<Self, AssetReadError> {
        if bytes.len() > MAX_ASSET_READ_BYTES {
            return Err(AssetReadError::SizeLimit);
        }
        let length = u64::try_from(bytes.len()).map_err(|_| AssetReadError::Range)?;
        Ok(Self {
            source: AssetSource::Memory(bytes),
            length,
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
        match &self.source {
            AssetSource::Host(file) => {
                bytes.resize(len, 0);
                file.read_exact_at(&mut bytes, offset)
                    .map_err(|error| AssetReadError::Io(error.kind()))?;
            }
            AssetSource::Memory(source) => {
                let start = usize::try_from(offset).map_err(|_| AssetReadError::Range)?;
                let end = start.checked_add(len).ok_or(AssetReadError::Range)?;
                let slice = source.get(start..end).ok_or(AssetReadError::Range)?;
                bytes.extend_from_slice(slice);
            }
        }
        Ok(bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn memory_snapshot_serves_positioned_reads() {
        let file = AssetFile::from_bytes(Arc::from(&b"abcdefgh"[..])).unwrap();
        assert_eq!(file.len(), 8);
        assert!(!file.is_empty());
        assert_eq!(file.read_range(0, 8).unwrap(), b"abcdefgh");
        assert_eq!(file.read_range(2, 4).unwrap(), b"cdef");
        assert_eq!(file.read_range(8, 0).unwrap(), b"");
        assert_eq!(file.read_range(7, 2), Err(AssetReadError::Range));
        assert_eq!(file.read_range(9, 0), Err(AssetReadError::Range));
    }

    #[test]
    fn empty_memory_snapshot_is_bounded() {
        let file = AssetFile::from_bytes(Arc::from(&b""[..])).unwrap();
        assert!(file.is_empty());
        assert_eq!(file.read_range(0, 0).unwrap(), b"");
        assert_eq!(file.read_range(0, 1), Err(AssetReadError::Range));
    }

    #[test]
    fn oversized_memory_snapshot_is_refused() {
        let bytes: Arc<[u8]> = vec![0u8; MAX_ASSET_READ_BYTES + 1].into();
        assert_eq!(
            AssetFile::from_bytes(bytes).err(),
            Some(AssetReadError::SizeLimit)
        );
    }
}
