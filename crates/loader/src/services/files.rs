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

// ---- Host-backed persistence for one guest subtree ----
//
// Files a guest writes under `C:\data\7952987A\` on the synthetic drive
// persist to `<root>/data/7952987A/` on the host, where the root is
// selected as follows (`guest_drive_root_resolved`):
//
// - `XENORA_GUEST_DRIVE_ROOT` set to an absolute path: that path.
// - `XENORA_GUEST_DRIVE_ROOT` set to an empty or non-absolute value: no
//   persistence at all (an explicit opt-out; the drive stays purely
//   in-memory, exactly as before this slice).
// - `XENORA_GUEST_DRIVE_ROOT` unset: the same root the XGameSave store
//   defaults to, `~/Documents/Example Publisher/ExampleGame/saves` (see
//   `documents_save_root` in `xgamesave.rs`), when `HOME` is absolute;
//   with no usable `HOME` there is no default and persistence stays off
//   rather than landing in a per-run temporary directory that could
//   never be found again. The guest-drive root is independent of
//   `XENORA_SAVE_ROOT`: set `XENORA_GUEST_DRIVE_ROOT` explicitly to
//   colocate the two stores under a custom root.
//
// Default-on matters: this subtree holds the title's settings file
// (brightness/legal/subtitle choices), and a launch that never sets the
// environment variable previously lost those choices at exit while
// XGameSave containers under the same `saves/` root persisted.
// Today only that one subtree is persisted; every other guest path
// keeps the ephemeral behaviour, so the default cannot leak other
// synthetic files onto the host.
//
// Writes go through on each successful Win32 `WriteFile` and CRT
// `drive_write`, and again on `FlushFileBuffers` and after a
// `SetEndOfFile` truncation; a host file left by an earlier run is
// seeded into the synthetic drive at `CreateFile` open, at the
// `GetFileAttributes{,Ex}` probes, at `FindFirstFile`/`FindNextFile`
// enumeration (the persisted directory and its contents), and at CRT
// `fopen`/`_open`. Seeding never overwrites a synthetic entry that
// already exists. A successful guest move persists the destination
// below the host root and unlinks the source host file; a successful
// guest delete unlinks the host file.
// Sizes stay bounded by the synthetic drive's own limits: a host file
// larger than `MAX_BYTES` is neither seeded nor written, and seeding
// obeys the drive's file and directory counts like any guest creation.
// Host writes are atomic (a temporary sibling renamed over the target)
// and best-effort: a failed host write never fails the guest write,
// whose synthetic-drive result has already been decided, but the
// failure is logged (`[file-persist]`) instead of discarded.
const GUEST_DRIVE_ROOT_ENV: &str = "XENORA_GUEST_DRIVE_ROOT";
const PERSISTED_GUEST_DIR: &str = "data\\7952987a";
const PERSISTED_GUEST_PREFIX: &str = "data\\7952987a\\";
static GUEST_DRIVE_TEMP_SEQUENCE: AtomicU64 = AtomicU64::new(0);

/// The host root an explicit `XENORA_GUEST_DRIVE_ROOT` value selects:
/// only an absolute path counts; anything else (including an empty
/// value) is no persistence at all. An explicitly set but invalid
/// value is an opt-out, not a fall-through to the default below.
fn guest_drive_root_from_var(value: Option<std::ffi::OsString>) -> Option<std::path::PathBuf> {
    let path = std::path::PathBuf::from(value?);
    path.is_absolute().then_some(path)
}

/// Default persistent guest-drive root: `~/Documents/Example Publisher/
/// ExampleGame/saves` when `HOME` is absolute, else `None`. Mirrors
/// `documents_save_root` in `xgamesave.rs` exactly, so guest settings
/// (`<root>/data/7952987A/settings.ini`) persist under the same `saves/`
/// root as the XGameSave containers, inside the one title folder.
fn documents_guest_drive_root(home: Option<&std::ffi::OsStr>) -> Option<std::path::PathBuf> {
    let home = std::path::PathBuf::from(home?);
    home.is_absolute().then(|| {
        home.join("Documents")
            .join("Example Publisher")
            .join("ExampleGame")
            .join("saves")
    })
}

/// Resolve the guest-drive root from the two environment inputs: an
/// explicitly set `XENORA_GUEST_DRIVE_ROOT` decides on its own
/// (absolute selects it, anything else disables persistence), while an
/// unset variable falls back to the Documents default for `home`.
/// Pure, so the selection rules are unit-testable without mutating the
/// process environment.
fn guest_drive_root_resolved(
    guest_var: Option<std::ffi::OsString>,
    home: Option<&std::ffi::OsStr>,
) -> Option<std::path::PathBuf> {
    match guest_var {
        Some(value) => guest_drive_root_from_var(Some(value)),
        None => documents_guest_drive_root(home),
    }
}

fn guest_drive_root() -> Option<std::path::PathBuf> {
    guest_drive_root_resolved(
        std::env::var_os(GUEST_DRIVE_ROOT_ENV),
        std::env::var_os("HOME").as_deref(),
    )
}

/// Whether a resolved synthetic-drive key (lowercase, backslash-folded)
/// names a file inside the persisted subtree.
fn is_persisted_guest_key(key: &str) -> bool {
    key.starts_with(PERSISTED_GUEST_PREFIX)
}

