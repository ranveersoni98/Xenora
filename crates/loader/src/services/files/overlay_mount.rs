// SPDX-License-Identifier: GPL-3.0-or-later

//! The optional package drive `P:`: one host package directory that is never
//! written, optionally under a copy-on-write overlay directory, both served by
//! `xenora-package-vfs`. The synthetic `C:` drive is unaffected, and nothing
//! here runs unless a host mounts the drive.
//!
//! Open files are cached in memory. The overlay is written when a file is
//! created, truncated, deleted or moved, on `FlushFileBuffers` and `_commit`,
//! when a handle, descriptor or stream on the file closes, and on
//! [`ServicesState::sync_package_drive`]. A file that a writer opened but did
//! not change is not copied into the overlay.

use super::super::crt_files::{EACCES, EEXIST, ENOENT, ENOSPC};
use super::super::{
    ERROR_ACCESS_DENIED, ERROR_INVALID_HANDLE, ERROR_NOT_ENOUGH_MEMORY, ERROR_NOT_SUPPORTED,
    GuestObject, ObjectState, ServicesState,
};
use super::{
    ALREADY_EXISTS, DISK_FULL, DriveEntry, EPOCH_FILETIME3, FILE_EXISTS, FILE_NOT_FOUND,
    INVALID_NAME, OpenFile, PATH_NOT_FOUND, SHARING_VIOLATION, SearchEntry, WRITE,
    WRITE_ATTRIBUTES, is_nul_path, share_mask, valid_component, wildcard_match,
};
use crate::memory::{GuestMemory, MemoryError, SparsePageStorage};
use std::collections::BTreeMap;
use std::collections::hash_map::DefaultHasher;
use std::hash::Hasher;
use std::path::PathBuf;
use std::sync::atomic::AtomicU64;
use std::sync::{Arc, Mutex, MutexGuard, TryLockError};
use xenora_package_vfs::{
    DirectoryEntry, EntryMetadata, MAX_FILE_BYTES, MAX_OVERLAY_FILE_BYTES, MAX_OVERLAY_TOTAL_BYTES,
    MAX_PATH_BYTES, MAX_PATH_COMPONENTS, PackageMount, PackageVfs, UserOverlayVfs, VfsError,
};

/// The drive letter a mounted package appears on.
pub const PACKAGE_DRIVE: char = 'P';
/// Bytes of package files the loader keeps cached at once.
pub const MAX_PACKAGE_CACHED_BYTES: u64 = 256 * 1024 * 1024;
/// Package files the loader keeps cached at once.
pub const MAX_PACKAGE_CACHED_FILES: usize = 512;

/// UTF-16 units, or bytes, of a package path without the `\\?\` prefix,
/// the terminator included.
const PLAIN_PATH_UNITS: u64 = 260;
const ERROR_NOT_SAME_DEVICE: u32 = 17;
const ERROR_FILE_TOO_LARGE: u32 = 223;
const ERROR_IO_DEVICE: u32 = 1117;
const EXDEV: u32 = 18;
const ATTRIBUTE_DIRECTORY: u32 = 0x10;
const ATTRIBUTE_NORMAL: u32 = 0x80;

/// The host directories behind the package drive. The host chooses both; a
/// guest can neither name them nor reach outside them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PackageDriveConfig {
    /// Directory holding the package. It is never written.
    pub package_root: PathBuf,
    /// Dedicated directory receiving every change, disjoint from the package.
    /// Without one the drive is read-only.
    pub overlay_root: Option<PathBuf>,
}

/// Why the host could not mount or synchronize the package drive.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PackageDriveError {
    /// A package drive is already mounted.
    AlreadyMounted,
    /// The host directories were refused.
    Mount(VfsError),
    /// Cached content could not be written to the overlay.
    Commit {
        /// The guest path of the file that stayed uncommitted.
        path: String,
        /// What the overlay refused.
        error: VfsError,
    },
}

impl std::fmt::Display for PackageDriveError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::AlreadyMounted => f.write_str("a package drive is already mounted"),
            Self::Mount(error) => write!(f, "package drive refused: {error}"),
            Self::Commit { path, error } => {
                write!(f, "could not write {path} to the overlay: {error}")
            }
        }
    }
}

impl std::error::Error for PackageDriveError {}

/// The Win32 error a refusal of the package layers is reported as.
fn error_code(error: &VfsError) -> u32 {
    match error {
        VfsError::NotFound => FILE_NOT_FOUND,
        VfsError::NotDirectory | VfsError::DriveNotMounted => PATH_NOT_FOUND,
        VfsError::AlreadyExists => ALREADY_EXISTS,
        VfsError::FileTooLarge => ERROR_FILE_TOO_LARGE,
        VfsError::OverlayByteLimit | VfsError::OverlayFileLimit | VfsError::DirectoryLimit => {
            DISK_FULL
        }
        VfsError::TooManyHandles | VfsError::ReadBudgetExceeded => ERROR_NOT_ENOUGH_MEMORY,
        VfsError::HandleExpired => ERROR_INVALID_HANDLE,
        VfsError::InvalidPath | VfsError::NotFile | VfsError::InvalidMount(_) => {
            ERROR_ACCESS_DENIED
        }
        VfsError::Io(std::io::ErrorKind::PermissionDenied) => ERROR_ACCESS_DENIED,
        VfsError::Io(std::io::ErrorKind::NotFound) => FILE_NOT_FOUND,
        VfsError::Io(_) => ERROR_IO_DEVICE,
    }
}

/// The `errno` form of a package refusal, for the C runtime.
fn errno(code: u32) -> u32 {
    match code {
        FILE_NOT_FOUND | PATH_NOT_FOUND => ENOENT,
        FILE_EXISTS | ALREADY_EXISTS => EEXIST,
        DISK_FULL | ERROR_FILE_TOO_LARGE => ENOSPC,
        ERROR_NOT_SAME_DEVICE => EXDEV,
        _ => EACCES,
    }
}

