// SPDX-License-Identifier: GPL-3.0-or-later

//! Isolated writable user overlay above the read-only package mounts.
//!
//! The overlay is one complete shadow tree in a caller-supplied dedicated
//! host directory. A virtual path resolves in the overlay first and falls
//! back to the immutable package mounts only when the overlay has no entry
//! for the exact path. Writes and deletes never touch a package mount:
//! a write places one bounded file in the overlay (atomically replacing an
//! earlier overlay copy of the same virtual path), and a delete removes the
//! overlay copy and records a whiteout marker that shadows the package file.
//!
//! Like the package layer, the overlay resolves component names
//! case-insensitively, refuses traversal components, control characters and
//! symlinks, and keeps every host path inside its own root.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use crate::{
    DirectoryEntry, EntryMetadata, MAX_DIRECTORY_ENTRIES, MAX_FILE_BYTES, MountInner, PackageMount,
    PackageVfs, ParsedPath, VfsError, named_root, parse_virtual_path, reject_symlink, resolve,
    stored_components,
};

/// Maximum number of content files retained in one overlay tree.
pub const MAX_OVERLAY_FILES: usize = 4096;
/// Maximum total content bytes retained in one overlay tree.
pub const MAX_OVERLAY_TOTAL_BYTES: u64 = 256 * 1024 * 1024;
/// Maximum bytes in one written overlay file. Shared with the package bound.
pub const MAX_OVERLAY_FILE_BYTES: u64 = MAX_FILE_BYTES;
/// Directory count at which [`UserOverlayVfs::create_directory`] stops
/// creating more. Parents that a file write creates are not refused by it.
pub const MAX_OVERLAY_DIRECTORIES: usize = 1024;

/// Prefix of a whiteout marker file inside the overlay tree.
const WHITEOUT_PREFIX: &str = ".xnwhiteout-";
/// Prefix of a temporary overlay write file.
const TEMPORARY_PREFIX: &str = ".xnwrite-";
/// Suffix of a temporary overlay write file.
const TEMPORARY_SUFFIX: &str = ".tmp";

fn io_error(error: io::Error) -> VfsError {
    VfsError::Io(error.kind())
}

fn is_whiteout_name(name: &str) -> bool {
    name.starts_with(WHITEOUT_PREFIX) && name.len() > WHITEOUT_PREFIX.len()
}

fn is_temporary_name(name: &str) -> bool {
    name.starts_with(TEMPORARY_PREFIX) && name.ends_with(TEMPORARY_SUFFIX)
}

/// Reports whether a virtual component would collide with the overlay's own
/// marker and temporary file namespace. The comparison folds letter case, as
/// the default macOS volume does.
pub(crate) fn is_reserved_component_name(component: &str) -> bool {
    let folded = folded_key(component);
    folded.starts_with(WHITEOUT_PREFIX) || folded.starts_with(TEMPORARY_PREFIX)
}

/// Case-folded overlay key. Unicode lowercase is the documented host
/// approximation shared with the package layer.
fn folded_key(text: &str) -> String {
    text.to_lowercase()
}

fn whiteout_name(component: &str) -> String {
    format!("{WHITEOUT_PREFIX}{}", folded_key(component))
}

/// Reports whether an overlay directory entry shadows the virtual component.
fn names_component(entry_name: &str, component: &str) -> bool {
    if is_whiteout_name(entry_name) {
        return folded_key(&entry_name[WHITEOUT_PREFIX.len()..]) == folded_key(component);
    }
    folded_key(entry_name) == folded_key(component)
}

/// What one overlay directory lookup found for a virtual component.
#[derive(Debug)]
enum DirectoryMatch {
    /// A regular content file.
    Content(PathBuf),
    /// A directory.
    Directory(PathBuf),
    /// A whiteout marker.
    Marker,
    /// A leftover temporary write file.
    Temporary,
    /// Nothing in this overlay directory names the component.
    None,
}

