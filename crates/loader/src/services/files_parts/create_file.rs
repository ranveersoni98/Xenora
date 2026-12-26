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
    // Movie opens trace at entry, before every gate below, so a movie
    // attempt refused by the access/flags/share gates still prints the
    // exact combination that was refused (see `trace_bink_file_open`).
    trace_bink_file_open(state, memory, path_ptr, narrow, access, share, disposition, flags);
    // ttdb attempt trace: the raw guest path before any gate, so a refused
    // open still names the exact access/share/disposition/flags.
    let ttdb_raw = {
        let read = if narrow {
            read_guest_path_a
        } else {
            read_guest_path
        };
        read(memory, path_ptr).ok().flatten()
    };
    if let Some(raw) = ttdb_raw.as_deref() {
        trace_ttdb_open(
            raw,
            "attempt",
            &format!(
                "access={access:#010x} share={share} disposition={disposition} flags={flags:#010x} narrow={narrow}"
            ),
        );
    }
    // SYNCHRONIZE (0x0010_0000, the wait right the event services use)
    // carries no enforceable meaning on a file object here - files are
    // not waitable objects in this model - so it is stripped instead of
    // refusing the whole open; the READ/WRITE rights it rides beside
    // are unchanged, and a SYNCHRONIZE-only open behaves like the
    // already-accepted zero-access open.
    let access = access & !0x0010_0000;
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
        // FILE_FLAG_SEQUENTIAL_SCAN (0x0800_0000) and
        // FILE_FLAG_RANDOM_ACCESS (0x1000_0000) are cache hints with no
        // modeled semantics on this drive (there is no host cache to
        // hint), so they are accepted beside the other stripped flags
        // instead of refusing an otherwise servable open; the
        // FILE_SHARE_DELETE share bit (4) is likewise accepted - the
        // sharing comparisons below map only the READ/WRITE share bits,
        // exactly as they already did for share 3.
        || !matches!(flags & !(0x0220_0000 | 0x1800_0000 | FILE_FLAG_OVERLAPPED | CVIII_NO_BUFFERING), 0 | 0x80)
        || access & !(READ | WRITE | WRITE_ATTRIBUTES) != 0
        || share & !7 != 0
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
    trace_ttdb_open(&path, "resolved", "");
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
    // Opt-in host-backed persistence: materialise a previously persisted
    // file (and its synthetic parent directories) from
    // `XENORA_GUEST_DRIVE_ROOT` before the parent and disposition logic
    // below, so OPEN_EXISTING finds the file an earlier run left there.
    // A no-op when the variable is unset or the path is outside the
    // persisted subtree.
    seed_guest_path_from_env(&mut objects, &path);
    let parent = parent(&path);
    if !parent.is_empty() && !objects.directories.contains(parent) {
        trace_ttdb_open(&path, "admission", "result=parent-not-found");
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
    // A streamed file opens read-only at OPEN_EXISTING, overlapped or
    // not: the read path completes such reads immediately (see
    // `read_write_file_typed`). Write access and every other
    // disposition stay refused on a stream.
    if objects.cxiii_streams.contains_key(&path)
        && (access & !READ != 0 || disposition != 3)
    {
        return state.fail(teb, ERROR_ACCESS_DENIED, INVALID_HANDLE);
    }
    let exists = objects.files.contains_key(&path);
    if exists && disposition == 1 {
        return state.fail(teb, FILE_EXISTS, INVALID_HANDLE);
    }
    if !exists && matches!(disposition, 3 | 5) {
        trace_ttdb_open(&path, "admission", "result=file-not-found");
        return state.fail(teb, FILE_NOT_FOUND, INVALID_HANDLE);
    }
    for object in objects.handles.values() {
        if let GuestObject::File(file) = object
            && file.path == path
            && (share_mask(access) & !file.share != 0 || share_mask(file.open_access) & !share != 0)
        {
            trace_ttdb_open(&path, "admission", "result=sharing-violation");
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
    trace_ttdb_open(&path, "opened", &format!("handle={handle:#x}"));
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
