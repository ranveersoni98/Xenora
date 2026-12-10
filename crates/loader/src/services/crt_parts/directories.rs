// The CRT directory surface. The process working directory is a path in
// the virtual filesystem: it starts at the volume root, `_chdir` validates
// against the directory set, `_fullpath` resolves lexically without an
// existence check - exactly the split the CRT documents. All paths resolve
// case-insensitively on the single machine drive, matching how the file
// surface stores them.
pub(crate) fn resolve_directory(cwd: &str, input: &str) -> String {
    let mut path = input.trim().to_lowercase().replace('/', "\\");
    if path.len() >= 2 && path.as_bytes()[1] == b':' {
        path = path.split_off(2);
    }
    let absolute = path.starts_with('\\');
    let mut segments: Vec<String> = if absolute {
        Vec::new()
    } else {
        cwd.split('\\')
            .filter(|part| !part.is_empty())
            .map(str::to_owned)
            .collect()
    };
    for part in path.split('\\') {
        match part {
            "" | "." => {}
            ".." => {
                segments.pop();
            }
            other => segments.push(other.to_owned()),
        }
    }
    segments.join("\\")
}

fn windows_form(vfs_path: &str) -> String {
    // The drive is case-folded and the merged `_fullpath` evidence answers
    // the lowercase form, so the working directory displays the same way.
    if vfs_path.is_empty() {
        "c:\\".to_owned()
    } else {
        format!("c:\\{vfs_path}")
    }
}

const ENOENT: u32 = 2;

fn read_crt_string(memory: &GuestMemory, address: u64, limit: u64) -> Result<String, MemoryError> {
    let mut bytes = Vec::new();
    for index in 0..limit {
        let slot = address.checked_add(index).ok_or(MemoryError::Overflow)?;
        let byte = memory.read_u8(slot)?;
        if byte == 0 {
            break;
        }
        bytes.push(byte);
    }
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

// ---- typed directory and console services, one per catalog handler ----

/// _getcwd answers the working directory in the caller's buffer, or in a
/// fresh heap allocation for a null buffer exactly as documented.
pub(super) fn crt_getcwd(
    state: &ServicesState,
    memory: &mut GuestMemory,
    teb: u64,
    buffer: u64,
    size: u64,
) -> Result<u64, ExitReason> {
    let form = windows_form(&state.crt_streams().working_directory());
    let needed = form.len() as u64 + 1;
    // A null buffer allocates exactly what the answer needs, the
    // allocation contract of mingw-w64 `_getcwd` - and what busybox-w32's
    // ash leans on through `getcwd(NULL, 0)` when it tracks PWD.
    let buffer = if buffer == 0 {
        match memory.map_heap_allocation(crate::memory::PROCESS_HEAP, needed as usize) {
            Ok(address) if address != 0 => address,
            _ => {
                set_errno(memory, teb, ENOMEM)?;
                return Ok(0);
            }
        }
    } else {
        if size < needed {
            set_errno(memory, teb, ERANGE)?;
            return Ok(0);
        }
        buffer
    };
    memory
        .write_bytes(buffer, form.as_bytes())
        .map_err(ExitReason::MemoryFault)?;
    memory
        .write_u8(buffer + form.len() as u64, 0)
        .map_err(ExitReason::MemoryFault)?;
    Ok(buffer)
}

/// _chdir resolves and validates the directory against the synthetic drive,
/// answering -1 with errno ENOENT for a missing one exactly as documented.
pub(super) fn crt_chdir(
    state: &ServicesState,
    memory: &mut GuestMemory,
    teb: u64,
    path: u64,
) -> Result<u64, ExitReason> {
    let input = read_crt_string(memory, path, 260).map_err(ExitReason::MemoryFault)?;
    let resolved = {
        let streams = state.crt_streams();
        resolve_directory(&streams.working_directory(), &input)
    };
    let exists = resolved.is_empty() || {
        let objects = state.objects.lock().expect("guest object state");
        objects.directories.contains(&resolved)
    };
    if !exists {
        set_errno(memory, teb, ENOENT)?;
        return Ok(u64::from(u32::MAX));
    }
    state.crt_streams().set_working_directory(resolved);
    Ok(0)
}

/// The console key input stops the guest honestly: the machine's console
/// input buffer is empty, so a read would block the one executor forever.
pub(super) fn crt_console_key() -> Result<u64, ExitReason> {
    Err(ExitReason::IllegalInstruction(0xFE))
}

pub(super) fn register_directories(registry: &mut ImportRegistry, state: &Arc<ServicesState>) {
    let _ = state;
    // `_fullpath` is served handwritten from `files.rs`; its legacy alias
    // stays with it.
    registry.alias(MSVCRT, UCRT, "_fullpath");
}