/// Scans one overlay directory for the entry naming `component`. Two content
/// entries naming one component are ambiguous and refused.
fn scan_overlay_directory(directory: &Path, component: &str) -> Result<DirectoryMatch, VfsError> {
    let entries = match fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Ok(DirectoryMatch::None);
        }
        Err(error) => return Err(io_error(error)),
    };
    let mut content: Option<PathBuf> = None;
    let mut directory: Option<PathBuf> = None;
    let mut marker = false;
    let mut temporary = false;
    for entry in entries {
        let entry = entry.map_err(io_error)?;
        let entry_name = entry.file_name();
        let Some(text) = entry_name.to_str() else {
            continue;
        };
        if !names_component(text, component) {
            continue;
        }
        reject_symlink(&entry.path())?;
        let file_type = entry.file_type().map_err(io_error)?;
        if is_whiteout_name(text) {
            marker = true;
        } else if is_temporary_name(text) {
            temporary = true;
        } else if file_type.is_dir() {
            if directory.is_some() {
                return Err(VfsError::InvalidPath);
            }
            directory = Some(entry.path());
        } else if file_type.is_file() {
            if content.is_some() {
                return Err(VfsError::InvalidPath);
            }
            content = Some(entry.path());
        } else {
            return Err(VfsError::InvalidPath);
        }
    }
    // Two different entry kinds naming one component are ambiguous.
    if content.is_some() && directory.is_some() {
        return Err(VfsError::InvalidPath);
    }
    Ok(match (content, directory, marker, temporary) {
        (Some(path), _, _, _) => DirectoryMatch::Content(path),
        (None, Some(path), _, _) => DirectoryMatch::Directory(path),
        (None, None, true, _) => DirectoryMatch::Marker,
        (None, None, false, true) => DirectoryMatch::Temporary,
        (None, None, false, false) => DirectoryMatch::None,
    })
}

/// What the overlay tree holds for one complete virtual path.
#[derive(Debug, PartialEq, Eq)]
enum OverlayEntry {
    /// A regular content file at the resolved host path.
    File(PathBuf),
    /// A whiteout marker shadowing the virtual path.
    Whiteout,
    /// No overlay entry for the virtual path.
    Missing,
}

struct OverlayInner {
    base: PackageVfs,
    root: PathBuf,
    active: AtomicBool,
    write_lock: Mutex<()>,
    file_count: AtomicUsize,
    total_bytes: AtomicU64,
    temporary_sequence: AtomicU64,
}

impl OverlayInner {
    fn active(&self) -> Result<(), VfsError> {
        if self.active.load(Ordering::SeqCst) {
            Ok(())
        } else {
            Err(VfsError::HandleExpired)
        }
    }

    /// The candidate overlay host path for the complete virtual path,
    /// including the final component.
    fn overlay_path(&self, parsed: &ParsedPath) -> PathBuf {
        let mut path = self.root.join(parsed.drive.to_string());
        for component in &parsed.components {
            path.push(component);
        }
        path
    }

    /// Resolves the complete virtual path inside the overlay tree only.
    fn resolve_overlay(&self, parsed: &ParsedPath) -> Result<OverlayEntry, VfsError> {
        reject_symlink(&self.root)?;
        let mut current = self.root.join(parsed.drive.to_string());
        match fs::symlink_metadata(&current) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Ok(OverlayEntry::Missing);
            }
            Err(error) => return Err(io_error(error)),
            Ok(metadata) if metadata.file_type().is_symlink() => {
                return Err(VfsError::InvalidPath);
            }
            Ok(metadata) if !metadata.is_dir() => return Err(VfsError::InvalidPath),
            Ok(_) => {}
        }
        let last = parsed.components.len().saturating_sub(1);
        for (index, component) in parsed.components.iter().enumerate() {
            match scan_overlay_directory(&current, component)? {
                DirectoryMatch::Content(path) => {
                    return if index == last {
                        Ok(OverlayEntry::File(path))
                    } else {
                        // A file cannot contain the remaining components, so
                        // the overlay has no entry for the complete path.
                        Ok(OverlayEntry::Missing)
                    };
                }
                DirectoryMatch::Directory(path) => {
                    if index == last {
                        return Err(VfsError::NotFile);
                    }
                    current = path;
                }
                DirectoryMatch::Marker => {
                    return if index == last {
                        Ok(OverlayEntry::Whiteout)
                    } else {
                        // Markers are only recorded for files; a marker at an
                        // intermediate position is not a directory.
                        Ok(OverlayEntry::Missing)
                    };
                }
                DirectoryMatch::Temporary | DirectoryMatch::None => {
                    return Ok(OverlayEntry::Missing);
                }
            }
        }
        // A drive root path names the overlay directory itself, not a file.
        Err(VfsError::NotFile)
    }
}