/// The host path a persisted guest key maps to, or `None` outside the
/// subtree. The literal `7952987A` component keeps the host spelling the
/// guest path carries; every remaining component is re-validated here
/// even though resolved drive keys already passed `valid_key`, so no
/// component can climb out of the host root.
fn persisted_host_path(root: &std::path::Path, key: &str) -> Option<std::path::PathBuf> {
    if !is_persisted_guest_key(key) {
        return None;
    }
    let mut path = root.to_path_buf();
    path.push("data");
    path.push("7952987A");
    for component in key[PERSISTED_GUEST_PREFIX.len()..].split('\\') {
        if component.is_empty()
            || matches!(component, "." | "..")
            || component.contains('/')
            || component.contains('\0')
        {
            return None;
        }
        path.push(component);
    }
    Some(path)
}

/// Write `bytes` as the host image of one persisted guest file,
/// creating the host subtree as needed. The rename over the target is
/// the only publication step, so a reader never sees a partial file.
fn write_persisted_host_file(root: &std::path::Path, key: &str, bytes: &[u8]) -> bool {
    use std::io::Write as _;
    if bytes.len() > MAX_BYTES {
        return false;
    }
    let Some(host) = persisted_host_path(root, key) else {
        return false;
    };
    let Some(parent) = host.parent() else {
        return false;
    };
    if std::fs::create_dir_all(parent).is_err() {
        return false;
    }
    let Some(file_name) = host.file_name().and_then(|name| name.to_str()) else {
        return false;
    };
    let sequence = GUEST_DRIVE_TEMP_SEQUENCE.fetch_add(1, Ordering::Relaxed);
    let mut temp = parent.to_path_buf();
    temp.push(format!(
        ".{file_name}.xenora-tmp-{}-{sequence}",
        std::process::id()
    ));
    let written = (|| -> std::io::Result<()> {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(&temp)?;
        file.write_all(bytes)?;
        file.sync_all()
    })();
    if written.is_err() || std::fs::rename(&temp, &host).is_err() {
        let _ = std::fs::remove_file(&temp);
        return false;
    }
    true
}

/// Persist the current synthetic content of `key` below `root`.
/// Streamed (host-admitted, metadata-only) files are never persisted:
/// their bytes do not live on the synthetic drive to begin with.
fn persist_guest_file(root: &std::path::Path, objects: &super::ObjectState, key: &str) -> bool {
    if !is_persisted_guest_key(key) || objects.cxiii_streams.contains_key(key) {
        return false;
    }
    let Some(bytes) = objects.drive_file_bytes(key) else {
        return false;
    };
    write_persisted_host_file(root, key, &bytes)
}

/// `persist_guest_file` below the environment-selected root, when one
/// is selected at all. The prefix check runs first, so paths outside
/// the subtree cost no environment lookup.
fn persist_guest_file_from_env(objects: &super::ObjectState, key: &str) -> bool {
    if !is_persisted_guest_key(key) {
        return false;
    }
    let Some(root) = guest_drive_root() else {
        return false;
    };
    persist_guest_file(&root, objects, key)
}

/// `persist_guest_file_from_env` for the write-through call sites: a
/// path outside the subtree, persistence switched off, a streamed
/// (host-admitted) file and a vanished synthetic entry are all
/// not-applicable, never failures, so they stay silent. An attempted
/// host write that fails is logged rather than discarded; the guest
/// write that triggered the mirror has already succeeded on the
/// synthetic drive and keeps its result either way.
fn persist_guest_file_from_env_traced(objects: &super::ObjectState, key: &str) {
    if !is_persisted_guest_key(key) || objects.cxiii_streams.contains_key(key) {
        return;
    }
    if guest_drive_root().is_none() {
        return;
    }
    if objects.drive_file_bytes(key).is_none() {
        return;
    }
    if !persist_guest_file_from_env(objects, key) {
        eprintln!("[file-persist] host write failed path={key:?}");
    }
}

/// Unlink the host image of one persisted guest key below `root`. A
/// host file that is already gone is the goal state, hence success.
fn unlink_persisted_host_file(root: &std::path::Path, key: &str) -> bool {
    let Some(host) = persisted_host_path(root, key) else {
        return false;
    };
    match std::fs::remove_file(&host) {
        Ok(()) => true,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => true,
        Err(_) => false,
    }
}

/// `unlink_persisted_host_file` below the environment-selected root,
/// logging an attempted unlink that fails. Outside the subtree (or
/// with persistence off) there is no host image to remove.
fn unlink_persisted_host_file_from_env(key: &str) {
    if !is_persisted_guest_key(key) {
        return;
    }
    let Some(root) = guest_drive_root() else {
        return;
    };
    if !unlink_persisted_host_file(&root, key) {
        eprintln!("[file-persist] host delete failed path={key:?}");
    }
}

/// Create `dir` and any missing ancestors as synthetic directories,
/// bounded by the drive's directory count. False when a component is
/// already a file or link, or the count is exhausted.
fn ensure_drive_dirs(objects: &mut super::ObjectState, dir: &str) -> bool {
    if dir.is_empty() {
        return true;
    }
    let mut prefix = String::new();
    for component in dir.split('\\') {
        if !prefix.is_empty() {
            prefix.push('\\');
        }
        prefix.push_str(component);
        if objects.directories.contains(&prefix) {
            continue;
        }
        if objects.files.contains_key(&prefix)
            || objects.hardlinks.contains_key(&prefix)
            || objects.symlinks.contains_key(&prefix)
            || !objects.drive_create_dir(&prefix)
        {
            return false;
        }
    }
    true
}

/// Seed one persisted guest file from its host image when the synthetic
/// drive does not hold the name yet: an existing entry always wins for
/// the rest of the run, exactly as the in-memory file a guest already
/// wrote must not be replaced by the older host copy.
fn seed_persisted_guest_file(root: &std::path::Path, objects: &mut super::ObjectState, key: &str) {
    let Some(host) = persisted_host_path(root, key) else {
        return;
    };
    seed_persisted_guest_file_at(&host, objects, key);
}

