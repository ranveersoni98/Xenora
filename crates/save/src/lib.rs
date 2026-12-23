// SPDX-License-Identifier: GPL-3.0-or-later

//! Bounded clean-room persistent save containers.
//!
//! This is an original host-side middleware model informed by public Microsoft
//! XGameSave documentation. It deliberately does not implement the guest ABI,
//! Xbox Live authentication, cloud synchronization or an authentic console
//! storage format. Containers are serialized as one original snapshot file and
//! replaced atomically so every submitted multi-blob update succeeds or leaves
//! the previous committed snapshot intact.

#![forbid(unsafe_code)]

use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{SystemTime, UNIX_EPOCH};

pub const MAX_CONTAINER_NAME_BYTES: usize = 256;
pub const MAX_BLOB_NAME_BYTES: usize = 256;
pub const MAX_BLOB_BYTES: usize = 16 * 1024 * 1024;
pub const MAX_UPDATE_BYTES: usize = 16 * 1024 * 1024;
pub const DEFAULT_QUOTA_BYTES: u64 = 256 * 1024 * 1024;
pub const MAX_CONTAINER_BYTES: u64 = 64 * 1024 * 1024;
pub const MAX_CONTAINERS: usize = 1024;
pub const MAX_BLOBS_PER_CONTAINER: usize = 1024;
/// Maximum bytes of one session key. Session keys stay short enough that
/// their directory name never needs chunking.
pub const MAX_SESSION_NAME_BYTES: usize = 60;
/// Directory below a shared host root holding one directory per session.
const SESSIONS_DIRECTORY: &str = "sessions";
const MAX_NAME_DEPTH: usize = 32;
const SNAPSHOT_MAGIC: &[u8; 8] = b"XNSAVE01";
const SNAPSHOT_VERSION_V1: u32 = 1;
const SNAPSHOT_VERSION: u32 = 2;
const SNAPSHOT_HEADER_BYTES: usize = 36;
const SNAPSHOT_FILE: &str = "container.xnsv";
const PREVIOUS_FILE: &str = "previous.xnsv";
const PENDING_PREVIOUS_FILE: &str = "previous-pending.xnsv";
const NAMESPACE_LOCK_FILE: &str = ".xenora-save.lock";
#[cfg(unix)]
static TRANSFER_SEQUENCE: AtomicU64 = AtomicU64::new(0);

#[cfg(test)]
thread_local! {
    /// Counts durability barriers on the current thread so unit tests can
    /// prove that an unchanged save performs no fsync. Release builds do not
    /// compile this seam.
    static FSYNC_COUNT: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
fn record_fsync() {
    FSYNC_COUNT.with(|count| count.set(count.get() + 1));
}

#[cfg(not(test))]
fn record_fsync() {}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SaveError {
    InvalidContainerName,
    InvalidBlobName,
    BlobTooLarge,
    UpdateTooLarge,
    ContainerTooLarge,
    QuotaExceeded,
    ContainerNotFound,
    BlobNotFound,
    DuplicateBlobAction,
    HandleExpired,
    ContainerInUse,
    CorruptContainer(String),
    TooManyContainers,
    TooManyBlobs,
    InvalidSessionName,
    SessionNotFound,
    Io(io::ErrorKind),
    PublicationNotSynced(io::ErrorKind),
    HistoryNotFinalized(io::ErrorKind),
    DeletionCleanupIncomplete(io::ErrorKind),
    PoisonedLock,
}

impl fmt::Display for SaveError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidContainerName => f.write_str("invalid save container name"),
            Self::InvalidBlobName => f.write_str("invalid save blob name"),
            Self::BlobTooLarge => f.write_str("save blob exceeds the 16 MiB bound"),
            Self::UpdateTooLarge => f.write_str("save update exceeds the 16 MiB bound"),
            Self::ContainerTooLarge => {
                f.write_str("save container exceeds the host snapshot bound")
            }
            Self::QuotaExceeded => f.write_str("save provider quota exceeded"),
            Self::ContainerNotFound => f.write_str("save container not found"),
            Self::BlobNotFound => f.write_str("save blob not found"),
            Self::DuplicateBlobAction => {
                f.write_str("a save update contains two actions for one blob")
            }
            Self::HandleExpired => f.write_str("save provider or container handle has expired"),
            Self::ContainerInUse => f.write_str("save container still has open handles"),
            Self::CorruptContainer(name) => write!(f, "save container `{name}` is corrupt"),
            Self::TooManyContainers => {
                f.write_str("save provider container count exceeds its bound")
            }
            Self::TooManyBlobs => f.write_str("save container blob count exceeds its bound"),
            Self::InvalidSessionName => f.write_str("invalid save session key"),
            Self::SessionNotFound => f.write_str("save session does not exist"),
            Self::Io(kind) => write!(f, "save storage I/O error: {kind:?}"),
            Self::PublicationNotSynced(kind) => {
                write!(f, "snapshot published, but directory sync failed: {kind:?}")
            }
            Self::HistoryNotFinalized(kind) => {
                write!(
                    f,
                    "snapshot published, but prior history was not finalized: {kind:?}"
                )
            }
            Self::DeletionCleanupIncomplete(kind) => {
                write!(
                    f,
                    "active snapshot removed, but delete synchronization or cleanup failed: {kind:?}"
                )
            }
            Self::PoisonedLock => f.write_str("save storage lock is poisoned"),
        }
    }
}
impl std::error::Error for SaveError {}

pub type Result<T> = std::result::Result<T, SaveError>;

fn io_error(error: io::Error) -> SaveError {
    SaveError::Io(error.kind())
}

fn valid_container_name(name: &str) -> bool {
    if name.is_empty() || name.len() > MAX_CONTAINER_NAME_BYTES || !name.is_ascii() {
        return false;
    }
    let split = name.rfind('/').map_or(0, |index| index + 1);
    let (path, file) = (&name[..split], &name[split..]);
    if file.is_empty() || file.ends_with('.') || file.contains("..") {
        return false;
    }
    path.bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'/')
        && file
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'.' | b'-'))
}

fn valid_blob_name(name: &str) -> bool {
    // The public pages name only a byte limit. Xenora's host model makes the
    // additional conservative choice of non-empty printable ASCII. Blob names
    // never become host paths in this snapshot format, so `/` needs no special
    // traversal rule here.
    !name.is_empty()
        && name.len() <= MAX_BLOB_NAME_BYTES
        && name.bytes().all(|byte| (0x20..=0x7e).contains(&byte))
}

fn valid_session_name(name: &str) -> bool {
    // Session keys become exactly one host directory name below the shared
    // root, so they exclude separators, dots and every other host-sensitive
    // character. The 60-byte bound keeps the name inside one filename.
    !name.is_empty()
        && name.len() <= MAX_SESSION_NAME_BYTES
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
}

