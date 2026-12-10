// SPDX-License-Identifier: GPL-3.0-or-later

//! Bounded synthetic C: drive with no host filesystem mapping.

use super::crt_files::{EEXIST, ENOENT, ENOSPC};
use super::iocp::FileCompletion;
use super::{
    ERROR_ACCESS_DENIED, ERROR_INVALID_HANDLE, ERROR_INVALID_PARAMETER, ERROR_LOCK_VIOLATION,
    ERROR_NOACCESS, ERROR_NOT_ENOUGH_MEMORY, ERROR_NOT_LOCKED, ERROR_NOT_SUPPORTED, GuestObject,
    KERNEL32, ServicesState,
};
use crate::cpu::ExitReason;
use crate::imports::{ImportRegistry, ServiceStatus};
use crate::memory::{GuestMemory, MemoryError, SPARSE_PAGE_SIZE, SparsePageStorage};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

const FILE_API: &str = "api-ms-win-core-file-l1-1-0.dll";
const INVALID_HANDLE: u64 = u64::MAX;
const READ: u32 = 0x8000_0000;
const WRITE: u32 = 0x4000_0000;
/// FILE_WRITE_ATTRIBUTES, the one granular right the simplified access
/// model accepts beside the generic pair: opening with it writes times and
/// nothing else, as Windows orders the rights.
const WRITE_ATTRIBUTES: u32 = 0x100;
const FILE_NOT_FOUND: u32 = 2;
const PATH_NOT_FOUND: u32 = 3;
const DIRECTORY_NOT_EMPTY: u32 = 145;
const FILE_EXISTS: u32 = 80;
const ALREADY_EXISTS: u32 = 183;
const INVALID_NAME: u32 = 123;
const NEGATIVE_SEEK: u32 = 131;
const SHARING_VIOLATION: u32 = 32;
const DISK_FULL: u32 = 112;
const MAX_FILES: usize = 256;
const MAX_DIRECTORIES: usize = 256;
const MAX_BYTES: usize = 16 * 1024 * 1024;
const MAX_LOGICAL_FILE_SIZE: u64 = i64::MAX as u64;
const MAX_TRANSFER: usize = 1024 * 1024;
/// FILE_FLAG_OVERLAPPED in CreateFile's flags-and-attributes argument.
const FILE_FLAG_OVERLAPPED: u32 = 0x4000_0000;
// PHOENIX_CVIII_NO_BUFFERING: synthetic drive has no host disk cache.
// The existing GetDiskFreeSpace contract advertises 4096-byte sectors.
const CVIII_NO_BUFFERING: u32 = 0x2000_0000;
const CVIII_SECTOR: u64 = 4096;

#[derive(Clone)]
pub(super) struct OpenFile {
    pub(super) path: String,
    // The object table serializes all operations on this open instance.
    position: Arc<AtomicU64>,
    open_access: u32,
    pub(super) access: u32,
    share: u32,
    // Whether this open instance was created for overlapped I/O. Association
    // is permanent once made and cloned with a duplicated handle, matching the
    // shared file object the duplicated Win32 handles name.
    pub(super) overlapped: bool,
    no_buffering: bool,
    pub(super) completion: Option<FileCompletion>,
    // A directory opens only through the backup-semantics flag and supports
    // no read or write: the handle exists so callers can prove the entry is
    // a directory and close it again, which is all the win32 opendir chain
    // of a real binary needs before it enumerates by path.
    pub(super) directory: bool,
    // An open made through FILE_FLAG_OPEN_REPARSE_POINT names the link
    // itself rather than anything it points at: the handle exists so a
    // guest can query the reparse point and close it again, exactly as
    // the reparse-open of Windows carries no content of its own.
    pub(super) reparse: bool,
}