// ---- guest path rules ----

/// The part of a name after `P:`, and whether the literal `\\?\` form
/// introduced it. `None` when the name addresses something else.
fn drive_tail(name: &str) -> Option<(bool, &str)> {
    let (literal, rest) = match name.strip_prefix("\\\\?\\") {
        Some(rest) => (true, rest),
        None => (false, name),
    };
    let bytes = rest.as_bytes();
    (bytes.len() >= 2 && bytes[0].eq_ignore_ascii_case(&(PACKAGE_DRIVE as u8)) && bytes[1] == b':')
        .then(|| (literal, &rest[2..]))
}

/// A name the package drive resolves. The NUL device is not one: it resolves
/// in any directory of any drive, as the synthetic drive already models.
fn is_package_name(name: &str) -> bool {
    drive_tail(name).is_some() && !is_nul_path(&name.replace('/', "\\").to_lowercase())
}

/// Whether a stored drive key names a package file. Synthetic `C:` keys hold
/// no colon outside the NUL device.
pub(in crate::services) fn is_package_key(path: &str) -> bool {
    let bytes = path.as_bytes();
    bytes.len() >= 3
        && bytes[0].eq_ignore_ascii_case(&(PACKAGE_DRIVE as u8))
        && bytes[1] == b':'
        && bytes[2] == b'\\'
        && !is_nul_path(&path.to_lowercase())
}

/// A parsed package path: the components below the drive root, spelled as the
/// guest spelled them.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct PackagePath {
    components: Vec<String>,
    /// The name ended in a separator, so it can only name a directory.
    trailing: bool,
}

/// The overlay's own marker and temporary names, which no guest name may use.
fn is_reserved(component: &str) -> bool {
    let folded = component.to_lowercase();
    folded.starts_with(".xnwhiteout-") || folded.starts_with(".xnwrite-")
}

fn accepts(component: &str) -> bool {
    valid_component(&component.to_lowercase()) && !is_reserved(component)
}

fn join(components: &[String]) -> String {
    format!("{PACKAGE_DRIVE}:\\{}", components.join("\\"))
}

/// The case-folded identity of a file or directory, which handles, locks and
/// the cache use.
fn key_of(components: &[String]) -> String {
    join(components).to_lowercase()
}

/// Parses a name [`is_package_name`] accepted. A `..` that would climb above
/// the drive root is refused rather than clamped, and the literal `\\?\` form
/// takes neither forward slashes nor dot components.
pub(super) fn parse(name: &str) -> Result<PackagePath, u32> {
    let (literal, tail) = drive_tail(name).ok_or(INVALID_NAME)?;
    if name.len() > MAX_PATH_BYTES {
        return Err(INVALID_NAME);
    }
    let tail = if literal {
        tail.to_owned()
    } else {
        tail.replace('/', "\\")
    };
    // `P:` and `P:name` are relative to a per-drive directory nothing here
    // keeps.
    let tail = tail.strip_prefix('\\').ok_or(INVALID_NAME)?;
    let mut parts: Vec<&str> = tail.split('\\').collect();
    let trailing = parts.last() == Some(&"");
    if trailing {
        parts.pop();
    }
    let mut components: Vec<String> = Vec::new();
    for part in parts {
        match part {
            "." if !literal => {}
            ".." if !literal => {
                components.pop().ok_or(INVALID_NAME)?;
            }
            part if accepts(part) => components.push(part.to_owned()),
            _ => return Err(INVALID_NAME),
        }
        if components.len() > MAX_PATH_COMPONENTS {
            return Err(INVALID_NAME);
        }
    }
    Ok(PackagePath {
        components,
        trailing,
    })
}

/// The C runtime's form of a package name: normalized, in the guest's letter
/// case. The outer `None` means the name is not on the package drive, the
/// inner one that the drive rejects it.
pub(in crate::services) fn crt_name(name: &str) -> Option<Option<String>> {
    if !is_package_name(name) {
        return None;
    }
    Some(parse(name).ok().map(|path| {
        format!(
            "{}:\\{}",
            PACKAGE_DRIVE.to_ascii_lowercase(),
            path.components.join("\\")
        )
    }))
}

/// The raw guest name when it addresses the mounted package drive: `None`
/// sends the caller down the unchanged synthetic-drive path, `Some(None)` is a
/// package name that cannot be read as a string. Only the few units of the
/// drive prefix are inspected before that decision.
pub(super) fn package_name(
    state: &ServicesState,
    memory: &GuestMemory,
    address: u64,
    narrow: bool,
) -> Result<Option<Option<String>>, MemoryError> {
    if address == 0 || !state.package_mounted() {
        return Ok(None);
    }
    let unit = |index: u64| -> Result<u16, MemoryError> {
        let offset = if narrow { index } else { index * 2 };
        let slot = address.checked_add(offset).ok_or(MemoryError::Overflow)?;
        if narrow {
            memory.read_u8(slot).map(u16::from)
        } else {
            memory.read_u16(slot)
        }
    };
    let matches = |index: u64, expected: u8| -> Result<bool, MemoryError> {
        Ok(u8::try_from(unit(index)?).is_ok_and(|byte| byte.eq_ignore_ascii_case(&expected)))
    };
    let drive = PACKAGE_DRIVE as u8;
    let plain = matches(0, drive)? && matches(1, b':')?;
    let literal = !plain
        && matches(0, b'\\')?
        && matches(1, b'\\')?
        && matches(2, b'?')?
        && matches(3, b'\\')?
        && matches(4, drive)?
        && matches(5, b':')?;
    if !plain && !literal {
        return Ok(None);
    }
    let limit = if literal {
        MAX_PATH_BYTES as u64 + 1
    } else {
        PLAIN_PATH_UNITS
    };
    let mut units = Vec::new();
    for index in 0..limit {
        let value = unit(index)?;
        if value == 0 {
            let text = if narrow {
                let bytes = units.iter().map(|&unit| unit as u8).collect();
                String::from_utf8(bytes).ok()
            } else {
                String::from_utf16(&units).ok()
            };
            return Ok(match text {
                Some(text) if !is_package_name(&text) => None,
                other => Some(other),
            });
        }
        units.push(value);
    }
    Ok(Some(None))
}