fn valid_display_name(name: &str) -> bool {
    // Public documentation does not define a display-name grammar. The host
    // snapshot conservatively stores bounded UTF-8 without control characters;
    // the container's stable machine name remains the authoritative key.
    name.len() <= MAX_CONTAINER_NAME_BYTES && !name.bytes().any(|byte| byte < 0x20 || byte == 0x7f)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BlobInfo {
    pub name: String,
    pub size: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ContainerInfo {
    pub name: String,
    pub display_name: String,
    pub blob_count: u32,
    pub total_size: u64,
    pub last_modified: SystemTime,
    pub needs_sync: bool,
    pub generation: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Quota {
    pub limit: u64,
    pub used: u64,
    pub remaining: u64,
}

/// A validated snapshot borrowing its names and payloads from the file
/// bytes. Reads never copy blob data into a second container; callers copy
/// only what they return to the guest.
#[derive(Clone, Debug)]
struct SnapshotView<'a> {
    generation: u64,
    display_name: &'a str,
    blobs: BTreeMap<&'a str, &'a [u8]>,
}

impl SnapshotView<'_> {
    fn data_bytes(&self) -> u64 {
        self.blobs.values().map(|data| data.len() as u64).sum()
    }
}

/// One serialized entry: unchanged bytes borrowed from the active snapshot,
/// or bytes staged by this update.
enum BlobSource<'a> {
    Existing(&'a [u8]),
    Written(Vec<u8>),
}

impl BlobSource<'_> {
    fn bytes(&self) -> &[u8] {
        match self {
            Self::Existing(bytes) => bytes,
            Self::Written(bytes) => bytes,
        }
    }
}

use xenora_checksum::update_raw as crc32_update;

fn snapshot_checksum(header_fields: &[u8], entries: &[u8]) -> u32 {
    let crc = crc32_update(!0, header_fields);
    !crc32_update(crc, entries)
}

/// Serialize the header and every entry into exactly one buffer. Each blob
/// payload is copied once: unchanged entries straight from the bytes already
/// read from the active snapshot, staged entries from their update buffer.
fn serialize_snapshot(
    generation: u64,
    display_name: &str,
    blobs: &BTreeMap<Cow<'_, str>, BlobSource<'_>>,
) -> Result<Vec<u8>> {
    if blobs.len() > MAX_BLOBS_PER_CONTAINER {
        return Err(SaveError::TooManyBlobs);
    }
    let data_bytes: u64 = blobs
        .values()
        .map(|source| source.bytes().len() as u64)
        .sum();
    if data_bytes > MAX_CONTAINER_BYTES {
        return Err(SaveError::ContainerTooLarge);
    }
    if !valid_display_name(display_name) {
        return Err(SaveError::InvalidContainerName);
    }
    let entry_bytes = blobs.iter().try_fold(
        2u64.saturating_add(display_name.len() as u64),
        |total, (name, source)| {
            total
                .checked_add(6)
                .and_then(|value| value.checked_add(name.len() as u64))
                .and_then(|value| value.checked_add(source.bytes().len() as u64))
        },
    );
    let entry_bytes = entry_bytes.ok_or(SaveError::ContainerTooLarge)?;
    let total_bytes = entry_bytes
        .checked_add(SNAPSHOT_HEADER_BYTES as u64)
        .ok_or(SaveError::ContainerTooLarge)?;
    if total_bytes > MAX_CONTAINER_BYTES {
        return Err(SaveError::ContainerTooLarge);
    }
    let mut header_fields = [0u8; 24];
    header_fields[..4].copy_from_slice(&SNAPSHOT_VERSION.to_le_bytes());
    header_fields[4..12].copy_from_slice(&generation.to_le_bytes());
    header_fields[12..16].copy_from_slice(&(blobs.len() as u32).to_le_bytes());
    header_fields[16..24].copy_from_slice(&entry_bytes.to_le_bytes());
    let mut out = Vec::with_capacity(total_bytes as usize);
    out.extend_from_slice(SNAPSHOT_MAGIC);
    out.extend_from_slice(&header_fields);
    out.extend_from_slice(&[0; 4]);
    let mut crc = crc32_update(!0, &header_fields);
    let display_len = (display_name.len() as u16).to_le_bytes();
    out.extend_from_slice(&display_len);
    out.extend_from_slice(display_name.as_bytes());
    crc = crc32_update(crc, &display_len);
    crc = crc32_update(crc, display_name.as_bytes());
    for (name, source) in blobs {
        let data = source.bytes();
        let name_len = (name.len() as u16).to_le_bytes();
        let data_len = (data.len() as u32).to_le_bytes();
        out.extend_from_slice(&name_len);
        out.extend_from_slice(&data_len);
        out.extend_from_slice(name.as_bytes());
        out.extend_from_slice(data);
        crc = crc32_update(crc, &name_len);
        crc = crc32_update(crc, &data_len);
        crc = crc32_update(crc, name.as_bytes());
        crc = crc32_update(crc, data);
    }
    out[32..36].copy_from_slice(&(!crc).to_le_bytes());
    Ok(out)
}

fn take<'a>(bytes: &mut &'a [u8], count: usize) -> Option<&'a [u8]> {
    if bytes.len() < count {
        return None;
    }
    let (head, tail) = bytes.split_at(count);
    *bytes = tail;
    Some(head)
}

fn parse_snapshot<'a>(name: &'a str, bytes: &'a [u8]) -> Result<SnapshotView<'a>> {
    let corrupt = || SaveError::CorruptContainer(name.to_owned());
    if bytes.len() > MAX_CONTAINER_BYTES as usize || bytes.len() < SNAPSHOT_HEADER_BYTES {
        return Err(corrupt());
    }
    if bytes[..8] != SNAPSHOT_MAGIC[..] {
        return Err(corrupt());
    }
    let version = u32::from_le_bytes(bytes[8..12].try_into().unwrap());
    if version != SNAPSHOT_VERSION && version != SNAPSHOT_VERSION_V1 {
        return Err(corrupt());
    }
    let generation = u64::from_le_bytes(bytes[12..20].try_into().unwrap());
    let blob_count = u32::from_le_bytes(bytes[20..24].try_into().unwrap()) as usize;
    let entry_len = u64::from_le_bytes(bytes[24..32].try_into().unwrap()) as usize;
    let expected_crc = u32::from_le_bytes(bytes[32..36].try_into().unwrap());
    if blob_count > MAX_BLOBS_PER_CONTAINER
        || entry_len != bytes.len() - SNAPSHOT_HEADER_BYTES
        || snapshot_checksum(&bytes[8..32], &bytes[SNAPSHOT_HEADER_BYTES..]) != expected_crc
    {
        return Err(corrupt());
    }
    let mut entries = &bytes[SNAPSHOT_HEADER_BYTES..];
    let display_name = if version == SNAPSHOT_VERSION {
        let display_len = take(&mut entries, 2)
            .map(|x| u16::from_le_bytes(x.try_into().unwrap()) as usize)
            .ok_or_else(corrupt)?;
        let display_bytes = take(&mut entries, display_len).ok_or_else(corrupt)?;
        let display = std::str::from_utf8(display_bytes).map_err(|_| corrupt())?;
        if !valid_display_name(display) {
            return Err(corrupt());
        }
        display
    } else {
        name
    };
    let mut blobs = BTreeMap::new();
    for _ in 0..blob_count {
        let name_len = take(&mut entries, 2)
            .map(|x| u16::from_le_bytes(x.try_into().unwrap()) as usize)
            .ok_or_else(corrupt)?;
        let data_len = take(&mut entries, 4)
            .map(|x| u32::from_le_bytes(x.try_into().unwrap()) as usize)
            .ok_or_else(corrupt)?;
        let name_bytes = take(&mut entries, name_len).ok_or_else(corrupt)?;
        let data = take(&mut entries, data_len).ok_or_else(corrupt)?;
        let blob_name = std::str::from_utf8(name_bytes).map_err(|_| corrupt())?;
        if !valid_blob_name(blob_name) || data.len() > MAX_BLOB_BYTES {
            return Err(corrupt());
        }
        if blobs.insert(blob_name, data).is_some() {
            return Err(corrupt());
        }
    }
    if !entries.is_empty() {
        return Err(corrupt());
    }
    Ok(SnapshotView {
        generation,
        display_name,
        blobs,
    })
}

