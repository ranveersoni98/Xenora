// SPDX-License-Identifier: GPL-3.0-or-later

//! Bounded read-only host package virtualization.
//!
//! This crate maps Windows-style drive paths such as `D:\data\config.bin` to
//! explicitly mounted, caller-selected host directories. It is an original
//! host middleware component, not a guest file ABI and not an authentic Xbox
//! package format. Mount contents are treated as immutable package data.

#![forbid(unsafe_code)]
#![deny(missing_docs)]

use std::collections::HashMap;
use std::ffi::OsString;
use std::fmt;
use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom};
#[cfg(unix)]
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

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

/// Most directory listings one VFS keeps. Past the bound lookups still work;
/// they simply re-read the directory. Mount content is immutable package data,
/// so one listing per directory is valid for the life of the table.
const MAX_CACHED_DIRECTORIES: usize = 1024;

/// One host directory entry: its exact name and the kind recorded by the read.
#[derive(Clone, Debug)]
struct ListedEntry {
    name: OsString,
    file_type: fs::FileType,
}

/// One directory's case-folded name index, built once from a single read.
///
/// A value of `None` means two or more host entries fold to the same name, so
/// looking that name up is ambiguous. Other names in the directory stay usable.
struct DirectoryListing {
    entries: HashMap<String, Option<ListedEntry>>,
}

#[cfg(test)]
static DIRECTORY_WALKS: AtomicUsize = AtomicUsize::new(0);
#[cfg(test)]
static SYMLINK_METADATA_CALLS: AtomicUsize = AtomicUsize::new(0);

struct VfsInner {
    mounts: Vec<MountInner>,
    active: AtomicBool,
    open_handles: AtomicUsize,
    pending_read_bytes: AtomicUsize,
    directories: Mutex<HashMap<PathBuf, Arc<DirectoryListing>>>,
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

/// A syntactically validated virtual path. Components are re-split from
/// `relative` during resolution so parsing allocates nothing.
struct VirtualPath<'a> {
    drive: char,
    relative: &'a str,
}

fn components(relative: &str) -> impl Iterator<Item = &str> {
    relative.split(['\\', '/']).filter(|part| !part.is_empty())
}

fn parse_virtual_path(path: &str) -> Result<VirtualPath<'_>> {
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
    let mut count = 0usize;
    for component in components(relative) {
        if component == "." || component == ".." {
            return Err(VfsError::InvalidPath);
        }
        count += 1;
        if count > MAX_PATH_COMPONENTS {
            return Err(VfsError::InvalidPath);
        }
    }
    Ok(VirtualPath {
        drive: bytes[0].to_ascii_uppercase() as char,
        relative,
    })
}

fn folded(text: &str) -> String {
    text.to_lowercase()
}

fn list_directory(directory: &Path) -> Result<DirectoryListing> {
    #[cfg(test)]
    DIRECTORY_WALKS.fetch_add(1, Ordering::SeqCst);
    let entries = fs::read_dir(directory).map_err(io_error)?;
    let mut listed: HashMap<String, Option<ListedEntry>> = HashMap::new();
    for entry in entries {
        let entry = entry.map_err(io_error)?;
        let name = entry.file_name();
        let Some(text) = name.to_str() else {
            continue;
        };
        let file_type = entry.file_type().map_err(io_error)?;
        listed
            .entry(folded(text))
            .and_modify(|slot| *slot = None)
            .or_insert(Some(ListedEntry { name, file_type }));
    }
    Ok(DirectoryListing { entries: listed })
}

fn find_entry(listing: &DirectoryListing, folded_wanted: &str) -> Result<Option<ListedEntry>> {
    match listing.entries.get(folded_wanted) {
        Some(Some(entry)) => Ok(Some(entry.clone())),
        Some(None) => Err(VfsError::InvalidPath),
        None => Ok(None),
    }
}

fn symlink_metadata(path: &Path) -> io::Result<fs::Metadata> {
    #[cfg(test)]
    SYMLINK_METADATA_CALLS.fetch_add(1, Ordering::SeqCst);
    fs::symlink_metadata(path)
}

