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

fn read_guest_path(memory: &GuestMemory, address: u64) -> Result<Option<String>, MemoryError> {
    if address == 0 {
        return Ok(None);
    }
    let mut units = Vec::new();
    for index in 0..260 {
        let slot = address
            .checked_add(index * 2)
            .ok_or(MemoryError::Overflow)?;
        let unit = memory.read_u16(slot)?;
        if unit == 0 {
            let Ok(path) = String::from_utf16(&units) else {
                return Ok(None);
            };
            // The empty string is no path at all: every operation on it
            // fails as invalid. Dot components stay untouched here - the
            // consumers resolve them at the point the path becomes
            // root-anchored, because a relative `..` must first join the
            // working directory before it knows what it climbs.
            if path.is_empty() {
                return Ok(None);
            }
            let path = path.replace('/', "\\").to_lowercase();
            // A drive-rooted `c:\foo` is an absolute path: it anchors at
            // the volume root exactly as a leading separator does, so it
            // keeps its anchor rather than collapsing into the relative
            // `foo` - which would resolve against the working directory and
            // stop resolving the moment the process leaves its start
            // directory (#1342).
            let name = match path.strip_prefix("c:\\") {
                Some(rest) => format!("\\{rest}"),
                None => path,
            };
            return Ok(Some(name));
        }
        units.push(unit);
    }
    Ok(None)
}

// The object keys of the drive are relative to its root, so a leading
// separator - which anchors the path at the drive root on Windows - is
// consumed rather than validated as a component: the anchor itself names no
// component. Exactly one separator is consumed. A second would be the UNC
// prefix this model cannot express, and stays invalid through the empty
// leading component it leaves behind; so does the bare root, which no
// object operation names. Consumers that resolve paths lexically against
// the working directory read the raw form instead, because the anchor is
// load-bearing there.
fn strip_root_anchor(name: &str) -> &str {
    name.strip_prefix('\\').unwrap_or(name)
}

/// The NUL device, as DOS device names resolve: the final component's base
/// name - before any extension - is `nul`, in any directory position. The
/// device needs no directory behind it, and nothing traverses into it: a
/// component after the device name cannot resolve. The paths the drive
/// compares here are already lowercase.
pub(super) fn is_nul_path(path: &str) -> bool {
    let final_component = path.rsplit('\\').next().unwrap_or_default();
    final_component.split('.').next().unwrap_or_default() == "nul"
}

/// The lexical resolution the path rules document: `.` is the directory the
/// path is already in and drops, `..` is its parent and pops one component,
/// and a `..` at the root stays at the root because there is nothing to pop.
/// The resolution is purely lexical - `a\..\b` is exactly `b` whether or
/// not `a` ever existed - and it runs ahead of validation, so the dot
/// components are never file names at all while a real name ending with a
/// dot stays rejected exactly as before.
fn resolve_dots(path: &str) -> String {
    let mut components: Vec<&str> = Vec::new();
    for component in path.split('\\') {
        match component {
            "." => {}
            ".." => {
                // The leading empty component of an anchored path is no real
                // component: the root cannot be climbed past, so it stays.
                if components.last().is_some_and(|last| !last.is_empty()) {
                    components.pop();
                }
            }
            _ => components.push(component),
        }
    }
    components.join("\\")
}

fn valid_key(name: &str) -> bool {
    // The empty key is the root: a path of dot components resolves to it.
    if name.is_empty() {
        return true;
    }
    if is_nul_path(name) {
        // The device resolves in any directory position; the components
        // before its name still have to be valid ones, and a trailing
        // component after the device name makes the path no device path at
        // all - it is rejected as a component, exactly as before.
        let directory = parent(name);
        return directory.is_empty() || directory.split('\\').all(valid_component);
    }
    name.split('\\').all(valid_component)
}

/// The bare drive key a guest path names, resolved as the drive resolves
/// every path: separators of either kind fold, dot segments resolve against
/// the process working directory, the drive prefix drops, and the empty key
/// is the volume root. `None` when any component is not a name the drive
/// accepts.
fn resolve_bare_path(state: &ServicesState, name: &str) -> Option<String> {
    let cwd = state.crt_streams().working_directory();
    resolve_bare_path_from(&cwd, name)
}

fn resolve_bare_path_from(cwd: &str, name: &str) -> Option<String> {
    // A drive prefix (`c:`) anchors at the volume; what remains resolves
    // against the working directory, dot segments included.
    let stripped = name.replace('/', "\\");
    let body = stripped.strip_prefix("c:").unwrap_or(&stripped);
    // `resolve_directory` deliberately drops empty segments while resolving
    // dot components against the working directory. Validate the raw shape
    // first so that an empty drive key or a single leading separator stays
    // the volume root, but a second separator, an interior double separator
    // or a trailing separator after a name still names no object. This
    // restores the rejection the object-key entrance applied before kernel32
    // paths were resolved with their anchor intact (#1562).
    let shape_ok = if body.is_empty() || body == "\\" {
        true
    } else {
        let mut components = body.split('\\');
        if body.starts_with('\\') {
            components.next();
        }
        components.all(|part| !part.is_empty())
    };
    if !shape_ok {
        return None;
    }
    let resolved = super::crt::resolve_directory(cwd, body);
    if resolved
        .split('\\')
        .all(|part| part.is_empty() || valid_component(part))
    {
        Some(resolved)
    } else {
        None
    }
}

/// The kernel32 path entrance: every service resolves a relative name
/// against the working directory exactly as the kernel32 paths of Windows
/// do, so the services share one reader-resolver pair per width.
fn kernel32_path_a(
    state: &ServicesState,
    memory: &GuestMemory,
    address: u64,
) -> Result<Option<String>, MemoryError> {
    // The raw name keeps its root anchor: stripping it before the working
    // directory resolution would read an absolute path as relative and
    // prefix the working directory a second time.
    Ok(read_guest_path_a(memory, address)?.and_then(|name| resolve_bare_path(state, &name)))
}

fn kernel32_path_w(
    state: &ServicesState,
    memory: &GuestMemory,
    address: u64,
) -> Result<Option<String>, MemoryError> {
    Ok(read_guest_path(memory, address)?.and_then(|name| resolve_bare_path(state, &name)))
}

fn guest_path(memory: &GuestMemory, address: u64) -> Result<Option<String>, MemoryError> {
    Ok(read_guest_path(memory, address)?
        .map(|name| resolve_dots(strip_root_anchor(&name)))
        .filter(|name| valid_key(name)))
}

/// The narrow form of `read_guest_path`: the process code page is UTF-8, so
/// the bytes are UTF-8 and no code page conversion applies. Invalid UTF-8
/// is no path, like an invalid wide string.
fn read_guest_path_a(memory: &GuestMemory, address: u64) -> Result<Option<String>, MemoryError> {
    if address == 0 {
        return Ok(None);
    }
    let mut bytes = Vec::new();
    for index in 0..260u64 {
        let slot = address.checked_add(index).ok_or(MemoryError::Overflow)?;
        let byte = memory.read_u8(slot)?;
        if byte == 0 {
            let Ok(path) = String::from_utf8(bytes) else {
                return Ok(None);
            };
            if path.is_empty() {
                return Ok(None);
            }
            let path = path.replace('/', "\\").to_lowercase();
            // A drive-rooted `c:\foo` is an absolute path: it anchors at
            // the volume root exactly as a leading separator does, so it
            // keeps its anchor rather than collapsing into the relative
            // `foo` - which would resolve against the working directory and
            // stop resolving the moment the process leaves its start
            // directory (#1342).
            let name = match path.strip_prefix("c:\\") {
                Some(rest) => format!("\\{rest}"),
                None => path,
            };
            return Ok(Some(name));
        }
        bytes.push(byte);
    }
    Ok(None)
}

fn guest_path_a(memory: &GuestMemory, address: u64) -> Result<Option<String>, MemoryError> {
    Ok(read_guest_path_a(memory, address)?
        .map(|name| resolve_dots(strip_root_anchor(&name)))
        .filter(|name| valid_key(name)))
}

// The operations the wide and narrow forms share. Each answers the error
// code it fails with, and the closures translate it through `fail`.

fn create_directory(objects: &mut super::ObjectState, path: &str) -> Result<(), u32> {
    let parent = parent(path);
    if !parent.is_empty() && !objects.directories.contains(parent) {
        return Err(PATH_NOT_FOUND);
    }
    if objects.directories.contains(path)
        || objects.files.contains_key(path)
        || objects.hardlinks.contains_key(path)
        || objects.symlinks.contains_key(path)
    {
        return Err(ALREADY_EXISTS);
    }
    if objects.directories.len() >= MAX_DIRECTORIES {
        return Err(DISK_FULL);
    }
    objects.directories.insert(path.to_owned());
    Ok(())
}

fn remove_directory(objects: &mut super::ObjectState, path: &str) -> Result<(), u32> {
    if !objects.directories.contains(path) {
        return Err(PATH_NOT_FOUND);
    }
    if objects.directories.iter().any(|key| parent(key) == path)
        || objects.files.keys().any(|key| parent(key) == path)
        || objects.hardlinks.keys().any(|key| parent(key) == path)
        || objects.symlinks.keys().any(|key| parent(key) == path)
    {
        return Err(DIRECTORY_NOT_EMPTY);
    }
    objects.directories.remove(path);
    Ok(())
}

fn move_file(
    objects: &mut super::ObjectState,
    source: &str,
    target: &str,
    replace_existing: bool,
) -> Result<(), u32> {
    if [source, target].into_iter().any(|name| objects.cxiii_streams.contains_key(
        objects.hardlinks.get(name).map_or(name, String::as_str))) {
        return Err(ERROR_ACCESS_DENIED);
    }
    if [parent(source), parent(target)]
        .into_iter()
        .any(|path| !path.is_empty() && !objects.directories.contains(path))
    {
        return Err(PATH_NOT_FOUND);
    }
    if objects.directories.contains(source) {
        return Err(ERROR_NOT_SUPPORTED);
    }
    if !objects.files.contains_key(source) && !objects.hardlinks.contains_key(source) {
        return Err(FILE_NOT_FOUND);
    }
    // A failed move must not modify the destination: every validation,
    // including the open-source sharing check, runs before a replaceable
    // target is removed. `MOVEFILE_REPLACE_EXISTING` only permits the
    // removal; it does not make the removal happen first.
    if objects
        .handles
        .values()
        .any(|object| matches!(object, GuestObject::File(file) if file.path == source))
    {
        return Err(SHARING_VIOLATION);
    }
    let target_is_directory = objects.directories.contains(target);
    let target_exists = objects.files.contains_key(target)
        || target_is_directory
        || objects.hardlinks.contains_key(target);
    if target_exists {
        if !replace_existing || source == target {
            return Err(ALREADY_EXISTS);
        }
        if target_is_directory {
            return Err(ERROR_ACCESS_DENIED);
        }
        if objects
            .handles
            .values()
            .any(|object| matches!(object, GuestObject::File(file) if file.path == target))
        {
            return Err(SHARING_VIOLATION);
        }
        objects.drive_remove(target);
    }
    objects.drive_rename(source, target);
    Ok(())
}

/// Copies a file inside the drive: `CopyFile` of either width. Windows
/// refuses a copy onto itself with a sharing violation, and the copy of an
/// open file shares the content the opener sees.
fn copy_file(
    objects: &mut super::ObjectState,
    source: &str,
    target: &str,
    fail_if_exists: bool,
) -> Result<(), u32> {
    if source == target {
        return Err(SHARING_VIOLATION);
    }
    if [parent(source), parent(target)]
        .into_iter()
        .any(|path| !path.is_empty() && !objects.directories.contains(path))
    {
        return Err(PATH_NOT_FOUND);
    }
    if objects.directories.contains(source) || objects.directories.contains(target) {
        return Err(ERROR_ACCESS_DENIED);
    }
    let canonical = objects.hardlinks.get(source).map_or(source, String::as_str);
    let target_canonical = objects.hardlinks.get(target).map_or(target, String::as_str);
    if objects.cxiii_streams.contains_key(canonical) || objects.cxiii_streams.contains_key(target_canonical) {
        return Err(ERROR_NOT_SUPPORTED);
    }
    let Some(data) = objects.files.get(canonical).cloned() else {
        return Err(FILE_NOT_FOUND);
    };
    if fail_if_exists
        && (objects.files.contains_key(target) || objects.hardlinks.contains_key(target))
    {
        return Err(FILE_EXISTS);
    }
    let copied = data.lock().expect("synthetic file").clone();
    objects
        .files
        .insert(target.to_owned(), Arc::new(Mutex::new(copied)));
    Ok(())
}

struct SearchEntry {
    name: String,
    attributes: u32,
    size: u64,
    times: [u64; 3],
    // The reparse tag a reparse point answers in dwReserved0, exactly as
    // the find data of Windows carries it: the whole mingw chain that
    // tells a symlink from a file reads the tag here rather than through
    // a control code.
    tag: u32,
}

pub(super) struct Search {
    entries: Vec<SearchEntry>,
    next: usize,
}

fn write_find_data(
    memory: &mut GuestMemory,
    output: u64,
    entry: &SearchEntry,
) -> Result<(), MemoryError> {
    if output == 0 {
        return Err(MemoryError::UnmappedAddress(0));
    }
    // WIN32_FIND_DATAW: attributes, three FILETIMEs, size high/low,
    // two reserved DWORDs, WCHAR[260], then WCHAR[14].
    // The three FILETIMEs are the times the drive tracks for the entry, or
    // the fixed Unix epoch for one it does not know - a valid time every
    // conversion accepts.
    let mut bytes = [0u8; 592];
    bytes[..4].copy_from_slice(&entry.attributes.to_le_bytes());
    // The FILETIMEs begin at offset 4, right after the attributes: writing
    // them further down splits them across the wrong fields and into the
    // size words, which is no time at all.
    for (slot, offset) in [4usize, 12, 20].into_iter().enumerate() {
        bytes[offset..offset + 8].copy_from_slice(&entry.times[slot].to_le_bytes());
    }
    bytes[28..32].copy_from_slice(&((entry.size >> 32) as u32).to_le_bytes());
    bytes[32..36].copy_from_slice(&(entry.size as u32).to_le_bytes());
    bytes[36..40].copy_from_slice(&entry.tag.to_le_bytes());
    for (slot, unit) in bytes[44..564]
        .as_chunks_mut::<2>()
        .0
        .iter_mut()
        .zip(entry.name.encode_utf16())
    {
        slot.copy_from_slice(&unit.to_le_bytes());
    }
    memory.write_bytes(output, &bytes)
}

/// The narrow find data: the same layout, the name in the UTF-8 process
/// code page. A name that does not fit in 260 bytes ends the search entry
/// truncated, as the fixed-size field requires.
fn write_find_data_a(
    memory: &mut GuestMemory,
    output: u64,
    entry: &SearchEntry,
) -> Result<(), MemoryError> {
    if output == 0 {
        return Err(MemoryError::UnmappedAddress(0));
    }
    // WIN32_FIND_DATAA is 318 bytes: the 44-byte head, CHAR[260],
    // CHAR[14]. Writing the wide 592 bytes here would smash the caller's
    // stack - the fixture caught exactly that.
    let mut bytes = [0u8; 318];
    bytes[..4].copy_from_slice(&entry.attributes.to_le_bytes());
    // The FILETIMEs sit at 4, 12 and 20 exactly as in the wide layout:
    // leaving them zero hands the guest the first day of 1601, whose
    // negative seconds no CRT ctime of a mingw binary answers - the busybox
    // ls long format dereferences that null and dies mid-row.
    for (slot, offset) in [4usize, 12, 20].into_iter().enumerate() {
        bytes[offset..offset + 8].copy_from_slice(&entry.times[slot].to_le_bytes());
    }
    bytes[28..32].copy_from_slice(&((entry.size >> 32) as u32).to_le_bytes());
    bytes[32..36].copy_from_slice(&(entry.size as u32).to_le_bytes());
    bytes[36..40].copy_from_slice(&entry.tag.to_le_bytes());
    let name = entry.name.as_bytes();
    let length = name.len().min(259);
    bytes[44..44 + length].copy_from_slice(&name[..length]);
    memory.write_bytes(output, &bytes)
}

fn wildcard_match(pattern: &str, name: &str) -> bool {
    let pattern: Vec<_> = pattern.encode_utf16().collect();
    let name: Vec<_> = name.encode_utf16().collect();
    let (mut p, mut n, mut retry) = (0, 0, None);
    while n < name.len() {
        match pattern.get(p).copied() {
            Some(42) => {
                p += 1;
                retry = Some((p, n));
            }
            Some(unit) if unit == 63 || unit == name[n] => {
                p += 1;
                n += 1;
            }
            _ => {
                let Some((after_star, previous)) = retry else {
                    return false;
                };
                n = previous + 1;
                p = after_star;
                retry = Some((p, n));
            }
        }
    }
    pattern[p..].iter().all(|&unit| unit == 42)
}

fn valid_component(name: &str) -> bool {
    let device = name.split('.').next().unwrap_or_default();
    !name.is_empty()
        && !name.ends_with([' ', '.'])
        && !name
            .chars()
            .any(|c| c.is_control() || "\\/:*?\"<>|".contains(c))
        && !matches!(device, "con" | "prn" | "aux" | "nul")
        && !(device.len() == 4
            && (device.starts_with("com") || device.starts_with("lpt"))
            && device.as_bytes()[3].is_ascii_digit())
}

/// The fixed Unix epoch in Windows FILETIME form for a file whose times the
/// drive does not know: creation, access and write slots in one value.
const EPOCH_FILETIME3: [u64; 3] = [116_444_736_000_000_000; 3];

fn parent(path: &str) -> &str {
    path.rsplit_once('\\').map_or("", |(parent, _)| parent)
}

fn share_mask(access: u32) -> u32 {
    u32::from(access & READ != 0) | (u32::from(access & WRITE != 0) << 1)
}

/// `FindFirstFile` of either width: the search snapshot is the directory's
/// matching entries sorted by name, and the first answer is written before
/// the handle exists, as the contract requires.
fn find_first(
    state: &ServicesState,
    memory: &mut GuestMemory,
    path: &str,
    output: u64,
    write: fn(&mut GuestMemory, u64, &SearchEntry) -> Result<(), MemoryError>,
    search_op: u32,
) -> Result<u64, u32> {
    // The search root resolves exactly as opening a file does: separators of
    // either kind fold, and a relative portion hangs under the process
    // working directory. Only the trailing component is the wildcard
    // pattern, so a search of `./*` enumerates the working directory as
    // Windows does.
    let folded = path.replace('/', "\\");
    let (root, pattern) = match folded.rsplit_once('\\') {
        Some((root, pattern)) => (root, pattern),
        None => ("", folded.as_str()),
    };
    if pattern.is_empty() || !valid_component(&pattern.replace(['*', '?'], "x")) {
        return Err(INVALID_NAME);
    }
    let pattern = if pattern == "*.*" { "*" } else { pattern };
    let cwd = state.crt_streams().working_directory();
    // A bare drive root (`c:` as the whole directory portion) anchors at the
    // volume root: the wildcard split consumed the separating backslash.
    let resolved = if root.len() == 2 && root.as_bytes()[1] == b':' {
        String::new()
    } else {
        super::crt::resolve_directory(&cwd, root)
    };
    if !resolved
        .split('\\')
        .all(|part| part.is_empty() || valid_component(part))
    {
        return Err(INVALID_NAME);
    }
    // The drive keys are the bare volume-relative form everywhere, with the
    // empty name for the root, exactly as creating or opening a file keys
    // them: the search compares like with like.
    let directory = resolved;
    let mut objects = state.objects.lock().expect("guest object state");
    if !directory.is_empty() && !objects.directories.contains(directory.as_str()) {
        return Err(PATH_NOT_FOUND);
    }
    let candidates = objects
        .directories
        .iter()
        .map(|path| (path, 0x10, 0))
        .chain(
            objects
                .files
                .iter()
                .map(|(path, data)| (path, 0x80, data.lock().expect("synthetic file").len())),
        )
        .chain(objects.hardlinks.iter().map(|(alias, canonical)| {
            let size = objects
                .files
                .get(canonical)
                .map_or(0, |data| data.lock().expect("synthetic file").len());
            (alias, 0x80, size)
        }))
        .chain(objects.symlinks.keys().map(|link| (link, 0x80 | 0x400, 0)));
    let mut entries = Vec::new();
    for (path, attributes, size) in
        candidates.filter(|(path, _, _)| parent(path) == directory.as_str())
    {
        let name = path.rsplit('\\').next().expect("candidate name");
        let is_directory = attributes & 0x10 != 0;
        // FindExSearchLimitToDirectories keeps only directories and
        // FindExSearchLimitToFiles only files; the name match keeps both.
        if search_op == 1 && !is_directory {
            continue;
        }
        if search_op == 2 && is_directory {
            continue;
        }
        if wildcard_match(pattern, name) {
            let times_key = objects
                .hardlinks
                .get(path.as_str())
                .map_or(path.as_str(), String::as_str);
            let times = objects
                .file_times
                .get(times_key)
                .copied()
                .unwrap_or(EPOCH_FILETIME3);
            entries.push(SearchEntry {
                name: name.to_owned(),
                attributes,
                size,
                times,
                // The find data carries the reparse tag of a symlink in
                // dwReserved0 exactly as Windows reports it - the mingw
                // chain that tells the link from the file reads it there.
                tag: if objects.symlinks.contains_key(path.as_str()) {
                    0xa000_000c
                } else {
                    0
                },
            });
        }
    }
    // The real enumeration of a directory always begins with the dot
    // entries: `.` is the directory itself and `..` its parent, both
    // directories, and even an empty directory answers them to a `*`
    // pattern. They go through the same wildcard match as real names.
    for dot in [".", ".."] {
        if wildcard_match(pattern, dot) {
            entries.push(SearchEntry {
                name: dot.to_owned(),
                attributes: 0x10,
                size: 0,
                times: EPOCH_FILETIME3,
                tag: 0,
            });
        }
    }
    entries.sort_by(|a, b| a.name.cmp(&b.name));
    let Some(first) = entries.first() else {
        return Err(FILE_NOT_FOUND);
    };
    if objects
        .handles
        .values()
        .filter(|object| matches!(object, GuestObject::Search(_)))
        .count()
        >= 32
    {
        return Err(ERROR_NOT_ENOUGH_MEMORY);
    }
    let Some(handle) = objects.next_handle() else {
        return Err(ERROR_NOT_ENOUGH_MEMORY);
    };
    if write(memory, output, first).is_err() {
        return Err(ERROR_NOACCESS);
    }
    objects.insert_handle(handle, GuestObject::Search(Search { entries, next: 1 }));
    Ok(handle)
}