fn containers_root(root: &Path) -> PathBuf {
    root.join("containers")
}

fn relative_container_path(name: &str) -> PathBuf {
    // Encode the logical name rather than using it as a host path. This is
    // collision-free for every publicly valid name, including empty path
    // segments, and cannot contain separators, dots or other host-sensitive
    // characters. Components are capped well below common filename limits.
    let mut hex = String::with_capacity(name.len() * 2);
    for byte in name.bytes() {
        hex.push(char::from_digit((byte >> 4).into(), 16).unwrap());
        hex.push(char::from_digit((byte & 15).into(), 16).unwrap());
    }
    let mut path = PathBuf::new();
    for chunk in hex.as_bytes().chunks(120) {
        path.push(std::str::from_utf8(chunk).unwrap());
    }
    path
}

fn decode_encoded_container_name(encoded: &str) -> Option<String> {
    let hex: String = encoded
        .chars()
        .filter(|&character| character != '/')
        .collect();
    if hex.is_empty() || hex.len() > MAX_CONTAINER_NAME_BYTES * 2 || !hex.len().is_multiple_of(2) {
        return None;
    }
    let mut bytes = Vec::with_capacity(hex.len() / 2);
    for pair in hex.as_bytes().as_chunks::<2>().0 {
        let high = (pair[0] as char).to_digit(16)?;
        let low = (pair[1] as char).to_digit(16)?;
        bytes.push(((high << 4) | low) as u8);
    }
    let name = String::from_utf8(bytes).ok()?;
    valid_container_name(&name).then_some(name)
}

fn container_dir(root: &Path, name: &str) -> PathBuf {
    containers_root(root).join(relative_container_path(name))
}

fn snapshot_path(root: &Path, name: &str) -> PathBuf {
    container_dir(root, name).join(SNAPSHOT_FILE)
}

fn reject_symlink_components(root: &Path, name: &str) -> Result<()> {
    let mut current = containers_root(root);
    if let Ok(metadata) = fs::symlink_metadata(&current)
        && metadata.file_type().is_symlink()
    {
        return Err(SaveError::InvalidContainerName);
    }
    for component in relative_container_path(name).components() {
        if !matches!(component, Component::Normal(_)) {
            return Err(SaveError::InvalidContainerName);
        }
        current.push(component);
        if let Ok(metadata) = fs::symlink_metadata(&current)
            && metadata.file_type().is_symlink()
        {
            return Err(SaveError::InvalidContainerName);
        }
    }
    Ok(())
}

fn read_snapshot_file(
    path: &Path,
    name: &str,
    strict_identity: bool,
) -> Result<Option<(Vec<u8>, SystemTime)>> {
    let corrupt = || SaveError::CorruptContainer(name.to_owned());
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(io_error(error)),
    };
    if !metadata.is_file() || metadata.len() > MAX_CONTAINER_BYTES {
        return Err(corrupt());
    }
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    // A replacement FIFO must not block before descriptor validation.
    options.custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW);
    let file = match options.open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound && !strict_identity => {
            return Ok(None);
        }
        Err(error) => return Err(io_error(error)),
    };
    let opened = file.metadata().map_err(io_error)?;
    if !opened.is_file() || opened.len() > MAX_CONTAINER_BYTES {
        return Err(corrupt());
    }
    // Live snapshots may be atomically replaced while opening. An explicit
    // external archive must still be the same regular file checked above.
    #[cfg(unix)]
    if strict_identity {
        use std::os::unix::fs::MetadataExt;
        if (opened.dev(), opened.ino()) != (metadata.dev(), metadata.ino()) {
            return Err(corrupt());
        }
    }
    #[cfg(not(unix))]
    let _ = strict_identity;
    let mut file = file;
    let length = opened.len() as usize;
    let mut bytes = Vec::new();
    bytes
        .try_reserve_exact(length)
        .map_err(|_| SaveError::Io(io::ErrorKind::OutOfMemory))?;
    bytes.resize(length, 0);
    file.read_exact(&mut bytes).map_err(io_error)?;
    if file.read(&mut [0]).map_err(io_error)? != 0 {
        return Err(corrupt());
    }
    let modified = opened.modified().unwrap_or(UNIX_EPOCH);
    Ok(Some((bytes, modified)))
}

/// Read the active snapshot bytes of one container. Callers parse the bytes
/// into a borrowing view and copy only the data they hand out.
fn read_active_snapshot(root: &Path, name: &str) -> Result<Option<(Vec<u8>, SystemTime)>> {
    reject_symlink_components(root, name)?;
    read_snapshot_file(&snapshot_path(root, name), name, false)
}

fn validate_transfer_path(path: &Path) -> Result<()> {
    if path.file_name().is_none()
        || path
            .components()
            .any(|part| matches!(part, Component::ParentDir))
    {
        return Err(SaveError::Io(io::ErrorKind::InvalidInput));
    }
    Ok(())
}

fn require_absent(path: &Path) -> Result<()> {
    match fs::symlink_metadata(path) {
        Ok(_) => Err(SaveError::Io(io::ErrorKind::AlreadyExists)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(io_error(error)),
    }
}

// A hard link into the same directory publishes the fully synced inode only if
// the destination is still free. A racing producer cannot be replaced.
#[cfg(unix)]
fn publish_new_snapshot(destination: &Path, bytes: &[u8]) -> Result<()> {
    let directory = destination
        .parent()
        .expect("snapshot publication has a parent");
    for _ in 0..32 {
        let sequence = TRANSFER_SEQUENCE.fetch_add(1, Ordering::Relaxed);
        let temporary = directory.join(format!(
            ".save-transfer-{}-{sequence}.tmp",
            std::process::id()
        ));
        if temporary == destination {
            continue;
        }
        let mut file = match OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&temporary)
        {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(io_error(error)),
        };
        let outcome = file.write_all(bytes).and_then(|()| file.sync_all());
        if outcome.is_ok() {
            record_fsync();
        }
        drop(file);
        let outcome = outcome.and_then(|()| fs::hard_link(&temporary, destination));
        let _ = fs::remove_file(&temporary);
        outcome.map_err(io_error)?;
        return sync_publication_directory(directory);
    }
    Err(SaveError::Io(io::ErrorKind::AlreadyExists))
}

fn sync_directory(directory: &Path) -> io::Result<()> {
    File::open(directory)?.sync_all()?;
    record_fsync();
    Ok(())
}

fn sync_publication_directory(directory: &Path) -> Result<()> {
    sync_directory(directory).map_err(|error| SaveError::PublicationNotSynced(error.kind()))
}

fn sync_snapshot_ancestors(directory: &Path, root: &Path) -> Result<()> {
    for ancestor in directory
        .ancestors()
        .take_while(|ancestor| ancestor.starts_with(root))
    {
        sync_publication_directory(ancestor)?;
    }
    Ok(())
}

#[cfg(not(unix))]
fn publish_new_snapshot(_destination: &Path, _bytes: &[u8]) -> Result<()> {
    Err(SaveError::Io(io::ErrorKind::Unsupported))
}

fn cleanup_stale_temporary_files(directory: &Path) -> io::Result<()> {
    let entries = match fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    for entry in entries {
        let entry = entry?;
        if entry.file_type()?.is_file() {
            let name = entry.file_name();
            if name
                .to_str()
                .is_some_and(|text| text.starts_with(".container-") && text.ends_with(".tmp"))
            {
                fs::remove_file(entry.path())?;
            }
        }
    }
    Ok(())
}