fn reject_symlink(path: &Path) -> Result<()> {
    match symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() => Err(VfsError::InvalidPath),
        Ok(_) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(io_error(error)),
    }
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
            reject_symlink(&mount.root)?;
            let root = mount.root.canonicalize().map_err(io_error)?;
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
                directories: Mutex::new(HashMap::new()),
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

    fn cache_poisoned() -> VfsError {
        VfsError::Io(io::ErrorKind::Other)
    }

    /// One listing per directory, read lazily. The documented model treats
    /// mounted package content as immutable while the table is alive.
    fn cached_listing(&self, directory: &Path) -> Result<Option<Arc<DirectoryListing>>> {
        let cache = self
            .inner
            .directories
            .lock()
            .map_err(|_| Self::cache_poisoned())?;
        Ok(cache.get(directory).map(Arc::clone))
    }

    /// Reads a directory afresh and replaces any cached copy. An already
    /// cached directory is always stored again; a new one respects the bound.
    fn refresh_listing(&self, directory: &Path) -> Result<Arc<DirectoryListing>> {
        let listing = Arc::new(list_directory(directory)?);
        let mut cache = self
            .inner
            .directories
            .lock()
            .map_err(|_| Self::cache_poisoned())?;
        if cache.contains_key(directory) || cache.len() < MAX_CACHED_DIRECTORIES {
            cache.insert(directory.to_path_buf(), Arc::clone(&listing));
        }
        Ok(listing)
    }

    fn lookup_component(&self, directory: &Path, wanted: &str) -> Result<ListedEntry> {
        let folded_wanted = folded(wanted);
        if let Some(listing) = self.cached_listing(directory)? {
            if let Some(name) = find_entry(&listing, &folded_wanted)? {
                return Ok(name);
            }
            // The cached listing may predate an entry created after the VFS
            // was built, so a miss re-reads once before reporting absence.
            let listing = self.refresh_listing(directory)?;
            return find_entry(&listing, &folded_wanted)?.ok_or(VfsError::NotFound);
        }
        let listing = self.refresh_listing(directory)?;
        find_entry(&listing, &folded_wanted)?.ok_or(VfsError::NotFound)
    }

    /// Walks each component once, rejecting symlinks and returning the final
    /// metadata so opening does not stat the target a second time.
    fn resolve(&self, mount: &MountInner, relative: &str) -> Result<(PathBuf, fs::Metadata)> {
        reject_symlink(&mount.root)?;
        let mut current = mount.root.clone();
        let mut walked = components(relative).peekable();
        let mut metadata = None;
        while let Some(component) = walked.next() {
            let entry = self.lookup_component(&current, component)?;
            current.push(entry.name);
            if walked.peek().is_some() {
                // The listing already recorded this entry's kind, so the walk
                // rejects symlinks and non-directories without another stat.
                if entry.file_type.is_symlink() {
                    return Err(VfsError::InvalidPath);
                }
                if !entry.file_type.is_dir() {
                    return Err(VfsError::NotFound);
                }
            } else {
                let found = symlink_metadata(&current).map_err(io_error)?;
                if found.file_type().is_symlink() {
                    return Err(VfsError::InvalidPath);
                }
                metadata = Some(found);
            }
        }
        if !current.starts_with(&mount.root) {
            return Err(VfsError::InvalidPath);
        }
        let metadata = match metadata {
            Some(metadata) => metadata,
            None => symlink_metadata(&current).map_err(io_error)?,
        };
        Ok((current, metadata))
    }

    /// Resolves and opens a regular package file without reading it.
    pub fn open_file(&self, path: &str) -> Result<PackageFile> {
        self.inner.active()?;
        let parsed = parse_virtual_path(path)?;
        let mount = self.mount(parsed.drive)?;
        let (host_path, metadata) = self.resolve(mount, parsed.relative)?;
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

    /// Reads up to `len` bytes starting at `offset` without moving the
    /// handle's sequential cursor.
    ///
    /// The range is clamped to the captured file size, so a range past the end
    /// returns a short read, and one entirely past the end returns an empty
    /// vector. Read memory is budgeted for the clamped length actually
    /// requested from the file, never for the whole file.
    pub fn read_at(&self, offset: u64, len: usize) -> Result<Vec<u8>> {
        self.check_active()?;
        let available = self.size.saturating_sub(offset);
        let to_read = (len as u64).min(available) as usize;
        if to_read == 0 {
            return Ok(Vec::new());
        }
        let _budget = self.vfs.acquire_read_budget(to_read as u64)?;
        let mut bytes = vec![0u8; to_read];
        #[cfg(unix)]
        {
            // The mutex only guards the sequential cursor used by `read_all`.
            // Duplicate the descriptor under it and then perform the positional
            // reads after releasing it, so neither read waits on the other.
            let file = {
                let locked = self
                    .file
                    .lock()
                    .map_err(|_| VfsError::Io(io::ErrorKind::Other))?;
                locked.try_clone().map_err(io_error)?
            };
            let mut filled = 0;
            while filled < to_read {
                let read = file
                    .read_at(&mut bytes[filled..], offset + filled as u64)
                    .map_err(io_error)?;
                if read == 0 {
                    break;
                }
                filled += read;
            }
            bytes.truncate(filled);
        }
        #[cfg(not(unix))]
        {
            let mut file = self
                .file
                .lock()
                .map_err(|_| VfsError::Io(io::ErrorKind::Other))?;
            file.seek(SeekFrom::Start(offset)).map_err(io_error)?;
            let mut filled = 0;
            while filled < to_read {
                let read = file.read(&mut bytes[filled..]).map_err(io_error)?;
                if read == 0 {
                    break;
                }
                filled += read;
            }
            bytes.truncate(filled);
        }
        Ok(bytes)
    }
}

