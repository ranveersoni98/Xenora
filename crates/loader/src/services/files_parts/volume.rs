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
    objects.insert_handle(
        handle,
        GuestObject::Search(Search {
            entries,
            next: 1,
            directory: String::new(),
        }),
    );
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
