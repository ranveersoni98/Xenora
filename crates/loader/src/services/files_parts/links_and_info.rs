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