fn remove_prior_snapshots(directory: &Path) -> io::Result<()> {
    let mut removed = false;
    for name in [PENDING_PREVIOUS_FILE, PREVIOUS_FILE] {
        match fs::remove_file(directory.join(name)) {
            Ok(()) => removed = true,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    if removed {
        // Make orphan cleanup durable before publishing a new active file.
        sync_directory(directory)?;
    }
    Ok(())
}

fn pending_previous(directory: &Path, name: &str) -> Result<Option<Vec<u8>>> {
    read_snapshot_file(&directory.join(PENDING_PREVIOUS_FILE), name, false)?
        .map(|(bytes, _)| {
            parse_snapshot(name, &bytes)?;
            Ok(bytes)
        })
        .transpose()
}

fn stage_snapshot(path: &Path, bytes: &[u8]) -> Result<()> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    options.mode(0o600);
    let mut file = options.open(path).map_err(io_error)?;
    let outcome = file.write_all(bytes).and_then(|()| file.sync_all());
    if outcome.is_ok() {
        record_fsync();
    }
    drop(file);
    if outcome.is_err() {
        let _ = fs::remove_file(path);
    }
    outcome.map_err(io_error)
}

fn stage_previous_snapshot(
    directory: &Path,
    name: &str,
    current: &[u8],
    sequence: u64,
) -> Result<()> {
    let pending = directory.join(PENDING_PREVIOUS_FILE);
    // A matching pending file was staged without publishing its replacement.
    // A distinct pending file is the logical previous version and must survive
    // until this write replaces the current file.
    if pending_previous(directory, name)?.is_some_and(|bytes| bytes.as_slice() != current) {
        // The interrupted writer may have renamed the active file but failed
        // to sync it. Stabilize it before replacing the finalized rollback.
        sync_directory(directory).map_err(io_error)?;
        fs::rename(&pending, directory.join(PREVIOUS_FILE)).map_err(io_error)?;
        sync_directory(directory).map_err(io_error)?;
    }
    let staged = directory.join(format!(
        ".container-previous-{}-{sequence}.tmp",
        std::process::id()
    ));
    stage_snapshot(&staged, current)?;
    if let Err(error) = fs::rename(&staged, pending) {
        let _ = fs::remove_file(staged);
        return Err(io_error(error));
    }
    sync_directory(directory).map_err(io_error)
}

fn remove_container_storage(root: &Path, name: &str) -> Result<()> {
    let directory = container_dir(root, name);
    fs::remove_file(directory.join(SNAPSHOT_FILE)).map_err(io_error)?;
    // Once the unlink succeeds, orphan history is invisible to prior export.
    // Keep that removal durable before deleting the orphaned history.
    sync_directory(&directory)
        .and_then(|()| cleanup_stale_temporary_files(&directory))
        .and_then(|()| remove_prior_snapshots(&directory))
        .map_err(|error| SaveError::DeletionCleanupIncomplete(error.kind()))?;

    // Containers are independent names even when one name is a path prefix of
    // another. Remove only empty directories left by this exact container;
    // nested containers and their snapshot files must remain untouched.
    let base = containers_root(root);
    let mut current = directory.as_path();
    while current != base && current.starts_with(&base) {
        if fs::remove_dir(current).is_err() {
            break;
        }
        let Some(parent) = current.parent() else {
            break;
        };
        current = parent;
    }
    Ok(())
}

fn snapshot_bytes_match(path: &Path, snapshot: &[u8]) -> Result<bool> {
    let mut file = File::open(path).map_err(io_error)?;
    if file.metadata().map_err(io_error)?.len() != snapshot.len() as u64 {
        return Ok(false);
    }
    let mut buffer = [0; 4096];
    for chunk in snapshot.chunks(buffer.len()) {
        let bytes = &mut buffer[..chunk.len()];
        file.read_exact(bytes).map_err(io_error)?;
        if &*bytes != chunk {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Whether a submitted update would leave the visible snapshot unchanged.
/// Generation is deliberately excluded: a save with identical blobs, display
/// name and payloads has nothing to make durable, so it must not pay for an
/// fsync or rotate history.
fn snapshot_content_unchanged(
    view: &SnapshotView<'_>,
    merged: &BTreeMap<Cow<'_, str>, BlobSource<'_>>,
    display_name: &str,
) -> bool {
    view.display_name == display_name
        && view.blobs.len() == merged.len()
        && merged.iter().all(|(name, source)| {
            view.blobs
                .get(name.as_ref())
                .is_some_and(|existing| *existing == source.bytes())
        })
}

#[allow(clippy::too_many_arguments)]
fn write_snapshot_atomic(
    root: &Path,
    name: &str,
    generation: u64,
    display_name: &str,
    blobs: &BTreeMap<Cow<'_, str>, BlobSource<'_>>,
    current: Option<&[u8]>,
    sequence: u64,
) -> Result<()> {
    reject_symlink_components(root, name)?;
    let directory = container_dir(root, name);
    fs::create_dir_all(&directory).map_err(io_error)?;
    cleanup_stale_temporary_files(&directory).map_err(io_error)?;
    let generation_saturated = generation == u64::MAX;
    let bytes = serialize_snapshot(generation, display_name, blobs)?;
    let temporary = directory.join(format!(".container-{}-{sequence}.tmp", std::process::id()));
    stage_snapshot(&temporary, &bytes)?;
    drop(bytes);
    let active = directory.join(SNAPSHOT_FILE);
    let outcome = (|| {
        if let Some(current) = current {
            // The namespace write lock still protects the same committed file;
            // verify it was not removed behind the lock before rotating history.
            match fs::symlink_metadata(&active) {
                Ok(metadata) if metadata.is_file() => {}
                Ok(_) => return Err(SaveError::CorruptContainer(name.to_owned())),
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    return Err(SaveError::ContainerNotFound);
                }
                Err(error) => return Err(io_error(error)),
            }
            if generation_saturated && snapshot_bytes_match(&temporary, current)? {
                // A byte-identical update cannot rotate the history.
                pending_previous(&directory, name)?;
                fs::remove_file(&temporary).map_err(io_error)?;
                return Ok(false);
            }
            stage_previous_snapshot(&directory, name, current, sequence)?;
        } else {
            remove_prior_snapshots(&directory).map_err(io_error)?;
        }
        fs::rename(&temporary, active).map_err(io_error)?;
        Ok(true)
    })();
    if outcome.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    if !outcome? {
        return Ok(());
    }
    sync_snapshot_ancestors(&directory, root)?;
    if current.is_some() {
        // The active snapshot is durable. A failure from here on must report
        // that it was committed, even if the history still has its pending name.
        fs::rename(
            directory.join(PENDING_PREVIOUS_FILE),
            directory.join(PREVIOUS_FILE),
        )
        .and_then(|()| sync_directory(&directory))
        .map_err(|error| SaveError::HistoryNotFinalized(error.kind()))?;
    }
    Ok(())
}

fn scan_containers(root: &Path) -> Result<Vec<ContainerInfo>> {
    let base = containers_root(root);
    match fs::symlink_metadata(&base) {
        Ok(metadata) if metadata.file_type().is_symlink() => {
            return Err(SaveError::InvalidContainerName);
        }
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(io_error(error)),
    }
    let mut out = Vec::new();
    let mut stack = vec![(base.clone(), String::new(), 0usize)];
    while let Some((directory, prefix, depth)) = stack.pop() {
        if depth > MAX_NAME_DEPTH {
            return Err(SaveError::TooManyContainers);
        }
        let entries = match fs::read_dir(&directory) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(io_error(error)),
        };
        for entry in entries {
            let entry = entry.map_err(io_error)?;
            let file_type = entry.file_type().map_err(io_error)?;
            if file_type.is_symlink() {
                return Err(SaveError::InvalidContainerName);
            }
            let entry_name = entry.file_name();
            let text = entry_name.to_str().ok_or(SaveError::InvalidContainerName)?;
            if file_type.is_dir() {
                let child = if prefix.is_empty() {
                    text.to_owned()
                } else {
                    format!("{prefix}/{text}")
                };
                stack.push((entry.path(), child, depth + 1));
            } else if file_type.is_file() && text == SNAPSHOT_FILE {
                if out.len() >= MAX_CONTAINERS {
                    return Err(SaveError::TooManyContainers);
                }
                let Some(name) = decode_encoded_container_name(&prefix) else {
                    return Err(SaveError::InvalidContainerName);
                };
                let Some((bytes, modified)) = read_snapshot_file(&entry.path(), &name, false)?
                else {
                    continue;
                };
                let snapshot = parse_snapshot(&name, &bytes)?;
                out.push(container_info(&name, &snapshot, modified));
            }
        }
    }
    out.sort_by(|left, right| left.name.cmp(&right.name));
    Ok(out)
}

fn container_info(name: &str, snapshot: &SnapshotView<'_>, modified: SystemTime) -> ContainerInfo {
    ContainerInfo {
        name: name.to_owned(),
        display_name: snapshot.display_name.to_owned(),
        blob_count: snapshot.blobs.len() as u32,
        total_size: snapshot.data_bytes(),
        last_modified: modified,
        needs_sync: false,
        generation: snapshot.generation,
    }
}

struct ProviderInner {
    root: PathBuf,
    quota: u64,
    active: AtomicBool,
    #[cfg(not(unix))]
    commit_lock: Mutex<()>,
    open_containers: Mutex<HashMap<String, usize>>,
    temporary_sequence: AtomicU64,
}

impl ProviderInner {
    fn active(&self) -> Result<()> {
        if self.active.load(Ordering::SeqCst) {
            Ok(())
        } else {
            Err(SaveError::HandleExpired)
        }
    }

    #[cfg(unix)]
    fn open_namespace_lock(&self, write: bool) -> Result<File> {
        use std::os::unix::fs::MetadataExt;

        // Open a separate descriptor for each operation. Retain the same
        // directory entry so every writer locks the same inode.
        let mut options = OpenOptions::new();
        options
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
        if write {
            options.write(true).create(true).truncate(false).mode(0o600);
        }
        let guard = options
            .open(self.root.join(NAMESPACE_LOCK_FILE))
            .map_err(io_error)?;
        let metadata = guard.metadata().map_err(io_error)?;
        if !metadata.is_file() || metadata.nlink() != 1 {
            return Err(SaveError::Io(io::ErrorKind::InvalidInput));
        }
        Ok(guard)
    }

    #[cfg(unix)]
    fn commit_guard(&self) -> Result<File> {
        let guard = self.open_namespace_lock(true)?;
        guard.lock().map_err(io_error)?;
        self.active()?;
        Ok(guard)
    }

    #[cfg(unix)]
    fn prior_guard(&self) -> Result<File> {
        let guard = self.open_namespace_lock(false)?;
        guard.lock_shared().map_err(io_error)?;
        self.active()?;
        Ok(guard)
    }

    #[cfg(not(unix))]
    fn commit_guard(&self) -> Result<MutexGuard<'_, ()>> {
        self.commit_lock.lock().map_err(|_| SaveError::PoisonedLock)
    }

    #[cfg(not(unix))]
    fn prior_guard(&self) -> Result<MutexGuard<'_, ()>> {
        self.commit_guard()
    }

    fn open_guard(&self) -> Result<MutexGuard<'_, HashMap<String, usize>>> {
        self.open_containers
            .lock()
            .map_err(|_| SaveError::PoisonedLock)
    }
}