/// Counts overlay content files and bytes, refusing symlinks and any entry
/// the overlay cannot classify.
fn walk_overlay(root: &Path) -> Result<(usize, u64), VfsError> {
    let mut files = 0usize;
    let mut bytes = 0u64;
    let mut stack = vec![root.to_path_buf()];
    while let Some(directory) = stack.pop() {
        let entries = fs::read_dir(&directory).map_err(io_error)?;
        for entry in entries {
            let entry = entry.map_err(io_error)?;
            reject_symlink(&entry.path())?;
            let file_type = entry.file_type().map_err(io_error)?;
            let name = entry
                .file_name()
                .to_str()
                .ok_or(VfsError::InvalidPath)?
                .to_owned();
            if file_type.is_dir() {
                if is_whiteout_name(&name) || is_temporary_name(&name) {
                    return Err(VfsError::InvalidPath);
                }
                stack.push(entry.path());
            } else if file_type.is_file() {
                if is_whiteout_name(&name) || is_temporary_name(&name) {
                    continue;
                }
                files += 1;
                let size = entry.metadata().map_err(io_error)?.len();
                if size > MAX_OVERLAY_FILE_BYTES {
                    return Err(VfsError::FileTooLarge);
                }
                bytes = bytes.saturating_add(size);
            } else {
                return Err(VfsError::InvalidPath);
            }
        }
    }
    Ok((files, bytes))
}

fn remove_stale_temporary_files(root: &Path) -> Result<(), VfsError> {
    let mut stack = vec![root.to_path_buf()];
    while let Some(directory) = stack.pop() {
        let entries = match fs::read_dir(&directory) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(io_error(error)),
        };
        for entry in entries {
            let entry = entry.map_err(io_error)?;
            let file_type = entry.file_type().map_err(io_error)?;
            if file_type.is_dir() {
                stack.push(entry.path());
            } else if file_type.is_file()
                && entry.file_name().to_str().is_some_and(is_temporary_name)
            {
                fs::remove_file(entry.path()).map_err(io_error)?;
            }
        }
    }
    Ok(())
}

/// Creates the overlay directory chain below the overlay root, refusing
/// symlinks and existing non-directory entries at every level.
fn ensure_overlay_directory(root: &Path, target: &Path) -> Result<(), VfsError> {
    reject_symlink(root)?;
    let relative = target
        .strip_prefix(root)
        .map_err(|_| VfsError::InvalidPath)?;
    let mut current = root.to_path_buf();
    for component in relative.components() {
        let Some(name) = component.as_os_str().to_str() else {
            return Err(VfsError::InvalidPath);
        };
        if is_reserved_component_name(name) {
            return Err(VfsError::InvalidPath);
        }
        current.push(component);
        match fs::symlink_metadata(&current) {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                return Err(VfsError::InvalidPath);
            }
            Ok(metadata) if metadata.is_dir() => {}
            Ok(_) => return Err(VfsError::NotFile),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                fs::create_dir(&current).map_err(io_error)?;
            }
            Err(error) => return Err(io_error(error)),
        }
    }
    Ok(())
}

/// Removes every whiteout marker shadowing `name` in `directory`, whatever
/// its letter case. Returns whether any marker was removed.
fn remove_markers(directory: &Path, name: &str) -> Result<bool, VfsError> {
    let entries = match fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(io_error(error)),
    };
    let mut removed = false;
    for entry in entries {
        let entry = entry.map_err(io_error)?;
        let entry_name = entry.file_name();
        let Some(text) = entry_name.to_str() else {
            continue;
        };
        if is_whiteout_name(text) && names_component(text, name) {
            fs::remove_file(entry.path()).map_err(io_error)?;
            removed = true;
        }
    }
    Ok(removed)
}

