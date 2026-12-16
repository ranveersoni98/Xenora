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
    seed_persisted_guest_subtree_from_env(&mut objects, &source);
    match move_file(
        &mut objects,
        &source,
        &target,
        flags & REPLACE_EXISTING != 0,
    ) {
        Ok(()) => {
            // Mirror the rename to the host: the destination lands
            // under its final name and the source host image goes.
            persist_guest_file_from_env_traced(&objects, &target);
            unlink_persisted_host_file_from_env(&source);
            Ok(1)
        }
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
    seed_persisted_guest_subtree_from_env(&mut objects, &source);
    match move_file(&mut objects, &source, &target, false) {
        Ok(()) => {
            persist_guest_file_from_env_traced(&objects, &target);
            unlink_persisted_host_file_from_env(&source);
            Ok(1)
        }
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
    seed_persisted_guest_subtree_from_env(&mut objects, &path);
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
    unlink_persisted_host_file_from_env(&path);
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
    seed_persisted_guest_subtree_from_env(&mut objects, &path);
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
    unlink_persisted_host_file_from_env(&path);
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
    // i128 throughout: the current position and length are u64 values
    // that are exact in i128 but wrap to negative in i64 once a seek
    // has landed past i64::MAX (reachable through the Ex form's
    // FILE_BEGIN distance), which previously turned a relative seek
    // from such a position into a spurious negative-seek refusal.
    let distance = i128::from((high_in as i64) << 32 | (low as i64 & 0xFFFF_FFFF));
    let position = i128::from(file.position.load(Ordering::Relaxed));
    let length = i128::from(
        objects
            .files
            .get(&file.path)
            .map(|data| data.lock().expect("synthetic file").len())
            .unwrap_or(0),
    );
    let base = match method as u32 {
        0 => 0,
        1 => position,
        2 => length,
        _ => return state.fail(teb, ERROR_INVALID_PARAMETER, u32::MAX as u64),
    };
    let Some(new_position) = base.checked_add(distance) else {
        return state.fail(teb, NEGATIVE_SEEK, u32::MAX as u64);
    };
    let Ok(new_position_u64) = u64::try_from(new_position) else {
        return state.fail(teb, NEGATIVE_SEEK, u32::MAX as u64);
    };
    if file.no_buffering && new_position_u64 % CVIII_SECTOR != 0 {
        return state.fail(teb, ERROR_INVALID_PARAMETER, u32::MAX as u64);
    }
    file.position.store(new_position_u64, Ordering::Relaxed);
    if high_ptr != 0 {
        let _ = memory.write_u32(high_ptr, (new_position_u64 >> 32) as u32);
    }
    trace_bink_file_seek(&file.path, handle, new_position_u64);
    Ok(new_position_u64 & 0xFFFF_FFFF)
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
    let persisted_path = file.path.clone();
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
    // The truncation is the new host image too, not only the next
    // write or flush.
    persist_guest_file_from_env_traced(&objects, &persisted_path);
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
    trace_bink_file_seek(&file.path, handle, position);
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