/// A bounded local save provider over a dedicated host namespace.
/// On Unix, cooperating writers serialize mutations to the same namespace.
/// Container handle bookkeeping is local to one provider.
pub struct SaveProvider {
    inner: Arc<ProviderInner>,
}

impl SaveProvider {
    pub fn open(root: impl AsRef<Path>, quota_bytes: u64) -> Result<Self> {
        let root = root.as_ref();
        fs::create_dir_all(root).map_err(io_error)?;
        Self::open_canonical(root, quota_bytes)
    }

    /// Open an existing provider directory without creating any directories.
    pub fn open_existing(root: impl AsRef<Path>, quota_bytes: u64) -> Result<Self> {
        let root = root.as_ref();
        if !fs::symlink_metadata(root).map_err(io_error)?.is_dir() {
            return Err(SaveError::Io(io::ErrorKind::NotADirectory));
        }
        Self::open_canonical(root, quota_bytes)
    }

    fn open_canonical(root: &Path, quota_bytes: u64) -> Result<Self> {
        let root = root.canonicalize().map_err(io_error)?;
        if !root.is_dir() {
            return Err(SaveError::Io(io::ErrorKind::NotADirectory));
        }
        Ok(Self {
            inner: Arc::new(ProviderInner {
                root,
                quota: quota_bytes,
                active: AtomicBool::new(true),
                #[cfg(not(unix))]
                commit_lock: Mutex::new(()),
                open_containers: Mutex::new(HashMap::new()),
                temporary_sequence: AtomicU64::new(0),
            }),
        })
    }

    pub fn open_with_default_quota(root: impl AsRef<Path>) -> Result<Self> {
        Self::open(root, DEFAULT_QUOTA_BYTES)
    }

    /// Opens a session-scoped provider below one shared host root.
    ///
    /// Each validated session key owns an isolated container namespace and an
    /// independent quota below `<root>/sessions/<session>`. The shared-root
    /// provider from [`SaveProvider::open`] and every other session keep
    /// separate namespaces. A symlinked session directory is refused.
    pub fn open_session(root: impl AsRef<Path>, session: &str, quota_bytes: u64) -> Result<Self> {
        Self::open(Self::session_path(root.as_ref(), session)?, quota_bytes)
    }

    /// Open an existing session without creating a root, session, or containers.
    pub fn open_existing_session(
        root: impl AsRef<Path>,
        session: &str,
        quota_bytes: u64,
    ) -> Result<Self> {
        let base = Self::session_path(root.as_ref(), session)?;
        Self::open_existing(base, quota_bytes).map_err(|error| match error {
            SaveError::Io(io::ErrorKind::NotFound) => SaveError::SessionNotFound,
            other => other,
        })
    }

    fn session_path(root: &Path, session: &str) -> Result<PathBuf> {
        if !valid_session_name(session) {
            return Err(SaveError::InvalidSessionName);
        }
        let sessions = root.join(SESSIONS_DIRECTORY);
        if let Ok(metadata) = fs::symlink_metadata(&sessions)
            && metadata.file_type().is_symlink()
        {
            return Err(SaveError::InvalidSessionName);
        }
        let base = sessions.join(session);
        if let Ok(metadata) = fs::symlink_metadata(&base)
            && metadata.file_type().is_symlink()
        {
            return Err(SaveError::InvalidSessionName);
        }
        Ok(base)
    }

