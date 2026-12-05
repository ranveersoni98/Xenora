// SPDX-License-Identifier: GPL-3.0-or-later

//! Bounded read-only host package virtualization.
//!
//! This crate maps Windows-style drive paths such as `D:\data\config.bin` to
//! explicitly mounted, caller-selected host directories. It is an original
//! host middleware component, not a guest file ABI and not an authentic Xbox
//! package format. Mount contents are treated as immutable package data.

#![forbid(unsafe_code)]
#![deny(missing_docs)]

use std::fmt;
use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

mod overlay;

pub use overlay::{
    MAX_OVERLAY_DIRECTORIES, MAX_OVERLAY_FILE_BYTES, MAX_OVERLAY_FILES, MAX_OVERLAY_TOTAL_BYTES,
    UserOverlayVfs,
};

/// Maximum number of package mounts in one table.
pub const MAX_MOUNTS: usize = 16;
/// Maximum bytes in one virtual path.
pub const MAX_PATH_BYTES: usize = 1024;
/// Maximum components in one virtual path.
pub const MAX_PATH_COMPONENTS: usize = 64;
/// Maximum size of one package file.
pub const MAX_FILE_BYTES: u64 = 64 * 1024 * 1024;
/// Maximum live file handles per VFS.
pub const MAX_FILE_HANDLES: usize = 256;
/// Maximum payload bytes reserved by concurrent reads in one VFS.
pub const MAX_PENDING_READ_BYTES: usize = 128 * 1024 * 1024;
/// Maximum entries one directory listing returns.
pub const MAX_DIRECTORY_ENTRIES: usize = 4096;

/// What one virtual path currently names.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EntryMetadata {
    /// The stored name of every component below the drive root, in the letter
    /// case recorded by the layer that provides it. Empty for the drive root.
    pub components: Vec<String>,
    /// Whether the entry is a directory.
    pub is_directory: bool,
    /// Byte length of a file; zero for a directory.
    pub len: u64,
    /// Whether the writable overlay, rather than a package mount, provides
    /// the entry. A directory both hold is the package's.
    pub from_overlay: bool,
}

/// One name in a directory listing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DirectoryEntry {
    /// The stored name, in the letter case recorded by its layer.
    pub name: String,
    /// Whether the entry is a directory.
    pub is_directory: bool,
    /// Byte length of a file; zero for a directory.
    pub len: u64,
}

/// Errors reported by the package VFS.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum VfsError {
    /// Virtual path syntax or a host path component is invalid.
    InvalidPath,
    /// No mount exists for the requested drive.
    DriveNotMounted,
    /// The file or directory does not exist.
    NotFound,
    /// The target is not a regular file.
    NotFile,
    /// The file exceeds the host package-file bound.
    FileTooLarge,
    /// Too many mounts were supplied or a drive was mounted twice.
    InvalidMount(&'static str),
    /// The VFS or file handle has expired.
    HandleExpired,
    /// The bounded file-handle table is full.
    TooManyHandles,
    /// Concurrent reads would exceed the VFS memory budget.
    ReadBudgetExceeded,
    /// A write would exceed the user-overlay total byte bound.
    OverlayByteLimit,
    /// A write would exceed the user-overlay file-count bound.
    OverlayFileLimit,
    /// The name to be created is already taken.
    AlreadyExists,
    /// The target of a directory operation is not a directory.
    NotDirectory,
    /// A listing or the overlay would exceed its directory bound.
    DirectoryLimit,
    /// Host I/O failed; only the error kind is retained.
    Io(io::ErrorKind),
}

impl fmt::Display for VfsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidPath => f.write_str("invalid or escaping package virtual path"),
            Self::DriveNotMounted => f.write_str("package drive is not mounted"),
            Self::NotFound => f.write_str("package path not found"),
            Self::NotFile => f.write_str("package target is not a regular file"),
            Self::FileTooLarge => f.write_str("package file exceeds the 64 MiB bound"),
            Self::InvalidMount(reason) => write!(f, "invalid package mount: {reason}"),
            Self::HandleExpired => f.write_str("package VFS or file handle has expired"),
            Self::TooManyHandles => f.write_str("package file-handle limit reached"),
            Self::ReadBudgetExceeded => f.write_str("package read memory budget exceeded"),
            Self::OverlayByteLimit => f.write_str("user overlay total byte budget exceeded"),
            Self::OverlayFileLimit => f.write_str("user overlay file-count budget exceeded"),
            Self::AlreadyExists => f.write_str("package path already exists"),
            Self::NotDirectory => f.write_str("package target is not a directory"),
            Self::DirectoryLimit => f.write_str("package directory bound exceeded"),
            Self::Io(kind) => write!(f, "package I/O error: {kind:?}"),
        }
    }
}
impl std::error::Error for VfsError {}