/// Parses what [`package_name`] returned.
pub(super) fn parsed(name: Option<String>) -> Result<PackagePath, u32> {
    parse(&name.ok_or(INVALID_NAME)?)
}

// ---- the cached drive ----

enum Layers {
    ReadOnly(PackageVfs),
    Writable(UserOverlayVfs),
}

impl Layers {
    fn metadata(&self, path: &str) -> Result<EntryMetadata, VfsError> {
        match self {
            Self::ReadOnly(vfs) => vfs.metadata(path),
            Self::Writable(vfs) => vfs.metadata(path),
        }
    }

    fn read_directory(&self, path: &str) -> Result<Vec<DirectoryEntry>, VfsError> {
        match self {
            Self::ReadOnly(vfs) => vfs.read_directory(path),
            Self::Writable(vfs) => vfs.read_directory(path),
        }
    }

    fn read_file(&self, path: &str) -> Result<Vec<u8>, VfsError> {
        match self {
            Self::ReadOnly(vfs) => vfs.read_file(path),
            Self::Writable(vfs) => vfs.read_file(path),
        }
    }
}

/// The length and digest of file content, to tell whether the cache still
/// matches what the layers hold. Writes through a mapped view bypass every
/// service, so a flag set by the services could not.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Stamp {
    len: u64,
    digest: u64,
}

impl Stamp {
    fn of(bytes: &[u8]) -> Self {
        let mut hasher = DefaultHasher::new();
        hasher.write(bytes);
        Self {
            len: bytes.len() as u64,
            digest: hasher.finish(),
        }
    }
}

struct Node {
    /// Component names as the layers store them, which overlay writes reuse.
    components: Vec<String>,
    storage: Arc<Mutex<SparsePageStorage>>,
    /// What the layers hold for this file.
    committed: Stamp,
    /// Whether the overlay is the layer holding it.
    in_overlay: bool,
    /// Whether any writer opened it. Only then can the cache differ.
    writable: bool,
    /// Whether a service changed the cache since the last commit.
    dirty: bool,
}

impl Node {
    fn len(&self) -> u64 {
        self.storage.lock().expect("package file").len()
    }

    /// Bytes the overlay already accounts for this file.
    fn overlay_len(&self) -> u64 {
        if self.in_overlay {
            self.committed.len
        } else {
            0
        }
    }

    /// Whether a mapping still shares the content.
    fn shared(&self) -> bool {
        Arc::strong_count(&self.storage) > 1
    }

    fn empty(components: Vec<String>) -> Self {
        Self {
            components,
            storage: Arc::default(),
            committed: Stamp::of(&[]),
            in_overlay: true,
            writable: false,
            dirty: false,
        }
    }
}

/// What a package path currently names.
enum Found {
    File {
        components: Vec<String>,
        len: u64,
    },
    Directory {
        components: Vec<String>,
    },
    /// Nothing has the name; `parent` is the stored form of its directory,
    /// when that exists.
    Missing {
        parent: Option<Vec<String>>,
    },
}

pub(in crate::services) struct PackageDrive {
    layers: Layers,
    nodes: Mutex<BTreeMap<String, Node>>,
}

impl PackageDrive {
    fn new(config: &PackageDriveConfig) -> Result<Self, VfsError> {
        let mounts = vec![PackageMount {
            drive: PACKAGE_DRIVE,
            root: config.package_root.clone(),
        }];
        let layers = match &config.overlay_root {
            Some(overlay) => Layers::Writable(UserOverlayVfs::new(mounts, overlay)?),
            None => Layers::ReadOnly(PackageVfs::new(mounts)?),
        };
        Ok(Self {
            layers,
            nodes: Mutex::default(),
        })
    }

