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
    // The resolved directory the enumeration walks, so a find-next
    // can re-seed the persisted subtree it enumerates (idempotent;
    // entries already snapshotted are unchanged).
    directory: String,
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
    let folded_raw = path.replace('/', "\\");
    // A device scheme (`platform:`, `xg:`) anchors at the volume root
    // here too, so `platform:/shaders/v2/*` enumerates the admitted
    // `shaders\v2`
    // directory instead of failing name validation on the colon. The
    // readers already map the scheme; this keeps any direct caller
    // honest as well.
    let folded_owned;
    let folded: &str = if scheme_rest(&folded_raw).is_some() {
        folded_owned = scheme_rooted(&folded_raw);
        &folded_owned
    } else {
        &folded_raw
    };
    let (root, pattern) = match folded.rsplit_once('\\') {
        Some((root, pattern)) => (root, pattern),
        None => ("", folded),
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
    // Enumerating a persisted directory must list what a previous
    // run left on the host, not only what this run created.
    seed_persisted_guest_subtree_from_env(&mut objects, &directory);
    if !directory.is_empty() && !objects.directories.contains(directory.as_str()) {
        return Err(PATH_NOT_FOUND);
    }
    // Reuse the drive's ordered indexes. All descendants share one contiguous
    // prefix; the parent check below excludes deeper levels. Root spans all keys.
    let prefix = if directory.is_empty() {
        String::new()
    } else {
        format!("{directory}\\")
    };
    let range = (std::ops::Bound::Included(prefix.as_str()), std::ops::Bound::Unbounded);
    let candidates = objects
        .directories
        .range::<str, _>(range)
        .take_while(|path| path.starts_with(&prefix))
        .map(|path| (path, 0x10, None))
        .chain(
            objects
                .files
                .range::<str, _>(range)
                .take_while(|(path, _)| path.starts_with(&prefix))
                .map(|(path, data)| (path, 0x80, Some(data))),
        )
        .chain(objects.hardlinks.range::<str, _>(range)
            .take_while(|(path, _)| path.starts_with(&prefix))
            .map(|(alias, canonical)| (alias, 0x80, objects.files.get(canonical))))
        .chain(objects.symlinks.range::<str, _>(range)
            .take_while(|(path, _)| path.starts_with(&prefix))
            .map(|(link, _)| (link, 0x80 | 0x400, None)));
    let mut entries = Vec::new();
    for (path, attributes, data) in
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
            let size = data.map_or(0, |file| file.lock().expect("synthetic file").len());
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
    objects.insert_handle(
        handle,
        GuestObject::Search(Search {
            entries,
            next: 1,
            directory,
        }),
    );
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
    // A device scheme (`platform:`, `xg:`) expands against the volume
    // root, never the working directory, exactly as the readers map it.
    let scheme_owned;
    let name = if scheme_rest(name).is_some() {
        scheme_owned = scheme_rooted(name);
        scheme_owned.as_str()
    } else {
        name
    };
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