    /// Lists the session keys that exist below one shared host root, in
    /// deterministic order. Unexpected entries make the listing fail closed.
    pub fn list_sessions(root: impl AsRef<Path>) -> Result<Vec<String>> {
        let sessions = root.as_ref().join(SESSIONS_DIRECTORY);
        if let Ok(metadata) = fs::symlink_metadata(&sessions)
            && metadata.file_type().is_symlink()
        {
            return Err(SaveError::InvalidSessionName);
        }
        let entries = match fs::read_dir(&sessions) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(io_error(error)),
        };
        let mut names = Vec::new();
        for entry in entries {
            let entry = entry.map_err(io_error)?;
            if entry.file_type().map_err(io_error)?.is_symlink() {
                return Err(SaveError::InvalidSessionName);
            }
            let name = entry.file_name();
            let Some(text) = name.to_str() else {
                return Err(SaveError::InvalidSessionName);
            };
            if !entry.file_type().map_err(io_error)?.is_dir() || !valid_session_name(text) {
                return Err(SaveError::InvalidSessionName);
            }
            names.push(text.to_owned());
        }
        names.sort();
        Ok(names)
    }

    /// Removes one session's whole namespace below a shared host root. The
    /// caller must ensure no provider for that session is still open. A
    /// missing session reports [`SaveError::SessionNotFound`].
    pub fn delete_session(root: impl AsRef<Path>, session: &str) -> Result<()> {
        if !valid_session_name(session) {
            return Err(SaveError::InvalidSessionName);
        }
        let sessions = root.as_ref().join(SESSIONS_DIRECTORY);
        if let Ok(metadata) = fs::symlink_metadata(&sessions)
            && metadata.file_type().is_symlink()
        {
            return Err(SaveError::InvalidSessionName);
        }
        let base = sessions.join(session);
        match fs::symlink_metadata(&base) {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                return Err(SaveError::InvalidSessionName);
            }
            Ok(metadata) if !metadata.is_dir() => {
                return Err(SaveError::SessionNotFound);
            }
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Err(SaveError::SessionNotFound);
            }
            Err(error) => return Err(io_error(error)),
        }
        fs::remove_dir_all(&base).map_err(io_error)
    }

    pub fn close(&self) {
        self.inner.active.store(false, Ordering::SeqCst);
    }

    fn check_active(&self) -> Result<()> {
        self.inner.active()
    }

    pub fn create_container(&self, name: &str) -> Result<SaveContainer> {
        self.check_active()?;
        if !valid_container_name(name) {
            return Err(SaveError::InvalidContainerName);
        }
        reject_symlink_components(&self.inner.root, name)?;
        let mut open = self.inner.open_guard()?;
        let count = open.entry(name.to_owned()).or_insert(0);
        *count += 1;
        Ok(SaveContainer {
            provider: Arc::clone(&self.inner),
            name: name.to_owned(),
            closed: AtomicBool::new(false),
        })
    }

    pub fn enumerate_containers(&self) -> Result<Vec<ContainerInfo>> {
        self.check_active()?;
        scan_containers(&self.inner.root)
    }

    /// Back up one committed snapshot verbatim to a new private UNIX file.
    /// The chosen output must be outside this provider's live container tree.
    pub fn backup_container(&self, name: &str, destination: impl AsRef<Path>) -> Result<()> {
        self.check_active()?;
        if !valid_container_name(name) {
            return Err(SaveError::InvalidContainerName);
        }
        let destination = self.backup_destination(destination.as_ref())?;
        reject_symlink_components(&self.inner.root, name)?;
        let (bytes, _) = read_snapshot_file(&snapshot_path(&self.inner.root, name), name, false)?
            .ok_or(SaveError::ContainerNotFound)?;
        parse_snapshot(name, &bytes)?;
        publish_new_snapshot(&destination, &bytes)
    }

    /// Back up the preceding committed snapshot verbatim to a new private UNIX file.
    /// Finalized rollback data can be read even when the active snapshot is
    /// corrupt. Resolving pending history requires a valid active snapshot.
    /// An existing container with no retained history returns an I/O NotFound error.
    pub fn backup_previous_container(
        &self,
        name: &str,
        destination: impl AsRef<Path>,
    ) -> Result<()> {
        self.check_active()?;
        if !valid_container_name(name) {
            return Err(SaveError::InvalidContainerName);
        }
        let destination = self.backup_destination(destination.as_ref())?;
        let bytes = {
            let _guard = self.inner.prior_guard()?;
            reject_symlink_components(&self.inner.root, name)?;
            let directory = container_dir(&self.inner.root, name);
            let active = directory.join(SNAPSHOT_FILE);
            match fs::symlink_metadata(&active) {
                Ok(metadata) if metadata.is_file() => {}
                Ok(_) => return Err(SaveError::CorruptContainer(name.to_owned())),
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    return Err(SaveError::ContainerNotFound);
                }
                Err(error) => return Err(io_error(error)),
            }
            let candidate = pending_previous(&directory, name)?
                .map(|candidate| -> Result<_> {
                    let (current, _) = read_snapshot_file(&active, name, false)?
                        .ok_or(SaveError::ContainerNotFound)?;
                    // A corrupt active file cannot establish whether the
                    // pending candidate was staged before or after a commit.
                    parse_snapshot(name, &current)?;
                    Ok((current != candidate).then_some(candidate))
                })
                .transpose()?
                .flatten();
            if let Some(candidate) = candidate {
                candidate
            } else {
                let (previous, _) =
                    read_snapshot_file(&directory.join(PREVIOUS_FILE), name, false)?
                        .ok_or(SaveError::Io(io::ErrorKind::NotFound))?;
                parse_snapshot(name, &previous)?;
                previous
            }
        };
        publish_new_snapshot(&destination, &bytes)
    }

    fn backup_destination(&self, destination: &Path) -> Result<PathBuf> {
        validate_transfer_path(destination)?;
        let directory = destination
            .parent()
            .filter(|path| !path.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let directory = directory.canonicalize().map_err(io_error)?;
        if directory.starts_with(containers_root(&self.inner.root)) {
            return Err(SaveError::Io(io::ErrorKind::InvalidInput));
        }
        let filename = destination.file_name().expect("validated archive name");
        if filename.eq_ignore_ascii_case(std::ffi::OsStr::new(NAMESPACE_LOCK_FILE)) {
            return Err(SaveError::Io(io::ErrorKind::InvalidInput));
        }
        let destination = directory.join(filename);
        require_absent(&destination)?;
        Ok(destination)
    }

    /// Publish an original snapshot under a new logical name in this namespace.
    /// All archive validation and quota checks precede publication.
    pub fn restore_container(&self, name: &str, archive: impl AsRef<Path>) -> Result<()> {
        self.check_active()?;
        if !valid_container_name(name) {
            return Err(SaveError::InvalidContainerName);
        }
        let archive = archive.as_ref();
        validate_transfer_path(archive)?;
        let (bytes, _) = read_snapshot_file(archive, name, true)?
            .ok_or(SaveError::Io(io::ErrorKind::NotFound))?;
        let archive_size = parse_snapshot(name, &bytes)?.data_bytes();
        let _commit = self.inner.commit_guard()?;
        let open = self.inner.open_guard()?;
        if open.contains_key(name) {
            return Err(SaveError::ContainerInUse);
        }
        reject_symlink_components(&self.inner.root, name)?;
        let destination = snapshot_path(&self.inner.root, name);
        require_absent(&destination)?;
        let containers = scan_containers(&self.inner.root)?;
        if containers.len() >= MAX_CONTAINERS {
            return Err(SaveError::TooManyContainers);
        }
        let used: u64 = containers.iter().map(|entry| entry.total_size).sum();
        if used.saturating_add(archive_size) > self.inner.quota {
            return Err(SaveError::QuotaExceeded);
        }
        let directory = destination
            .parent()
            .expect("snapshot destination has a parent");
        fs::create_dir_all(directory).map_err(io_error)?;
        reject_symlink_components(&self.inner.root, name)?;
        remove_prior_snapshots(directory).map_err(io_error)?;
        publish_new_snapshot(&destination, &bytes)?;
        // Publication already synchronized the snapshot's immediate parent.
        let parent = directory
            .parent()
            .expect("container directory has a parent");
        sync_snapshot_ancestors(parent, &self.inner.root)
    }

    pub fn delete_container(&self, name: &str) -> Result<()> {
        self.check_active()?;
        if !valid_container_name(name) {
            return Err(SaveError::InvalidContainerName);
        }
        let _commit = self.inner.commit_guard()?;
        let open = self.inner.open_guard()?;
        if open.get(name).copied().unwrap_or(0) != 0 {
            return Err(SaveError::ContainerInUse);
        }
        let Some((bytes, _)) = read_active_snapshot(&self.inner.root, name)? else {
            return Err(SaveError::ContainerNotFound);
        };
        parse_snapshot(name, &bytes)?;
        drop(bytes);
        remove_container_storage(&self.inner.root, name)
    }

    pub fn quota(&self) -> Result<Quota> {
        self.check_active()?;
        let used = scan_containers(&self.inner.root)?
            .iter()
            .map(|entry| entry.total_size)
            .sum();
        Ok(Quota {
            limit: self.inner.quota,
            used,
            remaining: self.inner.quota.saturating_sub(used),
        })
    }
}