    fn nodes(&self) -> MutexGuard<'_, BTreeMap<String, Node>> {
        self.nodes.lock().expect("package file cache")
    }

    fn writable(&self) -> bool {
        matches!(self.layers, Layers::Writable(_))
    }

    /// The writable layer, or the refusal a read-only drive gives.
    fn overlay(&self) -> Result<&UserOverlayVfs, u32> {
        match &self.layers {
            Layers::Writable(overlay) => Ok(overlay),
            Layers::ReadOnly(_) => Err(ERROR_ACCESS_DENIED),
        }
    }

    fn lookup(&self, components: &[String]) -> Result<Found, u32> {
        match self.layers.metadata(&join(components)) {
            Ok(entry) if entry.is_directory => Ok(Found::Directory {
                components: entry.components,
            }),
            Ok(entry) => {
                let len = self
                    .nodes()
                    .get(&key_of(components))
                    .map_or(entry.len, Node::len);
                Ok(Found::File {
                    components: entry.components,
                    len,
                })
            }
            Err(VfsError::NotFound) => {
                let Some((_, above)) = components.split_last() else {
                    return Err(PATH_NOT_FOUND);
                };
                match self.layers.metadata(&join(above)) {
                    Ok(entry) if entry.is_directory => Ok(Found::Missing {
                        parent: Some(entry.components),
                    }),
                    Ok(_) | Err(VfsError::NotFound) => Ok(Found::Missing { parent: None }),
                    Err(error) => Err(error_code(&error)),
                }
            }
            Err(error) => Err(error_code(&error)),
        }
    }

    /// Makes room for `bytes` more cached content and one more file, dropping
    /// files that only readers used.
    fn admit(nodes: &mut BTreeMap<String, Node>, bytes: u64) -> Result<(), u32> {
        let fits = |nodes: &BTreeMap<String, Node>| {
            nodes.len() < MAX_PACKAGE_CACHED_FILES
                && nodes
                    .values()
                    .map(Node::len)
                    .sum::<u64>()
                    .saturating_add(bytes)
                    <= MAX_PACKAGE_CACHED_BYTES
        };
        if fits(nodes) {
            return Ok(());
        }
        nodes.retain(|_, node| node.writable || node.shared());
        if fits(nodes) {
            Ok(())
        } else {
            Err(ERROR_NOT_ENOUGH_MEMORY)
        }
    }

    /// The cached content of a file, read from the layers when absent.
    pub(super) fn storage(&self, path: &str) -> Result<Arc<Mutex<SparsePageStorage>>, u32> {
        let key = path.to_lowercase();
        let mut nodes = self.nodes();
        if let Some(node) = nodes.get(&key) {
            return Ok(Arc::clone(&node.storage));
        }
        let entry = self.layers.metadata(&key).map_err(|e| error_code(&e))?;
        if entry.is_directory {
            return Err(ERROR_ACCESS_DENIED);
        }
        if entry.len > MAX_FILE_BYTES {
            return Err(ERROR_FILE_TOO_LARGE);
        }
        Self::admit(&mut nodes, entry.len)?;
        let bytes = self.layers.read_file(&key).map_err(|e| error_code(&e))?;
        let mut content = SparsePageStorage::default();
        content
            .write_at(0, &bytes)
            .map_err(|_| ERROR_NOT_ENOUGH_MEMORY)?;
        let storage = Arc::new(Mutex::new(content));
        nodes.insert(
            key,
            Node {
                components: entry.components,
                storage: Arc::clone(&storage),
                committed: Stamp::of(&bytes),
                in_overlay: entry.from_overlay,
                writable: false,
                dirty: false,
            },
        );
        Ok(storage)
    }

    /// The length of a file, without loading its content: an open handle can
    /// answer even when the cache has no room to read the file again.
    pub(super) fn len(&self, path: &str) -> Result<u64, u32> {
        if let Some(node) = self.nodes().get(&path.to_lowercase()) {
            return Ok(node.len());
        }
        let entry = self.layers.metadata(path).map_err(|e| error_code(&e))?;
        if entry.is_directory {
            return Err(ERROR_ACCESS_DENIED);
        }
        Ok(entry.len)
    }

    fn mark_writable(&self, path: &str) {
        if let Some(node) = self.nodes().get_mut(&path.to_lowercase()) {
            node.writable = true;
        }
    }

    /// Admits a change that leaves the file at least `len` bytes long, before
    /// any byte of it is made: the file bound, the overlay's byte budget with
    /// every uncommitted change counted, and the cache bound.
    pub(super) fn reserve(
        &self,
        path: &str,
        len: u64,
    ) -> Result<Arc<Mutex<SparsePageStorage>>, u32> {
        let overlay = self.overlay()?;
        if len > MAX_OVERLAY_FILE_BYTES {
            return Err(DISK_FULL);
        }
        let storage = self.storage(path)?;
        let key = path.to_lowercase();
        let mut nodes = self.nodes();
        let mut projected = overlay.content_bytes();
        let mut cached = 0u64;
        for (other, node) in nodes.iter() {
            if *other != key {
                let size = node.len();
                cached = cached.saturating_add(size);
                if node.dirty {
                    projected = projected.saturating_add(size.saturating_sub(node.overlay_len()));
                }
            }
        }
        let node = nodes.get_mut(&key).ok_or(ERROR_INVALID_HANDLE)?;
        let current = node.len();
        let target = current.max(len);
        let before = if node.dirty {
            current.saturating_sub(node.overlay_len())
        } else {
            0
        };
        let after = target.saturating_sub(node.overlay_len());
        // Only a change that needs more room is refused: rewriting bytes
        // already admitted is not.
        if after > before && projected.saturating_add(after) > MAX_OVERLAY_TOTAL_BYTES {
            return Err(DISK_FULL);
        }
        if target > current && cached.saturating_add(target) > MAX_PACKAGE_CACHED_BYTES {
            return Err(ERROR_NOT_ENOUGH_MEMORY);
        }
        node.writable = true;
        node.dirty = true;
        Ok(storage)
    }

    /// Creates an empty file, committed at once so every view lists it.
    fn create(&self, components: Vec<String>) -> Result<(), u32> {
        let overlay = self.overlay()?;
        let mut nodes = self.nodes();
        Self::admit(&mut nodes, 0)?;
        overlay
            .write_file(&join(&components), &[])
            .map_err(|e| error_code(&e))?;
        nodes.insert(key_of(&components), Node::empty(components));
        Ok(())
    }

    /// Empties an existing file, committed at once.
    fn truncate(&self, components: Vec<String>) -> Result<(), u32> {
        let overlay = self.overlay()?;
        let key = key_of(&components);
        let mut nodes = self.nodes();
        if !nodes.contains_key(&key) {
            Self::admit(&mut nodes, 0)?;
        }
        overlay
            .write_file(&join(&components), &[])
            .map_err(|e| error_code(&e))?;
        let node = nodes.entry(key).or_insert_with(|| Node::empty(components));
        node.storage.lock().expect("package file").clear();
        node.committed = Stamp::of(&[]);
        node.in_overlay = true;
        node.dirty = false;
        Ok(())
    }

    fn commit_node(layers: &Layers, node: &mut Node) -> Result<(), VfsError> {
        let Layers::Writable(overlay) = layers else {
            return Ok(());
        };
        if !node.writable {
            return Ok(());
        }
        let bytes = node
            .storage
            .lock()
            .expect("package file")
            .to_vec_bounded(MAX_OVERLAY_FILE_BYTES as usize)
            .ok_or(VfsError::FileTooLarge)?;
        let stamp = Stamp::of(&bytes);
        if stamp != node.committed {
            overlay.write_file(&join(&node.components), &bytes)?;
            node.committed = stamp;
            node.in_overlay = true;
        }
        node.dirty = false;
        Ok(())
    }

    /// Writes one cached file to the overlay if it changed.
    fn commit(&self, path: &str) -> Result<(), u32> {
        match self.nodes().get_mut(&path.to_lowercase()) {
            Some(node) => Self::commit_node(&self.layers, node).map_err(|e| error_code(&e)),
            None => Ok(()),
        }
    }

    /// Commits a file whose handle or stream closed, then forgets it unless a
    /// handle or mapping still uses it. A failed commit keeps the content.
    fn release(&self, path: &str, handle_open: bool) -> Result<(), u32> {
        let key = path.to_lowercase();
        self.commit(&key)?;
        let mut nodes = self.nodes();
        if !handle_open && nodes.get(&key).is_some_and(|node| !node.shared()) {
            nodes.remove(&key);
        }
        Ok(())
    }

    pub(in crate::services) fn sync(&self) -> Result<(), PackageDriveError> {
        let mut first = None;
        for node in self.nodes().values_mut() {
            if let Err(error) = Self::commit_node(&self.layers, node) {
                first.get_or_insert_with(|| PackageDriveError::Commit {
                    path: join(&node.components),
                    error,
                });
            }
        }
        first.map_or(Ok(()), Err)
    }

    fn mapped(&self, path: &str) -> bool {
        self.nodes()
            .get(&path.to_lowercase())
            .is_some_and(Node::shared)
    }

    fn forget(&self, path: &str) {
        self.nodes().remove(&path.to_lowercase());
    }

    /// The content a move carries: the cache when it holds the file, else the
    /// layers.
    fn content(&self, components: &[String]) -> Result<Vec<u8>, u32> {
        if let Some(node) = self.nodes().get(&key_of(components)) {
            return node
                .storage
                .lock()
                .expect("package file")
                .to_vec_bounded(MAX_OVERLAY_FILE_BYTES as usize)
                .ok_or(ERROR_FILE_TOO_LARGE);
        }
        self.layers
            .read_file(&join(components))
            .map_err(|e| error_code(&e))
    }
}