/// Resolves the complete virtual path inside the immutable package layer and
/// reports whether it names a regular file.
fn package_file(base: &PackageVfs, parsed: &ParsedPath) -> Result<Option<PathBuf>, VfsError> {
    let mount: &MountInner = base.mount(parsed.drive)?;
    match resolve(mount, parsed) {
        Ok(path) => {
            let metadata = fs::symlink_metadata(&path).map_err(io_error)?;
            Ok(metadata.is_file().then_some(path))
        }
        Err(VfsError::NotFound) => Ok(None),
        Err(error) => Err(error),
    }
}

/// How the overlay tree affects one complete virtual path in the merged view.
enum OverlayView {
    /// A regular overlay file.
    File(PathBuf),
    /// An overlay directory.
    Directory(PathBuf),
    /// A whiteout, or an overlay file standing where a directory would be:
    /// nothing below it is visible from the package.
    Hidden,
    /// The overlay says nothing about the path.
    Absent,
}

fn view_overlay(inner: &OverlayInner, parsed: &ParsedPath) -> Result<OverlayView, VfsError> {
    reject_symlink(&inner.root)?;
    let mut current = inner.root.join(parsed.drive.to_string());
    match fs::symlink_metadata(&current) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(OverlayView::Absent),
        Err(error) => return Err(io_error(error)),
        Ok(metadata) if !metadata.is_dir() => return Err(VfsError::InvalidPath),
        Ok(_) => {}
    }
    let last = parsed.components.len().saturating_sub(1);
    for (index, component) in parsed.components.iter().enumerate() {
        match scan_overlay_directory(&current, component)? {
            DirectoryMatch::Content(path) => {
                return Ok(if index == last {
                    OverlayView::File(path)
                } else {
                    OverlayView::Hidden
                });
            }
            DirectoryMatch::Directory(path) => current = path,
            DirectoryMatch::Marker => return Ok(OverlayView::Hidden),
            DirectoryMatch::Temporary | DirectoryMatch::None => return Ok(OverlayView::Absent),
        }
    }
    Ok(OverlayView::Directory(current))
}

/// Counts the directories below the overlay root.
fn count_overlay_directories(root: &Path) -> Result<usize, VfsError> {
    let mut count = 0usize;
    let mut stack = vec![root.to_path_buf()];
    while let Some(directory) = stack.pop() {
        for entry in fs::read_dir(&directory).map_err(io_error)? {
            let entry = entry.map_err(io_error)?;
            if entry.file_type().map_err(io_error)?.is_dir() {
                count += 1;
                stack.push(entry.path());
            }
        }
    }
    Ok(count)
}

/// The host identity of an existing directory. Comparing identities rather
/// than path text holds across letter case, aliases and firmlinks.
#[cfg(unix)]
fn identity(path: &Path) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    fs::metadata(path)
        .ok()
        .map(|metadata| (metadata.dev(), metadata.ino()))
}

#[cfg(not(unix))]
fn identity(path: &Path) -> Option<PathBuf> {
    fs::canonicalize(path).ok()
}

/// Refuses an overlay location that is, lies inside, or contains a package
/// root, before anything is created: otherwise an overlay write would be a
/// package write.
fn ensure_disjoint(base: &PackageVfs, requested: &Path) -> Result<(), VfsError> {
    let absolute = std::path::absolute(requested).map_err(io_error)?;
    let mut location = PathBuf::new();
    let mut missing = false;
    for component in absolute.components() {
        if missing && component == std::path::Component::ParentDir {
            return Err(VfsError::InvalidMount(
                "overlay path climbs out of a directory that does not exist",
            ));
        }
        location.push(component);
        if !missing {
            match fs::canonicalize(&location) {
                Ok(resolved) => location = resolved,
                Err(error) if error.kind() == io::ErrorKind::NotFound => missing = true,
                Err(error) => return Err(io_error(error)),
            }
        }
    }
    for mount in &base.inner.mounts {
        let package = identity(&mount.root).ok_or(VfsError::NotFound)?;
        let inside = location
            .ancestors()
            .filter_map(identity)
            .any(|ancestor| ancestor == package);
        let around = identity(&location).is_some_and(|overlay| {
            mount
                .root
                .ancestors()
                .filter_map(identity)
                .any(|ancestor| ancestor == overlay)
        });
        if inside || around {
            return Err(VfsError::InvalidMount(
                "overlay and package directories must be disjoint",
            ));
        }
    }
    Ok(())
}