/// A closeable name binding for one save container.
pub struct SaveContainer {
    provider: Arc<ProviderInner>,
    name: String,
    closed: AtomicBool,
}

impl SaveContainer {
    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn close(&self) {
        self.close_inner();
    }

    fn close_inner(&self) -> bool {
        if self.closed.swap(true, Ordering::SeqCst) {
            return false;
        }
        if let Ok(mut open) = self.provider.open_containers.lock()
            && let Some(count) = open.get_mut(&self.name)
        {
            *count -= 1;
            if *count == 0 {
                open.remove(&self.name);
            }
        }
        true
    }

    fn check_active(&self) -> Result<()> {
        self.provider.active()?;
        if self.closed.load(Ordering::SeqCst) {
            Err(SaveError::HandleExpired)
        } else {
            Ok(())
        }
    }

    pub fn info(&self) -> Result<ContainerInfo> {
        self.check_active()?;
        let Some((bytes, modified)) = read_active_snapshot(&self.provider.root, &self.name)? else {
            return Err(SaveError::ContainerNotFound);
        };
        let snapshot = parse_snapshot(&self.name, &bytes)?;
        Ok(container_info(&self.name, &snapshot, modified))
    }

    pub fn enumerate_blobs(&self) -> Result<Vec<BlobInfo>> {
        self.check_active()?;
        let Some((bytes, _)) = read_active_snapshot(&self.provider.root, &self.name)? else {
            return Err(SaveError::ContainerNotFound);
        };
        let snapshot = parse_snapshot(&self.name, &bytes)?;
        Ok(snapshot
            .blobs
            .iter()
            .map(|(name, data)| BlobInfo {
                name: (*name).to_owned(),
                size: data.len() as u64,
            })
            .collect())
    }

    pub fn read_blob(&self, name: &str) -> Result<Vec<u8>> {
        self.check_active()?;
        if !valid_blob_name(name) {
            return Err(SaveError::InvalidBlobName);
        }
        let Some((bytes, _)) = read_active_snapshot(&self.provider.root, &self.name)? else {
            return Err(SaveError::ContainerNotFound);
        };
        let snapshot = parse_snapshot(&self.name, &bytes)?;
        snapshot
            .blobs
            .get(name)
            .map(|data| (*data).to_vec())
            .ok_or(SaveError::BlobNotFound)
    }

    pub fn create_update(&self) -> Result<SaveUpdate> {
        self.check_active()?;
        Ok(SaveUpdate {
            container: self.clone_binding()?,
            actions: BTreeMap::new(),
            written_bytes: 0,
            display_name: None,
        })
    }

    /// Create an update which also atomically replaces the container display
    /// name. The stable container name remains the identity and storage key.
    pub fn create_update_with_display_name(&self, display_name: &str) -> Result<SaveUpdate> {
        self.check_active()?;
        if !valid_display_name(display_name) {
            return Err(SaveError::InvalidContainerName);
        }
        Ok(SaveUpdate {
            container: self.clone_binding()?,
            actions: BTreeMap::new(),
            written_bytes: 0,
            display_name: Some(display_name.to_owned()),
        })
    }

    fn clone_binding(&self) -> Result<SaveContainer> {
        self.provider.active()?;
        let mut open = self.provider.open_guard()?;
        if self.closed.load(Ordering::SeqCst) {
            return Err(SaveError::HandleExpired);
        }
        *open.entry(self.name.clone()).or_insert(0) += 1;
        Ok(SaveContainer {
            provider: Arc::clone(&self.provider),
            name: self.name.clone(),
            closed: AtomicBool::new(false),
        })
    }
}

impl Drop for SaveContainer {
    fn drop(&mut self) {
        self.close_inner();
    }
}

#[derive(Clone, Debug)]
enum BlobAction {
    Write(Vec<u8>),
    Delete,
}

/// One consumable atomic update. Validation failures consume no storage state;
/// like the public handle contract, `submit` consumes the update either way.
pub struct SaveUpdate {
    container: SaveContainer,
    actions: BTreeMap<String, BlobAction>,
    written_bytes: usize,
    display_name: Option<String>,
}

impl SaveUpdate {
    fn check_active(&self) -> Result<()> {
        self.container.check_active()
    }

    pub fn write_blob(&mut self, name: &str, data: impl AsRef<[u8]>) -> Result<()> {
        self.check_active()?;
        if !valid_blob_name(name) {
            return Err(SaveError::InvalidBlobName);
        }
        let data = data.as_ref();
        if data.len() > MAX_BLOB_BYTES {
            return Err(SaveError::BlobTooLarge);
        }
        if self.written_bytes.saturating_add(data.len()) > MAX_UPDATE_BYTES {
            return Err(SaveError::UpdateTooLarge);
        }
        if self.actions.contains_key(name) {
            return Err(SaveError::DuplicateBlobAction);
        }
        if self.actions.len() >= MAX_BLOBS_PER_CONTAINER {
            return Err(SaveError::TooManyBlobs);
        }
        self.written_bytes += data.len();
        self.actions
            .insert(name.to_owned(), BlobAction::Write(data.to_vec()));
        Ok(())
    }

    pub fn delete_blob(&mut self, name: &str) -> Result<()> {
        self.check_active()?;
        if !valid_blob_name(name) {
            return Err(SaveError::InvalidBlobName);
        }
        if self.actions.contains_key(name) {
            return Err(SaveError::DuplicateBlobAction);
        }
        if self.actions.len() >= MAX_BLOBS_PER_CONTAINER {
            return Err(SaveError::TooManyBlobs);
        }
        self.actions.insert(name.to_owned(), BlobAction::Delete);
        Ok(())
    }