/// Result type used by this crate.
pub type Result<T> = std::result::Result<T, VfsError>;

fn io_error(error: io::Error) -> VfsError {
    VfsError::Io(error.kind())
}

/// One immutable package mount. The drive letter is ASCII case-insensitive.
#[derive(Clone, Debug)]
pub struct PackageMount {
    /// ASCII drive letter without the colon, conventionally `D` or `T`.
    pub drive: char,
    /// Dedicated host package directory. It is canonicalized when the VFS is built.
    pub root: PathBuf,
}

struct MountInner {
    drive: char,
    root: PathBuf,
}

struct VfsInner {
    mounts: Vec<MountInner>,
    active: AtomicBool,
    open_handles: AtomicUsize,
    pending_read_bytes: AtomicUsize,
}

impl VfsInner {
    fn active(&self) -> Result<()> {
        if self.active.load(Ordering::SeqCst) {
            Ok(())
        } else {
            Err(VfsError::HandleExpired)
        }
    }

    fn acquire_handle(&self) -> Result<()> {
        self.active()?;
        let mut count = self.open_handles.load(Ordering::SeqCst);
        loop {
            if count >= MAX_FILE_HANDLES {
                return Err(VfsError::TooManyHandles);
            }
            match self.open_handles.compare_exchange_weak(
                count,
                count + 1,
                Ordering::SeqCst,
                Ordering::SeqCst,
            ) {
                Ok(_) => return Ok(()),
                Err(actual) => count = actual,
            }
        }
    }

    fn release_handle(&self) {
        self.open_handles.fetch_sub(1, Ordering::SeqCst);
    }

    fn acquire_read_budget(&self, bytes: u64) -> Result<ReadBudget<'_>> {
        let bytes = usize::try_from(bytes).map_err(|_| VfsError::FileTooLarge)?;
        let mut count = self.pending_read_bytes.load(Ordering::SeqCst);
        loop {
            let Some(next) = count.checked_add(bytes) else {
                return Err(VfsError::ReadBudgetExceeded);
            };
            if next > MAX_PENDING_READ_BYTES {
                return Err(VfsError::ReadBudgetExceeded);
            }
            match self.pending_read_bytes.compare_exchange_weak(
                count,
                next,
                Ordering::SeqCst,
                Ordering::SeqCst,
            ) {
                Ok(_) => return Ok(ReadBudget { vfs: self, bytes }),
                Err(actual) => count = actual,
            }
        }
    }
}

struct ReadBudget<'a> {
    vfs: &'a VfsInner,
    bytes: usize,
}

impl Drop for ReadBudget<'_> {
    fn drop(&mut self) {
        self.vfs
            .pending_read_bytes
            .fetch_sub(self.bytes, Ordering::SeqCst);
    }
}

#[derive(Debug)]
struct ParsedPath {
    drive: char,
    components: Vec<String>,
}

fn parse_virtual_path(path: &str) -> Result<ParsedPath> {
    if path.is_empty() || path.len() > MAX_PATH_BYTES || path.chars().any(char::is_control) {
        return Err(VfsError::InvalidPath);
    }
    let bytes = path.as_bytes();
    if bytes.len() < 3 || bytes[1] != b':' || !bytes[0].is_ascii_alphabetic() {
        return Err(VfsError::InvalidPath);
    }
    if !matches!(bytes[2], b'\\' | b'/') {
        return Err(VfsError::InvalidPath);
    }
    let relative = &path[3..];
    let mut components = Vec::new();
    for component in relative.split(['\\', '/']) {
        if component.is_empty() {
            continue;
        }
        if component == "." || component == ".." {
            return Err(VfsError::InvalidPath);
        }
        components.push(component.to_owned());
        if components.len() > MAX_PATH_COMPONENTS {
            return Err(VfsError::InvalidPath);
        }
    }
    Ok(ParsedPath {
        drive: bytes[0].to_ascii_uppercase() as char,
        components,
    })
}

fn folded(text: &str) -> String {
    text.to_lowercase()
}