/// The display form of a normalized drive name, `c:\name`, or nothing for
/// an empty or invalid name.
/// Resolve a guest path against the process working directory, lexically,
/// dot segments included: a drive letter or a leading backslash anchors at
/// the volume root, anything else hangs under the working directory. The
/// working directory itself starts at the root, which keeps the resolution
/// of a fresh process the historical one. The CRT `_chdir` moves it, so the
/// kernel file operations and the CRT forms stay consistent, the behaviour
/// a single Windows process exposes.
fn full_name(cwd: &str, name: &str) -> Option<String> {
    if name.is_empty() {
        return None;
    }
    let resolved = super::crt::resolve_directory(cwd, name);
    if !resolved
        .split('\\')
        .all(|part| part.is_empty() || valid_component(part))
    {
        return None;
    }
    Some(format!("c:\\{resolved}"))
}

/// The CRT `_finddata64i32_t` layout of mingw-w64: attributes at 0, the
/// three 64-bit times at 8/16/24, the 32-bit size at 32, the narrow name at
/// 36, 296 bytes in all. The drive does not track times yet, so the times
/// answer -1, which is what a volume without time stamps reports.
fn crt_write_finddata64i32(
    memory: &mut GuestMemory,
    output: u64,
    entry: &SearchEntry,
) -> Result<(), MemoryError> {
    if output == 0 {
        return Err(MemoryError::UnmappedAddress(0));
    }
    let mut bytes = [0u8; 296];
    bytes[0..4].copy_from_slice(&entry.attributes.to_le_bytes());
    // The CRT form carries seconds: the tracked times convert from Windows
    // FILETIMEs, and a file the drive does not know answers the zero
    // time_t, the 1970 epoch every conversion accepts.
    for (slot, offset) in [8usize, 16, 24].into_iter().enumerate() {
        let seconds =
            (entry.times[slot].saturating_sub(116_444_736_000_000_000) / 10_000_000) as i64;
        bytes[offset..offset + 8].copy_from_slice(&seconds.to_le_bytes());
    }
    bytes[32..36].copy_from_slice(&(entry.size as u32).to_le_bytes());
    let name = entry.name.as_bytes();
    let length = name.len().min(259);
    bytes[36..36 + length].copy_from_slice(&name[..length]);
    memory.write_bytes(output, &bytes)
}

/// Update a file's byte-range locks. Conflicting synchronous acquisitions
/// fail immediately because waiting for a lock is not modeled.
fn update_range_lock(
    ranges: &mut Vec<(u64, u64, u64, bool)>,
    handle: u64,
    offset: u64,
    length: u64,
    exclusive: bool,
    unlock: bool,
) -> Result<(), u32> {
    // A length of zero locks (or unlocks) every byte from the offset to
    // the end of the file, for both LockFile and LockFileEx. Normalizing
    // once here keeps lock/unlock matching and conflict checks in the
    // same to-end-of-file space.
    let length = if length == 0 { u64::MAX } else { length };
    if unlock {
        // When a handle owns both kinds on the exact range, release the
        // exclusive one first, even if the vector has been reordered.
        let matching = ranges
            .iter()
            .enumerate()
            .filter(|entry| {
                let &(owner, at, len, _) = entry.1;
                owner == handle && at == offset && len == length
            })
            .max_by_key(|(_, range)| range.3);
        let Some((index, _)) = matching else {
            return Err(ERROR_NOT_LOCKED);
        };
        ranges.swap_remove(index);
        return Ok(());
    }

    let end = u128::from(offset) + u128::from(length);
    let conflicts = ranges.iter().any(|&(owner, at, len, other_exclusive)| {
        u128::from(offset) < u128::from(at) + u128::from(len)
            && u128::from(at) < end
            && (exclusive || (other_exclusive && owner != handle))
    });
    if conflicts {
        return Err(ERROR_LOCK_VIOLATION);
    }
    ranges.push((handle, offset, length, exclusive));
    Ok(())
}

/// The machine has exactly one volume, mounted at C:. Its GUID name is
/// fixed: there is no mount manager to generate one.
pub(super) const VOLUME_GUID: &str = "\\\\?\\Volume{00000000-0000-0000-0000-000000000000}\\";
pub(super) const VOLUME_LABEL: &str = "XENORA";
const VOLUME_SERIAL: u32 = 0x58414E4F;
pub(super) const VOLUME_FS: &str = "XENORA-FS";
pub(super) const ERROR_NO_MORE_FILES: u32 = 18;
const ERROR_MORE_DATA: u32 = 234;

/// The path readers strip the `C:` prefix but keep the root separator since
/// #1342, so both spellings name the one volume.
fn is_volume_root(path: &str) -> bool {
    path.is_empty() || path == "\\"
}

fn write_string(
    memory: &mut GuestMemory,
    output: u64,
    capacity: u64,
    text: &str,
    wide: bool,
) -> bool {
    let units = text.chars().count() as u64 + 1;
    if output == 0 || capacity < units {
        return false;
    }
    if wide {
        let wide_units: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
        for (index, unit) in wide_units.iter().enumerate() {
            if memory.write_u16(output + index as u64 * 2, *unit).is_err() {
                return false;
            }
        }
    } else {
        let bytes = format!("{text}\0");
        if memory.write_bytes(output, bytes.as_bytes()).is_err() {
            return false;
        }
    }
    true
}

fn read_filetime(memory: &GuestMemory, ptr: u64) -> Option<u64> {
    if ptr == 0 {
        return None;
    }
    memory.read_u64(ptr).ok()
}

// ---- typed volume services, one per catalog handler ----

/// FindFirstVolume opens the volume enumeration exactly as documented: the
/// machine's one volume answers its GUID string, then the enumeration ends.
pub(super) fn find_first_volume_typed(
    state: &ServicesState,
    memory: &mut GuestMemory,
    teb: u64,
    buffer: u64,
    capacity: u64,
    wide: bool,
) -> Result<u64, ExitReason> {
    let mut objects = state.objects.lock().expect("guest object state");
    let Some(handle) = objects.next_handle() else {
        return state.fail(teb, ERROR_NOT_ENOUGH_MEMORY, INVALID_HANDLE);
    };
    if !write_string(memory, buffer, capacity, VOLUME_GUID, wide) {
        return state.fail(teb, ERROR_MORE_DATA, INVALID_HANDLE);
    }
    let entries = vec![SearchEntry {
        name: VOLUME_GUID.to_owned(),
        attributes: 0,
        size: 0,
        times: EPOCH_FILETIME3,
        tag: 0,
    }];
    objects.insert_handle(handle, GuestObject::Search(Search { entries, next: 1 }));
    Ok(handle)
}

/// FindNextVolume ends the enumeration exactly as documented: the machine
/// has exactly one volume, so the first call after the start always ends it.
pub(super) fn find_next_volume_typed(
    state: &ServicesState,
    teb: u64,
    handle: u64,
) -> Result<u64, ExitReason> {
    {
        let objects = state.objects.lock().expect("guest object state");
        if !matches!(objects.handles.get(&handle), Some(GuestObject::Search(_))) {
            return state.fail(teb, ERROR_INVALID_HANDLE, 0);
        }
    }
    state.fail(teb, ERROR_NO_MORE_FILES, 0)
}

/// GetVolumeInformation answers the fixed facts of the one volume exactly as
/// documented: one label, one serial, the hosted filesystem's limits.
#[allow(clippy::too_many_arguments)]
pub(super) fn get_volume_information_typed(
    state: &ServicesState,
    memory: &mut GuestMemory,
    teb: u64,
    root_ptr: u64,
    label_ptr: u64,
    label_capacity: u64,
    serial_out: u64,
    component_out: u64,
    flags_out: u64,
    fs_ptr: u64,
    fs_capacity: u64,
    wide: bool,
) -> Result<u64, ExitReason> {
    let root = if wide {
        read_guest_path(memory, root_ptr).map_err(ExitReason::MemoryFault)?
    } else {
        read_guest_path_a(memory, root_ptr).map_err(ExitReason::MemoryFault)?
    };
    let Some(root) = root else {
        return state.fail(teb, INVALID_NAME, 0);
    };
    if !is_volume_root(&root) {
        return state.fail(teb, FILE_NOT_FOUND, 0);
    }
    if label_ptr != 0 && !write_string(memory, label_ptr, label_capacity, VOLUME_LABEL, wide) {
        return state.fail(teb, ERROR_NOACCESS, 0);
    }
    if serial_out != 0 {
        memory
            .write_u32(serial_out, VOLUME_SERIAL)
            .map_err(ExitReason::MemoryFault)?;
    }
    if component_out != 0 {
        memory
            .write_u32(component_out, 255)
            .map_err(ExitReason::MemoryFault)?;
    }
    if flags_out != 0 {
        // Case-preserving names, Unicode stored on disk, persistent ACLs absent.
        memory
            .write_u32(flags_out, 0x2 | 0x4)
            .map_err(ExitReason::MemoryFault)?;
    }
    if fs_ptr != 0 && !write_string(memory, fs_ptr, fs_capacity, VOLUME_FS, wide) {
        return state.fail(teb, ERROR_NOACCESS, 0);
    }
    Ok(1)
}

/// GetVolumeNameForVolumeMountPoint translates the mount point into the
/// volume GUID exactly as documented on a one-volume machine.
pub(super) fn get_volume_name_for_mount_point_typed(
    state: &ServicesState,
    memory: &mut GuestMemory,
    teb: u64,
    point_ptr: u64,
    out: u64,
    capacity: u64,
    wide: bool,
) -> Result<u64, ExitReason> {
    let reader = if wide {
        read_guest_path
    } else {
        read_guest_path_a
    };
    let Some(point) = reader(memory, point_ptr).map_err(ExitReason::MemoryFault)? else {
        return state.fail(teb, INVALID_NAME, 0);
    };
    if !is_volume_root(&point) {
        return state.fail(teb, FILE_NOT_FOUND, 0);
    }
    if !write_string(memory, out, capacity, VOLUME_GUID, wide) {
        return state.fail(teb, ERROR_MORE_DATA, 0);
    }
    Ok(1)
}

/// GetVolumePathNamesForVolumeName answers the one mounting of the one
/// volume exactly as documented: a multi-string of `C:\` then the empty
/// terminator.
pub(super) fn get_volume_path_names_typed(
    state: &ServicesState,
    memory: &mut GuestMemory,
    teb: u64,
    name_ptr: u64,
    out: u64,
    capacity: u64,
    wide: bool,
) -> Result<u64, ExitReason> {
    let reader = if wide {
        read_guest_path
    } else {
        read_guest_path_a
    };
    let Some(name) = reader(memory, name_ptr).map_err(ExitReason::MemoryFault)? else {
        return state.fail(teb, INVALID_NAME, 0);
    };
    // The reader lowercases: compare case-insensitively, with or without
    // the trailing separator.
    let canonical = VOLUME_GUID.to_ascii_lowercase();
    if name != canonical && name != canonical.trim_end_matches('\\') {
        return state.fail(teb, FILE_NOT_FOUND, 0);
    }
    let needed = if wide { 10 } else { 5 };
    if capacity < needed {
        return state.fail(teb, ERROR_MORE_DATA, 0);
    }
    if wide {
        for (index, unit) in "C:\\".encode_utf16().enumerate() {
            memory
                .write_u16(out + index as u64 * 2, unit)
                .map_err(ExitReason::MemoryFault)?;
        }
        memory
            .write_u16(out + 6, 0)
            .map_err(ExitReason::MemoryFault)?;
        memory
            .write_u16(out + 8, 0)
            .map_err(ExitReason::MemoryFault)?;
    } else {
        memory
            .write_bytes(out, b"C:\\")
            .map_err(ExitReason::MemoryFault)?;
        memory
            .write_bytes(out + 3, b"\0\0")
            .map_err(ExitReason::MemoryFault)?;
    }
    Ok(1)
}

// Reads from an admitted descriptor or the ordinary synthetic drive. The
// object-state mutex serializes host seeks/reads. Short host reads and I/O
// errors are failures, not zero-filled successes. Guest offsets are 64-bit.
fn cxiii_read_exact(
    stream: Option<&std::fs::File>, storage: &SparsePageStorage,
    position: u64, output: &mut [u8],
) -> std::io::Result<()> {
    if let Some(file) = stream {
        let mut file = file;
        std::io::Seek::seek(&mut file, std::io::SeekFrom::Start(position))?;
        std::io::Read::read_exact(&mut file, output)?;
        if std::env::var_os("XENORA_CXIII_STREAM_TRACE").is_some() {
            static LINES: AtomicU64 = AtomicU64::new(0);
            let n = LINES.fetch_add(1, Ordering::Relaxed);
            if n < 512 || n % 1024 == 0 {
                eprintln!("[phoenix-cxiii] host-read offset={position:#x} bytes={} sequence={n}", output.len());
            }
        }
    } else if storage.read_at(position, output) != output.len() {
        return Err(std::io::Error::from(std::io::ErrorKind::UnexpectedEof));
    }
    Ok(())
}


// PHOENIX_STREAM_BATCH_V1: pin an already admitted file's backing independently
// of the guest handle, and read without disturbing its current file position.
pub(super) struct PhoenixReadSource {
    storage: Arc<Mutex<SparsePageStorage>>,
    stream: Option<std::fs::File>,
}

impl PhoenixReadSource {
    pub(super) fn read_at(&self, offset: u64, output: &mut [u8]) -> std::io::Result<()> {
        let storage = self.storage.lock().expect("synthetic file");
        let end = offset.checked_add(output.len() as u64)
            .ok_or(std::io::ErrorKind::InvalidInput)?;
        if end > storage.len() {
            return Err(std::io::ErrorKind::UnexpectedEof.into());
        }
        if let Some(file) = &self.stream {
            #[cfg(unix)]
            {
                use std::os::unix::fs::FileExt;
                return file.read_exact_at(output, offset);
            }
            #[cfg(not(unix))]
            {
                let _ = file;
                return Err(std::io::ErrorKind::Unsupported.into());
            }
        }
        if storage.read_at(offset, output) != output.len() {
            return Err(std::io::ErrorKind::UnexpectedEof.into());
        }
        Ok(())
    }
}

pub(super) fn phoenix_pin_read_source(state: &ServicesState, handle: u64)
    -> std::io::Result<PhoenixReadSource>
{
    let objects = state.objects.lock().expect("guest object state");
    let Some(GuestObject::File(file)) = objects.handles.get(&handle) else {
        return Err(std::io::ErrorKind::NotFound.into());
    };
    if file.directory || file.reparse || file.access & READ == 0 {
        return Err(std::io::ErrorKind::PermissionDenied.into());
    }
    let storage = objects.files.get(&file.path).cloned()
        .ok_or(std::io::ErrorKind::NotFound)?;
    let stream = objects.cxiii_streams.get(&file.path)
        .map(std::fs::File::try_clone).transpose()?;
    Ok(PhoenixReadSource { storage, stream })
}

fn storage_used_bytes(storage: &SparsePageStorage) -> usize {
    usize::try_from(storage.len().min(storage.allocated_bytes() as u64)).unwrap_or(usize::MAX)
}

fn storage_write_growth(storage: &SparsePageStorage, position: u64, bytes: &[u8]) -> usize {
    let old_used = storage_used_bytes(storage);
    let new_pages = storage
        .pages
        .len()
        .saturating_add(storage.new_pages_for_write(position, bytes));
    let new_allocated = (new_pages as u64).saturating_mul(SPARSE_PAGE_SIZE as u64);
    let new_len = storage
        .len()
        .max(position.saturating_add(bytes.len() as u64));
    let new_used = usize::try_from(new_len.min(new_allocated)).unwrap_or(usize::MAX);
    new_used.saturating_sub(old_used)
}

fn files_used_bytes(files: &BTreeMap<String, Arc<Mutex<SparsePageStorage>>>) -> usize {
    files
        .values()
        .map(|file| storage_used_bytes(&file.lock().expect("synthetic file")))
        .sum()
}

/// GetDiskFreeSpace answers the confined synthetic volume exactly as
/// documented: the drive's byte budget and the bytes its files hold, in
/// clusters of one 4096-byte sector.
#[allow(clippy::too_many_arguments)]
pub(super) fn get_disk_free_space_typed(
    state: &ServicesState,
    memory: &mut GuestMemory,
    teb: u64,
    root_ptr: u64,
    sectors_out: u64,
    bytes_out: u64,
    free_out: u64,
    total_out: u64,
    narrow: bool,
) -> Result<u64, ExitReason> {
    // A null root selects the current drive. An explicit C:\ root keeps its
    // root anchor in both string readers since #1342.
    if root_ptr != 0 {
        let read = if narrow {
            read_guest_path_a
        } else {
            read_guest_path
        };
        match read(memory, root_ptr) {
            Ok(Some(root)) if is_volume_root(&root) => {}
            Ok(Some(_)) => return state.fail(teb, PATH_NOT_FOUND, 0),
            Ok(None) => return state.fail(teb, INVALID_NAME, 0),
            Err(_) => return state.fail(teb, ERROR_NOACCESS, 0),
        }
    }
    let outputs = [sectors_out, bytes_out, free_out, total_out];
    if outputs
        .iter()
        .any(|&at| at == 0 || memory.check_write(at, 4).is_err())
    {
        return state.fail(teb, ERROR_NOACCESS, 0);
    }
    let objects = state.objects.lock().expect("guest object state");
    let used = objects.drive_used_bytes();
    const SECTOR_BYTES: usize = 4096;
    let clusters = |bytes: usize| (bytes / SECTOR_BYTES) as u32;
    for (at, value) in outputs.into_iter().zip([
        1,
        SECTOR_BYTES as u32,
        clusters(MAX_BYTES.saturating_sub(used)),
        clusters(MAX_BYTES),
    ]) {
        memory
            .write_u32(at, value)
            .map_err(ExitReason::MemoryFault)?;
    }
    Ok(1)
}

// ---- typed file services ----