// ---- host entry points ----

impl ServicesState {
    /// Mounts a host package directory on the guest drive `P:`, with an
    /// optional copy-on-write overlay. Mount before the guest runs. The
    /// synthetic `C:` drive is unchanged, and relative guest paths stay on it.
    pub fn mount_package_drive(
        &self,
        config: &PackageDriveConfig,
    ) -> Result<(), PackageDriveError> {
        let mut streams = self.crt_streams();
        let mut objects = self.objects.lock().expect("guest object state");
        if objects.package.is_some() {
            return Err(PackageDriveError::AlreadyMounted);
        }
        objects.package = Some(PackageDrive::new(config).map_err(PackageDriveError::Mount)?);
        streams.enable_package_drive();
        Ok(())
    }

    /// Writes every cached change of the package drive to its overlay. Call
    /// it when the guest has finished: handles a guest never closed are
    /// committed here. Without a mounted drive there is nothing to do.
    pub fn sync_package_drive(&self) -> Result<(), PackageDriveError> {
        self.objects
            .lock()
            .expect("guest object state")
            .package
            .as_ref()
            .map_or(Ok(()), PackageDrive::sync)
    }

    /// [`Self::sync_package_drive`] for a host that must not block, such as a
    /// deadline watchdog: `None` when guest state is in use.
    pub fn try_sync_package_drive(&self) -> Option<Result<(), PackageDriveError>> {
        let objects = match self.objects.try_lock() {
            Ok(objects) => objects,
            Err(TryLockError::Poisoned(poisoned)) => poisoned.into_inner(),
            Err(TryLockError::WouldBlock) => return None,
        };
        Some(objects.package.as_ref().map_or(Ok(()), PackageDrive::sync))
    }

    pub(super) fn package_mounted(&self) -> bool {
        self.objects
            .lock()
            .expect("guest object state")
            .package
            .is_some()
    }
}

// ---- Win32 operations ----

fn drive(objects: &ObjectState) -> Result<&PackageDrive, u32> {
    objects.package.as_ref().ok_or(PATH_NOT_FOUND)
}

fn handle_open(objects: &ObjectState, key: &str) -> bool {
    objects
        .handles
        .values()
        .any(|object| matches!(object, GuestObject::File(file) if file.path == key))
}

/// The arguments of one `CreateFile` on the package drive, validated by the
/// shared entrance.
pub(super) struct OpenRequest {
    pub(super) access: u32,
    pub(super) share: u32,
    pub(super) disposition: u32,
    pub(super) backup_semantics: bool,
    pub(super) overlapped: bool,
}