/// A writable user overlay above one immutable read-only package mount table.
///
/// The overlay root is a dedicated host directory owned by this instance.
/// External concurrent modification of that directory is outside the
/// supported model.
pub struct UserOverlayVfs {
    inner: Arc<OverlayInner>,
}

impl UserOverlayVfs {
    /// Builds the overlay above a validated read-only package mount table.
    ///
    /// The overlay directory is created if absent. Existing overlay content
    /// is validated against the documented bounds, and stale temporary write
    /// files are removed. A symlinked overlay root is refused, as is one
    /// that is, lies inside, or contains a package root.
    pub fn new(
        mounts: Vec<PackageMount>,
        overlay_root: impl AsRef<Path>,
    ) -> Result<Self, VfsError> {
        let base = PackageVfs::new(mounts)?;
        let requested = named_root(overlay_root.as_ref());
        reject_symlink(&requested)?;
        ensure_disjoint(&base, &requested)?;
        fs::create_dir_all(&requested).map_err(io_error)?;
        let root = requested.canonicalize().map_err(io_error)?;
        if !root.is_dir() {
            return Err(VfsError::InvalidMount("overlay root is not a directory"));
        }
        reject_symlink(&root)?;
        ensure_disjoint(&base, &root)?;
        remove_stale_temporary_files(&root)?;
        let (files, bytes) = walk_overlay(&root)?;
        if files > MAX_OVERLAY_FILES {
            return Err(VfsError::InvalidMount("overlay exceeds the file bound"));
        }
        if bytes > MAX_OVERLAY_TOTAL_BYTES {
            return Err(VfsError::InvalidMount("overlay exceeds the byte bound"));
        }
        Ok(Self {
            inner: Arc::new(OverlayInner {
                base,
                root,
                active: AtomicBool::new(true),
                write_lock: Mutex::new(()),
                file_count: AtomicUsize::new(files),
                total_bytes: AtomicU64::new(bytes),
                temporary_sequence: AtomicU64::new(0),
            }),
        })
    }

    /// Closes the overlay and expires every derived operation. The base
    /// package table is closed with it.
    pub fn close(&self) {
        self.inner.active.store(false, Ordering::SeqCst);
        self.inner.base.close();
    }

    /// The immutable read-only package table below this overlay.
    pub fn package_vfs(&self) -> &PackageVfs {
        &self.inner.base
    }

    fn parse(&self, path: &str) -> Result<ParsedPath, VfsError> {
        self.inner.active()?;
        let parsed = parse_virtual_path(path)?;
        if parsed.components.is_empty() {
            return Err(VfsError::NotFile);
        }
        self.inner.base.mount(parsed.drive)?;
        Ok(parsed)
    }

    /// Reports whether the virtual path currently names a visible file.
    pub fn file_exists(&self, path: &str) -> Result<bool, VfsError> {
        let parsed = self.parse(path)?;
        match self.inner.resolve_overlay(&parsed)? {
            OverlayEntry::File(_) => Ok(true),
            OverlayEntry::Whiteout => Ok(false),
            OverlayEntry::Missing => Ok(package_file(&self.inner.base, &parsed)?.is_some()),
        }
    }