/// Shared CreateFile open or create logic with the existing A/W path widths.
#[allow(clippy::too_many_arguments)]
pub(super) fn create_file_typed(
    state: &ServicesState,
    teb: u64,
    memory: &mut GuestMemory,
    path_ptr: u64,
    access: u32,
    share: u32,
    security: u64,
    disposition: u32,
    flags: u32,
    template: u64,
    narrow: bool,
) -> Result<u64, ExitReason> {
    // Backup semantics permits directory opens. Reparse and overlapped
    // flags retain their existing bounded behavior.
    let backup_semantics = flags & 0x0200_0000 != 0;
    let open_reparse = flags & 0x0020_0000 != 0;
    let overlapped = flags & FILE_FLAG_OVERLAPPED != 0;
    let no_buffering = flags & CVIII_NO_BUFFERING != 0;
    // This bounded implementation serves only synchronous read-only existing
    // regular files. Unsupported combinations remain explicit failures.
    if no_buffering && (access != READ || disposition != 3 || overlapped
        || backup_semantics || open_reparse) {
        return state.fail(teb, ERROR_NOT_SUPPORTED, INVALID_HANDLE);
    }
    if security != 0
        // BACKUP_SEMANTICS and OPEN_REPARSE_POINT are accepted beside
        // the zero and normal attribute flags: on a file the first is a
        // no-op on Windows itself, the machine models no backup
        // privilege, and directories refuse on their own path below.
        || template != 0
        || !matches!(flags & !(0x0220_0000 | FILE_FLAG_OVERLAPPED | CVIII_NO_BUFFERING), 0 | 0x80)
        || access & !(READ | WRITE | WRITE_ATTRIBUTES) != 0
        || share & !3 != 0
    {
        return state.fail(teb, ERROR_NOT_SUPPORTED, INVALID_HANDLE);
    }
    if !(1..=5).contains(&disposition) {
        return state.fail(teb, ERROR_INVALID_PARAMETER, INVALID_HANDLE);
    }
    if matches!(disposition, 2 | 5) && access & WRITE == 0 {
        return state.fail(teb, ERROR_ACCESS_DENIED, INVALID_HANDLE);
    }
    let read = if narrow {
        read_guest_path_a
    } else {
        read_guest_path
    };
    let Some(path) = read(memory, path_ptr).map_err(ExitReason::MemoryFault)? else {
        return state.fail(teb, INVALID_NAME, INVALID_HANDLE);
    };
    if no_buffering && is_nul_path(&path) {
        return state.fail(teb, ERROR_NOT_SUPPORTED, INVALID_HANDLE);
    }
    // Relative names resolve against the working directory exactly as
    // the kernel32 paths of Windows do - the raw reparse chain of a
    // mingw guest depends on it - while the NUL device keeps its
    // literal name because it is no file of any directory.
    let Some(path) = (if is_nul_path(&path) {
        Some(path)
    } else {
        resolve_bare_path(state, &path)
    }) else {
        return state.fail(teb, INVALID_NAME, INVALID_HANDLE);
    };
    let mut objects = state.objects.lock().expect("guest object state");
    if is_nul_path(&path) {
        // The NUL device needs no directory behind it, exists under every
        // disposition and takes no part in sharing or the drive's space:
        // the open is the handle alone.
        let Some(handle) = objects.next_handle() else {
            return state.fail(teb, ERROR_NOT_ENOUGH_MEMORY, INVALID_HANDLE);
        };
        objects.insert_handle(
            handle,
            GuestObject::File(OpenFile {
                path,
                position: Arc::new(AtomicU64::new(0)),
                open_access: access,
                access,
                share,
                overlapped,
                no_buffering,
                completion: None,
                directory: false,
                reparse: false,
            }),
        );
        return Ok(handle);
    }
    // A symlink opens as itself only through the reparse-point flag;
    // anything else follows the chain exactly as Windows does, with a
    // dangling link naming its missing target so the ordinary
    // disposition logic below can still create through it.
    let mut path = path;
    let mut reparse_open = false;
    if objects.symlinks.contains_key(&path) {
        if open_reparse {
            reparse_open = true;
        } else {
            match objects.drive_follow(&path, true) {
                Some(resolved) => path = resolved,
                None => return state.fail(teb, 1921, INVALID_HANDLE),
            }
        }
    }
    if reparse_open {
        if disposition != 3 {
            return state.fail(teb, ERROR_NOT_SUPPORTED, INVALID_HANDLE);
        }
        let Some(handle) = objects.next_handle() else {
            return state.fail(teb, ERROR_NOT_ENOUGH_MEMORY, INVALID_HANDLE);
        };
        objects.insert_handle(
            handle,
            GuestObject::File(OpenFile {
                path,
                position: Arc::new(AtomicU64::new(0)),
                open_access: access,
                access,
                share,
                overlapped,
                no_buffering,
                completion: None,
                directory: false,
                reparse: true,
            }),
        );
        return Ok(handle);
    }
    let parent = parent(&path);
    if !parent.is_empty() && !objects.directories.contains(parent) {
        return state.fail(teb, PATH_NOT_FOUND, INVALID_HANDLE);
    }
    if objects.directories.contains(&path) {
        // CreateFile never creates or truncates a directory, so only the
        // plain open of an existing one is meaningful, and the
        // documentation gates even that behind the backup-semantics
        // flag.
        if !backup_semantics || disposition != 3 {
            return state.fail(teb, ERROR_ACCESS_DENIED, INVALID_HANDLE);
        }
        let Some(handle) = objects.next_handle() else {
            return state.fail(teb, ERROR_NOT_ENOUGH_MEMORY, INVALID_HANDLE);
        };
        objects.insert_handle(
            handle,
            GuestObject::File(OpenFile {
                path,
                position: Arc::new(AtomicU64::new(0)),
                open_access: access,
                access,
                share,
                overlapped,
                no_buffering,
                completion: None,
                directory: true,
                reparse: false,
            }),
        );
        return Ok(handle);
    }
    // Opening a hard link opens the one file: the path canonicalizes
    // here, so the sharing checks compare the file rather than the
    // name and the handle tracks the canonical name, exactly as the
    // object of Windows belongs to the file rather than the link.
    let path = objects.hardlinks.get(&path).cloned().unwrap_or(path);
    if objects.cxiii_streams.contains_key(&path)
        && (access & !READ != 0 || disposition != 3 || overlapped) {
        return state.fail(teb, ERROR_ACCESS_DENIED, INVALID_HANDLE);
    }
    let exists = objects.files.contains_key(&path);
    if exists && disposition == 1 {
        return state.fail(teb, FILE_EXISTS, INVALID_HANDLE);
    }
    if !exists && matches!(disposition, 3 | 5) {
        return state.fail(teb, FILE_NOT_FOUND, INVALID_HANDLE);
    }
    for object in objects.handles.values() {
        if let GuestObject::File(file) = object
            && file.path == path
            && (share_mask(access) & !file.share != 0 || share_mask(file.open_access) & !share != 0)
        {
            return state.fail(teb, SHARING_VIOLATION, INVALID_HANDLE);
        }
    }
    let Some(handle) = objects.next_handle() else {
        return state.fail(teb, ERROR_NOT_ENOUGH_MEMORY, INVALID_HANDLE);
    };
    if !exists {
        if objects.files.len() >= MAX_FILES {
            return state.fail(teb, DISK_FULL, INVALID_HANDLE);
        }
        objects.files.insert(
            path.clone(),
            Arc::new(Mutex::new(SparsePageStorage::default())),
        );
        let now = state.clock.now_filetime();
        objects.file_times.insert(path.clone(), [now; 3]);
    } else if matches!(disposition, 2 | 5) {
        objects.files.insert(
            path.clone(),
            Arc::new(Mutex::new(SparsePageStorage::default())),
        );
    }
    if matches!(disposition, 2 | 4) {
        state.fail(teb, if exists { ALREADY_EXISTS } else { 0 }, 0)?;
    }
    objects.insert_handle(
        handle,
        GuestObject::File(OpenFile {
            path,
            position: Arc::new(AtomicU64::new(0)),
            open_access: access,
            access,
            share,
            overlapped,
            no_buffering,
            completion: None,
            directory: false,
            reparse: false,
        }),
    );
    if no_buffering && std::env::var_os("XENORA_MODULE_TRACE").is_some() {
        eprintln!("[phoenix-cviii] OpenFile no-buffering handle={handle:#x} sector={CVIII_SECTOR}");
    }
    Ok(handle)
}

/// Transfers file or pipe bytes, including the supported immediate IOCP form.
#[allow(clippy::too_many_arguments)]
pub(super) fn read_write_file_typed(
    state: &Arc<ServicesState>,
    teb: u64,
    memory: &mut GuestMemory,
    handle: u64,
    buffer: u64,
    count: u32,
    transferred_out: u64,
    overlapped: u64,
    writing: bool,
) -> Result<u64, ExitReason> {
    let count = count as usize;
    if count > MAX_TRANSFER {
        return state.fail(teb, ERROR_NOT_SUPPORTED, 0);
    }
    let pipe_end = {
        let objects = state.objects.lock().expect("guest object state");
        match objects.handles.get(&handle) {
            Some(GuestObject::Pipe {
                state: pipe_state,
                write,
            }) => Some((Arc::clone(pipe_state), *write)),
            _ => None,
        }
    };
    if let Some((pipe_state, is_write_end)) = pipe_end {
        if overlapped != 0 {
            return state.fail(teb, ERROR_NOT_SUPPORTED, 0);
        }
        if writing != is_write_end {
            return state.fail(teb, ERROR_ACCESS_DENIED, 0);
        }
        // A pipe the deferred CreateProcess child feeds cannot
        // answer until the child has run: the synchronous world
        // runs it exactly here, as the CRT read path does.
        if !writing {
            super::crt::run_pending_writer_for_pipe(state, &pipe_state, memory);
        }
        if transferred_out == 0 || memory.check_write(transferred_out, 4).is_err() {
            return state.fail(teb, ERROR_NOACCESS, 0);
        }
        let mut pipe = pipe_state.lock().expect("pipe state");
        let transferred = if writing {
            if count == 0 {
                0
            } else {
                if !pipe.read_open {
                    return state.fail(teb, 109, 0); // ERROR_BROKEN_PIPE
                }
                if pipe.buffer.len() + count > MAX_BYTES {
                    return state.fail(teb, ERROR_NOT_ENOUGH_MEMORY, 0);
                }
                let mut input = vec![0; count];
                if buffer == 0 || memory.read_bytes(buffer, &mut input).is_err() {
                    return state.fail(teb, ERROR_NOACCESS, 0);
                }
                pipe.buffer.extend(input);
                count
            }
        } else if pipe.buffer.is_empty() {
            if pipe.write_open {
                // A blocking read cannot be served: the guest would have
                // to run for the pipe to fill, and it is the one waiting.
                return state.fail(teb, ERROR_NOT_SUPPORTED, 0);
            }
            0
        } else {
            let transferred = count.min(pipe.buffer.len());
            let mut output = vec![0; transferred];
            for byte in output.iter_mut() {
                *byte = pipe.buffer.pop_front().expect("bounded length");
            }
            if buffer == 0 || memory.write_bytes(buffer, &output).is_err() {
                return state.fail(teb, ERROR_NOACCESS, 0);
            }
            transferred
        };
        memory
            .write_u32(transferred_out, transferred as u32)
            .map_err(ExitReason::MemoryFault)?;
        return Ok(1);
    }
    if !writing && handle == state.standard_input_handle() {
        if overlapped != 0 {
            return state.fail(teb, ERROR_NOT_SUPPORTED, 0);
        }
        // The standard input handle reads the captured input bytes,
        // exactly as on Windows when input is redirected: the CRT
        // streams and the handle layer name the same device.
        if transferred_out == 0 || memory.check_write(transferred_out, 4).is_err() {
            return state.fail(teb, ERROR_NOACCESS, 0);
        }
        let bytes = state.read_standard_input(count);
        let transferred = bytes.len();
        if transferred != 0 && (buffer == 0 || memory.write_bytes(buffer, &bytes).is_err()) {
            return state.fail(teb, ERROR_NOACCESS, 0);
        }
        memory
            .write_u32(transferred_out, transferred as u32)
            .map_err(ExitReason::MemoryFault)?;
        return Ok(1);
    }
    let now = {
        let objects = state.objects.lock().expect("guest object state");
        objects.stamp_now()
    };
    let mut objects = state.objects.lock().expect("guest object state");
    let super::ObjectState {
        handles,
        files,
        cxiii_streams,
        file_times,
        hardlinks,
        ..
    } = &mut *objects;
    let Some(GuestObject::File(file)) = handles.get_mut(&handle) else {
        return state.fail(teb, ERROR_INVALID_HANDLE, 0);
    };
    let stream = cxiii_streams.get(&file.path);
    if stream.is_some() && (writing || file.overlapped) {
        return state.fail(teb, ERROR_ACCESS_DENIED, 0);
    }
    let required = if writing { WRITE } else { READ };
    if file.access & required == 0 {
        return state.fail(teb, ERROR_ACCESS_DENIED, 0);
    }
    if file.directory {
        // A directory handle supports no transfer, exactly as on
        // Windows: the open exists to prove the entry and to close
        // again, never to read or write through.
        return state.fail(teb, ERROR_ACCESS_DENIED, 0);
    }
    if file.reparse {
        // A reparse-point handle names the link itself and carries no
        // content of its own (see the `reparse` field): transferring
        // through it is refused rather than dereferencing a drive entry
        // that was never created for this handle.
        return state.fail(teb, ERROR_ACCESS_DENIED, 0);
    }
    // PHOENIX_CXI_SYNC_OFFSET: a synchronous handle can use a non-null
    // OVERLAPPED to specify a byte offset. It still completes before return.
    // Restrict to regular reads without event/IOCP completion; do not pretend
    // that an asynchronous request has completed.
    if overlapped != 0 && !file.overlapped && !writing && !is_nul_path(&file.path) && !file.reparse {
        if transferred_out != 0 {
            if memory.check_write(transferred_out, 4).is_err() {
                return state.fail(teb, ERROR_NOACCESS, 0);
            }
            memory.write_u32(transferred_out, 0).map_err(ExitReason::MemoryFault)?;
        }
        if overlapped.checked_add(32).is_none() || memory.check_write(overlapped, 24).is_err() {
            return state.fail(teb, ERROR_NOACCESS, 0);
        }
        let Ok(event) = memory.read_u64(overlapped + 24) else {
            return state.fail(teb, ERROR_NOACCESS, 0);
        };
        let Ok(position) = memory.read_u64(overlapped + 16) else {
            return state.fail(teb, ERROR_NOACCESS, 0);
        };
        if event != 0 || file.completion.is_some() {
            return state.fail(teb, ERROR_NOT_SUPPORTED, 0);
        }
        if file.no_buffering && count != 0 && (position % CVIII_SECTOR != 0
            || count as u64 % CVIII_SECTOR != 0 || buffer % CVIII_SECTOR != 0) {
            return state.fail(teb, ERROR_INVALID_PARAMETER, 0);
        }
        let Some(data) = files.get(&file.path) else {
            return state.fail(teb, FILE_NOT_FOUND, 0);
        };
        let data = data.lock().expect("synthetic file");
        let transferred = usize::try_from(data.len().saturating_sub(position))
            .unwrap_or(usize::MAX).min(count);
        if count != 0 && transferred == 0 {
            memory.write_u64(overlapped, 0xc0000011).map_err(ExitReason::MemoryFault)?;
            memory.write_u64(overlapped + 8, 0).map_err(ExitReason::MemoryFault)?;
            if std::env::var_os("XENORA_CXI_IO_TRACE").is_some() {
                eprintln!("[phoenix-cxi] ReadFile EOF handle={handle:#x} path={:?} offset={position:#x} requested={count}", file.path);
            }
            return state.fail(teb, 38, 0); // ERROR_HANDLE_EOF
        }
        if transferred != 0 {
            if buffer == 0 || memory.check_write(buffer, transferred).is_err() {
                return state.fail(teb, ERROR_NOACCESS, 0);
            }
            let mut output = vec![0; transferred];
            if let Err(error) = cxiii_read_exact(stream, &data, position, &mut output) {
                eprintln!("[phoenix-cxiii] host-read-failed path={:?} offset={position:#x} error={error}", file.path);
                memory.write_u64(overlapped, 0xc0000185).map_err(ExitReason::MemoryFault)?;
                memory.write_u64(overlapped + 8, 0).map_err(ExitReason::MemoryFault)?;
                return state.fail(teb, 30, 0); // ERROR_READ_FAULT
            }
            memory.write_bytes(buffer, &output).map_err(ExitReason::MemoryFault)?;
        }
        let next = position.checked_add(transferred as u64)
            .ok_or(ExitReason::MemoryFault(MemoryError::Overflow))?;
        memory.write_u64(overlapped, 0).map_err(ExitReason::MemoryFault)?;
        memory.write_u64(overlapped + 8, transferred as u64).map_err(ExitReason::MemoryFault)?;
        memory.write_u64(overlapped + 16, next).map_err(ExitReason::MemoryFault)?;
        if transferred_out != 0 {
            memory.write_u32(transferred_out, transferred as u32).map_err(ExitReason::MemoryFault)?;
        }
        file.position.store(next, Ordering::Relaxed);
        if std::env::var_os("XENORA_CXI_IO_TRACE").is_some() {
            eprintln!("[phoenix-cxi] ReadFile handle={handle:#x} path={:?} offset={position:#x} requested={count} transferred={transferred} next={next:#x}", file.path);
        }
        return Ok(1);
    }
    let overlapped_transfer = if overlapped == 0 {
        if file.overlapped {
            // An overlapped file object needs a unique OVERLAPPED for
            // every transfer: the explicit offset is the operation's
            // only position.
            return state.fail(teb, ERROR_INVALID_PARAMETER, 0);
        }
        None
    } else {
        if !file.overlapped {
            return state.fail(teb, ERROR_NOT_SUPPORTED, 0);
        }
        let Some(completion) = file.completion.clone() else {
            // This first layer has no pending operation table, event
            // signaling or GetOverlappedResult. IOCP association is
            // therefore required before an overlapped transfer starts.
            return state.fail(teb, ERROR_NOT_SUPPORTED, 0);
        };
        let offsets = overlapped
            .checked_add(16)
            .ok_or(ExitReason::MemoryFault(MemoryError::Overflow))?;
        let event = overlapped
            .checked_add(24)
            .ok_or(ExitReason::MemoryFault(MemoryError::Overflow))?;
        if memory.read_u64(event).map_err(ExitReason::MemoryFault)? != 0 {
            return state.fail(teb, ERROR_NOT_SUPPORTED, 0);
        }
        if !super::iocp::completion_has_capacity(&completion.port) {
            return state.fail(teb, ERROR_NOT_ENOUGH_MEMORY, 0);
        }
        Some((
            memory.read_u64(offsets).map_err(ExitReason::MemoryFault)?,
            completion,
        ))
    };
    if (transferred_out == 0 && overlapped_transfer.is_none())
        || (transferred_out != 0 && memory.check_write(transferred_out, 4).is_err())
    {
        return state.fail(teb, ERROR_NOACCESS, 0);
    }

    if is_nul_path(&file.path) {
        // The NUL device: a write discards and reports the count, a
        // read is end of file, and neither touches the drive or even
        // the guest buffer - the device has no backing store.
        let transferred = if writing { count } else { 0 };
        memory
            .write_u32(transferred_out, transferred as u32)
            .map_err(ExitReason::MemoryFault)?;
        return Ok(1);
    }
    let used = if writing { files_used_bytes(files) } else { 0 };
    // NUL, directory and reparse handles returned above; a regular file
    // whose drive entry vanished under its handle is an error, never a
    // host panic.
    let Some(data) = files.get(&file.path) else {
        return state.fail(teb, FILE_NOT_FOUND, 0);
    };
    let mut file_data = data.lock().expect("synthetic file");
    let position = overlapped_transfer.as_ref().map_or_else(
        || file.position.load(Ordering::Relaxed),
        |(offset, _)| *offset,
    );
    if file.no_buffering && (writing || (count != 0 &&
        (position % CVIII_SECTOR != 0 || count as u64 % CVIII_SECTOR != 0
            || buffer % CVIII_SECTOR != 0))) {
        if transferred_out != 0 {
            memory.write_u32(transferred_out, 0).map_err(ExitReason::MemoryFault)?;
        }
        return state.fail(teb, ERROR_INVALID_PARAMETER, 0);
    }
    let transferred = if writing {
        if count == 0 {
            0
        } else {
            let Some(end) = position
                .checked_add(count as u64)
                .filter(|end| *end <= MAX_LOGICAL_FILE_SIZE)
            else {
                return state.fail(teb, DISK_FULL, 0);
            };
            let _ = end;
            let mut input = vec![0; count];
            if buffer == 0 || memory.read_bytes(buffer, &mut input).is_err() {
                return state.fail(teb, ERROR_NOACCESS, 0);
            }
            let growth = storage_write_growth(&file_data, position, &input);
            if growth > MAX_BYTES.saturating_sub(used) {
                return state.fail(teb, DISK_FULL, 0);
            }
            file_data
                .write_at(position, &input)
                .map_err(ExitReason::MemoryFault)?;
            let canonical = hardlinks
                .get(&file.path)
                .map_or(file.path.as_str(), String::as_str);
            let times = file_times.entry(canonical.to_owned()).or_insert([now; 3]);
            times[2] = now;
            count
        }
    } else {
        let available = file_data.len().saturating_sub(position);
        let transferred = usize::try_from(available).unwrap_or(usize::MAX).min(count);
        if transferred != 0 {
            let mut output = vec![0; transferred];
            if let Err(error) = cxiii_read_exact(stream, &file_data, position, &mut output) {
                eprintln!("[phoenix-cxiii] host-read-failed path={:?} offset={position:#x} error={error}", file.path);
                if transferred_out != 0 {
                    memory.write_u32(transferred_out, 0).map_err(ExitReason::MemoryFault)?;
                }
                return state.fail(teb, 30, 0); // ERROR_READ_FAULT
            }
            if buffer == 0 || memory.write_bytes(buffer, &output).is_err() {
                return state.fail(teb, ERROR_NOACCESS, 0);
            }
        }
        transferred
    };
    if file.no_buffering && std::env::var_os("XENORA_MODULE_TRACE").is_some() {
        eprintln!("[phoenix-cviii] ReadFile handle={handle:#x} offset={position:#x} requested={count} transferred={transferred}");
    }
    drop(file_data);
    if transferred_out != 0 {
        memory
            .write_u32(transferred_out, transferred as u32)
            .map_err(ExitReason::MemoryFault)?;
    }
    if let Some((_, completion)) = overlapped_transfer {
        super::iocp::queue_file_completion(
            state,
            &completion.port,
            transferred as u32,
            completion.key,
            overlapped,
        );
    } else {
        file.position
            .store(position + transferred as u64, Ordering::Relaxed);
    }
    Ok(1)
}

/// `_fullpath` is GetFullPathName of the narrow form with the CRT
/// contract: a null buffer means the caller wants a heap copy it frees, an
/// empty or invalid path sets EINVAL, and a buffer that is too small — or
/// a result longer than the 260 characters a null buffer gets — sets
/// ERANGE. The display form is lowercase because the drive's names are
/// case-folded.
pub(super) fn crt_fullpath_typed(
    state: &ServicesState,
    teb: u64,
    memory: &mut GuestMemory,
    buffer_in: u64,
    input: u64,
    size: u64,
) -> Result<u64, ExitReason> {
    fn fail(memory: &mut GuestMemory, teb: u64, error: u32) -> Result<u64, ExitReason> {
        super::crt::set_errno(memory, teb, error)?;
        Ok(0)
    }
    let Some(name) = read_guest_path_a(memory, input).map_err(ExitReason::MemoryFault)? else {
        return fail(memory, teb, super::crt_files::EINVAL);
    };
    let cwd = state.crt_streams().working_directory();
    let Some(resolved) = full_name(&cwd, &name) else {
        return fail(memory, teb, super::crt_files::EINVAL);
    };
    // `full_name` already answers the machine's display form — the
    // lowercase drive letter the case-folded drive uses everywhere.
    let bytes = resolved.as_bytes();
    let needed = bytes.len() + 1;
    let buffer = if buffer_in == 0 {
        if needed > 260 {
            return fail(memory, teb, super::crt_files::ERANGE);
        }
        match memory.map_heap_allocation(crate::memory::PROCESS_HEAP, needed.max(1)) {
            Ok(address) if address != 0 => address,
            _ => return fail(memory, teb, super::crt_files::ENOMEM),
        }
    } else {
        if size < needed as u64 {
            return fail(memory, teb, super::crt_files::ERANGE);
        }
        buffer_in
    };
    if memory.write_bytes(buffer, bytes).is_err()
        || memory.write_u8(buffer + bytes.len() as u64, 0).is_err()
    {
        return fail(memory, teb, super::crt_files::ENOMEM);
    }
    Ok(buffer)
}

/// _findclose releases the search snapshot, a bad handle ending with -1
/// and EBADF.
pub(super) fn crt_findclose_typed(
    state: &ServicesState,
    teb: u64,
    memory: &mut GuestMemory,
    handle: u64,
) -> Result<u64, ExitReason> {
    let mut objects = state.objects.lock().expect("guest object state");
    if !matches!(objects.handles.get(&handle), Some(GuestObject::Search(_))) {
        drop(objects);
        super::crt::set_errno(memory, teb, super::crt_files::EBADF)?;
        return Ok(u64::MAX);
    }
    objects.handles.remove(&handle);
    Ok(0)
}