fn lookup_component(directory: &Path, wanted: &str) -> Result<PathBuf> {
    let entries = fs::read_dir(directory).map_err(io_error)?;
    let folded_wanted = folded(wanted);
    let mut found = None;
    for entry in entries {
        let entry = entry.map_err(io_error)?;
        let name = entry.file_name();
        let Some(text) = name.to_str() else {
            continue;
        };
        if folded(text) == folded_wanted {
            if found.is_some() {
                return Err(VfsError::InvalidPath);
            }
            found = Some(entry.path());
        }
    }
    found.ok_or(VfsError::NotFound)
}

fn reject_symlink(path: &Path) -> Result<()> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() => Err(VfsError::InvalidPath),
        Ok(_) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(io_error(error)),
    }
}

fn resolve(mount: &MountInner, parsed: &ParsedPath) -> Result<PathBuf> {
    reject_symlink(&mount.root)?;
    let mut current = mount.root.clone();
    let last = parsed.components.len().saturating_sub(1);
    for (index, component) in parsed.components.iter().enumerate() {
        current = lookup_component(&current, component)?;
        reject_symlink(&current)?;
        let metadata = fs::symlink_metadata(&current).map_err(io_error)?;
        if index != last && !metadata.is_dir() {
            return Err(VfsError::NotFound);
        }
    }
    if !current.starts_with(&mount.root) {
        return Err(VfsError::InvalidPath);
    }
    Ok(current)
}

/// The names of `path` below `root`, as the host volume records them.
fn stored_components(root: &Path, path: &Path) -> Result<Vec<String>> {
    path.strip_prefix(root)
        .map_err(|_| VfsError::InvalidPath)?
        .components()
        .map(|component| {
            component
                .as_os_str()
                .to_str()
                .map(str::to_owned)
                .ok_or(VfsError::InvalidPath)
        })
        .collect()
}

/// A caller-supplied root without trailing separators or interior `.`
/// components. `symlink_metadata("link/")` follows the link, so the symlink
/// check must see the name itself.
fn named_root(path: &Path) -> PathBuf {
    path.components().collect()
}

/// Immutable read-only multi-package mount table.
pub struct PackageVfs {
    inner: Arc<VfsInner>,
}

impl PackageVfs {
    /// Builds a validated immutable mount table.
    pub fn new(mounts: Vec<PackageMount>) -> Result<Self> {
        if mounts.is_empty() || mounts.len() > MAX_MOUNTS {
            return Err(VfsError::InvalidMount("one to sixteen mounts are required"));
        }
        let mut validated = Vec::with_capacity(mounts.len());
        for mount in mounts {
            if !mount.drive.is_ascii_alphabetic() {
                return Err(VfsError::InvalidMount("drive must be one ASCII letter"));
            }
            let drive = mount.drive.to_ascii_uppercase();
            if validated
                .iter()
                .any(|existing: &MountInner| existing.drive == drive)
            {
                return Err(VfsError::InvalidMount("duplicate drive letter"));
            }
            let requested = named_root(&mount.root);
            reject_symlink(&requested)?;
            let root = requested.canonicalize().map_err(io_error)?;
            if !root.is_dir() {
                return Err(VfsError::InvalidMount("mount root is not a directory"));
            }
            reject_symlink(&root)?;
            validated.push(MountInner { drive, root });
        }
        Ok(Self {
            inner: Arc::new(VfsInner {
                mounts: validated,
                active: AtomicBool::new(true),
                open_handles: AtomicUsize::new(0),
                pending_read_bytes: AtomicUsize::new(0),
            }),
        })
    }

    /// Closes the table and expires all file handles derived from it.
    pub fn close(&self) {
        self.inner.active.store(false, Ordering::SeqCst);
    }

    fn mount(&self, drive: char) -> Result<&MountInner> {
        self.inner
            .mounts
            .iter()
            .find(|mount| mount.drive == drive)
            .ok_or(VfsError::DriveNotMounted)
    }

    /// Resolves and opens a regular package file without reading it.
    pub fn open_file(&self, path: &str) -> Result<PackageFile> {
        self.inner.active()?;
        let parsed = parse_virtual_path(path)?;
        let mount = self.mount(parsed.drive)?;
        let host_path = resolve(mount, &parsed)?;
        let metadata = fs::metadata(&host_path).map_err(io_error)?;
        if !metadata.is_file() {
            return Err(VfsError::NotFile);
        }
        if metadata.len() > MAX_FILE_BYTES {
            return Err(VfsError::FileTooLarge);
        }
        let file = File::open(&host_path).map_err(io_error)?;
        self.inner.acquire_handle()?;
        Ok(PackageFile {
            vfs: Arc::clone(&self.inner),
            file: Mutex::new(file),
            size: metadata.len(),
            active: AtomicBool::new(true),
        })
    }