    /// Reads the visible file. The overlay copy wins over the package layer;
    /// a whiteout shadows both layers. Overlay reads are bounded by the
    /// single-file package bound rather than the package handle table.
    pub fn read_file(&self, path: &str) -> Result<Vec<u8>, VfsError> {
        let parsed = self.parse(path)?;
        match self.inner.resolve_overlay(&parsed)? {
            OverlayEntry::File(host_path) => {
                let metadata = fs::symlink_metadata(&host_path).map_err(io_error)?;
                if !metadata.is_file() {
                    return Err(VfsError::NotFile);
                }
                if metadata.len() > MAX_OVERLAY_FILE_BYTES {
                    return Err(VfsError::FileTooLarge);
                }
                fs::read(&host_path).map_err(io_error)
            }
            OverlayEntry::Whiteout => Err(VfsError::NotFound),
            OverlayEntry::Missing => self.inner.base.read_file(path),
        }
    }

    /// Writes one bounded file into the overlay. The write never touches a
    /// package mount and atomically replaces an earlier overlay copy of the
    /// same virtual path, including one recorded under different letter case.
    /// A recorded whiteout for the path is lifted.
    pub fn write_file(&self, path: &str, bytes: &[u8]) -> Result<(), VfsError> {
        let parsed = self.parse(path)?;
        if bytes.len() as u64 > MAX_OVERLAY_FILE_BYTES {
            return Err(VfsError::FileTooLarge);
        }
        if parsed
            .components
            .iter()
            .any(|component| is_reserved_component_name(component))
        {
            return Err(VfsError::InvalidPath);
        }
        let _guard = self
            .inner
            .write_lock
            .lock()
            .map_err(|_| VfsError::Io(io::ErrorKind::Other))?;
        self.inner.active()?;

        let candidate = self.inner.overlay_path(&parsed);
        let directory = candidate
            .parent()
            .ok_or(VfsError::InvalidPath)?
            .to_path_buf();
        ensure_overlay_directory(&self.inner.root, &directory)?;

        // Resolve the existing overlay entry for this exact virtual path so
        // a replacement keeps one overlay name.
        let (target, replaced, fresh) = match self.inner.resolve_overlay(&parsed)? {
            OverlayEntry::File(host_path) => {
                let size = fs::symlink_metadata(&host_path)
                    .map_err(io_error)
                    .and_then(|metadata| {
                        metadata
                            .is_file()
                            .then_some(metadata.len())
                            .ok_or(VfsError::NotFile)
                    })?;
                (host_path, size, false)
            }
            OverlayEntry::Whiteout | OverlayEntry::Missing => (candidate, 0, true),
        };

        let total = self.inner.total_bytes.load(Ordering::SeqCst);
        let total = total
            .checked_sub(replaced)
            .ok_or(VfsError::InvalidPath)?
            .checked_add(bytes.len() as u64)
            .ok_or(VfsError::OverlayByteLimit)?;
        if total > MAX_OVERLAY_TOTAL_BYTES {
            return Err(VfsError::OverlayByteLimit);
        }
        let count = self.inner.file_count.load(Ordering::SeqCst);
        if fresh && count >= MAX_OVERLAY_FILES {
            return Err(VfsError::OverlayFileLimit);
        }

        let sequence = self.inner.temporary_sequence.fetch_add(1, Ordering::SeqCst);
        let temporary = directory.join(format!(
            "{TEMPORARY_PREFIX}{}-{sequence}.{TEMPORARY_SUFFIX}",
            std::process::id()
        ));
        let outcome = (|| {
            let mut file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&temporary)
                .map_err(io_error)?;
            file.write_all(bytes).map_err(io_error)?;
            file.sync_all().map_err(io_error)?;
            drop(file);
            fs::rename(&temporary, &target).map_err(io_error)?;
            Ok(())
        })();
        if outcome.is_err() {
            let _ = fs::remove_file(&temporary);
            return outcome;
        }
        self.inner.total_bytes.store(total, Ordering::SeqCst);
        if fresh {
            self.inner.file_count.store(count + 1, Ordering::SeqCst);
        }