impl OpenFile {
    /// The CRT interop synthesizes the kernel file object every real CRT
    /// descriptor has behind it, for a stream that was opened through the
    /// CRT alone (#1312): the object's position starts where the stream's
    /// is now, and the two move independently afterward exactly as a real
    /// CRT stream's buffered position and its kernel handle do.
    pub(super) fn for_interop(path: String, access: u32, position: u64) -> Self {
        OpenFile {
            path,
            position: Arc::new(AtomicU64::new(position)),
            open_access: access,
            access,
            share: 0,
            overlapped: false,
            no_buffering: false,
            completion: None,
            directory: false,
            reparse: false,
        }
    }

    /// The CRT interop reads and writes the object through these, under the
    /// same serialization the object table gives the kernel calls.
    pub(super) fn path(&self) -> &str {
        &self.path
    }

    pub(super) fn position(&self) -> &Arc<AtomicU64> {
        &self.position
    }
}

include!("files_parts/paths.rs");

include!("files_parts/directory_ops.rs");

include!("files_parts/search_helpers.rs");

include!("files_parts/volume.rs");

include!("files_parts/host_read.rs");

include!("files_parts/create_file.rs");

include!("files_parts/read_write_file.rs");

include!("files_parts/crt_and_find.rs");

include!("files_parts/links_and_info.rs");

pub(super) fn register(registry: &mut ImportRegistry, _state: &Arc<ServicesState>) {
    registry.alias(FILE_API, KERNEL32, "GetFileTime");
    for symbol in [
        "GetFileSizeEx",
        "SetFilePointerEx",
        "SetEndOfFile",
        "CreateDirectoryW",
        "RemoveDirectoryW",
        "DeleteFileW",
        "GetFileAttributesW",
        "MoveFileW",
        "FindClose",
        "CreateDirectoryA",
        "RemoveDirectoryA",
        "MoveFileA",
        "CopyFileW",
        "CopyFileA",
        "SetFileAttributesW",
        "SetFilePointer",
        "GetTempFileNameA",
        "AreFileApisANSI",
        "SetFileApisToANSI",
        "SetFileApisToOEM",
        "GetDiskFreeSpaceExW",
        "GetFileAttributesA",
        "LockFile",
        "UnlockFile",
        "LockFileEx",
        "UnlockFileEx",
        "FlushFileBuffers",
        "GetFileType",
        "FindVolumeClose",
        "GetFileAttributesExW",
        "GetFileAttributesExA",
        "UnlockFile",
        "SetFileTime",
        "DeviceIoControl",
    ] {
        registry.alias(FILE_API, KERNEL32, symbol);
        registry.set_status(KERNEL32, symbol, ServiceStatus::Partial);
    }
}

/// The shared state of one anonymous pipe: the bytes written and not yet read,
/// plus which ends are still open, so a read can tell a temporary empty pipe
/// from the end of the stream. The buffer is bounded like every guest object.
#[derive(Default)]
pub(crate) struct PipeState {
    pub buffer: std::collections::VecDeque<u8>,
    /// The read and wait modes `SetNamedPipeHandleState` recorded. Byte mode
    /// and blocking mode are zero, the defaults every pipe starts with.
    pub read_mode: u32,
    pub wait_mode: u32,
    pub write_open: bool,
    /// The mirror of `write_open` on the read side: once the last reference
    /// to the read end closes anywhere, writes fail broken instead of
    /// buffering forever, exactly as ERROR_BROKEN_PIPE reaches a Windows
    /// writer whose reader is gone.
    pub read_open: bool,
}

/// What a path names on the drive, for the C runtime's file streams.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum DriveEntry {
    File,
    Directory,
    /// A symlink holds this name, whatever its target is - even nothing,
    /// as a dangling link still answers its own name exactly as the
    /// reparse point of Windows does.
    Link,
    /// Nothing has this name. `parent` says whether its directory exists.
    Missing {
        parent: bool,
    },
}


include!("files_parts/state_provisioning.rs");

include!("files_parts/object_drive.rs");

include!("files_parts/drive_and_file_info.rs");

include!("files_parts/file_ops_typed.rs");

include!("files_parts/tests.rs");

include!("files_parts/phoenix_tail.rs");