/// The CRT search is the same snapshot the kernel32 search hands out; only
/// the record layout and the error channel differ: errno and -1 instead of
/// GetLastError and INVALID_HANDLE_VALUE. A search that finds nothing sets
/// ENOENT.
pub(super) fn crt_findfirst_typed(
    state: &ServicesState,
    teb: u64,
    memory: &mut GuestMemory,
    input: u64,
    output: u64,
) -> Result<u64, ExitReason> {
    let Some(path) = read_guest_path_a(memory, input).map_err(ExitReason::MemoryFault)? else {
        super::crt::set_errno(memory, teb, super::crt_files::EINVAL)?;
        return Ok(u64::MAX);
    };
    match find_first(state, memory, &path, output, crt_write_finddata64i32, 0) {
        Ok(handle) => Ok(handle),
        Err(code) => {
            let errno = match code {
                FILE_NOT_FOUND | PATH_NOT_FOUND => super::crt_files::ENOENT,
                ERROR_NOACCESS => super::crt_files::EACCES,
                ERROR_NOT_ENOUGH_MEMORY => super::crt_files::ENOMEM,
                _ => super::crt_files::EINVAL,
            };
            super::crt::set_errno(memory, teb, errno)?;
            Ok(u64::MAX)
        }
    }
}

/// _findnext64i32 answers the next entry of the CRT search snapshot,
/// ending with -1 and ENOENT when it is exhausted.
pub(super) fn crt_findnext_typed(
    state: &ServicesState,
    teb: u64,
    memory: &mut GuestMemory,
    handle: u64,
    output: u64,
) -> Result<u64, ExitReason> {
    let error = {
        let mut objects = state.objects.lock().expect("guest object state");
        let Some(GuestObject::Search(search)) = objects.handles.get_mut(&handle) else {
            drop(objects);
            super::crt::set_errno(memory, teb, super::crt_files::EINVAL)?;
            return Ok(u64::MAX);
        };
        let Some(entry) = search.entries.get(search.next) else {
            drop(objects);
            super::crt::set_errno(memory, teb, super::crt_files::ENOENT)?;
            return Ok(u64::MAX);
        };
        if crt_write_finddata64i32(memory, output, entry).is_err() {
            Some(super::crt_files::EACCES)
        } else {
            search.next += 1;
            None
        }
    };
    if let Some(error) = error {
        super::crt::set_errno(memory, teb, error)?;
        return Ok(u64::MAX);
    }
    Ok(0)
}

/// FindFirstFile of either width: the search root resolves exactly as
/// opening a file does, and only the trailing component is the wildcard
/// pattern.
pub(super) fn find_first_file_typed(
    state: &ServicesState,
    teb: u64,
    memory: &mut GuestMemory,
    input: u64,
    output: u64,
    narrow: bool,
) -> Result<u64, ExitReason> {
    let reader = if narrow {
        read_guest_path_a
    } else {
        read_guest_path
    };
    let Some(path) = reader(memory, input).map_err(ExitReason::MemoryFault)? else {
        return state.fail(teb, INVALID_NAME, INVALID_HANDLE);
    };
    let write = if narrow {
        write_find_data_a
    } else {
        write_find_data
    };
    match find_first(state, memory, &path, output, write, 0) {
        Ok(handle) => Ok(handle),
        Err(error) => state.fail(teb, error, INVALID_HANDLE),
    }
}

/// FindFirstFileEx of either width: the information levels Standard and
/// Basic share the one output layout, the search operations filter the
/// snapshot by kind. This bounded model ignores the filter and flags. An
/// unknown level or operation returns ERROR_INVALID_PARAMETER.
#[allow(clippy::too_many_arguments)]
pub(super) fn find_first_file_ex_typed(
    state: &ServicesState,
    teb: u64,
    memory: &mut GuestMemory,
    input: u64,
    level: u64,
    output: u64,
    search_op: u64,
    narrow: bool,
) -> Result<u64, ExitReason> {
    if level as u32 > 1 || search_op as u32 > 2 {
        return state.fail(teb, ERROR_INVALID_PARAMETER, INVALID_HANDLE);
    }
    let reader = if narrow {
        read_guest_path_a
    } else {
        read_guest_path
    };
    let Some(path) = reader(memory, input).map_err(ExitReason::MemoryFault)? else {
        return state.fail(teb, INVALID_NAME, INVALID_HANDLE);
    };
    let write = if narrow {
        write_find_data_a
    } else {
        write_find_data
    };
    match find_first(state, memory, &path, output, write, search_op as u32) {
        Ok(handle) => Ok(handle),
        Err(error) => state.fail(teb, error, INVALID_HANDLE),
    }
}

/// FindNextFile of either width answers the next entry of the snapshot the
/// search handle carries, ending honestly when it is exhausted.
pub(super) fn find_next_file_typed(
    state: &ServicesState,
    teb: u64,
    memory: &mut GuestMemory,
    handle: u64,
    output: u64,
    narrow: bool,
) -> Result<u64, ExitReason> {
    let mut objects = state.objects.lock().expect("guest object state");
    let Some(GuestObject::Search(search)) = objects.handles.get_mut(&handle) else {
        return state.fail(teb, ERROR_INVALID_HANDLE, 0);
    };
    let Some(entry) = search.entries.get(search.next) else {
        return state.fail(teb, 18, 0); // ERROR_NO_MORE_FILES
    };
    let write = if narrow {
        write_find_data_a
    } else {
        write_find_data
    };
    // The entry fields copy out before the write so the borrow of the
    // search state ends first.
    let entry = SearchEntry {
        name: entry.name.clone(),
        attributes: entry.attributes,
        size: entry.size,
        times: entry.times,
        tag: entry.tag,
    };
    if write(memory, output, &entry).is_err() {
        return state.fail(teb, ERROR_NOACCESS, 0);
    }
    search.next += 1;
    Ok(1)
}

// ---- typed link creation services, one per catalog handler ----

/// CreateHardLink of either width: the link names the file the target
/// names, security attributes of the one machine unimplemented either way.
/// Windows refuses directories here — hard links are file-only — and the
/// one drive makes the same-volume rule vacuous. The link name comes first
/// in the native order, exactly as busybox-w32's own link() shim passes
/// them.
pub(super) fn create_hard_link_typed(
    state: &ServicesState,
    teb: u64,
    memory: &mut GuestMemory,
    raw_link_in: u64,
    raw_target_in: u64,
    security: u64,
    narrow: bool,
) -> Result<u64, ExitReason> {
    let reader = if narrow {
        read_guest_path_a
    } else {
        read_guest_path
    };
    let Some(raw_link) = reader(memory, raw_link_in).map_err(ExitReason::MemoryFault)? else {
        return state.fail(teb, INVALID_NAME, 0);
    };
    let Some(raw_target) = reader(memory, raw_target_in).map_err(ExitReason::MemoryFault)? else {
        return state.fail(teb, INVALID_NAME, 0);
    };
    let Some(link) = resolve_bare_path(state, &raw_link) else {
        return state.fail(teb, INVALID_NAME, 0);
    };
    let Some(target) = resolve_bare_path(state, &raw_target) else {
        return state.fail(teb, INVALID_NAME, 0);
    };
    if security != 0 {
        return state.fail(teb, ERROR_NOT_SUPPORTED, 0);
    }
    let mut objects = state.objects.lock().expect("guest object state");
    if objects.directories.contains(&target) {
        return state.fail(teb, ERROR_ACCESS_DENIED, 0);
    }
    let link_parent = parent(&link);
    if !link_parent.is_empty() && !objects.directories.contains(link_parent) {
        return state.fail(teb, PATH_NOT_FOUND, 0);
    }
    if !objects.files.contains_key(&target) && !objects.hardlinks.contains_key(&target) {
        return state.fail(teb, FILE_NOT_FOUND, 0);
    }
    if objects.files.contains_key(&link)
        || objects.hardlinks.contains_key(&link)
        || objects.directories.contains(&link)
    {
        return state.fail(teb, ALREADY_EXISTS, 0);
    }
    if objects.drive_hardlink(&target, &link) {
        Ok(1)
    } else {
        state.fail(teb, FILE_NOT_FOUND, 0)
    }
}

/// CreateSymbolicLink of either width: the link points at the target text,
/// needing it to exist no more than Windows does. The flags pick the
/// directory bit, which the one drive stores only as a hint — resolution
/// decides what the target is when the link is followed, exactly as the
/// reparse text is re-evaluated. The link name comes first in the native
/// order; the target text is stored in the drive-relative canonical form
/// the path reader produces.
pub(super) fn create_symbolic_link_typed(
    state: &ServicesState,
    teb: u64,
    memory: &mut GuestMemory,
    raw_link_in: u64,
    raw_target_in: u64,
    flags: u64,
    narrow: bool,
) -> Result<u64, ExitReason> {
    let reader = if narrow {
        read_guest_path_a
    } else {
        read_guest_path
    };
    let Some(raw_link) = reader(memory, raw_link_in).map_err(ExitReason::MemoryFault)? else {
        return state.fail(teb, INVALID_NAME, 0);
    };
    let Some(raw_target) = reader(memory, raw_target_in).map_err(ExitReason::MemoryFault)? else {
        return state.fail(teb, INVALID_NAME, 0);
    };
    let Some(link) = resolve_bare_path(state, &raw_link) else {
        return state.fail(teb, INVALID_NAME, 0);
    };
    if flags & !3 != 0 {
        return state.fail(teb, ERROR_NOT_SUPPORTED, 0);
    }
    let mut objects = state.objects.lock().expect("guest object state");
    let link_parent = parent(&link);
    if !link_parent.is_empty() && !objects.directories.contains(link_parent) {
        return state.fail(teb, PATH_NOT_FOUND, 0);
    }
    let target = raw_target.replace('/', "\\").to_lowercase();
    if objects.drive_symlink(&target, &link) {
        Ok(1)
    } else {
        state.fail(teb, ALREADY_EXISTS, 0)
    }
}

// ---- typed file information queries, one per catalog handler ----

/// GetFileInformationByHandle: the attributes, size, link count, index and
/// times of an open file in the fixed BY_HANDLE_FILE_INFORMATION layout —
/// creation, access and write at offsets 4, 12 and 20, exactly as the
/// layout orders them.
pub(super) fn get_file_information_by_handle_typed(
    state: &ServicesState,
    teb: u64,
    memory: &mut GuestMemory,
    handle: u64,
    out: u64,
) -> Result<u64, ExitReason> {
    let mut bytes = [0u8; 52];
    {
        let objects = state.objects.lock().expect("guest object state");
        let Some(GuestObject::File(file)) = objects.handles.get(&handle) else {
            return state.fail(teb, ERROR_INVALID_HANDLE, 0);
        };
        let Some(data) = objects.files.get(&file.path) else {
            return state.fail(teb, FILE_NOT_FOUND, 0);
        };
        let file_len = data.lock().expect("synthetic file").len();
        let link_count = 1 + objects
            .hardlinks
            .values()
            .filter(|canonical| canonical.as_str() == file.path)
            .count() as u32;
        let times_key = objects
            .hardlinks
            .get(&file.path)
            .map_or(file.path.as_str(), String::as_str);
        let times = objects
            .file_times
            .get(times_key)
            .copied()
            .unwrap_or(EPOCH_FILETIME3);
        bytes[..4].copy_from_slice(&0x80u32.to_le_bytes()); // FILE_ATTRIBUTE_NORMAL
        for (slot, offset) in [(0, 4), (1, 12), (2, 20)] {
            bytes[offset..offset + 8].copy_from_slice(&times[slot].to_le_bytes());
        }
        bytes[28..32].copy_from_slice(&VOLUME_SERIAL.to_le_bytes());
        bytes[32..36].copy_from_slice(&((file_len >> 32) as u32).to_le_bytes());
        bytes[36..40].copy_from_slice(&(file_len as u32).to_le_bytes());
        bytes[40..44].copy_from_slice(&link_count.to_le_bytes());
    }
    if out == 0 || memory.write_bytes(out, &bytes).is_err() {
        return state.fail(teb, ERROR_NOACCESS, 0);
    }
    Ok(1)
}

/// GetCompressedFileSizeA: nothing on the drive is compressed, so the
/// compressed size is the size, and the high word of a memory drive's file
/// is always zero.
pub(super) fn get_compressed_file_size_a_typed(
    state: &ServicesState,
    teb: u64,
    memory: &mut GuestMemory,
    name: u64,
    high_out: u64,
) -> Result<u64, ExitReason> {
    let Some(path) = guest_path_a(memory, name).map_err(ExitReason::MemoryFault)? else {
        return state.fail(teb, INVALID_NAME, 0);
    };
    let length = {
        let objects = state.objects.lock().expect("guest object state");
        let Some(data) = objects.files.get(
            objects
                .hardlinks
                .get(&path)
                .map_or(path.as_str(), String::as_str),
        ) else {
            return state.fail(teb, FILE_NOT_FOUND, 0xFFFF_FFFF);
        };
        data.lock().expect("synthetic file").len()
    };
    if high_out != 0 {
        if memory.check_write(high_out, 4).is_err() {
            return state.fail(teb, ERROR_NOACCESS, 0xFFFF_FFFF);
        }
        memory
            .write_u32(high_out, (length >> 32) as u32)
            .map_err(ExitReason::MemoryFault)?;
    }
    Ok(length & 0xFFFF_FFFF)
}

// ---- typed full-path resolution services, one per catalog handler ----

/// GetFullPathName in either width: a relative input resolves against the
/// working directory of the synthetic drive and answers the `c:\` form.
/// The buffer-too-small answer counts the terminator as the pages
/// document.
pub(super) fn get_full_path_name_typed(
    state: &ServicesState,
    teb: u64,
    memory: &mut GuestMemory,
    input: u64,
    size: u64,
    buffer: u64,
    narrow: bool,
) -> Result<u64, ExitReason> {
    let reader = if narrow {
        read_guest_path_a
    } else {
        read_guest_path
    };
    let Some(name) = reader(memory, input).map_err(ExitReason::MemoryFault)? else {
        return state.fail(teb, INVALID_NAME, 0);
    };
    let cwd = state.crt_streams().working_directory();
    let Some(full_path) = full_name(&cwd, &name) else {
        return state.fail(teb, INVALID_NAME, 0);
    };
    let size = size as usize;
    if narrow {
        let bytes = full_path.as_bytes();
        if size < bytes.len() + 1 {
            return Ok((bytes.len() + 1) as u64);
        }
        if memory.write_bytes(buffer, bytes).is_err()
            || memory.write_u8(buffer + bytes.len() as u64, 0).is_err()
        {
            return state.fail(teb, ERROR_NOACCESS, 0);
        }
        Ok(bytes.len() as u64)
    } else {
        let units: Vec<u16> = full_path.encode_utf16().collect();
        if size < units.len() + 1 {
            return Ok((units.len() + 1) as u64);
        }
        let mut ok = true;
        for (index, unit) in units.iter().enumerate() {
            if memory.write_u16(buffer + index as u64 * 2, *unit).is_err() {
                ok = false;
                break;
            }
        }
        if ok
            && memory
                .write_u16(buffer + units.len() as u64 * 2, 0)
                .is_err()
        {
            ok = false;
        }
        if !ok {
            return state.fail(teb, ERROR_NOACCESS, 0);
        }
        Ok(units.len() as u64)
    }
}

// ---- typed file-mode and type-query services, one per catalog handler ----

/// AreFileApisANSI answers the selected file API mode exactly as documented.
pub(super) fn are_file_apis_ansi_typed(state: &ServicesState) -> Result<u64, ExitReason> {
    Ok(u64::from(state.file_apis_use_ansi()))
}

/// SetFileApisToANSI selects the ANSI mode exactly as documented.
pub(super) fn set_file_apis_to_ansi_typed(state: &ServicesState) -> Result<u64, ExitReason> {
    state.set_file_apis_ansi(true);
    Ok(0)
}

/// SetFileApisToOEM selects the OEM mode exactly as documented.
pub(super) fn set_file_apis_to_oem_typed(state: &ServicesState) -> Result<u64, ExitReason> {
    state.set_file_apis_ansi(false);
    Ok(0)
}

/// IsDBCSLeadByteEx answers 0: the machine carries no double-byte codepage.
pub(super) fn is_dbcs_lead_byte_ex_typed() -> Result<u64, ExitReason> {
    Ok(0)
}

/// LocalFileTimeToFileTime is the bounded UTC identity: the machine models
/// no timezone database, so local time is UTC exactly as documented for a
/// machine in the UTC zone.
pub(super) fn local_filetime_to_filetime_typed(
    state: &ServicesState,
    memory: &mut GuestMemory,
    teb: u64,
    input: u64,
    output: u64,
) -> Result<u64, ExitReason> {
    let Some(value) = read_filetime(memory, input) else {
        return state.fail(teb, ERROR_INVALID_PARAMETER, 0);
    };
    // A null output is an unwritable output (ERROR_NOACCESS), not a
    // successful conversion whose result is silently discarded.
    if output == 0 || memory.write_u64(output, value).is_err() {
        return state.fail(teb, ERROR_NOACCESS, 0);
    }
    Ok(1)
}

/// GetFileType answers the documented type of the handle: the console
/// handles are character devices whether or not a mode was ever queried, a
/// NUL file is a character device, and a handle the file API does not know
/// has no type.
pub(super) fn get_file_type_typed(
    state: &ServicesState,
    teb: u64,
    handle: u64,
) -> Result<u64, ExitReason> {
    if matches!(handle, 0x101..=0x103) {
        return Ok(2); // FILE_TYPE_CHAR
    }
    let objects = state.objects.lock().expect("guest object state");
    match objects.handles.get(&handle) {
        Some(GuestObject::File(file)) if is_nul_path(&file.path) => Ok(2), // FILE_TYPE_CHAR
        Some(GuestObject::File(_)) => Ok(1),                               // FILE_TYPE_DISK
        Some(GuestObject::Pipe { .. }) => Ok(3),                           // FILE_TYPE_PIPE
        Some(_) => Ok(0),                                                  // FILE_TYPE_UNKNOWN
        None => state.fail(teb, ERROR_INVALID_HANDLE, 0),
    }
}

// ---- typed copy and temporary-name services, one per catalog handler ----

/// CopyFile copies the file exactly as documented, the fail-if-exists flag
/// honored by the shared drive helper.
pub(super) fn copy_file_typed(
    state: &ServicesState,
    memory: &mut GuestMemory,
    teb: u64,
    source_ptr: u64,
    target_ptr: u64,
    fail_if_exists: u64,
    narrow: bool,
) -> Result<u64, ExitReason> {
    let reader = if narrow { guest_path_a } else { guest_path };
    let Some(source) = reader(memory, source_ptr).map_err(ExitReason::MemoryFault)? else {
        return state.fail(teb, INVALID_NAME, 0);
    };
    let Some(target) = reader(memory, target_ptr).map_err(ExitReason::MemoryFault)? else {
        return state.fail(teb, INVALID_NAME, 0);
    };
    let mut objects = state.objects.lock().expect("guest object state");
    match copy_file(&mut objects, &source, &target, fail_if_exists != 0) {
        Ok(()) => Ok(1),
        Err(error) => state.fail(teb, error, 0),
    }
}

/// GetTempFileNameA creates the uniquely named empty file exactly as
/// documented: the guest's own number when nonzero, else the next one, the
/// prefix lowercased and truncated at three bytes, and the empty file
/// materialized on the drive.
pub(super) fn get_temp_file_name_typed(
    state: &ServicesState,
    memory: &mut GuestMemory,
    teb: u64,
    directory_ptr: u64,
    prefix_ptr: u64,
    unique: u64,
    output: u64,
) -> Result<u64, ExitReason> {
    let Some(directory) = guest_path_a(memory, directory_ptr).map_err(ExitReason::MemoryFault)?
    else {
        return state.fail(teb, INVALID_NAME, 0);
    };
    let mut prefix_bytes = Vec::new();
    for index in 0..3u64 {
        match memory.read_u8(prefix_ptr + index) {
            Ok(0) | Err(_) => break,
            Ok(byte) => prefix_bytes.push(byte),
        }
    }
    let prefix = String::from_utf8_lossy(&prefix_bytes).to_ascii_lowercase();
    if prefix.is_empty() {
        return state.fail(teb, ERROR_INVALID_PARAMETER, 0);
    }
    let mut objects = state.objects.lock().expect("guest object state");
    if !directory.is_empty() && !objects.directories.contains(&directory) {
        return state.fail(teb, PATH_NOT_FOUND, 0);
    }
    let mut number = unique as u32;
    if number == 0 {
        objects.next_temp = objects.next_temp.max(1) + 1;
        number = objects.next_temp;
    }
    let name = format!("{prefix}{number:x}.tmp");
    let path = if directory.is_empty() {
        name.clone()
    } else {
        format!("{directory}\\{name}")
    };
    if !valid_component(&name)
        || objects.files.contains_key(&path)
        || objects.hardlinks.contains_key(&path)
    {
        return state.fail(teb, FILE_EXISTS, 0);
    }
    if objects.files.len() >= MAX_FILES {
        return state.fail(teb, DISK_FULL, 0);
    }
    objects
        .files
        .insert(path, Arc::new(Mutex::new(SparsePageStorage::default())));
    let mut output_bytes = name.into_bytes();
    output_bytes.push(0);
    if memory.write_bytes(output, &output_bytes).is_err() {
        return state.fail(teb, ERROR_NOACCESS, 0);
    }
    Ok(u64::from(number))
}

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