/// `seed_persisted_guest_file` from an exact host path: the subtree
/// walk knows the on-disk spelling (whose case a lowercase guest key
/// need not reproduce on a case-sensitive host filesystem), so it
/// seeds from the entry it enumerated instead of re-deriving the path.
fn seed_persisted_guest_file_at(
    host: &std::path::Path,
    objects: &mut super::ObjectState,
    key: &str,
) {
    if !is_persisted_guest_key(key)
        || objects.files.contains_key(key)
        || objects.hardlinks.contains_key(key)
        || objects.symlinks.contains_key(key)
        || objects.directories.contains(key)
    {
        return;
    }
    let Ok(metadata) = std::fs::metadata(host) else {
        return;
    };
    if !metadata.is_file() || metadata.len() > MAX_BYTES as u64 {
        return;
    }
    let Ok(bytes) = std::fs::read(host) else {
        return;
    };
    if bytes.len() > MAX_BYTES || !ensure_drive_dirs(objects, parent(key)) {
        return;
    }
    if objects.drive_create(key) && objects.drive_write(key, 0, &bytes) != Some(true) {
        objects.drive_remove(key);
    }
}

/// Seed one persisted subtree directory (`data`, or
/// `data\7952987a`) when its host image exists, so a directory open or
/// attributes query for it answers as it would against the host tree.
fn seed_persisted_guest_dir(root: &std::path::Path, objects: &mut super::ObjectState, key: &str) {
    let host = if key == PERSISTED_GUEST_DIR {
        root.join("data").join("7952987A")
    } else {
        root.join("data")
    };
    if host.is_dir() {
        ensure_drive_dirs(objects, key);
    }
}

/// The `CreateFile` open hook: seed `key` (a file inside the persisted
/// subtree, or one of its two directories) from the host root the
/// environment selects. A no-op when persistence is off.
fn seed_guest_path_from_env(objects: &mut super::ObjectState, key: &str) {
    if is_persisted_guest_key(key) {
        if let Some(root) = guest_drive_root() {
            seed_persisted_guest_file(&root, objects, key);
        }
    } else if key == "data" || key == PERSISTED_GUEST_DIR {
        if let Some(root) = guest_drive_root() {
            seed_persisted_guest_dir(&root, objects, key);
        }
    }
}

/// The host path a persisted-subtree key names, directory keys
/// included (`persisted_host_path` itself admits only files below the
/// subtree): the empty root key names the host root, `data` and
/// `data\7952987a` their two literal directories.
fn persisted_host_path_for_key(root: &std::path::Path, key: &str) -> Option<std::path::PathBuf> {
    if key.is_empty() {
        return Some(root.to_path_buf());
    }
    if key == "data" {
        return Some(root.join("data"));
    }
    if key == PERSISTED_GUEST_DIR {
        return Some(root.join("data").join("7952987A"));
    }
    persisted_host_path(root, key)
}

/// Seed the persisted subtree at `key` from the host tree below
/// `root`: a file key seeds that one file, a directory key seeds the
/// directory and everything below it on the host (bounded in depth
/// and entries, and never outside the persisted subtree), and the
/// empty root key only materialises the `data` directories so a root
/// enumeration lists them without walking the host saves root. A key
/// the host does not hold seeds its parent directory instead, so a
/// probe of a missing sibling still enumerates the siblings that do
/// exist. Every seeding step is idempotent: a synthetic entry that
/// already exists is never overwritten.
fn seed_persisted_guest_subtree(
    root: &std::path::Path,
    objects: &mut super::ObjectState,
    key: &str,
) {
    if key.is_empty() {
        seed_persisted_guest_dir(root, objects, "data");
        seed_persisted_guest_dir(root, objects, PERSISTED_GUEST_DIR);
        return;
    }
    if key != "data" && key != PERSISTED_GUEST_DIR && !is_persisted_guest_key(key) {
        return;
    }
    let Some(host) = persisted_host_path_for_key(root, key) else {
        return;
    };
    if host.is_file() {
        seed_persisted_guest_file_at(&host, objects, key);
        return;
    }
    if !host.is_dir() {
        let parent_key = parent(key);
        if parent_key != key && !parent_key.is_empty() {
            seed_persisted_guest_subtree(root, objects, parent_key);
        }
        return;
    }
    // The walk stays inside the persisted subtree: `data` itself is
    // the only key outside `data\7952987a\...` the walk may create,
    // and host entries beside the subtree are skipped outright.
    let mut stack = vec![(host, key.to_owned(), 0usize)];
    let mut visited = 0usize;
    while let Some((host_dir, guest_dir, depth)) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&host_dir) else {
            continue;
        };
        for entry in entries {
            visited += 1;
            if visited > 4096 {
                return;
            }
            let Ok(entry) = entry else {
                continue;
            };
            let Ok(name) = entry.file_name().into_string() else {
                continue;
            };
            if name.is_empty()
                || matches!(name.as_str(), "." | "..")
                || name.contains('/')
                || name.contains('\\')
                || name.contains('\0')
            {
                continue;
            }
            let guest_child = format!("{guest_dir}\\{}", name.to_lowercase());
            if guest_child != PERSISTED_GUEST_DIR && !is_persisted_guest_key(&guest_child) {
                continue;
            }
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            if kind.is_dir() {
                if ensure_drive_dirs(objects, &guest_child) && depth < 16 {
                    stack.push((entry.path(), guest_child, depth + 1));
                }
            } else if kind.is_file() {
                seed_persisted_guest_file_at(&entry.path(), objects, &guest_child);
            }
        }
    }
}

