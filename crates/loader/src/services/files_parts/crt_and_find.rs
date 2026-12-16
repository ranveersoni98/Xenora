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
        let directory = match objects.handles.get(&handle) {
            Some(GuestObject::Search(search)) => Some(search.directory.clone()),
            _ => None,
        };
        if let Some(directory) = directory.as_deref() {
            seed_persisted_guest_subtree_from_env(&mut objects, directory);
        }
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
    let directory = match objects.handles.get(&handle) {
        Some(GuestObject::Search(search)) => Some(search.directory.clone()),
        _ => None,
    };
    if let Some(directory) = directory.as_deref() {
        seed_persisted_guest_subtree_from_env(&mut objects, directory);
    }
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