impl ServicesState {
    /// Admit a batch of owned file snapshots to the synthetic C: drive.
    ///
    /// Paths resolve from the drive root. Parents must already exist, and
    /// aliases of existing or repeated names are refused. A rejected batch
    /// leaves the drive unchanged.
    pub fn install_startup_files(&self, files: Vec<(String, Vec<u8>)>) -> Result<(), &'static str> {
        self.objects
            .lock()
            .expect("guest object state")
            .drive_install_startup_files(files)
    }

    /// Copy one explicitly supplied authored data snapshot to the synthetic
    /// drive root. No host path or package identity is attached to the bytes.
    /// Intended for original fixture programs; the caller owns admission.
    pub fn provision_fixture_data(&self, name: &str, bytes: &[u8]) -> Result<(), &'static str> {
        if name.is_empty() || name.len() > 128 || name.starts_with('.')
            || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
            || ![".txt", ".xml", ".json", ".config"].iter().any(|suffix| name.to_ascii_lowercase().ends_with(*suffix))
            || bytes.len() > 1024 * 1024
        {
            return Err("invalid fixture data name or size");
        }
        self.provision_root_data_snapshot(name, bytes)
    }

    /// PHOENIX CVI: explicit asset snapshot. Host bytes are copied into the
    /// guest's synthetic drive; no guest access to the host file is granted.
    /// This does not mount a directory or parse any archive format.
    // PHOENIX CXII: bounded multi-asset snapshots: retain the existing aggregate drive cap.
    pub fn provision_asset_snapshot(&self, name: &str, bytes: &[u8]) -> Result<(), &'static str> {
        if name.is_empty() || name.len() > 128 || name.starts_with('.')
            || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
            || !name.to_ascii_lowercase().ends_with(".rpf")
            || bytes.len() > 8 * 1024 * 1024
        {
            return Err("invalid binary asset snapshot name or size");
        }
        self.provision_root_data_snapshot(name, bytes)
    }

    /// PHOENIX_CXIII_STREAM: admit one already-opened read-only host archive.
    /// Only explicit flat basenames are admitted. The guest never chooses
    /// a host path. The sparse entry stores length only, not content.
    pub fn provision_asset_stream(&self, name: &str, file: std::fs::File) -> Result<(), &'static str> {
        if name.is_empty() || name.len() > 128 || name.starts_with('.')
            || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b)) {
            return Err("invalid stream archive basename");
        }
        let metadata = file.metadata().map_err(|_| "cannot inspect archive descriptor")?;
        if !metadata.is_file() || metadata.len() > MAX_LOGICAL_FILE_SIZE {
            return Err("invalid stream archive length or type");
        }
        let key = name.to_ascii_lowercase();
        let mut objects = self.objects.lock().expect("guest object state");
        if objects.cxiii_streams.len() >= 32 {
            return Err("too many stream archives");
        }
        if !matches!(objects.drive_entry(&key), DriveEntry::Missing { parent: true }) {
            return Err("stream archive name already exists");
        }
        if !objects.drive_create(&key) {
            return Err("stream archive file count exceeded");
        }
        objects.files.get(&key).expect("new metadata entry")
            .lock().expect("synthetic file").set_len(metadata.len());
        objects.readonly.insert(key.clone());
        objects.cxiii_streams.insert(key, file);
        Ok(())
    }

    fn provision_root_data_snapshot(&self, name: &str, bytes: &[u8]) -> Result<(), &'static str> {
        let key = name.to_ascii_lowercase();
        let mut objects = self.objects.lock().expect("guest object state");
        if !matches!(objects.drive_entry(&key), DriveEntry::Missing { parent: true }) {
            return Err("fixture data name already exists");
        }
        if !objects.drive_create(&key) {
            return Err("fixture data file count exceeded");
        }
        if objects.drive_write(&key, 0, bytes) != Some(true) {
            objects.drive_remove(&key);
            return Err("fixture data drive capacity exceeded");
        }
        Ok(())
    }
}

/// The drive as the C runtime's file streams (`crt_files.rs`) use it. They read
/// and write the same files as the handle services above. A stream is not a
/// handle: it takes no part in sharing, and a file it has open can be deleted
/// or moved, after which its operations fail.
impl super::ObjectState {
    fn drive_install_startup_files(
        &mut self,
        files: Vec<(String, Vec<u8>)>,
    ) -> Result<(), &'static str> {
        if files.len() > MAX_FILES.saturating_sub(self.files.len()) {
            return Err("startup files exceed the drive file limit");
        }

        let mut submitted_bytes = MAX_BYTES;
        let mut free_bytes = MAX_BYTES.saturating_sub(self.drive_used_bytes());
        let mut staged = BTreeMap::new();
        for (path, bytes) in files {
            if path.is_empty() || path.encode_utf16().take(260).count() >= 260 || path.contains('\0')
            {
                return Err("invalid startup file path");
            }
            let folded = path.replace('/', "\\").to_lowercase();
            let relative = folded.strip_prefix("c:\\").unwrap_or(&folded);
            if relative.contains(':') {
                return Err("invalid startup file drive");
            }
            let key = resolve_bare_path_from("", &folded).ok_or("invalid startup file path")?;
            match self.drive_entry(&key) {
                DriveEntry::Missing { parent: true } => {}
                DriveEntry::Missing { parent: false } => return Err("startup file parent is absent"),
                _ => return Err("startup file path already exists"),
            }
            if self.drive_follow(&key, false).as_deref() != Some(key.as_str()) {
                return Err("startup file parent crosses a symbolic link");
            }
            if staged.contains_key(&key) {
                return Err("duplicate startup file path");
            }
            submitted_bytes = submitted_bytes
                .checked_sub(bytes.len())
                .ok_or("startup files exceed the submitted byte limit")?;

            let mut storage = SparsePageStorage::default();
            free_bytes = free_bytes
                .checked_sub(storage_write_growth(&storage, 0, &bytes))
                .ok_or("startup files exceed the drive byte limit")?;
            storage
                .write_at(0, &bytes)
                .map_err(|_| "could not allocate startup file bytes")?;
            staged.insert(key, storage);
        }

        let now = self.stamp_now();
        for (key, storage) in staged {
            self.file_times.insert(key.clone(), [now; 3]);
            self.files.insert(key, Arc::new(Mutex::new(storage)));
        }
        Ok(())
    }

    /// A narrow file name as the drive stores it: UTF-8 of the process code
    /// page, either slash, case-folded, with or without `C:\`. `None` for a
    /// name the drive rejects. Folding is the Unicode lowercase, the drive's
    /// documented approximation of the case-insensitive comparison NTFS
    /// applies across the whole range rather than the ASCII letters alone.
    pub(super) fn drive_path(name: &[u8]) -> Option<String> {
        let path = String::from_utf8_lossy(name)
            .replace('/', "\\")
            .to_lowercase();
        let path = path.strip_prefix("c:\\").unwrap_or(&path);
        // The empty string is no path at all, while a path of dot components
        // - or the root anchor itself - resolves to the root, which is valid.
        if path.is_empty() {
            return None;
        }
        let path = resolve_dots(strip_root_anchor(path));
        // A trailing separator is the directory marker of the Windows path
        // grammar: `dir\` names `dir`, as mkdir -p and a hundred shell
        // idioms depend on. The empty components it leaves are not part of
        // the key. The file edge - a trailing separator on a file stays
        // acceptable here where Windows refuses it - is documented rather
        // than modeled, as no caller depends on the refusal.
        let path = path.trim_end_matches('\\').to_owned();
        valid_key(&path).then_some(path)
    }

    pub(super) fn drive_entry(&self, path: &str) -> DriveEntry {
        if self.symlinks.contains_key(path) {
            return DriveEntry::Link;
        }
        if self.files.contains_key(path) || self.hardlinks.contains_key(path) {
            DriveEntry::File
        } else if path.is_empty() || self.directories.contains(path) {
            // The empty key is the root, which always exists.
            DriveEntry::Directory
        } else {
            let parent = parent(path);
            DriveEntry::Missing {
                parent: parent.is_empty() || self.directories.contains(parent),
            }
        }
    }

    /// Create a directory, as `_mkdir` does: the parent has to exist, the
    /// name has to be free, and the drive holds at most its many. The errno
    /// is the caller's mapping of the false.
    pub(super) fn drive_mkdir(&mut self, path: &str) -> Result<(), u32> {
        let parent = parent(path);
        if !parent.is_empty() && !self.directories.contains(parent) {
            return Err(ENOENT);
        }
        if self.directories.contains(path)
            || self.files.contains_key(path)
            || self.hardlinks.contains_key(path)
            || self.symlinks.contains_key(path)
        {
            return Err(EEXIST);
        }
        if self.directories.len() >= MAX_DIRECTORIES {
            return Err(ENOSPC);
        }
        self.directories.insert(path.to_owned());
        Ok(())
    }

    /// Remove an empty directory, as `_rmdir` does: nothing it holds may
    /// remain, file or directory.
    pub(super) fn drive_rmdir(&mut self, path: &str) -> Result<(), u32> {
        if !self.directories.contains(path) {
            return Err(ENOENT);
        }
        if self.directories.iter().any(|key| parent(key) == path)
            || self.files.keys().any(|key| parent(key) == path)
            || self.hardlinks.keys().any(|key| parent(key) == path)
            || self.symlinks.keys().any(|key| parent(key) == path)
        {
            return Err(EEXIST);
        }
        self.directories.remove(path);
        Ok(())
    }

    /// The time a mutation stamps, as Windows FILETIME: the machine's clock
    /// inside it, the fixed Unix epoch in a bare drive that has none.
    fn stamp_now(&self) -> u64 {
        self.clock
            .as_ref()
            .map_or(EPOCH_FILETIME3[0], |clock| clock.now_filetime())
    }

    /// The write time of a file moves to now, as Windows moves it on every
    /// write and truncation: creation and access stay as they were, a file
    /// with no entry yet is born at the same time.
    fn touch_write_time(&mut self, canonical: &str) {
        let now = self.stamp_now();
        let times = self
            .file_times
            .entry(canonical.to_owned())
            .or_insert([now; 3]);
        times[2] = now;
    }

    /// Create an empty file. False when the drive already holds as many files
    /// as it can.
    pub(super) fn drive_create(&mut self, path: &str) -> bool {
        if self.cxiii_streams.contains_key(path) || self.files.len() >= MAX_FILES {
            return false;
        }
        self.files.insert(
            path.to_owned(),
            Arc::new(Mutex::new(SparsePageStorage::default())),
        );
        let now = self.stamp_now();
        self.file_times.insert(path.to_owned(), [now; 3]);
        true
    }

    pub(super) fn drive_file_arc(&self, path: &str) -> Option<Arc<Mutex<SparsePageStorage>>> {
        let followed = self
            .drive_follow(path, true)
            .unwrap_or_else(|| path.to_owned());
        let canonical = self
            .hardlinks
            .get(&followed)
            .map_or(followed.as_str(), String::as_str);
        // CRT byte reads and section mapping are not stream-aware yet.
        // Refuse rather than expose metadata-only sparse pages as zeros.
        if self.cxiii_streams.contains_key(canonical) {
            return None;
        }
        self.files.get(canonical).cloned()
    }

    pub(super) fn drive_file_len(&self, path: &str) -> Option<u64> {
        let followed = self.drive_follow(path, true).unwrap_or_else(|| path.to_owned());
        let canonical = self.hardlinks.get(&followed).map_or(followed.as_str(), String::as_str);
        self.files.get(canonical).map(|data| data.lock().expect("synthetic file").len())
    }

    pub(super) fn drive_file_bytes(&self, path: &str) -> Option<Vec<u8>> {
        self.drive_file_arc(path).and_then(|data| {
            data.lock()
                .expect("synthetic file")
                .to_vec_bounded(MAX_BYTES)
        })
    }

    pub(super) fn drive_used_bytes(&self) -> usize {
        files_used_bytes(&self.files)
    }

    /// Install `bytes` as the whole content of a drive file, replacing any
    /// previous content (including a longer previous file, which has no
    /// truncation operation). Harness-oriented helper for fixtures.
    pub(super) fn install_drive_file(&mut self, path: &str, bytes: &[u8]) {
        let key = path.replace('/', "\\").to_ascii_lowercase();
        let storage = self
            .files
            .entry(key)
            .or_insert_with(|| Arc::new(Mutex::new(SparsePageStorage::default())))
            .clone();
        let mut data = storage.lock().expect("synthetic file");
        let mut replacement = SparsePageStorage::default();
        let _ = replacement.write_at(0, bytes);
        *data = replacement;
    }

    pub(super) fn drive_is_readonly(&self, path: &str) -> bool {
        let canonical = self.hardlinks.get(path).map_or(path, String::as_str);
        self.readonly.contains(canonical) || self.cxiii_streams.contains_key(canonical)
    }

    /// `_wchmod`: set or clear the read-only mark of a file the drive holds.
    /// Directories accept the mark exactly as `SetFileAttributes` accepts it
    /// on Windows: nothing here enforces it against directory operations,
    /// and a path names a file or a directory but never both, so the one
    /// mark set serves the two without confusion.
    pub(super) fn drive_chmod(&mut self, path: &str, readonly: bool) -> bool {
        let canonical = self.hardlinks.get(path).map_or(path, String::as_str);
        if self.cxiii_streams.contains_key(canonical) || (!self.files.contains_key(canonical) && !self.directories.contains(path)) {
            return false;
        }
        if readonly {
            self.readonly.insert(canonical.to_owned());
        } else {
            self.readonly.remove(canonical);
        }
        true
    }

    /// Create a directory. False when the parent is missing, the name is
    /// taken or the drive holds all the directories it can.
    pub(super) fn drive_create_dir(&mut self, path: &str) -> bool {
        let parent = parent(path);
        if self.directories.len() >= MAX_DIRECTORIES
            || (!parent.is_empty() && !self.directories.contains(parent))
            || self.directories.contains(path)
            || self.files.contains_key(path)
            || self.hardlinks.contains_key(path)
            || self.symlinks.contains_key(path)
        {
            return false;
        }
        self.directories.insert(path.to_owned());
        true
    }

    /// Delete a file. False when it does not exist. Streams that have it
    /// open keep their path, so their operations fail afterwards. Deleting
    /// one hard link of several only drops that name, exactly as the file
    /// on Windows dies with its last name: when the canonical name goes
    /// while aliases survive, one of them takes over the content.
    pub(super) fn drive_remove(&mut self, path: &str) -> bool {
        // Deleting a symlink deletes the link, exactly as unlink on Windows
        // removes the reparse point rather than anything it names.
        if self.symlinks.remove(path).is_some() {
            return true;
        }
        if self.drive_is_readonly(path) {
            return false;
        }
        let followed = self
            .drive_follow(path, false)
            .unwrap_or_else(|| path.to_owned());
        let path = followed.as_str();
        if self.hardlinks.remove(path).is_some() {
            return true;
        }
        let Some(data) = self.files.remove(path) else {
            return false;
        };
        self.file_times.remove(path);
        // The first surviving alias in order becomes the canonical name,
        // deterministic so every observer agrees which one.
        if let Some(heir) = self
            .hardlinks
            .iter()
            .filter(|(_, canonical)| canonical.as_str() == path)
            .map(|(alias, _)| alias.clone())
            .min()
        {
            self.hardlinks.remove(&heir);
            self.files.insert(heir.clone(), data);
            if let Some(times) = self.file_times.remove(path) {
                self.file_times.insert(heir.clone(), times);
            }
            if self.readonly.remove(path) {
                self.readonly.insert(heir.clone());
            }
            if let Some(locks) = self.locks.remove(path) {
                self.locks.insert(heir.clone(), locks);
            }
            for canonical in self.hardlinks.values_mut() {
                if canonical == path {
                    *canonical = heir.clone();
                }
            }
        }
        true
    }

    /// Give a file a new name. The caller has checked that `from` is a file
    /// and that `to` names nothing yet in an existing directory. Renaming
    /// one hard link moves only that name; renaming the canonical name
    /// carries the aliases along, as they name the file rather than the
    /// directory entry.
    pub(super) fn drive_rename(&mut self, from: &str, to: &str) {
        if self.cxiii_streams.contains_key(to) { return; }
        // Renaming a symlink renames the link - the target text travels
        // unchanged, exactly as the reparse point of Windows moves rather
        // than anything it names.
        if let Some(target) = self.symlinks.remove(from) {
            self.symlinks.insert(to.to_owned(), target);
            return;
        }
        if let Some(canonical) = self.hardlinks.remove(from) {
            self.hardlinks.insert(to.to_owned(), canonical);
            return;
        }
        if let Some(stream) = self.cxiii_streams.remove(from) {
            self.cxiii_streams.insert(to.to_owned(), stream);
        }
        if let Some(data) = self.files.remove(from) {
            self.files.insert(to.to_owned(), data);
        }
        if let Some(times) = self.file_times.remove(from) {
            self.file_times.insert(to.to_owned(), times);
        }
        if self.readonly.remove(from) {
            self.readonly.insert(to.to_owned());
        }
        if let Some(locks) = self.locks.remove(from) {
            self.locks.insert(to.to_owned(), locks);
        }
        for canonical in self.hardlinks.values_mut() {
            if canonical == from {
                *canonical = to.to_owned();
            }
        }
    }

    /// Empty a file. False when it does not exist.
    pub(super) fn drive_truncate(&mut self, path: &str) -> bool {
        if self.drive_is_readonly(path) {
            return false;
        }
        let followed = self
            .drive_follow(path, true)
            .unwrap_or_else(|| path.to_owned());
        let canonical = self
            .hardlinks
            .get(&followed)
            .map_or(followed.as_str(), String::as_str);
        if self.cxiii_streams.contains_key(canonical) { return false; }
        if let Some(file) = self.files.get(canonical) {
            file.lock().expect("synthetic file").clear();
            let canonical = canonical.to_owned();
            self.touch_write_time(&canonical);
            return true;
        }
        false
    }

    /// Write `bytes` at `position`, growing the file as needed. `None` when
    /// the file does not exist; `Some(false)`, with nothing written, when the
    /// write would pass the drive's size bound.
    pub(super) fn drive_write(&mut self, path: &str, position: u64, bytes: &[u8]) -> Option<bool> {
        if self.drive_is_readonly(path) {
            return Some(false);
        }
        let followed = self
            .drive_follow(path, true)
            .unwrap_or_else(|| path.to_owned());
        let used = self.drive_used_bytes();
        let canonical = self
            .hardlinks
            .get(&followed)
            .map_or(followed.as_str(), String::as_str);
        if self.cxiii_streams.contains_key(canonical) { return Some(false); }
        let data = self.files.get(canonical)?;
        let Some(end) = position
            .checked_add(bytes.len() as u64)
            .filter(|end| *end <= MAX_LOGICAL_FILE_SIZE)
        else {
            return Some(false);
        };
        let _ = end;
        {
            let mut file_data = data.lock().expect("synthetic file");
            let growth = storage_write_growth(&file_data, position, bytes);
            if growth > MAX_BYTES.saturating_sub(used) {
                return Some(false);
            }
            if file_data.write_at(position, bytes).is_err() {
                return Some(false);
            }
        }
        let canonical = canonical.to_owned();
        self.touch_write_time(&canonical);
        Some(true)
    }

    /// `CreateSymbolicLink`: point the new name `link` at the target text
    /// exactly as written. The target needs not exist - a link to a
    /// missing target is as meaningful as it is on Windows, readable and
    /// failing only when followed. False when the link name is taken.
    pub(super) fn drive_symlink(&mut self, target: &str, link: &str) -> bool {
        if self.files.contains_key(link)
            || self.directories.contains(link)
            || self.hardlinks.contains_key(link)
            || self.symlinks.contains_key(link)
        {
            return false;
        }
        self.symlinks.insert(link.to_owned(), target.to_owned());
        true
    }

    /// The target text of a symlink, exactly as written at creation.
    pub(super) fn drive_readlink(&self, link: &str) -> Option<&str> {
        self.symlinks.get(link).map(String::as_str)
    }

    /// Resolve `path` through the symlinks of the drive, component by
    /// component exactly as Windows does: a link in any position
    /// substitutes its target - absolute targets anchoring at the volume
    /// root, relative ones inside the link's own parent directory - and
    /// the scan continues over the substituted text, since the target may
    /// itself pass through links. `follow_final` is the follow matrix:
    /// content operations resolve a link at the final component too, while
    /// the operations on the name itself - unlink, rename - resolve only
    /// the components before it. `None` when the chain cycles past the
    /// reparse recursion limit Windows enforces.
    pub(super) fn drive_follow(&self, path: &str, follow_final: bool) -> Option<String> {
        let mut resolved = path.to_owned();
        // Each iteration performs at most one substitution; forty of them
        // cap the cyclic chains, standing in for the reparse recursion
        // limit whose exact count no guest observes.
        for _ in 0..40 {
            let parts: Vec<&str> = resolved.split('\\').collect();
            let mut prefix = String::new();
            let mut substitution = None;
            for (index, part) in parts.iter().enumerate() {
                if index != 0 {
                    prefix.push('\\');
                }
                prefix.push_str(part);
                let final_component = index + 1 == parts.len();
                if final_component && !follow_final {
                    break;
                }
                let Some(target) = self.symlinks.get(&prefix) else {
                    continue;
                };
                // The target resolves its dots lexically after the join,
                // anchored at the volume root when it starts with a
                // separator and inside the link's parent otherwise - never
                // the working directory, exactly as the stored reparse text
                // of Windows resolves beside the link rather than beside
                // the caller. The join comes first because a target of
                // `../sibling` climbs the link's parent, which the isolated
                // target text cannot express.
                let normalized = target.replace('/', "\\").to_lowercase();
                let parent_text = parent(&prefix);
                let mut base = if normalized.starts_with('\\') {
                    strip_root_anchor(&normalized).to_owned()
                } else if parent_text.is_empty() {
                    normalized
                } else {
                    format!("{parent_text}\\{normalized}")
                };
                for rest in &parts[index + 1..] {
                    if !base.is_empty() {
                        base.push('\\');
                    }
                    base.push_str(rest);
                }
                substitution = Some(resolve_dots(&base));
                break;
            }
            match substitution {
                Some(next) => resolved = next,
                None => return Some(resolved),
            }
        }
        None
    }

    /// `CreateHardLink`: give the file at `target` the additional name
    /// `link`. False when the target is no file the drive holds or the
    /// link name is taken, the cases the caller maps to its errors. The
    /// new name is an alias for the canonical one; linking a link links
    /// the file, exactly as the directory entries of Windows name the
    /// file rather than each other.
    pub(super) fn drive_hardlink(&mut self, target: &str, link: &str) -> bool {
        let canonical = self.hardlinks.get(target).map_or(target, String::as_str);
        if !self.files.contains_key(canonical) {
            return false;
        }
        if self.files.contains_key(link)
            || self.directories.contains(link)
            || self.hardlinks.contains_key(link)
            || self.symlinks.contains_key(link)
        {
            return false;
        }
        self.hardlinks.insert(link.to_owned(), canonical.to_owned());
        true
    }
}