/// Opens or creates on the package drive. Returns the handle and, for the
/// dispositions that report it, the last-error value of a success.
pub(super) fn create_file(
    objects: &mut ObjectState,
    path: PackagePath,
    request: &OpenRequest,
) -> Result<(u64, Option<u32>), u32> {
    let package = drive(objects)?;
    let &OpenRequest {
        access,
        share,
        disposition,
        backup_semantics,
        overlapped,
    } = request;
    let (components, exists, directory) = match package.lookup(&path.components)? {
        Found::Directory { components } => {
            if !backup_semantics || disposition != 3 {
                return Err(ERROR_ACCESS_DENIED);
            }
            (components, true, true)
        }
        Found::File { .. } | Found::Missing { parent: Some(_) } if path.trailing => {
            return Err(INVALID_NAME);
        }
        Found::File { components, .. } => (components, true, false),
        Found::Missing { parent: None } => return Err(PATH_NOT_FOUND),
        Found::Missing {
            parent: Some(mut components),
        } => {
            components.extend(path.components.last().cloned());
            (components, false, false)
        }
    };
    let key = key_of(&components);
    let truncates = exists && matches!(disposition, 2 | 5);
    if !directory {
        if exists && disposition == 1 {
            return Err(FILE_EXISTS);
        }
        if !exists && matches!(disposition, 3 | 5) {
            return Err(FILE_NOT_FOUND);
        }
        if !package.writable() && (!exists || truncates || access & (WRITE | WRITE_ATTRIBUTES) != 0)
        {
            return Err(ERROR_ACCESS_DENIED);
        }
        let conflict = objects.handles.values().any(|object| {
            matches!(object, GuestObject::File(file) if file.path == key
                && (share_mask(access) & !file.share != 0
                    || share_mask(file.open_access) & !share != 0))
        });
        if conflict {
            return Err(SHARING_VIOLATION);
        }
        if truncates && package.mapped(&key) {
            return Err(ERROR_ACCESS_DENIED);
        }
    }
    let handle = objects.next_handle().ok_or(ERROR_NOT_ENOUGH_MEMORY)?;
    if !directory {
        if !exists {
            package.create(components)?;
        } else if truncates {
            package.truncate(components)?;
        } else {
            package.storage(&key)?;
        }
        if access & WRITE != 0 {
            package.mark_writable(&key);
        }
    }
    objects.insert_handle(
        handle,
        GuestObject::File(OpenFile {
            path: key,
            position: Arc::new(AtomicU64::new(0)),
            open_access: access,
            access,
            share,
            overlapped,
            completion: None,
            directory,
            reparse: false,
        }),
    );
    let last_error =
        matches!(disposition, 2 | 4).then_some(if exists { ALREADY_EXISTS } else { 0 });
    Ok((handle, last_error))
}

/// Attributes and size of a package path. Package files keep no times.
pub(super) fn attributes(objects: &ObjectState, path: &PackagePath) -> Result<(u32, u64), u32> {
    match drive(objects)?.lookup(&path.components)? {
        Found::Directory { .. } => Ok((ATTRIBUTE_DIRECTORY, 0)),
        Found::File { .. } if path.trailing => Err(INVALID_NAME),
        Found::File { len, .. } => Ok((ATTRIBUTE_NORMAL, len)),
        Found::Missing { parent: Some(_) } => Err(FILE_NOT_FOUND),
        Found::Missing { parent: None } => Err(PATH_NOT_FOUND),
    }
}

/// `SetFileAttributes` with the two attributes the shared entrance accepts:
/// every writable package file already has them.
pub(super) fn set_attributes(objects: &ObjectState, path: &PackagePath) -> Result<(), u32> {
    attributes(objects, path)?;
    drive(objects)?.overlay().map(|_| ())
}

pub(super) fn create_directory(objects: &ObjectState, path: &PackagePath) -> Result<(), u32> {
    let package = drive(objects)?;
    let mut components = match package.lookup(&path.components)? {
        Found::File { .. } | Found::Directory { .. } => return Err(ALREADY_EXISTS),
        Found::Missing { parent: None } => return Err(PATH_NOT_FOUND),
        Found::Missing {
            parent: Some(parent),
        } => parent,
    };
    components.extend(path.components.last().cloned());
    package
        .overlay()?
        .create_directory(&join(&components))
        .map_err(|e| error_code(&e))
}

/// The stored components of an existing file.
fn existing_file(package: &PackageDrive, path: &PackagePath) -> Result<Vec<String>, u32> {
    match package.lookup(&path.components)? {
        Found::Directory { .. } => Err(ERROR_ACCESS_DENIED),
        Found::File { .. } if path.trailing => Err(INVALID_NAME),
        Found::File { components, .. } => Ok(components),
        Found::Missing { parent: Some(_) } => Err(FILE_NOT_FOUND),
        Found::Missing { parent: None } => Err(PATH_NOT_FOUND),
    }
}

/// Deletes a file from the merged view: the overlay copy goes, and a package
/// file is hidden by a whiteout.
fn delete_key(objects: &ObjectState, components: &[String]) -> Result<(), u32> {
    let package = drive(objects)?;
    let overlay = package.overlay()?;
    let key = key_of(components);
    if handle_open(objects, &key) {
        return Err(SHARING_VIOLATION);
    }
    if package.mapped(&key) {
        return Err(ERROR_ACCESS_DENIED);
    }
    overlay
        .delete_file(&join(components))
        .map_err(|e| error_code(&e))?;
    package.forget(&key);
    Ok(())
}

pub(super) fn delete_file(objects: &ObjectState, path: &PackagePath) -> Result<(), u32> {
    let components = existing_file(drive(objects)?, path)?;
    delete_key(objects, &components)
}