    /// Reads one complete bounded regular file.
    pub fn read_file(&self, path: &str) -> Result<Vec<u8>> {
        self.open_file(path)?.read_all()
    }

    /// Reports what a virtual path names without opening or reading it. The
    /// drive root is a directory.
    pub fn metadata(&self, path: &str) -> Result<EntryMetadata> {
        self.inner.active()?;
        let parsed = parse_virtual_path(path)?;
        let mount = self.mount(parsed.drive)?;
        let host_path = resolve(mount, &parsed)?;
        let metadata = fs::symlink_metadata(&host_path).map_err(io_error)?;
        if !metadata.is_dir() && !metadata.is_file() {
            return Err(VfsError::InvalidPath);
        }
        Ok(EntryMetadata {
            components: stored_components(&mount.root, &host_path)?,
            is_directory: metadata.is_dir(),
            len: if metadata.is_file() {
                metadata.len()
            } else {
                0
            },
            from_overlay: false,
        })
    }

    /// Lists one directory, sorted by case-folded name. Symlinks, other
    /// non-regular entries, names that are not UTF-8 and the overlay's own
    /// marker namespace are left out, as none of them can be opened.
    pub fn read_directory(&self, path: &str) -> Result<Vec<DirectoryEntry>> {
        self.inner.active()?;
        let parsed = parse_virtual_path(path)?;
        let mount = self.mount(parsed.drive)?;
        let host_path = resolve(mount, &parsed)?;
        if !fs::symlink_metadata(&host_path).map_err(io_error)?.is_dir() {
            return Err(VfsError::NotDirectory);
        }
        let mut listing = Vec::new();
        for entry in fs::read_dir(&host_path).map_err(io_error)? {
            let entry = entry.map_err(io_error)?;
            let Ok(name) = entry.file_name().into_string() else {
                continue;
            };
            if overlay::is_reserved_component_name(&name) {
                continue;
            }
            let file_type = entry.file_type().map_err(io_error)?;
            if !file_type.is_dir() && !file_type.is_file() {
                continue;
            }
            if listing.len() >= MAX_DIRECTORY_ENTRIES {
                return Err(VfsError::DirectoryLimit);
            }
            let len = if file_type.is_file() {
                entry.metadata().map_err(io_error)?.len()
            } else {
                0
            };
            listing.push(DirectoryEntry {
                name,
                is_directory: file_type.is_dir(),
                len,
            });
        }
        listing.sort_by_cached_key(|entry| folded(&entry.name));
        Ok(listing)
    }
}

/// A closeable independent handle to one opened package file.
pub struct PackageFile {
    vfs: Arc<VfsInner>,
    file: Mutex<File>,
    size: u64,
    active: AtomicBool,
}

impl PackageFile {
    fn check_active(&self) -> Result<()> {
        self.vfs.active()?;
        if self.active.load(Ordering::SeqCst) {
            Ok(())
        } else {
            Err(VfsError::HandleExpired)
        }
    }

    /// Returns the file size captured when the handle opened.
    pub fn size(&self) -> Result<u64> {
        self.check_active()?;
        Ok(self.size)
    }

    /// Closes this handle. Closing is idempotent.
    pub fn close(&self) {
        if self.active.swap(false, Ordering::SeqCst) {
            self.vfs.release_handle();
        }
    }

    /// Reads the complete file from the beginning. Concurrent reads through
    /// one handle are serialized by its internal mutex.
    pub fn read_all(&self) -> Result<Vec<u8>> {
        self.check_active()?;
        let _budget = self.vfs.acquire_read_budget(self.size)?;
        let mut file = self
            .file
            .lock()
            .map_err(|_| VfsError::Io(io::ErrorKind::Other))?;
        file.seek(SeekFrom::Start(0)).map_err(io_error)?;
        let mut bytes = Vec::with_capacity(self.size as usize);
        (&mut *file)
            .take(MAX_FILE_BYTES.saturating_add(1))
            .read_to_end(&mut bytes)
            .map_err(io_error)?;
        if bytes.len() as u64 > MAX_FILE_BYTES {
            return Err(VfsError::FileTooLarge);
        }
        Ok(bytes)
    }
}

impl Drop for PackageFile {
    fn drop(&mut self) {
        self.close();
    }
}