pub(super) fn get_drive_type_typed() -> Result<u64, ExitReason> {
    Ok(3)
}

pub(super) fn get_disk_free_space_ex_typed(
    state: &ServicesState,
    memory: &mut GuestMemory,
    teb: u64,
    free_to_user: u64,
    total: u64,
    total_free: u64,
) -> Result<u64, ExitReason> {
    let gig = 1u64 << 30;
    for pointer in [free_to_user, total, total_free] {
        if pointer == 0 {
            continue;
        }
        if memory.check_write(pointer, 8).is_err() {
            return state.fail(teb, ERROR_NOACCESS, 0);
        }
        memory
            .write_u64(pointer, gig)
            .map_err(ExitReason::MemoryFault)?;
    }
    if free_to_user == 0 && total == 0 && total_free == 0 {
        return state.fail(teb, ERROR_INVALID_PARAMETER, 0);
    }
    Ok(1)
}

pub(super) fn get_logical_drives_typed() -> Result<u64, ExitReason> {
    Ok(1 << 2)
}

pub(super) fn set_handle_information_typed(
    state: &ServicesState,
    teb: u64,
    handle: u64,
) -> Result<u64, ExitReason> {
    let objects = state.objects.lock().expect("guest object state");
    if objects.handles.contains_key(&handle) {
        Ok(1)
    } else {
        state.fail(teb, ERROR_INVALID_HANDLE, 0)
    }
}

pub(super) fn get_file_size_typed(
    state: &ServicesState,
    memory: &mut GuestMemory,
    teb: u64,
    handle: u64,
    high_out: u64,
) -> Result<u64, ExitReason> {
    let objects = state.objects.lock().expect("guest object state");
    let Some(GuestObject::File(file)) = objects.handles.get(&handle) else {
        return state.fail(teb, ERROR_INVALID_HANDLE, 0xFFFF_FFFF);
    };
    let length = objects
        .files
        .get(&file.path)
        .map(|data| data.lock().expect("synthetic file").len())
        .unwrap_or_default();
    if high_out != 0 {
        if memory.check_write(high_out, 4).is_err() {
            return state.fail(teb, ERROR_NOACCESS, 0xFFFF_FFFF);
        }
        memory
            .write_u32(high_out, (length >> 32) as u32)
            .map_err(ExitReason::MemoryFault)?;
    }
    Ok(length & 0xFFFF_FFFF)
}

pub(super) fn get_file_size_ex_typed(
    state: &ServicesState,
    memory: &mut GuestMemory,
    teb: u64,
    handle: u64,
    output: u64,
) -> Result<u64, ExitReason> {
    let objects = state.objects.lock().expect("guest object state");
    let Some(GuestObject::File(file)) = objects.handles.get(&handle) else {
        return state.fail(teb, ERROR_INVALID_HANDLE, 0);
    };
    // Directory, reparse and NUL handles have no drive entry and report
    // length zero, matching `get_file_size_typed` above; a regular file
    // whose entry vanished is FILE_NOT_FOUND, never a host panic.
    let bytes = if file.directory || file.reparse || is_nul_path(&file.path) {
        0
    } else {
        match objects.files.get(&file.path) {
            Some(data) => data.lock().expect("synthetic file").len(),
            None => return state.fail(teb, FILE_NOT_FOUND, 0),
        }
    };
    if output == 0 || memory.write_u64(output, bytes).is_err() {
        return state.fail(teb, ERROR_NOACCESS, 0);
    }
    Ok(1)
}

pub(super) fn flush_file_buffers_typed(
    state: &ServicesState,
    teb: u64,
    handle: u64,
) -> Result<u64, ExitReason> {
    let objects = state.objects.lock().expect("guest object state");
    let file = match objects.handles.get(&handle) {
        Some(GuestObject::File(file)) => file,
        _ => return state.fail(teb, ERROR_INVALID_HANDLE, 0),
    };
    if file.access & WRITE == 0 {
        return state.fail(teb, ERROR_ACCESS_DENIED, 0);
    }
    Ok(1)
}

pub(super) fn get_file_time_typed(
    state: &ServicesState,
    memory: &mut GuestMemory,
    teb: u64,
    handle: u64,
    creation_out: u64,
    access_out: u64,
    write_out: u64,
) -> Result<u64, ExitReason> {
    let objects = state.objects.lock().expect("guest object state");
    let Some(GuestObject::File(file)) = objects.handles.get(&handle) else {
        return state.fail(teb, ERROR_INVALID_HANDLE, 0);
    };
    let path = file.path.clone();
    let times_key = objects
        .hardlinks
        .get(&path)
        .map_or(path.as_str(), String::as_str)
        .to_owned();
    let times = objects
        .file_times
        .get(&times_key)
        .copied()
        .unwrap_or(EPOCH_FILETIME3);
    drop(objects);
    for (index, pointer) in [creation_out, access_out, write_out]
        .into_iter()
        .enumerate()
    {
        if pointer != 0 && memory.write_u64(pointer, times[index]).is_err() {
            return state.fail(teb, ERROR_NOACCESS, 0);
        }
    }
    Ok(1)
}

pub(super) fn get_file_attributes_ex_typed(
    state: &ServicesState,
    memory: &mut GuestMemory,
    teb: u64,
    path_ptr: u64,
    class: u64,
    output: u64,
    narrow: bool,
) -> Result<u64, ExitReason> {
    if class != 0 {
        return state.fail(teb, ERROR_INVALID_PARAMETER, 0);
    }
    let reader = if narrow {
        read_guest_path_a
    } else {
        read_guest_path
    };
    let Some(raw) = reader(memory, path_ptr).map_err(ExitReason::MemoryFault)? else {
        return state.fail(teb, INVALID_NAME, 0);
    };
    let Some(path) = resolve_bare_path(state, &raw) else {
        return state.fail(teb, INVALID_NAME, 0);
    };
    if output == 0 {
        return state.fail(teb, ERROR_NOACCESS, 0);
    }
    let objects = state.objects.lock().expect("guest object state");
    let (attributes, size) = if path.is_empty() || objects.directories.contains(&path) {
        (0x10u32, 0u64)
    } else if objects.symlinks.contains_key(&path) {
        (0x80u32 | 0x400, 0u64)
    } else if let Some(content) = objects.files.get(
        objects
            .hardlinks
            .get(&path)
            .map_or(path.as_str(), String::as_str),
    ) {
        (0x80u32, content.lock().expect("synthetic file").len())
    } else {
        let parent = parent(&path);
        let error = if parent.is_empty() || objects.directories.contains(parent) {
            FILE_NOT_FOUND
        } else {
            PATH_NOT_FOUND
        };
        return state.fail(teb, error, 0);
    };
    memory
        .write_u32(output, attributes)
        .map_err(ExitReason::MemoryFault)?;
    let times_key = objects
        .hardlinks
        .get(&path)
        .map_or(path.as_str(), String::as_str);
    let times = objects
        .file_times
        .get(times_key)
        .copied()
        .unwrap_or(EPOCH_FILETIME3);
    for (slot, offset) in [4u64, 12, 20].into_iter().enumerate() {
        memory
            .write_u64(output + offset, times[slot])
            .map_err(ExitReason::MemoryFault)?;
    }
    memory
        .write_u32(output + 28, (size >> 32) as u32)
        .map_err(ExitReason::MemoryFault)?;
    memory
        .write_u32(output + 32, size as u32)
        .map_err(ExitReason::MemoryFault)?;
    Ok(1)
}

pub(super) fn set_file_attributes_typed(
    state: &ServicesState,
    memory: &mut GuestMemory,
    teb: u64,
    path_ptr: u64,
    attributes: u64,
    narrow: bool,
) -> Result<u64, ExitReason> {
    let reader = if narrow {
        kernel32_path_a
    } else {
        kernel32_path_w
    };
    let Some(path) = reader(state, memory, path_ptr).map_err(ExitReason::MemoryFault)? else {
        return state.fail(teb, INVALID_NAME, 0);
    };
    if attributes != 0x80 && attributes != 0x20 {
        return state.fail(teb, ERROR_NOT_SUPPORTED, 0);
    }
    let objects = state.objects.lock().expect("guest object state");
    if !objects.files.contains_key(&path)
        && !objects.hardlinks.contains_key(&path)
        && !objects.directories.contains(&path)
    {
        return state.fail(teb, FILE_NOT_FOUND, 0);
    }
    Ok(1)
}

pub(super) fn get_file_attributes_typed(
    state: &ServicesState,
    memory: &mut GuestMemory,
    teb: u64,
    path_ptr: u64,
    narrow: bool,
) -> Result<u64, ExitReason> {
    const INVALID_ATTRIBUTES: u64 = u32::MAX as u64;
    let reader = if narrow {
        kernel32_path_a
    } else {
        kernel32_path_w
    };
    let Some(path) = reader(state, memory, path_ptr).map_err(ExitReason::MemoryFault)? else {
        return state.fail(teb, INVALID_NAME, INVALID_ATTRIBUTES);
    };
    let diagnostic = std::env::var_os("XENORA_MODULE_TRACE").is_some();
    if diagnostic {
        eprintln!(
            "[file-attributes] normalized-path={path:?} wide={}",
            !narrow
        );
    }
    let objects = state.objects.lock().expect("guest object state");
    // The empty drive key is the C: root. GetFileAttributesEx already
    // recognizes it as a directory; the basic query must agree.
    if path.is_empty() || objects.directories.contains(&path) {
        return Ok(0x10); // FILE_ATTRIBUTE_DIRECTORY
    }
    if objects.symlinks.contains_key(&path) {
        return Ok(0x80 | 0x400); // normal bits under FILE_ATTRIBUTE_REPARSE_POINT
    }
    if objects.files.contains_key(&path) || objects.hardlinks.contains_key(&path) {
        return Ok(0x80); // FILE_ATTRIBUTE_NORMAL
    }
    let parent = parent(&path);
    let error = if parent.is_empty() || objects.directories.contains(parent) {
        FILE_NOT_FOUND
    } else {
        PATH_NOT_FOUND
    };
    if diagnostic {
        eprintln!("[file-attributes] result=missing last-error={error}");
    }
    state.fail(teb, error, INVALID_ATTRIBUTES)
}

pub(super) fn set_file_time_typed(
    state: &ServicesState,
    memory: &mut GuestMemory,
    teb: u64,
    handle: u64,
    creation: u64,
    access: u64,
    write: u64,
) -> Result<u64, ExitReason> {
    let mut objects = state.objects.lock().expect("guest object state");
    let Some(GuestObject::File(file)) = objects.handles.get(&handle) else {
        return state.fail(teb, ERROR_INVALID_HANDLE, 0);
    };
    if file.open_access & (WRITE | WRITE_ATTRIBUTES) == 0 {
        return state.fail(teb, ERROR_ACCESS_DENIED, 0);
    }
    let path = file.path.clone();
    let times_key = objects
        .hardlinks
        .get(&path)
        .map_or(path.as_str(), String::as_str)
        .to_owned();
    let mut times = objects
        .file_times
        .get(&times_key)
        .copied()
        .unwrap_or(EPOCH_FILETIME3);
    let mut read_error = false;
    for (index, pointer) in [creation, access, write].into_iter().enumerate() {
        if pointer == 0 {
            continue;
        }
        match memory.read_u64(pointer) {
            Ok(value) => times[index] = value,
            Err(_) => read_error = true,
        }
    }
    if read_error {
        return state.fail(teb, ERROR_NOACCESS, 0);
    }
    objects.file_times.insert(times_key, times);
    drop(objects);
    Ok(1)
}

pub(super) fn set_system_time_typed(state: &ServicesState, teb: u64) -> Result<u64, ExitReason> {
    state.fail(teb, ERROR_NOT_SUPPORTED, 0)
}

pub(super) fn find_close_typed(
    state: &ServicesState,
    teb: u64,
    handle: u64,
) -> Result<u64, ExitReason> {
    let mut objects = state.objects.lock().expect("guest object state");
    if !matches!(objects.handles.get(&handle), Some(GuestObject::Search(_))) {
        return state.fail(teb, ERROR_INVALID_HANDLE, 0);
    }
    objects.handles.remove(&handle);
    Ok(1)
}

pub(super) fn create_directory_typed(
    state: &ServicesState,
    memory: &mut GuestMemory,
    teb: u64,
    path_ptr: u64,
    security: u64,
    narrow: bool,
) -> Result<u64, ExitReason> {
    if security != 0 {
        return state.fail(teb, ERROR_NOT_SUPPORTED, 0);
    }
    let reader = if narrow {
        kernel32_path_a
    } else {
        kernel32_path_w
    };
    let Some(path) = reader(state, memory, path_ptr).map_err(ExitReason::MemoryFault)? else {
        return state.fail(teb, INVALID_NAME, 0);
    };
    let mut objects = state.objects.lock().expect("guest object state");
    match create_directory(&mut objects, &path) {
        Ok(()) => Ok(1),
        Err(error) => state.fail(teb, error, 0),
    }
}

pub(super) fn move_file_ex_typed(
    state: &ServicesState,
    memory: &mut GuestMemory,
    teb: u64,
    source_ptr: u64,
    target_ptr: u64,
    flags: u64,
    narrow: bool,
) -> Result<u64, ExitReason> {
    const REPLACE_EXISTING: u64 = 1;
    const DELAY_UNTIL_REBOOT: u64 = 4;
    if flags & DELAY_UNTIL_REBOOT != 0 {
        return state.fail(teb, ERROR_NOT_SUPPORTED, 0);
    }
    let reader = if narrow {
        read_guest_path_a
    } else {
        read_guest_path
    };
    let Some(raw_source) = reader(memory, source_ptr).map_err(ExitReason::MemoryFault)? else {
        return state.fail(teb, INVALID_NAME, 0);
    };
    let Some(raw_target) = reader(memory, target_ptr).map_err(ExitReason::MemoryFault)? else {
        return state.fail(teb, INVALID_NAME, 0);
    };
    let Some(source) = resolve_bare_path(state, &raw_source) else {
        return state.fail(teb, INVALID_NAME, 0);
    };
    let Some(target) = resolve_bare_path(state, &raw_target) else {
        return state.fail(teb, INVALID_NAME, 0);
    };
    let mut objects = state.objects.lock().expect("guest object state");
    match move_file(&mut objects, &source, &target, flags & REPLACE_EXISTING != 0) {
        Ok(()) => Ok(1),
        Err(error) => state.fail(teb, error, 0),
    }
}

pub(super) fn move_file_typed(
    state: &ServicesState,
    memory: &mut GuestMemory,
    teb: u64,
    source_ptr: u64,
    target_ptr: u64,
    narrow: bool,
) -> Result<u64, ExitReason> {
    let reader = if narrow {
        kernel32_path_a
    } else {
        kernel32_path_w
    };
    let Some(source) = reader(state, memory, source_ptr).map_err(ExitReason::MemoryFault)? else {
        return state.fail(teb, INVALID_NAME, 0);
    };
    let Some(target) = reader(state, memory, target_ptr).map_err(ExitReason::MemoryFault)? else {
        return state.fail(teb, INVALID_NAME, 0);
    };
    let mut objects = state.objects.lock().expect("guest object state");
    match move_file(&mut objects, &source, &target, false) {
        Ok(()) => Ok(1),
        Err(error) => state.fail(teb, error, 0),
    }
}

pub(super) fn remove_directory_typed(
    state: &ServicesState,
    memory: &mut GuestMemory,
    teb: u64,
    path_ptr: u64,
    narrow: bool,
) -> Result<u64, ExitReason> {
    let reader = if narrow {
        kernel32_path_a
    } else {
        kernel32_path_w
    };
    let Some(path) = reader(state, memory, path_ptr).map_err(ExitReason::MemoryFault)? else {
        return state.fail(teb, INVALID_NAME, 0);
    };
    let mut objects = state.objects.lock().expect("guest object state");
    match remove_directory(&mut objects, &path) {
        Ok(()) => Ok(1),
        Err(error) => state.fail(teb, error, 0),
    }
}

pub(super) fn delete_file_typed(
    state: &ServicesState,
    memory: &mut GuestMemory,
    teb: u64,
    path_ptr: u64,
) -> Result<u64, ExitReason> {
    let Some(path) = guest_path(memory, path_ptr).map_err(ExitReason::MemoryFault)? else {
        return state.fail(teb, INVALID_NAME, 0);
    };
    let mut objects = state.objects.lock().expect("guest object state");
    if objects.directories.contains(&path) {
        return state.fail(teb, ERROR_ACCESS_DENIED, 0);
    }
    let parent = parent(&path);
    if !parent.is_empty() && !objects.directories.contains(parent) {
        return state.fail(teb, PATH_NOT_FOUND, 0);
    }
    if objects
        .handles
        .values()
        .any(|object| matches!(object, GuestObject::File(file) if file.path == path))
    {
        return state.fail(teb, SHARING_VIOLATION, 0);
    }
    if !objects.drive_remove(&path) {
        return state.fail(teb, FILE_NOT_FOUND, 0);
    }
    Ok(1)
}


// Narrow UTF-8 guest-drive counterpart of DeleteFileW.
pub(super) fn delete_file_a_batch196(
    state: &ServicesState,
    memory: &mut GuestMemory,
    teb: u64,
    path_ptr: u64,
) -> Result<u64, ExitReason> {
    let Some(path) = guest_path_a(memory, path_ptr).map_err(ExitReason::MemoryFault)? else {
        return state.fail(teb, INVALID_NAME, 0);
    };
    let mut objects = state.objects.lock().expect("guest object state");
    if objects.directories.contains(&path) {
        return state.fail(teb, ERROR_ACCESS_DENIED, 0);
    }
    let parent = parent(&path);
    if !parent.is_empty() && !objects.directories.contains(parent) {
        return state.fail(teb, PATH_NOT_FOUND, 0);
    }
    if objects
        .handles
        .values()
        .any(|object| matches!(object, GuestObject::File(file) if file.path == path))
    {
        return state.fail(teb, SHARING_VIOLATION, 0);
    }
    if !objects.drive_remove(&path) {
        return state.fail(teb, FILE_NOT_FOUND, 0);
    }
    Ok(1)
}

// Keep the documented ABI arguments explicit in the typed service bridge.
#[allow(clippy::too_many_arguments)]
pub(super) fn lock_file_ex_typed(
    state: &ServicesState,
    memory: &mut GuestMemory,
    teb: u64,
    handle: u64,
    flags: u64,
    length_low: u64,
    length_high: u64,
    overlapped: u64,
) -> Result<u64, ExitReason> {
    let mut objects = state.objects.lock().expect("guest object state");
    let path = match range_lock_validate(&objects, handle) {
        Ok(path) => path,
        Err(error) => return state.fail(teb, error, 0),
    };
    let offsets = overlapped
        .checked_add(16)
        .ok_or(ExitReason::MemoryFault(MemoryError::Overflow))?;
    let offset = memory.read_u64(offsets).map_err(ExitReason::MemoryFault)?;
    let length = (length_high as u32 as u64) << 32 | length_low as u32 as u64;
    let exclusive = flags & 2 != 0;
    let ranges = objects.locks.entry(path).or_default();
    match update_range_lock(ranges, handle, offset, length, exclusive, false) {
        Ok(()) => Ok(1),
        Err(error) => state.fail(teb, error, 0),
    }
}

pub(super) fn unlock_file_ex_typed(
    state: &ServicesState,
    memory: &mut GuestMemory,
    teb: u64,
    handle: u64,
    length_low: u64,
    length_high: u64,
    overlapped: u64,
) -> Result<u64, ExitReason> {
    let mut objects = state.objects.lock().expect("guest object state");
    let path = match range_lock_validate(&objects, handle) {
        Ok(path) => path,
        Err(error) => return state.fail(teb, error, 0),
    };
    let offsets = overlapped
        .checked_add(16)
        .ok_or(ExitReason::MemoryFault(MemoryError::Overflow))?;
    let offset = memory.read_u64(offsets).map_err(ExitReason::MemoryFault)?;
    let length = (length_high as u32 as u64) << 32 | length_low as u32 as u64;
    let ranges = objects.locks.entry(path).or_default();
    match update_range_lock(ranges, handle, offset, length, false, true) {
        Ok(()) => Ok(1),
        Err(error) => state.fail(teb, error, 0),
    }
}

// Keep the documented ABI arguments explicit in the typed service bridge.
#[allow(clippy::too_many_arguments)]
pub(super) fn lock_file_plain_typed(
    state: &ServicesState,
    teb: u64,
    handle: u64,
    offset_low: u64,
    offset_high: u64,
    length_low: u64,
    length_high: u64,
    unlock: bool,
) -> Result<u64, ExitReason> {
    let mut objects = state.objects.lock().expect("guest object state");
    let path = match range_lock_validate(&objects, handle) {
        Ok(path) => path,
        Err(error) => return state.fail(teb, error, 0),
    };
    let offset = (offset_high as u32 as u64) << 32 | offset_low as u32 as u64;
    let length = (length_high as u32 as u64) << 32 | length_low as u32 as u64;
    let ranges = objects.locks.entry(path).or_default();
    match update_range_lock(ranges, handle, offset, length, true, unlock) {
        Ok(()) => Ok(1),
        Err(error) => state.fail(teb, error, 0),
    }
}

fn range_lock_validate(objects: &super::ObjectState, handle: u64) -> Result<String, u32> {
    match objects.handles.get(&handle) {
        Some(GuestObject::File(file)) if file.access & (READ | WRITE) != 0 => Ok(file.path.clone()),
        Some(GuestObject::File(_)) => Err(ERROR_ACCESS_DENIED),
        _ => Err(ERROR_INVALID_HANDLE),
    }
}