    pub fn submit(self) -> Result<()> {
        self.container.check_active()?;
        let provider = Arc::clone(&self.container.provider);
        let _guard = provider.commit_guard()?;
        let name = self.container.name.clone();
        // Read the active snapshot once: the same bytes feed the merge, the
        // quota delta and the rollback history, with no payload copy per blob.
        let current = read_active_snapshot(&provider.root, &name)?;
        let current_bytes = current.map(|(bytes, _)| bytes);
        let view = match &current_bytes {
            Some(bytes) => Some(parse_snapshot(&name, bytes)?),
            None => None,
        };
        let has_existing = view.is_some();
        let old_container_bytes = view.as_ref().map_or(0, |view| view.data_bytes());
        let mut merged: BTreeMap<Cow<'_, str>, BlobSource<'_>> = match &view {
            Some(view) => view
                .blobs
                .iter()
                .map(|(blob, data)| (Cow::Borrowed(*blob), BlobSource::Existing(data)))
                .collect(),
            None => BTreeMap::new(),
        };
        for (blob, action) in self.actions {
            match action {
                BlobAction::Write(data) => {
                    merged.insert(Cow::Owned(blob), BlobSource::Written(data));
                }
                BlobAction::Delete => {
                    if merged.remove(blob.as_str()).is_none() {
                        return Err(SaveError::BlobNotFound);
                    }
                }
            }
        }
        if merged.len() > MAX_BLOBS_PER_CONTAINER {
            return Err(SaveError::TooManyBlobs);
        }
        let new_container_bytes: u64 = merged
            .values()
            .map(|source| source.bytes().len() as u64)
            .sum();
        if new_container_bytes > MAX_CONTAINER_BYTES {
            return Err(SaveError::ContainerTooLarge);
        }
        let display_name = match (&self.display_name, &view) {
            (Some(display), _) => display.as_str(),
            (None, Some(view)) => view.display_name,
            (None, None) => name.as_str(),
        };
        // An unchanged update has nothing to make durable, cannot change quota
        // usage or the container count, and needs no history rotation, so it
        // returns before the namespace scan that a real write needs for its
        // quota and container-limit checks. Quota health stays observable
        // through `SaveProvider::quota`.
        if let Some(view) = &view
            && snapshot_content_unchanged(view, &merged, display_name)
        {
            return Ok(());
        }
        let generation = view
            .as_ref()
            .map_or(1, |view| view.generation.saturating_add(1));
        let all = scan_containers(&provider.root)?;
        if !has_existing && all.len() >= MAX_CONTAINERS {
            return Err(SaveError::TooManyContainers);
        }
        let total_used: u64 = all.iter().map(|entry| entry.total_size).sum();
        let other_usage = total_used.saturating_sub(old_container_bytes);
        if other_usage.saturating_add(new_container_bytes) > provider.quota {
            return Err(SaveError::QuotaExceeded);
        }
        let sequence = provider.temporary_sequence.fetch_add(1, Ordering::SeqCst);
        write_snapshot_atomic(
            &provider.root,
            &name,
            generation,
            display_name,
            &merged,
            current_bytes.as_deref(),
            sequence,
        )
    }

    pub fn close(self) {}
}

#[cfg(all(test, unix))]
mod namespace_lock_tests {
    use super::*;
    use std::{fs::TryLockError, process::Command};

    #[test]
    fn failed_active_unlink_keeps_both_prior_files() {
        let root = std::env::temp_dir().join(format!(
            "xenora-delete-order-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let directory = container_dir(&root, "slot");
        fs::create_dir_all(directory.join(SNAPSHOT_FILE)).unwrap();
        let previous = directory.join(PREVIOUS_FILE);
        let pending = directory.join(PENDING_PREVIOUS_FILE);
        fs::write(&previous, b"previous").unwrap();
        fs::write(&pending, b"pending").unwrap();

        // A directory cannot be unlinked by remove_file on Unix.
        let result = remove_container_storage(&root, "slot");
        let retained_previous = fs::read(previous);
        let retained_pending = fs::read(pending);
        fs::remove_dir_all(&root).unwrap();
        assert!(matches!(result, Err(SaveError::Io(_))));
        assert_eq!(retained_previous.unwrap(), b"previous");
        assert_eq!(retained_pending.unwrap(), b"pending");
    }

    #[test]
    fn namespace_guard_excludes_independent_process() {
        if let Some(path) = std::env::var_os("XENORA_TEST_SAVE_LOCK_PATH") {
            let lock = OpenOptions::new()
                .read(true)
                .write(true)
                .open(path)
                .unwrap();
            let result = lock.try_lock();
            if std::env::var_os("XENORA_TEST_SAVE_LOCK_HELD").is_some() {
                assert!(matches!(result, Err(TryLockError::WouldBlock)));
            } else {
                result.unwrap();
            }
            println!("independent lock probe ran");
            return;
        }

        let root = std::env::temp_dir().join(format!(
            "xenora-lock-unit-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let provider = SaveProvider::open(&root, DEFAULT_QUOTA_BYTES).unwrap();
        let held = provider.inner.commit_guard().unwrap();
        let probe = |locked| {
            let mut child = Command::new(std::env::current_exe().unwrap());
            child
                .args([
                    "--exact",
                    "namespace_lock_tests::namespace_guard_excludes_independent_process",
                    "--nocapture",
                ])
                .env("XENORA_TEST_SAVE_LOCK_PATH", root.join(NAMESPACE_LOCK_FILE))
                .env_remove("XENORA_TEST_SAVE_LOCK_HELD");
            if locked {
                child.env("XENORA_TEST_SAVE_LOCK_HELD", "1");
            }
            child.output().unwrap()
        };
        let excluded = probe(true);
        drop(held);
        let available = probe(false);
        fs::remove_dir_all(&root).unwrap();
        for output in [excluded, available] {
            assert!(
                output.status.success(),
                "child lock probe failed: {output:?}"
            );
            assert!(
                String::from_utf8_lossy(&output.stdout).contains("independent lock probe ran"),
                "child lock probe was not executed: {output:?}"
            );
        }
    }
}

#[cfg(all(test, unix))]
mod commit_durability_tests {
    use super::*;

    fn temp_root(tag: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "xenora-save-{tag}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ))
    }

    #[test]
    fn unchanged_submit_skips_fsync_while_changed_submit_still_syncs() {
        let root = temp_root("fsync");
        let provider = SaveProvider::open(&root, DEFAULT_QUOTA_BYTES).unwrap();
        let container = provider.create_container("slot").unwrap();
        let mut update = container.create_update().unwrap();
        update.write_blob("progress", b"chapter-2").unwrap();
        update.submit().unwrap();
        let committed_generation = container.info().unwrap().generation;

        // The seam counts durability barriers on this test thread.
        let before_unchanged = FSYNC_COUNT.with(|count| count.get());
        container.create_update().unwrap().submit().unwrap();
        let after_unchanged = FSYNC_COUNT.with(|count| count.get());
        assert_eq!(
            after_unchanged, before_unchanged,
            "an unchanged save must not fsync"
        );
        assert_eq!(container.info().unwrap().generation, committed_generation);
        assert_eq!(container.read_blob("progress").unwrap(), b"chapter-2");

        let mut changed = container.create_update().unwrap();
        changed.write_blob("progress", b"chapter-3").unwrap();
        changed.submit().unwrap();
        let after_changed = FSYNC_COUNT.with(|count| count.get());
        assert!(
            after_changed > after_unchanged,
            "a changed save must still fsync: {after_unchanged} -> {after_changed}"
        );
        assert_eq!(container.read_blob("progress").unwrap(), b"chapter-3");
        fs::remove_dir_all(&root).unwrap();
    }
}
