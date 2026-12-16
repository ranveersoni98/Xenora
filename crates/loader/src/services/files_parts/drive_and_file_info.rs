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
    // Opt-in host-backed persistence: a flush publishes the file's
    // current synthetic content below `XENORA_GUEST_DRIVE_ROOT` when the
    // path is inside the persisted subtree. Best-effort, like the
    // write-through hooks: the flush still reports success.
    let path = file.path.clone();
    persist_guest_file_from_env_traced(&objects, &path);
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
    let mut objects = state.objects.lock().expect("guest object state");
    // A probe must see a file a previous run persisted even when no
    // open preceded it.
    seed_persisted_guest_subtree_from_env(&mut objects, &path);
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
    let mut objects = state.objects.lock().expect("guest object state");
    seed_persisted_guest_subtree_from_env(&mut objects, &path);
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