pub(super) fn set_file_pointer_typed(
    state: &ServicesState,
    memory: &mut GuestMemory,
    teb: u64,
    handle: u64,
    low: u64,
    high_ptr: u64,
    method: u64,
) -> Result<u64, ExitReason> {
    let objects = state.objects.lock().expect("guest object state");
    let Some(GuestObject::File(file)) = objects.handles.get(&handle) else {
        return state.fail(teb, ERROR_INVALID_HANDLE, u32::MAX as u64);
    };
    let low = low as u32;
    let high_in = if high_ptr == 0 {
        0i32
    } else {
        memory.read_u32(high_ptr).unwrap_or(0) as i32
    };
    let distance = ((high_in as i64) << 32) | (low as i64 & 0xFFFF_FFFF);
    let position = file.position.load(Ordering::Relaxed) as i64;
    let length = objects
        .files
        .get(&file.path)
        .map(|data| data.lock().expect("synthetic file").len() as i64)
        .unwrap_or(0);
    let base = match method as u32 {
        0 => 0,
        1 => position,
        2 => length,
        _ => return state.fail(teb, ERROR_INVALID_PARAMETER, u32::MAX as u64),
    };
    let Some(new_position) = base.checked_add(distance) else {
        return state.fail(teb, NEGATIVE_SEEK, u32::MAX as u64);
    };
    if new_position < 0 {
        return state.fail(teb, NEGATIVE_SEEK, u32::MAX as u64);
    }
    if file.no_buffering && new_position as u64 % CVIII_SECTOR != 0 {
        return state.fail(teb, ERROR_INVALID_PARAMETER, u32::MAX as u64);
    }
    file.position.store(new_position as u64, Ordering::Relaxed);
    if high_ptr != 0 {
        let _ = memory.write_u32(high_ptr, (new_position >> 32) as u32);
    }
    Ok(new_position as u64 & 0xFFFF_FFFF)
}

// Keep the documented ABI arguments explicit in the typed service bridge.
#[allow(clippy::too_many_arguments)]
pub(super) fn peek_named_pipe_typed(
    state: &ServicesState,
    memory: &mut GuestMemory,
    teb: u64,
    handle: u64,
    buffer: u64,
    buffer_size: u64,
    copied_out: u64,
    total_out: u64,
    left_out: u64,
) -> Result<u64, ExitReason> {
    let pipe_end = {
        let objects = state.objects.lock().expect("guest object state");
        match objects.handles.get(&handle) {
            Some(GuestObject::Pipe { state, write }) => Some((Arc::clone(state), *write)),
            Some(_) => None,
            None => return state.fail(teb, ERROR_INVALID_HANDLE, 0),
        }
    };
    let Some((pipe_state, is_write_end)) = pipe_end else {
        return state.fail(teb, ERROR_INVALID_HANDLE, 0);
    };
    if is_write_end {
        return state.fail(teb, ERROR_ACCESS_DENIED, 0);
    }
    let pipe = pipe_state.lock().expect("pipe state");
    if pipe.buffer.is_empty() && !pipe.write_open {
        drop(pipe);
        return state.fail(teb, 109, 0); // ERROR_BROKEN_PIPE
    }
    // Peek never blocks: a live but empty pipe succeeds with zero bytes
    // available, which is exactly what polling guests ask about. Only a
    // closed write end is ERROR_BROKEN_PIPE above.
    let available = pipe.buffer.len() as u32;
    let copied = if buffer != 0 && buffer_size != 0 {
        let take = (buffer_size as u32).min(available) as usize;
        let bytes: Vec<u8> = pipe.buffer.iter().take(take).copied().collect();
        if memory.write_bytes(buffer, &bytes).is_err() {
            return state.fail(teb, ERROR_NOACCESS, 0);
        }
        take as u32
    } else {
        0
    };
    if copied_out != 0 {
        memory
            .write_u32(copied_out, copied)
            .map_err(ExitReason::MemoryFault)?;
    }
    if total_out != 0 {
        memory
            .write_u32(total_out, available)
            .map_err(ExitReason::MemoryFault)?;
    }
    if left_out != 0 {
        // Bytes remaining unread after this peek: total available minus
        // what was copied into the caller's buffer.
        memory
            .write_u32(left_out, available - copied)
            .map_err(ExitReason::MemoryFault)?;
    }
    Ok(1)
}

pub(super) fn set_end_of_file_typed(
    state: &ServicesState,
    teb: u64,
    handle: u64,
) -> Result<u64, ExitReason> {
    let now = state
        .objects
        .lock()
        .expect("guest object state")
        .stamp_now();
    let mut objects = state.objects.lock().expect("guest object state");
    let super::ObjectState {
        handles,
        files,
        file_times,
        hardlinks,
        ..
    } = &mut *objects;
    let Some(GuestObject::File(file)) = handles.get(&handle) else {
        return state.fail(teb, ERROR_INVALID_HANDLE, 0);
    };
    if file.access & WRITE == 0 {
        return state.fail(teb, ERROR_ACCESS_DENIED, 0);
    }
    // There is no end of file to set without content. Both codes are
    // Xenora's documented choice for these content-free handles.
    if file.directory || file.reparse {
        return state.fail(teb, ERROR_ACCESS_DENIED, 0);
    }
    if is_nul_path(&file.path) {
        return state.fail(teb, ERROR_INVALID_PARAMETER, 0);
    }
    let position = file.position.load(Ordering::Relaxed);
    if position > MAX_LOGICAL_FILE_SIZE {
        return state.fail(teb, DISK_FULL, 0);
    }
    let Some(data) = files.get(&file.path) else {
        return state.fail(teb, FILE_NOT_FOUND, 0);
    };
    data.lock().expect("synthetic file").set_len(position);
    let canonical = hardlinks
        .get(&file.path)
        .map_or(file.path.as_str(), String::as_str);
    let times = file_times.entry(canonical.to_owned()).or_insert([now; 3]);
    times[2] = now;
    Ok(1)
}

pub(super) fn set_file_pointer_ex_typed(
    state: &ServicesState,
    memory: &mut GuestMemory,
    teb: u64,
    handle: u64,
    distance: u64,
    output: u64,
    method: u64,
) -> Result<u64, ExitReason> {
    let mut objects = state.objects.lock().expect("guest object state");
    let super::ObjectState { handles, files, .. } = &mut *objects;
    let Some(GuestObject::File(file)) = handles.get_mut(&handle) else {
        return state.fail(teb, ERROR_INVALID_HANDLE, 0);
    };
    if file.access & (READ | WRITE) == 0 {
        return state.fail(teb, ERROR_ACCESS_DENIED, 0);
    }
    let origin = match method as u32 {
        0 => None,
        1 => Some(file.position.load(Ordering::Relaxed)),
        2 => {
            if file.directory || file.reparse || is_nul_path(&file.path) {
                // Content-free handles have length zero, as in
                // `get_file_size_typed`; seeking from their end is a
                // seek from zero, not a dereference of a missing entry.
                Some(0)
            } else {
                match files.get(&file.path) {
                    Some(data) => Some(data.lock().expect("synthetic file").len()),
                    None => return state.fail(teb, FILE_NOT_FOUND, 0),
                }
            }
        }
        _ => return state.fail(teb, ERROR_INVALID_PARAMETER, 0),
    };
    let position = match origin {
        None => distance,
        Some(origin) => {
            let distance = distance as i64;
            if distance.is_negative() && distance.unsigned_abs() > origin {
                return state.fail(teb, NEGATIVE_SEEK, 0);
            }
            let Some(position) = origin.checked_add_signed(distance) else {
                return state.fail(teb, ERROR_INVALID_PARAMETER, 0);
            };
            position
        }
    };
    if file.no_buffering && position % CVIII_SECTOR != 0 {
        return state.fail(teb, ERROR_INVALID_PARAMETER, 0);
    }
    if output != 0 && memory.write_u64(output, position).is_err() {
        return state.fail(teb, ERROR_NOACCESS, 0);
    }
    file.position.store(position, Ordering::Relaxed);
    Ok(1)
}

// Keep the documented ABI arguments explicit in the typed service bridge.
#[allow(clippy::too_many_arguments)]
pub(super) fn device_io_control_typed(
    state: &ServicesState,
    teb: u64,
    memory: &mut GuestMemory,
    handle: u64,
    code: u64,
    out: u64,
    capacity: u64,
    returned: u64,
) -> Result<u64, ExitReason> {
    let target = {
        let objects = state.objects.lock().expect("guest object state");
        let Some(object) = objects.handles.get(&handle) else {
            return state.fail(teb, ERROR_INVALID_HANDLE, 0);
        };
        if code as u32 != 0x0009_00a8 {
            return state.fail(teb, ERROR_NOT_SUPPORTED, 0);
        }
        let GuestObject::File(file) = object else {
            return state.fail(teb, ERROR_NOT_SUPPORTED, 0);
        };
        if !file.reparse {
            return state.fail(teb, ERROR_NOT_SUPPORTED, 0);
        }
        let Some(target) = objects.drive_readlink(&file.path) else {
            return state.fail(teb, FILE_NOT_FOUND, 0);
        };
        target.to_owned()
    };
    let capacity = capacity as usize;
    // The substitute and print names sit in the path buffer back to back,
    // both in the target text exactly as the link was written: offset 0
    // for the substitute, the substitute length for the print.
    let wide: Vec<u16> = target.encode_utf16().collect();
    let name_bytes = wide.len() * 2;
    let total = 20 + name_bytes * 2;
    if out == 0 || capacity < total {
        return state.fail(teb, ERROR_INVALID_PARAMETER, 0);
    }
    let mut block = vec![0u8; total];
    block[0..4].copy_from_slice(&0xa000_000cu32.to_le_bytes()); // IO_REPARSE_TAG_SYMLINK
    block[4..6].copy_from_slice(&((total - 8) as u16).to_le_bytes());
    block[8..10].copy_from_slice(&0u16.to_le_bytes()); // substitute offset
    block[10..12].copy_from_slice(&(name_bytes as u16).to_le_bytes());
    block[12..14].copy_from_slice(&(name_bytes as u16).to_le_bytes()); // print offset
    block[14..16].copy_from_slice(&(name_bytes as u16).to_le_bytes());
    let relative = u32::from(!target.starts_with('\\'));
    block[16..20].copy_from_slice(&relative.to_le_bytes());
    for (index, unit) in wide.iter().enumerate() {
        block[20 + index * 2..22 + index * 2].copy_from_slice(&unit.to_le_bytes());
        block[20 + name_bytes + index * 2..22 + name_bytes + index * 2]
            .copy_from_slice(&unit.to_le_bytes());
    }
    memory
        .write_bytes(out, &block)
        .map_err(ExitReason::MemoryFault)?;
    if returned != 0 {
        memory
            .write_bytes(returned, &(total as u32).to_le_bytes())
            .map_err(ExitReason::MemoryFault)?;
    }
    Ok(1)
}

#[cfg(test)]
mod tests {
    use super::super::ObjectState;
    use super::{EPOCH_FILETIME3, get_file_attributes_typed, read_guest_path, read_guest_path_a};
    use crate::memory::GuestMemory;
    use crate::services::{Clock, MockClock, ServicesState};
    use std::sync::Arc;

    #[test]
    fn phoenix_cxii_multiple_asset_snapshots() {
        let state = ServicesState::new(Arc::new(MockClock::new(0)));
        let a = vec![0x5a; 8880];
        let b = vec![0xa5; 7 * 1024 * 1024];
        assert!(state.provision_asset_snapshot("small.rpf", &a).is_ok());
        assert!(state.provision_asset_snapshot("large.rpf", &b).is_ok());
        assert_eq!(state.file_contents("small.rpf").as_deref(), Some(a.as_slice()));
        assert_eq!(state.file_contents("large.rpf").as_deref(), Some(b.as_slice()));
        assert!(state.provision_fixture_data("oversize.txt", &b).is_err());
        assert!(state.provision_asset_snapshot("LARGE.RPF", b"replacement").is_err());
        assert!(state.provision_asset_snapshot("../outside.rpf", &a).is_err());
        // Nonzero bytes consume actual sparse page storage. The two extra
        // 7 MiB admissions would exceed the unchanged 16 MiB drive limit.
        assert!(state.provision_asset_snapshot("extra.rpf", &b).is_ok());
        assert!(state.provision_asset_snapshot("excess.rpf", &b).is_err());
        assert!(state.file_contents("excess.rpf").is_none());
        assert_eq!(state.file_contents("large.rpf").as_deref(), Some(b.as_slice()));
    }

    #[test]
    fn phoenix_cvi_asset_snapshot_contract() {
        let state = ServicesState::new(Arc::new(MockClock::new(0)));
        let mut memory = mapped_memory();
        let bytes = b"\x00\x01\xffauthored-binary-test";
        assert!(state.provision_fixture_data("sample.rpf", bytes).is_err());
        assert!(state.provision_asset_snapshot("Sample.rpf", bytes).is_ok());
        assert_eq!(state.file_contents("sample.rpf").as_deref(), Some(bytes.as_slice()));
        assert!(state.provision_asset_snapshot("SAMPLE.RPF", b"replacement").is_err());
        assert_eq!(state.file_contents("sample.rpf").as_deref(), Some(bytes.as_slice()));
        for bad in ["", "../outside.rpf", "C:\\outside.rpf", "nested/file.rpf", "file.exe", ".hidden.rpf"] {
            assert!(state.provision_asset_snapshot(bad, bytes).is_err());
        }
        assert!(state.provision_asset_snapshot("oversize.rpf", &vec![0; 8 * 1024 * 1024 + 1]).is_err());
        narrow_at(&mut memory, 0x1000, "C:\\Sample.rpf");
        assert_eq!(get_file_attributes_typed(&state, &mut memory, 0, 0x1000, true), Ok(0x80));
        let wide: Vec<u8> = "sample.rpf\0".encode_utf16().flat_map(u16::to_le_bytes).collect();
        memory.write_bytes(0x1100, &wide).unwrap();
        assert_eq!(get_file_attributes_typed(&state, &mut memory, 0, 0x1100, false), Ok(0x80));
    }

    #[test]
    fn phoenix_xxx_fixture_data_snapshot() {
        let state = ServicesState::new(Arc::new(MockClock::new(0)));
        let mut memory = mapped_memory();
        let bytes = b"<Fixture><Value>42</Value></Fixture>";
        assert!(state.provision_fixture_data("Authored.xml", bytes).is_ok());
        assert_eq!(state.file_contents("C:\\AUTHORED.XML").as_deref(), Some(bytes.as_slice()));
        assert!(state.provision_fixture_data("authored.XML", b"overwrite").is_err());
        for bad in ["", "..\\outside.xml", "C:\\outside.xml", "a/b.xml", "a.dll", "a.exe"] {
            assert!(state.provision_fixture_data(bad, b"x").is_err());
        }
        assert!(state.provision_fixture_data("big.txt", &vec![0u8; 1024 * 1024 + 1]).is_err());
        narrow_at(&mut memory, 0x1000, "C:\\Authored.xml");
        assert_eq!(get_file_attributes_typed(&state, &mut memory, 0, 0x1000, true), Ok(0x80));
        let wide: Vec<u8> = "C:\\Authored.xml\0".encode_utf16().flat_map(u16::to_le_bytes).collect();
        memory.write_bytes(0x1100, &wide).unwrap();
        assert_eq!(get_file_attributes_typed(&state, &mut memory, 0, 0x1100, false), Ok(0x80));
        assert_eq!(state.file_contents("authored.xml").as_deref(), Some(bytes.as_slice()));
        let other = ServicesState::new(Arc::new(MockClock::new(0)));
        assert!(other.file_contents("authored.xml").is_none());
    }

    #[test]
    fn drive_root_has_directory_attributes_in_both_path_widths() {
        let state = ServicesState::new(Arc::new(MockClock::new(0)));
        let mut memory = mapped_memory();
        narrow_at(&mut memory, 0x1000, "C:\\");
        let wide: Vec<u8> = "C:\\\0".encode_utf16().flat_map(u16::to_le_bytes).collect();
        memory.write_bytes(0x1100, &wide).unwrap();
        assert_eq!(
            get_file_attributes_typed(&state, &mut memory, 0, 0x1000, true),
            Ok(0x10)
        );
        assert_eq!(
            get_file_attributes_typed(&state, &mut memory, 0, 0x1100, false),
            Ok(0x10)
        );
        memory.write_u16(0x1100, 0).unwrap();
        assert_eq!(
            get_file_attributes_typed(&state, &mut memory, 0, 0x1100, false),
            Ok(u32::MAX as u64)
        );
    }

    fn narrow_at(memory: &mut GuestMemory, address: u64, text: &str) {
        memory.write_bytes(address, text.as_bytes()).expect("write");
        memory
            .write_u8(address + text.len() as u64, 0)
            .expect("terminator");
    }

    fn mapped_memory() -> GuestMemory {
        let mut memory = GuestMemory::new();
        memory
            .map_region(0x1000, 0x1000, crate::memory::MemoryPermissions::READ_WRITE)
            .expect("map");
        memory
    }

    /// The write time moves with the clock on creation, writes and
    /// truncation, exactly as Windows moves it: creation and access stay at
    /// the birth, and a bare drive without a clock stamps the fixed epoch
    /// as before. The freshness lattice of `find -newer` and make's
    /// rebuild decisions reads exactly this.
    #[test]
    fn file_times_follow_the_drive_clock() {
        use std::sync::Arc;
        let clock = Arc::new(crate::services::MockClock::new(
            EPOCH_FILETIME3[0] + 10_000_000,
        ));
        let mut objects = ObjectState {
            clock: Some(Arc::clone(&clock) as Arc<dyn crate::services::Clock>),
            ..ObjectState::default()
        };
        let born = clock.now_filetime();
        assert!(objects.drive_create("timed.txt"));
        assert_eq!(objects.file_times["timed.txt"], [born; 3]);
        // A write later moves only the write time.
        clock.advance(10_000_000);
        let written = clock.now_filetime();
        assert_eq!(objects.drive_write("timed.txt", 0, b"abc"), Some(true));
        assert_eq!(objects.file_times["timed.txt"], [born, born, written]);
        // Truncation is a write: the write time moves again.
        clock.advance(10_000_000);
        let truncated = clock.now_filetime();
        assert!(objects.drive_truncate("timed.txt"));
        assert_eq!(objects.file_times["timed.txt"], [born, born, truncated]);
        // A bare drive stamps the fixed epoch exactly as before.
        let mut bare = ObjectState::default();
        assert!(bare.drive_create("plain.txt"));
        assert_eq!(bare.file_times["plain.txt"], EPOCH_FILETIME3);
        assert_eq!(bare.drive_write("plain.txt", 0, b"x"), Some(true));
        assert_eq!(bare.file_times["plain.txt"], EPOCH_FILETIME3);
    }

    /// Unicode names are the names NTFS holds: the narrow path arrives as
    /// the UTF-8 of the process code page, and the folding is the Unicode
    /// lowercase, so `fünf.txt` and `FÜNF.TXT` name the one file exactly as
    /// `plain.txt` and `PLAIN.TXT` do. Before the acceptance the CRT entry
    /// point rejected every non-ASCII name outright (#1510).
    #[test]
    fn unicode_names_fold_like_the_ascii_ones() {
        assert_eq!(
            ObjectState::drive_path("fünf.txt".as_bytes()),
            Some("fünf.txt".to_owned())
        );
        // The uppercase form folds onto the same key, accented letters
        // included - pure ASCII folding would leave the Ü untouched.
        assert_eq!(
            ObjectState::drive_path("FÜNF.TXT".as_bytes()),
            Some("fünf.txt".to_owned())
        );
        // ASCII folding is unchanged.
        assert_eq!(
            ObjectState::drive_path(b"PLAIN.TXT"),
            Some("plain.txt".to_owned())
        );
        let mut objects = ObjectState::default();
        assert!(objects.drive_create("fünf.txt"));
        objects.drive_write("fünf.txt", 0, "données".as_bytes());
        assert_eq!(
            objects.drive_file_bytes("fünf.txt").as_deref(),
            Some("données".as_bytes())
        );
    }

    /// Hard links share the one file under several names, exactly as the
    /// directory entries of Windows do: content written through either name
    /// reads back through both, deleting one name keeps the file alive
    /// through the other - with the first surviving alias taking over the
    /// canonical entry when the canonical name goes - and renaming a link
    /// moves only that name.
    #[test]
    fn hard_links_share_one_file_under_several_names() {
        let mut objects = ObjectState::default();
        objects.directories.insert("d".to_owned());
        assert!(objects.drive_create("d\\orig"));
        objects.drive_write("d\\orig", 0, b"one");

        // The link is a second name of the same file, not a copy.
        assert!(objects.drive_hardlink("d\\orig", "d\\alias"));
        assert_eq!(
            objects.drive_file_bytes("d\\alias").as_deref(),
            Some(b"one".as_slice())
        );
        // A write through either name is visible through both.
        objects.drive_write("d\\alias", 3, b"two");
        assert_eq!(
            objects.drive_file_bytes("d\\orig").as_deref(),
            Some(b"onetwo".as_slice())
        );
        objects.drive_write("d\\orig", 6, b"three");
        assert_eq!(
            objects.drive_file_bytes("d\\alias").as_deref(),
            Some(b"onetwothree".as_slice())
        );

        // Linking a link links the file rather than chaining.
        assert!(objects.drive_hardlink("d\\alias", "d\\second"));
        assert_eq!(
            objects.hardlinks.get("d\\second").map(String::as_str),
            Some("d\\orig")
        );

        // Deleting an alias only drops that name.
        assert!(objects.drive_remove("d\\second"));
        assert_eq!(
            objects.drive_file_bytes("d\\orig").as_deref(),
            Some(b"onetwothree".as_slice())
        );

        // Deleting the canonical name promotes a surviving alias, and the
        // file lives on under it.
        assert!(objects.drive_remove("d\\orig"));
        assert_eq!(objects.drive_file_len("d\\orig"), None);
        assert_eq!(
            objects.drive_file_bytes("d\\alias").as_deref(),
            Some(b"onetwothree".as_slice())
        );
        assert!(!objects.hardlinks.contains_key("d\\alias"));

        // A further write through the survivor keeps the file growing.
        objects.drive_write("d\\alias", 11, b"!");
        assert_eq!(
            objects.drive_file_bytes("d\\alias").as_deref(),
            Some(b"onetwothree!".as_slice())
        );
        // The last name dying ends the file.
        assert!(objects.drive_remove("d\\alias"));
        assert_eq!(objects.drive_file_len("d\\alias"), None);
    }