/// `seed_persisted_guest_subtree` below the environment-selected
/// root, for the probe entrances that are not `CreateFile`: the
/// attributes queries, the find-first/find-next enumeration and the
/// CRT stream/descriptor opens. A no-op when persistence is off or
/// the key is outside the persisted subtree and its two directories.
pub(super) fn seed_persisted_guest_subtree_from_env(objects: &mut super::ObjectState, key: &str) {
    if key.is_empty() || key == "data" || key == PERSISTED_GUEST_DIR || is_persisted_guest_key(key)
    {
        if let Some(root) = guest_drive_root() {
            seed_persisted_guest_subtree(&root, objects, key);
        }
    }
}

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

#[cfg(test)]
mod guest_drive_persistence_tests {
    use super::super::ObjectState;
    use super::super::crt_files::FileStreams;
    use super::{
        DriveEntry, MAX_BYTES, create_directory_typed, create_file_typed, delete_file_typed,
        documents_guest_drive_root, find_close_typed, find_first_file_typed, find_next_file_typed,
        flush_file_buffers_typed, get_file_attributes_ex_typed, get_file_attributes_typed,
        guest_drive_root, guest_drive_root_from_var, guest_drive_root_resolved,
        is_persisted_guest_key, move_file_ex_typed, persist_guest_file, persisted_host_path,
        read_write_file_typed, seed_persisted_guest_file, set_end_of_file_typed,
        set_file_pointer_ex_typed,
    };
    use crate::memory::{GuestMemory, MemoryPermissions};
    use crate::services::{MockClock, ServicesState};
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEMP_SEQUENCE: AtomicU64 = AtomicU64::new(0);