/// Moves a file within the package drive: the target is written to the
/// overlay, then the source is deleted from the merged view. The two host
/// operations are not one atomic step; every refusal is decided before them.
pub(super) fn move_file(
    objects: &ObjectState,
    source: &PackagePath,
    target: &PackagePath,
    replace: bool,
) -> Result<(), u32> {
    let package = drive(objects)?;
    let from = match package.lookup(&source.components)? {
        Found::Directory { .. } => return Err(ERROR_NOT_SUPPORTED),
        _ => existing_file(package, source)?,
    };
    let (to, replaced) = match package.lookup(&target.components)? {
        Found::File { components, .. } if key_of(&components) == key_of(&from) => return Ok(()),
        Found::File { .. } | Found::Missing { .. } if target.trailing => return Err(INVALID_NAME),
        Found::File { components, .. } => (components, true),
        Found::Directory { .. } if replace => return Err(ERROR_ACCESS_DENIED),
        Found::Directory { .. } => return Err(ALREADY_EXISTS),
        Found::Missing { parent: None } => return Err(PATH_NOT_FOUND),
        Found::Missing {
            parent: Some(mut components),
        } => {
            components.extend(target.components.last().cloned());
            (components, false)
        }
    };
    if replaced && !replace {
        return Err(ALREADY_EXISTS);
    }
    let overlay = package.overlay()?;
    let (from_key, to_key) = (key_of(&from), key_of(&to));
    if handle_open(objects, &from_key) || handle_open(objects, &to_key) {
        return Err(SHARING_VIOLATION);
    }
    if package.mapped(&from_key) || package.mapped(&to_key) {
        return Err(ERROR_ACCESS_DENIED);
    }
    let bytes = package.content(&from)?;
    overlay
        .write_file(&join(&to), &bytes)
        .map_err(|e| error_code(&e))?;
    package.forget(&to_key);
    delete_key(objects, &from)
}

/// A move naming the package drive on either side. Drives are not bridged.
pub(super) fn move_between(
    objects: &ObjectState,
    source: Option<Option<String>>,
    target: Option<Option<String>>,
    replace: bool,
    copy_allowed: bool,
) -> Result<(), u32> {
    match (source, target) {
        (Some(source), Some(target)) => {
            let (source, target) = (parsed(source)?, parsed(target)?);
            move_file(objects, &source, &target, replace)
        }
        _ if copy_allowed => Err(ERROR_NOT_SUPPORTED),
        _ => Err(ERROR_NOT_SAME_DEVICE),
    }
}

/// The search snapshot of one package directory: the merged names matching the
/// pattern without regard to case, in case-folded order, after the dot
/// entries every directory search begins with.
pub(super) fn search(
    objects: &ObjectState,
    name: Option<String>,
    search_op: u32,
) -> Result<Vec<SearchEntry>, u32> {
    let name = name.ok_or(INVALID_NAME)?;
    let literal = name.starts_with("\\\\?\\");
    let split = name
        .rfind(|c| c == '\\' || (!literal && c == '/'))
        .ok_or(INVALID_NAME)?;
    let (root, pattern) = name.split_at(split + 1);
    if pattern.is_empty() || !accepts(&pattern.replace(['*', '?'], "x")) {
        return Err(INVALID_NAME);
    }
    let directory = parse(root)?;
    let package = drive(objects)?;
    let Found::Directory { components } = package.lookup(&directory.components)? else {
        return Err(PATH_NOT_FOUND);
    };
    let pattern = if pattern == "*.*" {
        "*".to_owned()
    } else {
        pattern.to_lowercase()
    };
    let entry = |name: String, attributes: u32, size: u64| SearchEntry {
        name,
        attributes,
        size,
        times: EPOCH_FILETIME3,
        tag: 0,
    };
    let mut entries: Vec<SearchEntry> = [".", ".."]
        .into_iter()
        .filter(|dot| wildcard_match(&pattern, dot))
        .map(|dot| entry(dot.to_owned(), ATTRIBUTE_DIRECTORY, 0))
        .collect();
    let listing =
        package
            .layers
            .read_directory(&join(&components))
            .map_err(|error| match error {
                // A listing beyond its bound is not a full disk.
                VfsError::DirectoryLimit => ERROR_NOT_ENOUGH_MEMORY,
                error => error_code(&error),
            })?;
    for found in listing {
        let wanted = match search_op {
            1 => found.is_directory,
            2 => !found.is_directory,
            _ => true,
        };
        if !wanted || !accepts(&found.name) || !wildcard_match(&pattern, &found.name.to_lowercase())
        {
            continue;
        }
        if found.is_directory {
            entries.push(entry(found.name, ATTRIBUTE_DIRECTORY, 0));
        } else {
            let mut full = components.clone();
            full.push(found.name.clone());
            let size = package
                .nodes()
                .get(&key_of(&full))
                .map_or(found.len, Node::len);
            entries.push(entry(found.name, ATTRIBUTE_NORMAL, size));
        }
    }
    Ok(entries)
}

// ---- operations on open package files ----

impl ObjectState {
    /// The cached content of an open package file.
    pub(in crate::services) fn package_storage(
        &self,
        path: &str,
    ) -> Result<Arc<Mutex<SparsePageStorage>>, u32> {
        drive(self)?.storage(path)
    }

    /// `FlushFileBuffers`: the file's changes reach the overlay now.
    pub(in crate::services) fn package_commit(&self, path: &str) -> Result<(), u32> {
        drive(self)?.commit(path)
    }

    /// A handle or stream on `path` closed. Does nothing off the package drive.
    pub(in crate::services) fn file_closed(&self, path: &str) -> Result<(), u32> {
        if !is_package_key(path) {
            return Ok(());
        }
        let open = handle_open(self, &path.to_lowercase());
        drive(self)?.release(path, open)
    }

    /// Removes a file handle the C runtime owns, committing a package file.
    pub(in crate::services) fn close_file_handle(&mut self, handle: u64) -> Result<(), u32> {
        match self.handles.remove(&handle) {
            Some(GuestObject::File(file)) => self.file_closed(&file.path),
            _ => Ok(()),
        }
    }
}

// ---- the C runtime's view ----

impl ObjectState {
    pub(super) fn package_entry(&self, path: &str) -> DriveEntry {
        let found = parse(path).and_then(|path| drive(self)?.lookup(&path.components));
        match found {
            Ok(Found::File { .. }) => DriveEntry::File,
            Ok(Found::Directory { .. }) => DriveEntry::Directory,
            Ok(Found::Missing { parent }) => DriveEntry::Missing {
                parent: parent.is_some(),
            },
            Err(_) => DriveEntry::Missing { parent: false },
        }
    }