    /// Hard link naming rules: the target must be a file, the link name
    /// must be free, and chmod through either name marks the one file.
    #[test]
    fn hard_link_names_follow_the_one_file_rules() {
        let mut objects = ObjectState::default();
        objects.directories.insert("d".to_owned());
        assert!(objects.drive_create("d\\orig"));
        // A missing target cannot be linked, nor can a directory.
        assert!(!objects.drive_hardlink("d\\missing", "d\\link"));
        assert!(objects.drive_mkdir("d\\sub").is_ok());
        assert!(!objects.drive_hardlink("d\\sub", "d\\link"));
        // A taken name cannot become a link.
        assert!(objects.drive_create("d\\taken"));
        assert!(!objects.drive_hardlink("d\\orig", "d\\taken"));
        assert!(objects.drive_hardlink("d\\orig", "d\\alias"));
        // The alias name is taken now: nothing else may claim it.
        assert!(!objects.drive_hardlink("d\\taken", "d\\alias"));
        // chmod through the alias marks the one file behind both names.
        assert!(objects.drive_chmod("d\\alias", true));
        assert!(objects.drive_is_readonly("d\\orig"));
        assert_eq!(objects.drive_write("d\\orig", 0, b"x"), Some(false));
        assert_eq!(objects.drive_write("d\\alias", 0, b"x"), Some(false));
        // A read-only file keeps its names, exactly as Windows refuses the
        // deletion of the file rather than of one directory entry.
        assert!(!objects.drive_remove("d\\orig"));
        assert!(!objects.drive_remove("d\\alias"));
        assert!(objects.drive_chmod("d\\orig", false));
        assert!(!objects.drive_is_readonly("d\\alias"));
    }

    /// Symlinks resolve relatively to their own parent directory, anchor
    /// absolute targets at the volume root, and answer their missing target
    /// when dangling - while removal, renaming and cycles keep the shapes
    /// Windows reparse points keep.
    #[test]
    fn symlinks_resolve_survive_and_terminate() {
        let mut objects = ObjectState::default();
        objects.directories.insert("dir".to_owned());
        assert!(objects.drive_create("dir\\real.txt"));
        objects.drive_write("dir\\real.txt", 0, b"content");
        // A link beside its target resolves relatively to its own parent.
        assert!(objects.drive_symlink("real.txt", "dir\\link.txt"));
        assert_eq!(
            objects.drive_follow("dir\\link.txt", true).as_deref(),
            Some("dir\\real.txt")
        );
        // An absolute target anchors at the volume root.
        assert!(objects.drive_symlink("\\dir\\real.txt", "dir\\abs.txt"));
        assert_eq!(
            objects.drive_follow("dir\\abs.txt", true).as_deref(),
            Some("dir\\real.txt")
        );
        // A dangling link still answers its missing target.
        assert!(objects.drive_symlink("missing.txt", "dir\\dang.txt"));
        assert_eq!(
            objects.drive_follow("dir\\dang.txt", true).as_deref(),
            Some("dir\\missing.txt")
        );
        // Removing the link itself leaves the target untouched.
        assert!(objects.drive_remove("dir\\link.txt"));
        assert!(objects.files.contains_key("dir\\real.txt"));
        assert!(objects.symlinks.contains_key("dir\\dang.txt"));
        // Cycles terminate at the reparse limit rather than looping.
        assert!(objects.drive_symlink("b.txt", "dir\\a.txt"));
        assert!(objects.drive_symlink("a.txt", "dir\\b.txt"));
        assert_eq!(objects.drive_follow("dir\\a.txt", true), None);
        // Renaming the link carries its target text with the name.
        assert!(objects.drive_symlink("\\dir\\real.txt", "dir\\mv.txt"));
        objects.drive_rename("dir\\mv.txt", "dir\\moved.txt");
        assert_eq!(
            objects.symlinks.get("dir\\moved.txt").map(String::as_str),
            Some("\\dir\\real.txt")
        );
        // Dot segments inside the link text resolve lexically.
        assert!(objects.drive_symlink("sub\\..\\real.txt", "dir\\dots.txt"));
        assert_eq!(
            objects.drive_follow("dir\\dots.txt", true).as_deref(),
            Some("dir\\real.txt")
        );
        // A `..` climbing out of the link's parent resolves after the
        // join: the target text alone cannot express the climb.
        objects.directories.insert("dir\\sub".to_owned());
        assert!(objects.drive_symlink("..\\real.txt", "dir\\sub\\up.txt"));
        assert_eq!(
            objects.drive_follow("dir\\sub\\up.txt", true).as_deref(),
            Some("dir\\real.txt")
        );
    }

    /// Renaming a hard link moves only that name; renaming the canonical
    /// name carries the aliases along to the file's new home.
    #[test]
    fn hard_link_renames_move_names_not_files() {
        let mut objects = ObjectState::default();
        objects.directories.insert("d".to_owned());
        assert!(objects.drive_create("d\\orig"));
        objects.drive_write("d\\orig", 0, b"data");
        assert!(objects.drive_hardlink("d\\orig", "d\\alias"));
        // Moving the alias leaves the canonical name and content alone.
        objects.drive_rename("d\\alias", "d\\renamed");
        assert_eq!(
            objects.drive_file_bytes("d\\orig").as_deref(),
            Some(b"data".as_slice())
        );
        assert_eq!(
            objects.drive_file_bytes("d\\renamed").as_deref(),
            Some(b"data".as_slice())
        );
        assert_eq!(objects.drive_file_len("d\\alias"), None);
        // Moving the canonical name carries the alias along.
        objects.drive_rename("d\\orig", "d\\moved");
        assert_eq!(
            objects.drive_file_bytes("d\\renamed").as_deref(),
            Some(b"data".as_slice())
        );
        assert_eq!(
            objects.hardlinks.get("d\\renamed").map(String::as_str),
            Some("d\\moved")
        );
    }

    /// A drive-rooted path keeps its anchor through the kernel32 path
    /// readers exactly as it does on Windows: `c:\f` is absolute, so it
    /// reads as the rooted `\f` rather than the relative `f` - which would
    /// resolve against the working directory and stop resolving the moment
    /// the process leaves its start directory. busybox-w32 stats its own
    /// executable through this very path before every spawn, and the spawn
    /// broke after `cd` because the absolute answer of GetModuleFileName
    /// lost its anchor here (#1342).
    #[test]
    fn drive_rooted_paths_keep_their_anchor_through_the_readers() {
        let mut memory = mapped_memory();
        narrow_at(&mut memory, 0x1000, "c:\\d\\f");
        assert_eq!(
            read_guest_path_a(&memory, 0x1000).expect("read"),
            Some("\\d\\f".to_owned())
        );
        narrow_at(&mut memory, 0x1100, "C:/d/f");
        assert_eq!(
            read_guest_path_a(&memory, 0x1100).expect("read"),
            Some("\\d\\f".to_owned())
        );
        // A relative name keeps no anchor, so the working directory still
        // reaches it.
        narrow_at(&mut memory, 0x1200, "d\\f");
        assert_eq!(
            read_guest_path_a(&memory, 0x1200).expect("read"),
            Some("d\\f".to_owned())
        );
        // An already-rooted name is unchanged, as is a drive-relative one.
        narrow_at(&mut memory, 0x1300, "\\d\\f");
        assert_eq!(
            read_guest_path_a(&memory, 0x1300).expect("read"),
            Some("\\d\\f".to_owned())
        );
        // The wide reader canonicalises the same way.
        let wide: Vec<u16> = "c:\\d\\f".encode_utf16().collect();
        for (index, unit) in wide.iter().enumerate() {
            memory
                .write_u16(0x1400 + index as u64 * 2, *unit)
                .expect("write");
        }
        memory
            .write_u16(0x1400 + wide.len() as u64 * 2, 0)
            .expect("terminator");
        assert_eq!(
            read_guest_path(&memory, 0x1400).expect("read"),
            Some("\\d\\f".to_owned())
        );
    }

    /// The trailing separator of the Windows path grammar: `dir/` names
    /// `dir`, as the shell's mkdir -p idiom depends on when it creates
    /// parents through the slashed form (#1270).
    #[test]
    fn drive_path_collapses_trailing_separators_to_the_directory_key() {
        assert_eq!(
            ObjectState::drive_path(b"u/").as_deref(),
            ObjectState::drive_path(b"u").as_deref()
        );
        assert_eq!(
            ObjectState::drive_path(b"a/b/").as_deref(),
            ObjectState::drive_path(b"a\\b").as_deref()
        );
        // A bare separator resolves to the root rather than vanishing into
        // an invalid key.
        assert_eq!(ObjectState::drive_path(b"/").as_deref(), Some(""));
    }

    /// mkdir of an existing directory is EEXIST, as the CRT contract busybox
    /// keys its -p continuation on (#1270).
    #[test]
    fn drive_mkdir_of_an_existing_directory_is_eexist() {
        let mut drive = ObjectState::default();
        drive.drive_mkdir("u").expect("first mkdir");
        assert_eq!(drive.drive_mkdir("u"), Err(super::super::crt_files::EEXIST));
    }
}

pub(super) fn register_phoenix_search(registry:&mut crate::imports::ImportRegistry,state:&std::sync::Arc<ServicesState>){
    use crate::imports::ServiceStatus;
    let st=std::sync::Arc::clone(state);
    registry.register_with_status("api-ms-win-core-processenvironment-l1-1-0.dll","SearchPathW",ServiceStatus::Partial,move |a,c,m|{
        let buffer=a.get(4,m).map_err(ExitReason::MemoryFault)?;
        let part=a.get(5,m).map_err(ExitReason::MemoryFault)?;
        let Some(mut name)=read_guest_path(m,a.rdx).map_err(ExitReason::MemoryFault)? else{return st.fail(c.gs_base,87,0);};
        if !name.rsplit('\\').next().unwrap_or("").contains('.') && a.r8!=0 {
            let Some(ext)=read_guest_path(m,a.r8).map_err(ExitReason::MemoryFault)? else{return st.fail(c.gs_base,87,0);};
            if !ext.starts_with('.')||ext.contains('\\'){return st.fail(c.gs_base,87,0);}
            name.push_str(&ext);
        }
        let candidates=if name.contains('\\')||name.contains(':'){vec![name]}else{
            if a.rcx==0 {return Err(ExitReason::IllegalInstruction(0xfe));}
            let Some(dirs)=read_guest_path(m,a.rcx).map_err(ExitReason::MemoryFault)? else{return st.fail(c.gs_base,87,0);};
            dirs.split(';').map(|d|if d.is_empty(){name.clone()}else{format!("{}\\{}",d.trim_end_matches('\\'),name)}).collect()
        };
        let mut found=None;
        for p in candidates {
            if let Some(key)=resolve_bare_path(&st,&p){
                let objects=st.objects.lock().expect("guest object state");
                if let Some(resolved)=objects.drive_follow(&key,true){
                    if matches!(objects.drive_entry(&resolved),DriveEntry::File){found=Some(key);break;}
                }
            }
        }
        let Some(key)=found else{return st.fail(c.gs_base,2,0);};
        let path=format!("c:\\{key}");
        let units:Vec<u16>=path.encode_utf16().collect();
        let size=units.len() as u64;
        if a.r9<=size {return Ok(size+1);}
        if buffer==0{return st.fail(c.gs_base,87,0);}
        let mut bytes=Vec::with_capacity((units.len()+1)*2);
        for v in units.iter().copied().chain([0]){bytes.extend(v.to_le_bytes());}
        m.validate_access(buffer,bytes.len(),"write").map_err(ExitReason::MemoryFault)?;
        if part!=0{m.validate_access(part,8,"write").map_err(ExitReason::MemoryFault)?;}
        m.write_bytes(buffer,&bytes).map_err(ExitReason::MemoryFault)?;
        if part!=0{
            let index=units.iter().rposition(|u|*u==92).map_or(0,|i|i+1);
            m.write_u64(part,buffer+2*index as u64).map_err(ExitReason::MemoryFault)?;
        }
        Ok(size)
    });
}


#[cfg(test)]
mod phoenix_cviii_tests {
    use super::*;
    use crate::services::MockClock;
    use crate::memory::MemoryPermissions;

    #[test]
    fn cviii_aligned_reads_and_rejections() {
        let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
        let mut mem = GuestMemory::new();
        mem.map_region(0x1000, 0x4000, MemoryPermissions::READ_WRITE).unwrap();
        let bytes: Vec<u8> = (0..8880).map(|i| (i % 251) as u8).collect();
        state.provision_fixture_data("authored.txt", &bytes).unwrap();
        let name: Vec<u8> = "C:\\authored.txt\0".encode_utf16().flat_map(u16::to_le_bytes).collect();
        mem.write_bytes(0x1000, &name).unwrap();
        let ordinary = create_file_typed(&state, 0, &mut mem, 0x1000, READ, 1, 0, 3, 0, 0, false).unwrap();
        assert_ne!(ordinary, INVALID_HANDLE);
        let h = create_file_typed(&state, 0, &mut mem, 0x1000, READ, 1, 0, 3, CVIII_NO_BUFFERING, 0, false).unwrap();
        assert_ne!(h, INVALID_HANDLE);
        assert_ne!(h, ordinary);
        assert_eq!(read_write_file_typed(&state, 0, &mut mem, h, 0x2001, 4096, 0x1100, 0, false), Ok(0));
        assert_eq!(state.last_error(0), ERROR_INVALID_PARAMETER);
        assert_eq!(read_write_file_typed(&state, 0, &mut mem, h, 0x2000, 4095, 0x1100, 0, false), Ok(0));
        assert_eq!(set_file_pointer_ex_typed(&state, &mut mem, 0, h, 1, 0, 0), Ok(0));
        assert_eq!(read_write_file_typed(&state, 0, &mut mem, h, 0x2000, 4096, 0x1100, 0, false), Ok(1));
        assert_eq!(mem.read_u32(0x1100).unwrap(), 4096);
        let mut actual = vec![0; 4096];
        mem.read_bytes(0x2000, &mut actual).unwrap();
        assert_eq!(&actual[..], &bytes[..4096]);
        assert_eq!(set_file_pointer_ex_typed(&state, &mut mem, 0, h, 8192, 0, 0), Ok(1));
        assert_eq!(read_write_file_typed(&state, 0, &mut mem, h, 0x2000, 4096, 0x1100, 0, false), Ok(1));
        assert_eq!(mem.read_u32(0x1100).unwrap(), 688);
        assert_eq!(create_file_typed(&state, 0, &mut mem, 0x1000, WRITE, 1, 0, 3, CVIII_NO_BUFFERING, 0, false), Ok(INVALID_HANDLE));
        assert_eq!(read_write_file_typed(&state, 0, &mut mem, ordinary, 0x2001, 7, 0x1100, 0, false), Ok(1));
        assert_eq!(mem.read_u32(0x1100).unwrap(), 7);
    }
}


#[cfg(test)]
mod phoenix_cxi_tests {
    use super::*;
    use crate::services::MockClock;
    use crate::memory::MemoryPermissions;

    #[test]
    fn cxi_synchronous_offset_reads_and_eof() {
        let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
        let mut mem = GuestMemory::new();
        mem.map_region(0x1000, 0x4000, MemoryPermissions::READ_WRITE).unwrap();
        let bytes: Vec<u8> = (0..8880).map(|i| (i % 251) as u8).collect();
        state.provision_fixture_data("authored.txt", &bytes).unwrap();
        let name: Vec<u8> = "C:\\authored.txt\0".encode_utf16().flat_map(u16::to_le_bytes).collect();
        mem.write_bytes(0x1000, &name).unwrap();
        let h = create_file_typed(&state, 0, &mut mem, 0x1000, READ, 1, 0, 3, CVIII_NO_BUFFERING, 0, false).unwrap();
        assert_ne!(h, INVALID_HANDLE);
        let ov = 0x1200;
        mem.write_bytes(ov, &[0;32]).unwrap();
        mem.write_u64(ov + 16, 4096).unwrap();
        assert_eq!(read_write_file_typed(&state, 0, &mut mem, h, 0x2000, 4096, 0x1100, ov, false), Ok(1));
        assert_eq!(mem.read_u32(0x1100).unwrap(), 4096);
        assert_eq!(mem.read_u64(ov+8).unwrap(), 4096);
        assert_eq!(mem.read_u64(ov+16).unwrap(), 8192);
        let mut actual = vec![0;4096];
        mem.read_bytes(0x2000, &mut actual).unwrap();
        assert_eq!(&actual[..], &bytes[4096..8192]);
        assert_eq!(read_write_file_typed(&state, 0, &mut mem, h, 0x2000, 4096, 0x1100, ov, false), Ok(1));
        assert_eq!(mem.read_u32(0x1100).unwrap(), 688);
        assert_eq!(mem.read_u64(ov+16).unwrap(), 8880);
        mem.write_u64(ov+16, 12288).unwrap();
        assert_eq!(read_write_file_typed(&state, 0, &mut mem, h, 0x2000, 4096, 0x1100, ov, false), Ok(0));
        assert_eq!(state.last_error(0), 38);
        assert_eq!(mem.read_u32(0x1100).unwrap(), 0);
        mem.write_u64(ov+16, 1).unwrap();
        assert_eq!(read_write_file_typed(&state, 0, &mut mem, h, 0x2000, 4096, 0x1100, ov, false), Ok(0));
        assert_eq!(state.last_error(0), ERROR_INVALID_PARAMETER);
        // Eventful operations remain outside the immediate contract.
        mem.write_u64(ov+16, 0).unwrap();
        mem.write_u64(ov+24, 1).unwrap();
        assert_eq!(read_write_file_typed(&state, 0, &mut mem, h, 0x2000, 4096, 0x1100, ov, false), Ok(0));
        assert_eq!(state.last_error(0), ERROR_NOT_SUPPORTED);
    }
}


#[cfg(test)]
mod phoenix_cxiii_tests {
    use super::*;
    use crate::services::MockClock;
    use crate::memory::MemoryPermissions;
    use std::io::{Seek, SeekFrom, Write};

    #[test]
    fn cxiii_sparse_host_archive_reads_above_4gib() {
        let path = std::env::temp_dir().join(format!("xenora-cxiii-{}-{}.rpf", std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()));
        struct Cleanup(std::path::PathBuf);
        impl Drop for Cleanup { fn drop(&mut self) { let _ = std::fs::remove_file(&self.0); } }
        let mut host = std::fs::OpenOptions::new().write(true).create_new(true).open(&path).unwrap();
        let _cleanup = Cleanup(path.clone());
        let offset = 0x1_0000_0000u64;
        host.write_all(&[0x5a;4096]).unwrap();
        host.seek(SeekFrom::Start(offset)).unwrap();
        host.write_all(&[0xa7;4096]).unwrap();
        host.write_all(&[0x36;37]).unwrap();
        drop(host);
        let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
        state.provision_asset_stream("Large.rpf", std::fs::File::open(&path).unwrap()).unwrap();
        assert!(state.provision_asset_stream("LARGE.RPF", std::fs::File::open(&path).unwrap()).is_err());
        assert!(state.provision_asset_stream("../bad.rpf", std::fs::File::open(&path).unwrap()).is_err());
        {
            let mut objects = state.objects.lock().unwrap();
            assert_eq!(objects.drive_file_len("large.rpf"), Some(offset+4096+37));
            assert_eq!(objects.drive_used_bytes(), 0);
            assert!(objects.drive_file_arc("large.rpf").is_none());
            assert!(!objects.drive_chmod("large.rpf", false));
            assert_eq!(objects.drive_write("large.rpf", 0, b"bad"), Some(false));
            assert!(!objects.drive_remove("large.rpf"));
            assert!(!objects.drive_truncate("large.rpf"));
        }
        let mut mem=GuestMemory::new();
        mem.map_region(0x1000,0x4000,MemoryPermissions::READ_WRITE).unwrap();
        let name: Vec<u8> = "C:\\large.rpf\0".encode_utf16().flat_map(u16::to_le_bytes).collect();
        mem.write_bytes(0x1000,&name).unwrap();
        assert_eq!(create_file_typed(&state,0,&mut mem,0x1000,WRITE,1,0,3,0,0,false),Ok(INVALID_HANDLE));
        let h=create_file_typed(&state,0,&mut mem,0x1000,READ,1,0,3,CVIII_NO_BUFFERING,0,false).unwrap();
        assert_ne!(h,INVALID_HANDLE);
        assert_eq!(read_write_file_typed(&state,0,&mut mem,h,0x2000,4096,0x1100,0,false),Ok(1));
        assert_eq!(mem.read_u8(0x2000).unwrap(),0x5a);
        let ov=0x1200;
        mem.write_bytes(ov,&[0;32]).unwrap();
        mem.write_u64(ov+16,offset).unwrap();
        assert_eq!(read_write_file_typed(&state,0,&mut mem,h,0x2000,4096,0x1100,ov,false),Ok(1));
        assert_eq!(mem.read_u32(0x1100).unwrap(),4096);
        assert_eq!(mem.read_u8(0x2000).unwrap(),0xa7);
        assert_eq!(mem.read_u8(0x2fff).unwrap(),0xa7);
        assert_eq!(mem.read_u64(ov+16).unwrap(),offset+4096);
        assert_eq!(read_write_file_typed(&state,0,&mut mem,h,0x2000,4096,0x1100,ov,false),Ok(1));
        assert_eq!(mem.read_u32(0x1100).unwrap(),37);
        assert_eq!(mem.read_u8(0x2000).unwrap(),0x36);
        assert_eq!(std::fs::metadata(&path).unwrap().len(),offset+4096+37);
        // A host read failure is never reported as a zero-filled success.
        std::fs::OpenOptions::new().write(true).open(&path).unwrap().set_len(0).unwrap();
        mem.write_u64(ov+16,offset).unwrap();
        mem.write_u8(0x2000,0x99).unwrap();
        assert_eq!(read_write_file_typed(&state,0,&mut mem,h,0x2000,4096,0x1100,ov,false),Ok(0));
        assert_eq!(state.last_error(0),30);
        assert_eq!(mem.read_u32(0x1100).unwrap(),0);
        assert_eq!(mem.read_u8(0x2000).unwrap(),0x99);
    }
}