    fn temp_root(label: &str) -> PathBuf {
        let sequence = TEMP_SEQUENCE.fetch_add(1, Ordering::Relaxed);
        std::env::temp_dir().join(format!(
            "xenora-guest-drive-{label}-{}-{sequence}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ))
    }

    struct Cleanup(PathBuf);

    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// Serialises the one test that sets `XENORA_GUEST_DRIVE_ROOT` for
    /// the whole (parallel) test process; the variable is restored on
    /// drop, including on a panic unwind.
    static ENV_LOCK: std::sync::OnceLock<std::sync::Mutex<()>> = std::sync::OnceLock::new();

    struct GuestDriveEnvGuard(Option<std::ffi::OsString>);

    impl GuestDriveEnvGuard {
        fn set(root: &Path) -> Self {
            let previous = std::env::var_os("XENORA_GUEST_DRIVE_ROOT");
            // SAFETY: guarded by ENV_LOCK for the guard's lifetime; no
            // other test in this module reads the variable concurrently.
            unsafe {
                std::env::set_var("XENORA_GUEST_DRIVE_ROOT", root);
            }
            Self(previous)
        }

        fn unset() -> Self {
            let previous = std::env::var_os("XENORA_GUEST_DRIVE_ROOT");
            // SAFETY: same ENV_LOCK discipline as `set`.
            unsafe {
                std::env::remove_var("XENORA_GUEST_DRIVE_ROOT");
            }
            Self(previous)
        }
    }

    impl Drop for GuestDriveEnvGuard {
        fn drop(&mut self) {
            // SAFETY: same ENV_LOCK discipline as `set`.
            unsafe {
                match &self.0 {
                    Some(value) => std::env::set_var("XENORA_GUEST_DRIVE_ROOT", value),
                    None => std::env::remove_var("XENORA_GUEST_DRIVE_ROOT"),
                }
            }
        }
    }

    fn mapped_memory() -> GuestMemory {
        let mut memory = GuestMemory::new();
        memory
            .map_region(0x1000, 0x3000, MemoryPermissions::READ_WRITE)
            .expect("map guest memory");
        memory
    }

    fn narrow_at(memory: &mut GuestMemory, address: u64, text: &str) {
        memory
            .write_bytes(address, text.as_bytes())
            .expect("write path");
        memory
            .write_u8(address + text.len() as u64, 0)
            .expect("path terminator");
    }

    fn wide_at(memory: &mut GuestMemory, address: u64, text: &str) {
        for (index, unit) in text.encode_utf16().enumerate() {
            memory
                .write_u16(address + 2 * index as u64, unit)
                .expect("write wide path");
        }
        memory
            .write_u16(address + 2 * text.encode_utf16().count() as u64, 0)
            .expect("wide path terminator");
    }

    /// Create `path` with `payload` through the typed CreateFile/
    /// WriteFile services and close the handle by dropping it from
    /// the object table, so a later move or delete is not refused
    /// for sharing.
    fn typed_create_write_close(
        state: &Arc<ServicesState>,
        memory: &mut GuestMemory,
        path: &str,
        payload: &[u8],
    ) {
        narrow_at(memory, 0x1080, path);
        let handle = create_file_typed(
            state,
            0,
            memory,
            0x1080,
            0x4000_0000, // GENERIC_WRITE
            3,
            0,
            2, // CREATE_ALWAYS
            0,
            0,
            true,
        )
        .expect("CreateFileA CREATE_ALWAYS");
        assert_ne!(handle, u64::MAX);
        memory.write_bytes(0x1200, payload).expect("write payload");
        assert_eq!(
            read_write_file_typed(
                state,
                0,
                memory,
                handle,
                0x1200,
                payload.len() as u32,
                0x1240,
                0,
                true,
            ),
            Ok(1)
        );
        state
            .objects
            .lock()
            .expect("guest object state")
            .handles
            .remove(&handle);
    }

    /// The explicit-variable parse mirrors the XGameSave rule: unset,
    /// empty or relative values select nothing here (the unset case is
    /// resolved to the Documents default by `guest_drive_root_resolved`,
    /// tested separately below), and the host mapping admits only files
    /// inside the one subtree, with no component able to climb out of it.
    #[test]
    fn guest_drive_root_selection_and_host_mapping() {
        assert_eq!(guest_drive_root_from_var(None), None);
        assert_eq!(
            guest_drive_root_from_var(Some(std::ffi::OsString::new())),
            None
        );
        assert_eq!(
            guest_drive_root_from_var(Some("relative/root".into())),
            None
        );
        assert_eq!(
            guest_drive_root_from_var(Some("/tmp/xenora-root".into())),
            Some(PathBuf::from("/tmp/xenora-root"))
        );

        assert!(is_persisted_guest_key("data\\7952987a\\settings.ini"));
        assert!(!is_persisted_guest_key("data\\7952987a"));
        assert!(!is_persisted_guest_key("data\\other\\settings.ini"));
        assert!(!is_persisted_guest_key("settings.ini"));

        let root = Path::new("/tmp/xenora-root");
        assert_eq!(
            persisted_host_path(root, "data\\7952987a\\settings.ini"),
            Some(PathBuf::from("/tmp/xenora-root/data/7952987A/settings.ini"))
        );
        assert_eq!(
            persisted_host_path(root, "data\\7952987a\\sub\\note.txt"),
            Some(PathBuf::from("/tmp/xenora-root/data/7952987A/sub/note.txt"))
        );
        assert_eq!(
            persisted_host_path(root, "data\\7952987a\\..\\evil.ini"),
            None
        );
        assert_eq!(persisted_host_path(root, "data\\other\\x.ini"), None);
        assert_eq!(persisted_host_path(root, "data\\7952987a"), None);
    }

    /// Root resolution: an unset `XENORA_GUEST_DRIVE_ROOT` falls back to
    /// `~/Documents/Example Publisher/ExampleGame/saves` (the default XGameSave
    /// root) when `HOME` is absolute, and to no persistence when it is
    /// not. An explicitly set variable decides alone: absolute selects
    /// it, empty/relative disables persistence outright instead of
    /// falling through to the default.
    #[test]
    fn guest_drive_root_resolved_defaults_to_the_documents_title_dir() {
        let home = std::ffi::OsStr::new("/home/tester");
        let documents = PathBuf::from("/home/tester/Documents/Example Publisher/ExampleGame/saves");

        assert_eq!(
            documents_guest_drive_root(Some(home)),
            Some(documents.clone())
        );
        assert_eq!(documents_guest_drive_root(None), None);
        assert_eq!(
            documents_guest_drive_root(Some(std::ffi::OsStr::new("relative/home"))),
            None
        );

        // Unset variable: Documents default.
        assert_eq!(
            guest_drive_root_resolved(None, Some(home)),
            Some(documents.clone())
        );
        assert_eq!(guest_drive_root_resolved(None, None), None);
        assert_eq!(
            guest_drive_root_resolved(None, Some(std::ffi::OsStr::new("relative/home"))),
            None
        );

        // Absolute override wins over the default.
        assert_eq!(
            guest_drive_root_resolved(Some("/srv/xenora-data".into()), Some(home)),
            Some(PathBuf::from("/srv/xenora-data"))
        );
        // Explicit empty/relative values are an opt-out, not a fallback.
        assert_eq!(
            guest_drive_root_resolved(Some(std::ffi::OsString::new()), Some(home)),
            None
        );
        assert_eq!(
            guest_drive_root_resolved(Some("relative/root".into()), Some(home)),
            None
        );

        // The default root is exactly the XGameSave default root
        // `~/Documents/Example Publisher/ExampleGame/saves`, so guest settings
        // land at `saves/data/7952987A/settings.ini` beside the
        // XGameSave containers under the same `saves/` root.
        assert_eq!(
            PathBuf::from(
                "/home/tester/Documents/Example Publisher/ExampleGame/saves/data/7952987A/settings.ini"
            ),
            documents_guest_drive_root(Some(home))
                .expect("absolute HOME")
                .join("data")
                .join("7952987A")
                .join("settings.ini")
        );
        assert_eq!(
            documents.join("data").join("7952987A").join("settings.ini"),
            documents_guest_drive_root(Some(home))
                .expect("absolute HOME")
                .join("data")
                .join("7952987A")
                .join("settings.ini")
        );
    }

    /// Persistence below the resolved default root (in a sandbox
    /// `HOME`): the host subtree is created on demand, the settings
    /// image lands whole with no temporary file left behind, and a
    /// fresh synthetic drive seeds the same bytes back.
    #[test]
    fn default_documents_root_creates_the_settings_path_in_a_sandbox_home() {
        let home = temp_root("default-home");
        let _cleanup = Cleanup(home.clone());
        let root =
            documents_guest_drive_root(Some(home.as_os_str())).expect("absolute sandbox HOME");
        assert_eq!(root, home.join("Documents/Example Publisher/ExampleGame/saves"));
        let key = "data\\7952987a\\settings.ini";
        let payload: &[u8] = b"brightness=0.7\naccepted=1\n";
        let host = root.join("data").join("7952987A").join("settings.ini");
        assert!(!host.parent().expect("settings parent").exists());

        let mut objects = ObjectState::default();
        assert!(objects.drive_create_dir("data"));
        assert!(objects.drive_create_dir("data\\7952987a"));
        assert!(objects.drive_create(key));
        assert_eq!(objects.drive_write(key, 0, payload), Some(true));
        assert!(persist_guest_file(&root, &objects, key));

        assert_eq!(std::fs::read(&host).unwrap(), payload);
        let siblings: Vec<String> = std::fs::read_dir(host.parent().unwrap())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(siblings, vec!["settings.ini".to_owned()]);

        let mut fresh = ObjectState::default();
        seed_persisted_guest_file(&root, &mut fresh, key);
        assert_eq!(fresh.drive_file_bytes(key).as_deref(), Some(payload));
    }

    /// The environment wiring of the resolver: with
    /// `XENORA_GUEST_DRIVE_ROOT` removed, `guest_drive_root` yields the
    /// Documents default for the process `HOME` (or nothing when
    /// `HOME` is unusable). Serialized with the typed-services test
    /// through `ENV_LOCK`, the only other mutator of the variable.
    #[test]
    fn guest_drive_root_from_env_defaults_when_the_variable_is_unset() {
        let _lock = ENV_LOCK
            .get_or_init(|| std::sync::Mutex::new(()))
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let _env = GuestDriveEnvGuard::unset();
        let expected = documents_guest_drive_root(std::env::var_os("HOME").as_deref());
        assert_eq!(guest_drive_root(), expected);
    }

    /// Write in one synthetic drive, persist below an explicit host
    /// root, and seed a fresh drive from that host image: the seeded
    /// bytes are the written bytes.
    #[test]
    fn persisted_guest_file_round_trips_through_the_host_root() {
        let root = temp_root("roundtrip");
        let _cleanup = Cleanup(root.clone());
        let key = "data\\7952987a\\settings.ini";
        let payload: &[u8] = b"accepted=1\n";

        let mut objects = ObjectState::default();
        assert!(objects.drive_create_dir("data"));
        assert!(objects.drive_create_dir("data\\7952987a"));
        assert!(objects.drive_create(key));
        assert_eq!(objects.drive_write(key, 0, payload), Some(true));
        assert!(persist_guest_file(&root, &objects, key));
        assert_eq!(
            std::fs::read(root.join("data").join("7952987A").join("settings.ini")).unwrap(),
            payload
        );

        let mut fresh = ObjectState::default();
        seed_persisted_guest_file(&root, &mut fresh, key);
        assert_eq!(fresh.drive_entry("data"), DriveEntry::Directory);
        assert_eq!(fresh.drive_entry("data\\7952987a"), DriveEntry::Directory);
        assert_eq!(fresh.drive_file_bytes(key).as_deref(), Some(payload));

        // A path outside the persisted subtree is never written to the
        // host, even when the caller asks explicitly.
        assert!(objects.drive_create("data\\other.ini"));
        assert_eq!(
            objects.drive_write("data\\other.ini", 0, b"nope"),
            Some(true)
        );
        assert!(!persist_guest_file(&root, &objects, "data\\other.ini"));
        assert!(!root.join("data").join("other.ini").exists());

        // A host file past the synthetic drive's byte bound is refused
        // rather than truncated into the drive.
        let big_key = "data\\7952987a\\big.ini";
        let big_host = persisted_host_path(&root, big_key).expect("persisted key");
        std::fs::write(&big_host, vec![0u8; MAX_BYTES + 1]).unwrap();
        let mut fresh = ObjectState::default();
        seed_persisted_guest_file(&root, &mut fresh, big_key);
        assert_eq!(fresh.drive_file_bytes(big_key), None);
    }

    /// The production wiring end to end, through the typed services the
    /// registrations call: one run creates the directories, writes the
    /// settings file and flushes it; a second, fresh run opens the same
    /// path with OPEN_EXISTING — which only succeeds because the open
    /// seeded the host image — and reads the written bytes back.
    #[test]
    fn guest_drive_file_round_trips_through_typed_services() {
        let _lock = ENV_LOCK
            .get_or_init(|| std::sync::Mutex::new(()))
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let root = temp_root("typed");
        let _cleanup = Cleanup(root.clone());
        let _env = GuestDriveEnvGuard::set(&root);
        let payload: &[u8] = b"accepted=1\n";

        let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
        let mut memory = mapped_memory();
        narrow_at(&mut memory, 0x1000, "C:\\data");
        assert_eq!(
            create_directory_typed(&state, &mut memory, 0, 0x1000, 0, true),
            Ok(1)
        );
        narrow_at(&mut memory, 0x1040, "C:\\data\\7952987A");
        assert_eq!(
            create_directory_typed(&state, &mut memory, 0, 0x1040, 0, true),
            Ok(1)
        );
        narrow_at(&mut memory, 0x1080, "C:\\data\\7952987A\\settings.ini");
        let handle = create_file_typed(
            &state,
            0,
            &mut memory,
            0x1080,
            0x4000_0000, // GENERIC_WRITE
            3,           // FILE_SHARE_READ | FILE_SHARE_WRITE
            0,
            2, // CREATE_ALWAYS
            0,
            0,
            true,
        )
        .expect("CreateFileA CREATE_ALWAYS");
        assert_ne!(handle, u64::MAX);
        memory.write_bytes(0x1200, payload).expect("write payload");
        assert_eq!(
            read_write_file_typed(
                &state,
                0,
                &mut memory,
                handle,
                0x1200,
                payload.len() as u32,
                0x1240,
                0,
                true,
            ),
            Ok(1)
        );
        assert_eq!(
            memory.read_u32(0x1240).expect("bytes written"),
            payload.len() as u32
        );
        assert_eq!(flush_file_buffers_typed(&state, 0, handle), Ok(1));
        assert_eq!(
            std::fs::read(root.join("data").join("7952987A").join("settings.ini")).unwrap(),
            payload
        );
        drop(state);

        let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
        let mut memory = mapped_memory();
        narrow_at(&mut memory, 0x1080, "C:\\data\\7952987A\\settings.ini");
        let handle = create_file_typed(
            &state,
            0,
            &mut memory,
            0x1080,
            0x8000_0000, // GENERIC_READ
            3,
            0,
            3, // OPEN_EXISTING: succeeds only from the seeded host image
            0,
            0,
            true,
        )
        .expect("CreateFileA OPEN_EXISTING on the seeded file");
        assert_ne!(handle, u64::MAX);
        assert_eq!(
            read_write_file_typed(
                &state,
                0,
                &mut memory,
                handle,
                0x1200,
                payload.len() as u32,
                0x1240,
                0,
                false,
            ),
            Ok(1)
        );
        let mut read_back = vec![0u8; payload.len()];
        memory
            .read_bytes(0x1200, &mut read_back)
            .expect("read back");
        assert_eq!(read_back.as_slice(), payload);
    }

    /// The non-`CreateFile` entrances see a previous run's host image
    /// from a fresh synthetic drive: an attributes probe (both
    /// forms), a `FindFirstFile` enumeration of the persisted
    /// directory, a CRT `fopen` and a CRT `_open`, each against its
    /// own fresh state so no earlier entrance can seed for a later
    /// one.
    #[test]
    fn persisted_file_is_visible_to_probes_find_and_crt_opens_from_fresh_state() {
        let _lock = ENV_LOCK
            .get_or_init(|| std::sync::Mutex::new(()))
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let root = temp_root("probe-visibility");
        let _cleanup = Cleanup(root.clone());
        let _env = GuestDriveEnvGuard::set(&root);
        let payload: &[u8] = b"brightness=0.7\naccepted=1\n";
        let host_dir = root.join("data").join("7952987A");
        std::fs::create_dir_all(&host_dir).unwrap();
        std::fs::write(host_dir.join("settings.ini"), payload).unwrap();
        std::fs::write(host_dir.join("save1.dat"), b"slot-one").unwrap();

        // GetFileAttributes{,Ex} against a fresh drive.
        {
            let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
            let mut memory = mapped_memory();
            narrow_at(&mut memory, 0x1000, "C:\\data\\7952987A\\settings.ini");
            assert_eq!(
                get_file_attributes_typed(&state, &mut memory, 0, 0x1000, true),
                Ok(0x80)
            );
            assert_eq!(
                get_file_attributes_ex_typed(&state, &mut memory, 0, 0x1000, 0, 0x2000, true),
                Ok(1)
            );
            assert_eq!(memory.read_u32(0x2000).expect("attributes"), 0x80);
            assert_eq!(
                memory.read_u32(0x2000 + 32).expect("size low"),
                payload.len() as u32
            );
            assert_eq!(memory.read_u32(0x2000 + 28).expect("size high"), 0);
        }

        // FindFirstFile enumeration of the persisted directory
        // against a fresh drive: the host files appear, sorted with
        // the dot entries the enumeration always begins with.
        {
            let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
            let mut memory = mapped_memory();
            narrow_at(&mut memory, 0x1000, "C:\\data\\7952987A\\*");
            let search = find_first_file_typed(&state, 0, &mut memory, 0x1000, 0x2000, true)
                .expect("find first in the seeded directory");
            assert_ne!(search, u64::MAX);
            let mut found = Vec::new();
            loop {
                let mut name = Vec::new();
                for index in 0..260u64 {
                    let byte = memory.read_u8(0x2000 + 44 + index).expect("find name");
                    if byte == 0 {
                        break;
                    }
                    name.push(byte);
                }
                found.push(String::from_utf8(name).unwrap());
                match find_next_file_typed(&state, 0, &mut memory, search, 0x2000, true) {
                    Ok(1) => {}
                    Ok(0) => break,
                    other => panic!("unexpected FindNextFileA result: {other:?}"),
                }
            }
            assert_eq!(
                found,
                vec![
                    ".".to_owned(),
                    "..".to_owned(),
                    "save1.dat".to_owned(),
                    "settings.ini".to_owned(),
                ]
            );
            assert_eq!(find_close_typed(&state, 0, search), Ok(1));
        }

        // CRT `fopen`/`_open` against a fresh drive object.
        {
            let mut drive = ObjectState::default();
            let mut streams = FileStreams::default();
            let mut memory = mapped_memory();
            let file = streams
                .open(
                    &mut memory,
                    &mut drive,
                    b"C:\\data\\7952987A\\settings.ini",
                    b"rb",
                    false,
                )
                .expect("fopen sees the persisted file");
            assert_eq!(
                streams.read_stream_bytes(&drive, file, payload.len()),
                Ok(payload.to_vec())
            );

            let mut drive = ObjectState::default();
            let mut streams = FileStreams::default();
            let fd = streams
                .open_descriptor(
                    &mut drive,
                    b"C:\\data\\7952987A\\settings.ini",
                    0x8000, // _O_BINARY, read-only
                    false,
                )
                .expect("_open sees the persisted file");
            assert_eq!(
                streams.descriptor_read(&drive, fd, payload.len()),
                Ok(payload.to_vec())
            );
        }

        // Idempotence: a synthetic entry written this run is never
        // overwritten by the older host image a later probe seeds.
        {
            let mut drive = ObjectState::default();
            assert!(drive.drive_create_dir("data"));
            assert!(drive.drive_create_dir("data\\7952987a"));
            assert!(drive.drive_create("data\\7952987a\\settings.ini"));
            assert_eq!(
                drive.drive_write("data\\7952987a\\settings.ini", 0, b"this-run"),
                Some(true)
            );
            let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
            state
                .objects
                .lock()
                .expect("guest object state")
                .files
                .insert(
                    "data\\7952987a\\settings.ini".to_owned(),
                    drive
                        .files
                        .get("data\\7952987a\\settings.ini")
                        .expect("synthetic settings file")
                        .clone(),
                );
            drop(drive);
            // `drive_write` above mirrored "this-run" to the host;
            // restore the older, longer host image so the probe
            // below can only answer 8 by keeping the synthetic entry.
            std::fs::write(host_dir.join("settings.ini"), payload).unwrap();
            let mut memory = mapped_memory();
            narrow_at(&mut memory, 0x1000, "C:\\data\\7952987A\\settings.ini");
            assert_eq!(
                get_file_attributes_ex_typed(&state, &mut memory, 0, 0x1000, 0, 0x2000, true),
                Ok(1)
            );
            assert_eq!(memory.read_u32(0x2000 + 32).expect("size low"), 8);
        }
    }

    /// A written `.tmp` settings file renamed over the final name
    /// with `MoveFileExW` semantics (`REPLACE_EXISTING`) lands under
    /// the final name on the host and leaves no `.tmp` host file; a
    /// later `SetEndOfFile` truncation is mirrored the same way.
    #[test]
    fn move_file_ex_replace_existing_lands_final_name_on_host() {
        let _lock = ENV_LOCK
            .get_or_init(|| std::sync::Mutex::new(()))
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let root = temp_root("move-mirror");
        let _cleanup = Cleanup(root.clone());
        let _env = GuestDriveEnvGuard::set(&root);
        let fresh_payload: &[u8] = b"brightness=0.9\naccepted=1\n";
        let host_dir = root.join("data").join("7952987A");

        let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
        let mut memory = mapped_memory();
        narrow_at(&mut memory, 0x1040, "C:\\data");
        assert_eq!(
            create_directory_typed(&state, &mut memory, 0, 0x1040, 0, true),
            Ok(1)
        );
        narrow_at(&mut memory, 0x1040, "C:\\data\\7952987A");
        assert_eq!(
            create_directory_typed(&state, &mut memory, 0, 0x1040, 0, true),
            Ok(1)
        );
        typed_create_write_close(
            &state,
            &mut memory,
            "C:\\data\\7952987A\\settings.tmp",
            fresh_payload,
        );
        typed_create_write_close(
            &state,
            &mut memory,
            "C:\\data\\7952987A\\settings.ini",
            b"stale=true\n",
        );
        assert_eq!(
            std::fs::read(host_dir.join("settings.tmp")).unwrap(),
            fresh_payload
        );
        assert_eq!(
            std::fs::read(host_dir.join("settings.ini")).unwrap(),
            b"stale=true\n"
        );

        narrow_at(&mut memory, 0x1400, "C:\\data\\7952987A\\settings.tmp");
        narrow_at(&mut memory, 0x1500, "C:\\data\\7952987A\\settings.ini");
        assert_eq!(
            move_file_ex_typed(&state, &mut memory, 0, 0x1400, 0x1500, 1, true),
            Ok(1)
        );
        assert!(!host_dir.join("settings.tmp").exists());
        assert_eq!(
            std::fs::read(host_dir.join("settings.ini")).unwrap(),
            fresh_payload
        );

        // Truncation at position 4 mirrors to the host image.
        narrow_at(&mut memory, 0x1600, "C:\\data\\7952987A\\settings.ini");
        let handle = create_file_typed(
            &state,
            0,
            &mut memory,
            0x1600,
            0x8000_0000 | 0x4000_0000,
            3,
            0,
            3, // OPEN_EXISTING
            0,
            0,
            true,
        )
        .expect("open the moved file");
        assert_eq!(
            set_file_pointer_ex_typed(&state, &mut memory, 0, handle, 4, 0, 0),
            Ok(1)
        );
        assert_eq!(set_end_of_file_typed(&state, 0, handle), Ok(1));
        assert_eq!(
            std::fs::read(host_dir.join("settings.ini")).unwrap(),
            &fresh_payload[..4]
        );
    }

    /// A guest delete of a persisted file unlinks the host image, so
    /// a later run cannot resurrect it by seeding.
    #[test]
    fn delete_file_removes_the_host_file() {
        let _lock = ENV_LOCK
            .get_or_init(|| std::sync::Mutex::new(()))
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let root = temp_root("delete-mirror");
        let _cleanup = Cleanup(root.clone());
        let _env = GuestDriveEnvGuard::set(&root);
        let payload: &[u8] = b"accepted=1\n";
        let host_dir = root.join("data").join("7952987A");

        let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
        let mut memory = mapped_memory();
        narrow_at(&mut memory, 0x1040, "C:\\data");
        assert_eq!(
            create_directory_typed(&state, &mut memory, 0, 0x1040, 0, true),
            Ok(1)
        );
        narrow_at(&mut memory, 0x1040, "C:\\data\\7952987A");
        assert_eq!(
            create_directory_typed(&state, &mut memory, 0, 0x1040, 0, true),
            Ok(1)
        );
        typed_create_write_close(
            &state,
            &mut memory,
            "C:\\data\\7952987A\\settings.ini",
            payload,
        );
        assert_eq!(
            std::fs::read(host_dir.join("settings.ini")).unwrap(),
            payload
        );

        wide_at(&mut memory, 0x1400, "C:\\data\\7952987A\\settings.ini");
        assert_eq!(delete_file_typed(&state, &mut memory, 0, 0x1400), Ok(1));
        assert!(!host_dir.join("settings.ini").exists());

        // A fresh drive probes the name as missing: the host image
        // is gone, so seeding cannot bring the file back.
        let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
        let mut memory = mapped_memory();
        narrow_at(&mut memory, 0x1000, "C:\\data\\7952987A\\settings.ini");
        assert_eq!(
            get_file_attributes_typed(&state, &mut memory, 0, 0x1000, true),
            Ok(u32::MAX as u64)
        );
    }
}