        // Lift any whiteout after the new content is in place, so a failed
        // lift still leaves the new overlay copy visible.
        remove_markers(
            &directory,
            parsed.components.last().ok_or(VfsError::InvalidPath)?,
        )?;
        Ok(())
    }

    /// Deletes the visible file. The overlay copy is removed and, when the
    /// package layer holds the file, a whiteout marker shadows it, so the
    /// file disappears from both layers until it is written again. A file
    /// only the overlay held leaves no marker behind. Deleting an absent file
    /// reports [`VfsError::NotFound`] and changes nothing; deleting an
    /// already shadowed package file succeeds.
    pub fn delete_file(&self, path: &str) -> Result<(), VfsError> {
        let parsed = self.parse(path)?;
        let _guard = self
            .inner
            .write_lock
            .lock()
            .map_err(|_| VfsError::Io(io::ErrorKind::Other))?;
        self.inner.active()?;

        let package = package_file(&self.inner.base, &parsed)?;
        let name = parsed.components.last().ok_or(VfsError::InvalidPath)?;
        let directory = self
            .inner
            .overlay_path(&parsed)
            .parent()
            .ok_or(VfsError::InvalidPath)?
            .to_path_buf();

        match self.inner.resolve_overlay(&parsed)? {
            OverlayEntry::File(host_path) => {
                if package.is_some() {
                    self.shadow(&directory, name)?;
                } else if let Some(parent) = host_path.parent() {
                    remove_markers(parent, name)?;
                }
                let removed = fs::symlink_metadata(&host_path)
                    .map_err(io_error)
                    .and_then(|metadata| {
                        metadata
                            .is_file()
                            .then_some(metadata.len())
                            .ok_or(VfsError::NotFile)
                    })?;
                fs::remove_file(&host_path).map_err(io_error)?;
                let total = self.inner.total_bytes.load(Ordering::SeqCst);
                self.inner
                    .total_bytes
                    .store(total.saturating_sub(removed), Ordering::SeqCst);
                self.inner.file_count.fetch_sub(1, Ordering::SeqCst);
                Ok(())
            }
            OverlayEntry::Whiteout => {
                if package.is_some() {
                    Ok(())
                } else {
                    Err(VfsError::NotFound)
                }
            }
            OverlayEntry::Missing => {
                if package.is_none() {
                    return Err(VfsError::NotFound);
                }
                self.shadow(&directory, name)
            }
        }
    }

    fn parse_view(&self, path: &str) -> Result<ParsedPath, VfsError> {
        self.inner.active()?;
        let parsed = parse_virtual_path(path)?;
        self.inner.base.mount(parsed.drive)?;
        Ok(parsed)
    }

    /// Reports what a virtual path names in the merged view, without reading
    /// it. An overlay file wins over the package; a whiteout hides it. A
    /// directory both layers hold keeps the package's letter case.
    pub fn metadata(&self, path: &str) -> Result<EntryMetadata, VfsError> {
        let parsed = self.parse_view(path)?;
        let drive_root = self.inner.root.join(parsed.drive.to_string());
        match view_overlay(&self.inner, &parsed)? {
            OverlayView::File(host_path) => {
                let metadata = fs::symlink_metadata(&host_path).map_err(io_error)?;
                Ok(EntryMetadata {
                    components: stored_components(&drive_root, &host_path)?,
                    is_directory: false,
                    len: metadata.len(),
                    from_overlay: true,
                })
            }
            OverlayView::Hidden => Err(VfsError::NotFound),
            OverlayView::Directory(host_path) => match self.inner.base.metadata(path) {
                Ok(package) if package.is_directory => Ok(package),
                // The drive root exists in the package even before the
                // overlay holds anything for it.
                Ok(_) | Err(VfsError::NotFound) => Ok(EntryMetadata {
                    components: stored_components(&drive_root, &host_path)?,
                    is_directory: true,
                    len: 0,
                    from_overlay: true,
                }),
                Err(error) => Err(error),
            },
            OverlayView::Absent => self.inner.base.metadata(path),
        }
    }

    /// Lists one directory of the merged view, sorted by case-folded name:
    /// each name once, overlay files in place of package files, shadowed
    /// package files and the overlay's own markers left out.
    pub fn read_directory(&self, path: &str) -> Result<Vec<DirectoryEntry>, VfsError> {
        if !self.metadata(path)?.is_directory {
            return Err(VfsError::NotDirectory);
        }
        let parsed = self.parse_view(path)?;
        let package = match self.inner.base.read_directory(path) {
            Ok(listing) => listing,
            Err(VfsError::NotFound | VfsError::NotDirectory) => Vec::new(),
            Err(error) => return Err(error),
        };
        let mut shadowed = BTreeSet::new();
        let mut own = BTreeMap::new();
        if let OverlayView::Directory(directory) = view_overlay(&self.inner, &parsed)? {
            for entry in fs::read_dir(&directory).map_err(io_error)? {
                let entry = entry.map_err(io_error)?;
                let name = entry
                    .file_name()
                    .into_string()
                    .map_err(|_| VfsError::InvalidPath)?;
                reject_symlink(&entry.path())?;
                if is_whiteout_name(&name) {
                    shadowed.insert(folded_key(&name[WHITEOUT_PREFIX.len()..]));
                    continue;
                }
                if is_reserved_component_name(&name) {
                    continue;
                }
                let file_type = entry.file_type().map_err(io_error)?;
                if !file_type.is_dir() && !file_type.is_file() {
                    return Err(VfsError::InvalidPath);
                }
                let len = if file_type.is_file() {
                    entry.metadata().map_err(io_error)?.len()
                } else {
                    0
                };
                let entry = DirectoryEntry {
                    name,
                    is_directory: file_type.is_dir(),
                    len,
                };
                if own.insert(folded_key(&entry.name), entry).is_some() {
                    return Err(VfsError::InvalidPath);
                }
            }
        }
        let mut merged: BTreeMap<String, DirectoryEntry> = package
            .into_iter()
            .map(|entry| (folded_key(&entry.name), entry))
            .filter(|(key, _)| !shadowed.contains(key))
            .collect();
        for (key, entry) in own {
            let keep_package_name =
                entry.is_directory && merged.get(&key).is_some_and(|package| package.is_directory);
            if !keep_package_name {
                merged.insert(key, entry);
            }
        }
        if merged.len() > MAX_DIRECTORY_ENTRIES {
            return Err(VfsError::DirectoryLimit);
        }
        Ok(merged.into_values().collect())
    }

    /// Creates one directory in the overlay. The parent must be visible in
    /// the merged view and the name free in it.
    pub fn create_directory(&self, path: &str) -> Result<(), VfsError> {
        let parsed = self.parse(path)?;
        if parsed
            .components
            .iter()
            .any(|component| is_reserved_component_name(component))
        {
            return Err(VfsError::InvalidPath);
        }
        let _guard = self
            .inner
            .write_lock
            .lock()
            .map_err(|_| VfsError::Io(io::ErrorKind::Other))?;
        match self.metadata(path) {
            Ok(_) => return Err(VfsError::AlreadyExists),
            Err(VfsError::NotFound) => {}
            Err(error) => return Err(error),
        }
        let parents = &parsed.components[..parsed.components.len() - 1];
        let parent = format!("{}:\\{}", parsed.drive, parents.join("\\"));
        if !self.metadata(&parent)?.is_directory {
            return Err(VfsError::NotFound);
        }
        if count_overlay_directories(&self.inner.root)? >= MAX_OVERLAY_DIRECTORIES {
            return Err(VfsError::DirectoryLimit);
        }
        ensure_overlay_directory(&self.inner.root, &self.inner.overlay_path(&parsed))
    }

    /// Content bytes the overlay currently holds, markers excluded.
    pub fn content_bytes(&self) -> u64 {
        self.inner.total_bytes.load(Ordering::SeqCst)
    }

    /// Records the canonical whiteout marker for `name` in `directory`,
    /// lifting any earlier differently-cased marker first.
    fn shadow(&self, directory: &Path, name: &str) -> Result<(), VfsError> {
        ensure_overlay_directory(&self.inner.root, directory)?;
        remove_markers(directory, name)?;
        let marker = directory.join(whiteout_name(name));
        if !marker.exists() {
            let file = File::create(&marker).map_err(io_error)?;
            file.sync_all().map_err(io_error)?;
        }
        Ok(())
    }
}