    pub(super) fn package_create(&self, path: &str) -> bool {
        let Ok(path) = parse(path) else {
            return false;
        };
        let Ok(package) = drive(self) else {
            return false;
        };
        let Ok(Found::Missing {
            parent: Some(mut components),
        }) = package.lookup(&path.components)
        else {
            return false;
        };
        components.extend(path.components.last().cloned());
        package.create(components).is_ok()
    }

    /// The length of an open package file.
    pub(super) fn package_file_len(&self, path: &str) -> Result<u64, u32> {
        drive(self)?.len(path)
    }

    pub(super) fn package_len(&self, path: &str) -> Option<u64> {
        self.package_file_len(path).ok()
    }

    pub(super) fn package_bytes(&self, path: &str) -> Option<Vec<u8>> {
        let storage = self.package_storage(path).ok()?;
        let content = storage.lock().expect("package file");
        content.to_vec_bounded(MAX_OVERLAY_FILE_BYTES as usize)
    }

    pub(in crate::services) fn package_writable(&self) -> bool {
        drive(self).is_ok_and(PackageDrive::writable)
    }

    pub(super) fn package_mkdir(&self, path: &str) -> Result<(), u32> {
        parse(path)
            .and_then(|path| create_directory(self, &path))
            .map_err(errno)
    }

    pub(super) fn package_remove(&self, path: &str) -> bool {
        parse(path)
            .and_then(|path| delete_file(self, &path))
            .is_ok()
    }

    pub(super) fn package_truncate(&self, path: &str) -> bool {
        let Ok(package) = drive(self) else {
            return false;
        };
        if package.mapped(path) {
            return false;
        }
        parse(path)
            .and_then(|path| existing_file(package, &path))
            .and_then(|components| package.truncate(components))
            .is_ok()
    }

    /// `None` when the file is gone, `Some(false)` when a bound or the
    /// read-only drive refuses the write.
    pub(super) fn package_write(&self, path: &str, position: u64, bytes: &[u8]) -> Option<bool> {
        let package = drive(self).ok()?;
        package.len(path).ok()?;
        let Some(end) = position.checked_add(bytes.len() as u64) else {
            return Some(false);
        };
        let Ok(storage) = package.reserve(path, end) else {
            return Some(false);
        };
        let written = storage
            .lock()
            .expect("package file")
            .write_at(position, bytes)
            .is_ok();
        Some(written)
    }

    /// The C runtime's close and `_commit`: a package file reaches the
    /// overlay now, and a refusal is an `errno` value. Other files have
    /// nothing to write.
    pub(in crate::services) fn commit_file(&self, path: &str) -> Result<(), u32> {
        if !is_package_key(path) {
            return Ok(());
        }
        self.package_commit(path).map_err(errno)
    }

    /// `_chmod` on the package drive: files of a writable drive are writable,
    /// and no other mode can be stored.
    pub(in crate::services) fn package_chmod(&self, path: &str, readonly: bool) -> Result<(), u32> {
        let found = parse(path).and_then(|path| attributes(self, &path));
        found.map_err(errno)?;
        if readonly || !self.package_writable() {
            return Err(EACCES);
        }
        Ok(())
    }

    /// `rename` with either name on the package drive. It does not replace.
    pub(in crate::services) fn package_rename(&self, from: &str, to: &str) -> Result<(), u32> {
        if !is_package_key(from) || !is_package_key(to) {
            return Err(EXDEV);
        }
        parse(from)
            .and_then(|from| move_file(self, &from, &parse(to)?, false))
            .map_err(errno)
    }
}

#[cfg(test)]
mod tests {
    use super::{PackagePath, crt_name, is_package_key, parse};

    fn components(name: &str) -> Option<PackagePath> {
        parse(name).ok()
    }

    fn path(parts: &[&str], trailing: bool) -> Option<PackagePath> {
        Some(PackagePath {
            components: parts.iter().map(|&part| part.to_owned()).collect(),
            trailing,
        })
    }

    #[test]
    fn package_names_normalize_and_never_climb_above_the_root() {
        assert_eq!(components("P:\\"), path(&[], true));
        assert_eq!(
            components("p:/Data\\.\\x\\..\\File.bin"),
            path(&["Data", "File.bin"], false)
        );
        assert_eq!(components("P:\\dir\\"), path(&["dir"], true));
        assert_eq!(components("\\\\?\\P:\\a\\b"), path(&["a", "b"], false));
        for refused in [
            "P:",
            "P:relative",
            "P:\\..",
            "P:\\..\\..\\etc\\passwd",
            "P:\\a\\..\\..\\b",
            "P:\\a\\\\b",
            "P:\\\\server",
            "P:\\a:stream",
            "P:\\trailing.",
            "P:\\con",
            "P:\\.xnwhiteout-a",
            "P:\\dir\\.XNWRITE-1.tmp",
            "\\\\?\\P:\\a\\..\\b",
            "\\\\?\\P:\\a/b",
        ] {
            assert_eq!(components(refused), None, "{refused}");
        }
    }

    #[test]
    fn only_package_names_leave_the_synthetic_drive() {
        assert_eq!(crt_name("c:\\x"), None);
        assert_eq!(crt_name("relative"), None);
        assert_eq!(crt_name("P:\\Nul"), None);
        assert_eq!(crt_name("P:/A/B"), Some(Some("p:\\A\\B".to_owned())));
        assert_eq!(crt_name("P:\\..\\x"), Some(None));
        assert!(is_package_key("p:\\a"));
        assert!(!is_package_key("p:\\nul"));
        assert!(!is_package_key("a\\p:"));
    }
}
