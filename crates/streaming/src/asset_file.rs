// SPDX-License-Identifier: GPL-3.0-or-later

//! Bounded positioned reads from an explicitly opened host asset file.
//!
//! The caller selects and opens the file. This module never resolves a host
//! path, accepts a non-regular file, or exposes the owned handle for mutation.

use std::fmt;
use std::fs::File;
use std::io::ErrorKind;
use std::os::unix::fs::FileExt;
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
use std::os::unix::io::AsRawFd;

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

    /// Advise the kernel that the range will be read soon (macOS
    /// `F_RDADVISE`); a pure hint with no data copy and no effect on the
    /// seek position or on any later [`Self::read_range`] result. Errors
    /// are ignored, so callers may advise speculatively when a range is
    /// queued/submitted and let the `pread` path stay byte-identical.
    /// No `mmap` is involved, so the truncation/SIGBUS behaviour of
    /// [`Self::read_range`] is unchanged.
    ///
    /// The range is clamped to the admitted length. `ra_count` is a C
    /// `int`, so the range is issued in windows of at most 1 GiB.
    pub fn advise_range(&self, offset: u64, len: u64) {
        advise_file_range(&self.file, self.length, offset, len);
    }

    /// Read the exact requested bytes without altering the file's seek position.
    pub fn read_range(&self, offset: u64, len: usize) -> Result<Vec<u8>, AssetReadError> {
        let mut bytes = Vec::new();
        self.read_range_into(offset, len, &mut bytes)?;
        Ok(bytes)
    }

    /// Read the exact requested bytes into `buffer`, reusing its allocation.
    ///
    /// The buffer grows (and is zero-filled only for the new bytes) on first
    /// use or when a larger request arrives. A warm buffer holding at least
    /// `len` initialized bytes is overwritten in place by the positioned read,
    /// so steady-state reads pay neither an allocation nor a memset. Returns
    /// the `len`-byte prefix the read filled.
    pub fn read_range_into<'a>(
        &self,
        offset: u64,
        len: usize,
        buffer: &'a mut Vec<u8>,
    ) -> Result<&'a [u8], AssetReadError> {
        self.validate_range(offset, len)?;
        if buffer.len() < len {
            buffer
                .try_reserve_exact(len - buffer.len())
                .map_err(|_| AssetReadError::Allocation)?;
            buffer.resize(len, 0);
        }
        let bytes = &mut buffer[..len];
        self.file
            .read_exact_at(bytes, offset)
            .map_err(|error| AssetReadError::Io(error.kind()))?;
        Ok(bytes)
    }
}

/// Largest `ra_count` in one advisory window: 1 GiB, within C `int`.
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
const ADVISE_WINDOW_BYTES: u64 = 1 << 30;

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
const F_RDADVISE: std::ffi::c_int = 44;

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
#[repr(C)]
struct Radvisory {
    ra_offset: i64,
    ra_count: i32,
}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
const _: () = assert!(std::mem::size_of::<Radvisory>() == 16);

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
unsafe extern "C" {
    fn fcntl(fd: std::ffi::c_int, cmd: std::ffi::c_int, ...) -> std::ffi::c_int;
}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
fn advise_file_range(file: &File, length: u64, offset: u64, len: u64) {
    if len == 0 || offset >= length {
        return;
    }
    let end = offset.saturating_add(len).min(length);
    let mut current = offset;
    while current < end {
        let Ok(ra_offset) = i64::try_from(current) else {
            return;
        };
        let window = (end - current).min(ADVISE_WINDOW_BYTES);
        let Ok(ra_count) = i32::try_from(window) else {
            return;
        };
        let advisory = Radvisory {
            ra_offset,
            ra_count,
        };
        // SAFETY: the descriptor is borrowed from the live `File` for the
        // call, and `advisory` outlives it. The result is deliberately
        // ignored: `F_RDADVISE` is purely advisory, so a failure changes
        // nothing and later windows are still attempted.
        let _ = unsafe { fcntl(file.as_raw_fd(), F_RDADVISE, &advisory as *const Radvisory) };
        current += window;
    }
}

#[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
fn advise_file_range(_file: &File, _length: u64, _offset: u64, _len: u64) {}