impl Drop for PackageFile {
    fn drop(&mut self) {
        self.close();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    static NEXT_TEMP: AtomicUsize = AtomicUsize::new(0);

    struct TempRoot(PathBuf);

    impl TempRoot {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!(
                "xenora-package-vfs-unit-{}-{}",
                std::process::id(),
                NEXT_TEMP.fetch_add(1, Ordering::SeqCst)
            ));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TempRoot {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn walks() -> usize {
        DIRECTORY_WALKS.load(Ordering::SeqCst)
    }

    fn reset_walks() {
        DIRECTORY_WALKS.store(0, Ordering::SeqCst);
    }

    fn metadata_calls() -> usize {
        SYMLINK_METADATA_CALLS.load(Ordering::SeqCst)
    }

    fn reset_metadata_calls() {
        SYMLINK_METADATA_CALLS.store(0, Ordering::SeqCst);
    }

    #[test]
    fn cached_listings_are_map_lookups_and_clear_with_the_package_generation() {
        let temp = TempRoot::new();
        let root = temp.0.join("game");
        fs::create_dir_all(root.join("Assets/Deep")).unwrap();
        fs::write(root.join("Assets/Deep/Config.bin"), b"config").unwrap();
        let canonical = root.canonicalize().unwrap();

        let vfs = PackageVfs::new(vec![PackageMount {
            drive: 'D',
            root: root.clone(),
        }])
        .unwrap();
        let mount = vfs.mount('D').unwrap();

        reset_walks();
        reset_metadata_calls();
        let (cold, cold_metadata) = vfs.resolve(mount, r"Assets\Deep\Config.bin").unwrap();
        assert_eq!(walks(), 3, "root, Assets and Deep are each read once");
        assert_eq!(
            metadata_calls(),
            2,
            "only the mount root and the final target are stat'd"
        );
        assert_eq!(cold, canonical.join("Assets/Deep/Config.bin"));
        assert!(cold_metadata.is_file());

        reset_walks();
        reset_metadata_calls();
        let (warm, _) = vfs.resolve(mount, r"assets\DEEP\config.BIN").unwrap();
        assert_eq!(walks(), 0, "a repeated open performs no directory walks");
        assert_eq!(metadata_calls(), 2, "a warm open stats the same two paths");
        assert_eq!(warm, cold);

        let next = PackageVfs::new(vec![PackageMount { drive: 'D', root }]).unwrap();
        let next_mount = next.mount('D').unwrap();
        reset_walks();
        reset_metadata_calls();
        let (next_path, _) = next.resolve(next_mount, r"Assets\Deep\Config.bin").unwrap();
        assert_eq!(
            walks(),
            3,
            "a new package generation starts with no listings"
        );
        assert_eq!(
            metadata_calls(),
            2,
            "a cold generation stats the same two paths"
        );
        assert_eq!(next_path, cold);

        let dir_type = fs::metadata(&canonical).unwrap().file_type();
        let mut entries = HashMap::new();
        entries.insert("dup.txt".to_owned(), None);
        entries.insert(
            "ok.txt".to_owned(),
            Some(ListedEntry {
                name: OsString::from("OK.txt"),
                file_type: dir_type,
            }),
        );
        let listing = DirectoryListing { entries };
        assert_eq!(
            find_entry(&listing, "dup.txt").unwrap_err(),
            VfsError::InvalidPath
        );
        assert_eq!(
            find_entry(&listing, "ok.txt")
                .unwrap()
                .map(|entry| entry.name),
            Some(OsString::from("OK.txt"))
        );
        assert!(find_entry(&listing, "absent").unwrap().is_none());

        for path in [r"D:\Assets\..\Deep\Config.bin", r"D:\Assets\.\Config.bin"] {
            let first = vfs.open_file(path).err().unwrap();
            let second = vfs.open_file(path).err().unwrap();
            assert_eq!(first, VfsError::InvalidPath, "{path}");
            assert_eq!(second, first, "{path}");
        }

        for path in [r"D:\Assets\Deep\Config.bin\child", r"D:\Assets\missing.bin"] {
            let first = vfs.open_file(path).err().unwrap();
            let second = vfs.open_file(path).err().unwrap();
            assert_eq!(first, VfsError::NotFound, "{path}");
            assert_eq!(second, first, "{path}");
        }

        #[cfg(unix)]
        {
            let outside = temp.0.join("outside");
            fs::create_dir_all(&outside).unwrap();
            fs::write(outside.join("secret.txt"), b"secret").unwrap();
            std::os::unix::fs::symlink(outside.join("secret.txt"), temp.0.join("game/link.txt"))
                .unwrap();
            std::os::unix::fs::symlink(&outside, temp.0.join("game/linkdir")).unwrap();

            for path in [r"D:\link.txt", r"D:\linkdir\secret.txt"] {
                let first = vfs.open_file(path).err().unwrap();
                let second = vfs.open_file(path).err().unwrap();
                assert_eq!(first, VfsError::InvalidPath, "{path}");
                assert_eq!(second, first, "{path}");
            }
        }
    }
}
