/// `_P_WAIT`: the parent suspends until the child exits, and the spawn
/// returns the child's exit status. The other modes - nowait, overlay,
/// detach - are process topologies the machine does not have, so they keep
/// the honest ENOSYS refusal.
const P_WAIT: u64 = 0;

/// `_P_NOWAIT`: the spawn answers a process handle instead of the exit
/// status, and `_cwait`/`waitpid` collect the child later. The machine runs
/// the child to completion inside the spawn either way - process
/// concurrency does not exist - which is exact for the spawn-then-wait
/// pattern shells use, and documented in the PR as the limit for programs
/// that truly overlap parent and child.
const P_NOWAIT: u64 = 1;

/// The child runs with a generous but finite step budget: enough for real
/// applet work, bounded so a runaway child cannot hang the suspended parent
/// forever. Measured busybox applets take millions of steps, not billions.
const CHILD_STEP_BUDGET: usize = 1 << 28;

/// Read one NUL-terminated string, narrow or wide, with the scan budget the
/// other CRT string services use.
fn spawn_string(memory: &GuestMemory, address: u64, wide: bool) -> Result<Vec<u8>, ExitReason> {
    if address == 0 {
        return Err(RUNTIME_LIMIT);
    }
    let unit = if wide {
        StringUnit::Wide
    } else {
        StringUnit::Byte
    };
    let len = string_length(memory, address, 4096, unit)?;
    if len >= 4096 {
        return Err(RUNTIME_LIMIT);
    }
    let mut bytes = vec![0u8; (len * unit.width()) as usize];
    memory
        .read_bytes(address, &mut bytes)
        .map_err(ExitReason::MemoryFault)?;
    if wide {
        let mut narrow = Vec::with_capacity(len as usize);
        for index in 0..len as usize {
            let at = 2 * index;
            let unit = u16::from_le_bytes([bytes[at], bytes[at + 1]]);
            if unit > 0xFF {
                // The synthetic narrow world is UTF-8 bytes; a wide argument
                // outside Latin-1 has no faithful narrow form.
                return Err(RUNTIME_LIMIT);
            }
            narrow.push(unit as u8);
        }
        return Ok(narrow);
    }
    Ok(bytes)
}

/// Read a `char *const *` vector: a NUL-terminated array of pointers to
/// NUL-terminated strings. Capped the way the CRT caps argument vectors.
fn spawn_string_vector(
    memory: &GuestMemory,
    address: u64,
    wide: bool,
) -> Result<Vec<Vec<u8>>, ExitReason> {
    let mut entries = Vec::new();
    for index in 0..256u64 {
        let pointer = memory
            .read_u64(address + index * 8)
            .map_err(ExitReason::MemoryFault)?;
        if pointer == 0 {
            return Ok(entries);
        }
        entries.push(spawn_string(memory, pointer, wide)?);
    }
    Err(RUNTIME_LIMIT)
}

/// Flatten argv into the command line the CRT builds for the child, the
/// exact inverse of the parse every Windows process runs on startup:
/// arguments that carry whitespace or quotes - or are empty - quote, and
/// inside quotes a backslash run before a quote doubles while the quote
/// itself escapes.
/// Flatten argv into the command line the CRT hands the child process.
/// The CRT of the spawn family joins the vector verbatim - quoting is the
/// caller's contract, the documented reason arguments with spaces break
/// for guests that do not quote them, and the reason busybox-w32 escapes
/// and quotes every argument itself in `quote_arg`. The child's CRT
/// startup then parses the line back, consuming exactly the caller's
/// quote layer.
fn flatten_command_line(argv: &[String]) -> String {
    argv.join(" ")
}

#[allow(clippy::too_many_arguments)] // the four spawn arguments plus the typed dispatch context
pub(super) fn spawnve(
    state: &ServicesState,
    memory: &mut GuestMemory,
    teb: u64,
    mode: i32,
    path: u64,
    argv: u64,
    envp: u64,
    wide: bool,
) -> Result<u64, ExitReason> {
    const ENOENT: u32 = 2;
    const EINVAL: u32 = 22;
    if mode != P_WAIT as i32 && mode != P_NOWAIT as i32 {
        set_errno(memory, teb, 40)?;
        return Ok(u64::MAX);
    }
    let image = match state.spawn_image() {
        Some(image) => image,
        None => {
            // No image was kept: there is nothing a child could run.
            set_errno(memory, teb, ENOENT)?;
            return Ok(u64::MAX);
        }
    };
    let command = spawn_string(memory, path, wide)?;
    let expected = state.spawn_image_name();
    let trailing = command
        .rsplit(|byte| *byte == b'\\' || *byte == b'/')
        .next()
        .unwrap_or(&command);
    if !trailing.eq_ignore_ascii_case(expected.as_bytes()) {
        // Only the program's own image can run today: the machine keeps no
        // other executable, so any other path is honestly not found.
        set_errno(memory, teb, ENOENT)?;
        return Ok(u64::MAX);
    }
    let argv_bytes = spawn_string_vector(memory, argv, wide)?;
    let mut verbatim = Vec::with_capacity(argv_bytes.len());
    for entry in &argv_bytes {
        match std::str::from_utf8(entry) {
            Ok(text) => verbatim.push(text.to_owned()),
            Err(_) => {
                set_errno(memory, teb, EINVAL)?;
                return Ok(u64::MAX);
            }
        }
    }
    // The child's argv is not the parent's vector verbatim: the CRT
    // flattens the vector into one command line, and the child's CRT
    // startup parses it back. Guests rely on the round-trip eating the
    // quotes they add for the flattening - busybox-w32 passes the shell's
    // `-c` argument pre-quoted, and only the reparse makes it one word.
    let argv = super::process::parse_command_line(&flatten_command_line(&verbatim));

    let child = state.child_for_spawn();
    // The environment vector is the child's whole environment, as the CRT
    // contracts it: the parent's kernel32 block - which `child_for_spawn`
    // copies as a starting point - is not part of a spawn that carries
    // an explicit vector. Entries are the same pointer-array encoding as
    // argv, `NAME=value` strings split at the first '='.
    if envp != 0 {
        let envp_bytes = spawn_string_vector(memory, envp, wide)?;
        let mut entries = Vec::with_capacity(envp_bytes.len());
        for entry in &envp_bytes {
            match std::str::from_utf8(entry) {
                Ok(text) => {
                    if let Some((name, value)) = text.split_once('=') {
                        entries.push((name.to_owned(), value.to_owned()));
                    }
                }
                Err(_) => {
                    set_errno(memory, teb, EINVAL)?;
                    return Ok(u64::MAX);
                }
            }
        }
        *child.environment.lock().expect("guest environment") = entries;
    } else {
        // A null environment vector inherits the parent's CRT environment,
        // as the CRT contracts the spawn it performs: the copy `_putenv`
        // maintains, not the kernel32 block `child_for_spawn` cloned - the
        // shell shapes that count on this update the CRT copy right before
        // spawning. The CRT-owned strings are read back out of the parent's
        // memory and become the child's whole environment block, which the
        // child's CRT startup snapshots in turn.
        let mut entries = Vec::new();
        let inherited: Vec<u64> = state
            .crt_environment
            .lock()
            .expect("crt environment")
            .iter()
            .map(|(_, pointer)| *pointer)
            .collect();
        for pointer in inherited {
            let bytes = spawn_string(memory, pointer, false)?;
            match std::str::from_utf8(&bytes) {
                Ok(text) => {
                    if let Some((name, value)) = text.split_once('=') {
                        entries.push((name.to_owned(), value.to_owned()));
                    }
                }
                Err(_) => {
                    set_errno(memory, teb, EINVAL)?;
                    return Ok(u64::MAX);
                }
            }
        }
        *child.environment.lock().expect("guest environment") = entries;
    }
    {
        // The descriptors the child inherited are references of its own,
        // as Windows handle inheritance adds to the kernel object's count.
        let child_streams = child.crt_streams();
        let mut drive = child.objects.lock().expect("guest object state");
        child_streams.count_inherited_pipe_references(&mut drive, &[]);
    }
    {
        let refs: Vec<&str> = argv.iter().map(String::as_str).collect();
        if child.set_program_arguments(&refs).is_err() {
            set_errno(memory, teb, EINVAL)?;
            return Ok(u64::MAX);
        }
    }
    let mut imports = ImportRegistry::new();
    crate::services::register_standard_services(&mut imports, Arc::clone(&child));
    // Shared-memory hand-off: the suspended parent's writes live in its own
    // views, so they copy out to the backing stores before the child maps
    // them, and the views the child leaves behind drop with its memory.
    super::file_mapping::sync_views_to_backings(state, memory);
    let parent_views = super::file_mapping::live_view_addresses(state);
    let run = crate::startup::run_synthetic_startup_scheduled_with_budget(
        &image,
        crate::startup::StartupLayout {
            image_base: 0x150000000,
            stack_top: 0x200010000,
            tls_base: 0x300000000,
        },
        imports,
        Arc::clone(&child),
        CHILD_STEP_BUDGET,
        crate::scheduler::DEFAULT_QUANTUM,
        crate::pe::DEFAULT_MAPPED_IMAGE_BUDGET,
        |_| {},
    );
    super::file_mapping::drop_views_except(state, &parent_views);
    // Process exit closes the child's descriptors: its pipe ends stop
    // counting for the readers, as they would once the writer died.
    {
        let mut child_streams = child.crt_streams();
        let mut drive = child.objects.lock().expect("guest object state");
        child_streams.close_pipe_ends_for_exit(&mut drive);
    }
    // The positions the child left on inherited file descriptors write back
    // into the parent's streams: one advancing position across the two
    // processes, as the shared open file description behaves on Windows.
    state
        .crt_streams()
        .absorb_child_positions(&child.crt_streams());
    let startup = match run {
        Ok(startup) => startup,
        Err(_) => {
            set_errno(memory, teb, EINVAL)?;
            return Ok(u64::MAX);
        }
    };
    state.forward_child_output(&child.standard_output(), &child.standard_error());
    match startup.execution.exit_reason {
        ExitReason::ProcessExit(status) => {
            if mode == P_NOWAIT as i32 {
                Ok(state.finish_spawn_child(status))
            } else {
                Ok(u64::from(status))
            }
        }
        // A child that stops any other way - a refusal, a fault, the budget -
        // died abnormally, which the CRT reports as a spawn failure rather
        // than an exit status.
        _ => {
            set_errno(memory, teb, EINVAL)?;
            Ok(u64::MAX)
        }
    }
}

/// Run a deferred `CreateProcess` child to completion, as the parent's wait
/// reaches it: the machine has no concurrent processes, so the child
/// executes exactly where the synchronous world can no longer proceed
/// without it. The execution mirrors the spawn child's: same image
/// re-execution, same hand-off ordering, same pipe-end closing at exit -
/// except the standard descriptors come from the startup structure's
/// handles instead of plain inheritance, and the exit lands in the process
/// object rather than a spawn answer. Returns whether a pending launch
/// was taken for this process.
pub(crate) fn run_pending_child(
    state: &Arc<ServicesState>,
    process_id: u32,
    memory: &mut GuestMemory,
) -> bool {
    let spec = {
        let mut pending = state.pending_children.lock().expect("pending children");
        match pending.remove(&process_id) {
            Some(spec) => spec,
            None => return false,
        }
    };
    let status = execute_pending_child(state, &spec, memory).unwrap_or_else(|| {
        let mut objects = state.objects.lock().expect("guest object state");
        for handle in spec.standard_handles {
            if matches!(
                objects.handles.get(&handle),
                Some(super::GuestObject::Pipe { .. })
            ) {
                let _ = objects.close_pipe_handle(handle);
            }
        }
        3
    });
    spec.process
        .complete_with_hooks(status, Arc::clone(&state.hooks));
    true
}

fn execute_pending_child(
    state: &Arc<ServicesState>,
    spec: &super::PendingChild,
    memory: &mut GuestMemory,
) -> Option<u32> {
    let image = state.spawn_image()?;
    let child = state.child_for_spawn();
    // An explicit environment block replaces the inheritance the child
    // state cloned, as CreateProcess contracts it.
    if let Some(environment) = &spec.environment {
        *child.environment.lock().expect("guest environment") = environment.clone();
    }
    let arguments: Vec<&str> = spec.argv.iter().map(String::as_str).collect();
    child.set_program_arguments(&arguments).ok()?;
    {
        let mut child_streams = child.crt_streams();
        let mut drive = child.objects.lock().expect("guest object state");
        // Each explicit standard descriptor takes the reference reserved
        // at CreateProcess. Count the remaining inherited descriptors.
        for (fd, handle) in spec.standard_handles.into_iter().enumerate() {
            if handle != 0 {
                child_streams.wire_handle_as_fd(fd as u32, handle);
            }
        }
        child_streams.count_inherited_pipe_references(&mut drive, &spec.standard_handles);
    }
    let mut imports = ImportRegistry::new();
    crate::services::register_standard_services(&mut imports, Arc::clone(&child));
    super::file_mapping::sync_views_to_backings(state, memory);
    let parent_views = super::file_mapping::live_view_addresses(state);
    let run = crate::startup::run_synthetic_startup_scheduled_with_budget(
        &image,
        crate::startup::StartupLayout {
            image_base: 0x150000000,
            stack_top: 0x200010000,
            tls_base: 0x300000000,
        },
        imports,
        Arc::clone(&child),
        CHILD_STEP_BUDGET,
        crate::scheduler::DEFAULT_QUANTUM,
        crate::pe::DEFAULT_MAPPED_IMAGE_BUDGET,
        |_| {},
    );
    super::file_mapping::drop_views_except(state, &parent_views);
    {
        let mut child_streams = child.crt_streams();
        let mut drive = child.objects.lock().expect("guest object state");
        child_streams.close_pipe_ends_for_exit(&mut drive);
    }
    state
        .crt_streams()
        .absorb_child_positions(&child.crt_streams());
    Some(match run {
        Ok(startup) => match startup.execution.exit_reason {
            ExitReason::ProcessExit(status) => {
                state.forward_child_output(&child.standard_output(), &child.standard_error());
                status
            }
            _ => 3,
        },
        Err(_) => 3,
    })
}

/// Run the deferred `CreateProcess` child feeding a pipe before the pipe's
/// read: in the synchronous world the child has not run when the parent
/// starts draining, so a read of the pipe the child's standard output or
/// error writes would answer the empty end-of-file the concurrent world
/// never sees. The child executes exactly here, where the bytes can no
/// longer arrive any later. Matching is by the shared pipe object: the
/// startup structure's handles and the parent's read end name the one pipe.
pub(crate) fn run_pending_writer_for_pipe(
    state: &Arc<ServicesState>,
    pipe: &std::sync::Arc<std::sync::Mutex<super::files::PipeState>>,
    memory: &mut GuestMemory,
) {
    let owner = {
        let pending = state.pending_children.lock().expect("pending children");
        let objects = state.objects.lock().expect("guest object state");
        pending.iter().find_map(|(owner, spec)| {
            let feeds = spec.standard_handles[1..].iter().any(|handle| {
                matches!(
                    objects.handles.get(handle),
                    Some(super::GuestObject::Pipe { state: other, write: true })
                        if std::sync::Arc::ptr_eq(other, pipe)
                )
            });
            feeds.then_some(*owner)
        })
    };
    if let Some(owner) = owner {
        run_pending_child(state, owner, memory);
    }
}

/// The descriptor-facing half of the pipe trigger: resolve the descriptor
/// to the pipe end it drains, then run the deferred child feeding it, as
/// `run_pending_writer_for_pipe` does. Only a read end can be fed.
pub(crate) fn run_pending_writer_for_fd(
    state: &Arc<ServicesState>,
    fd: u32,
    memory: &mut GuestMemory,
) {
    let pipe = {
        let streams = state.crt_streams();
        let objects = state.objects.lock().expect("guest object state");
        streams
            .descriptor_kernel_handle(fd)
            .and_then(|handle| match objects.handles.get(&handle) {
                Some(super::GuestObject::Pipe {
                    state: pipe,
                    write: false,
                }) => Some(std::sync::Arc::clone(pipe)),
                _ => None,
            })
            .or_else(|| {
                // A `_fdopen` stream owns the pipe end the descriptor wrapped:
                // the shared entry resolves to the stream's backing instead.
                let file = streams.shared_file_of(fd)?;
                let (pipe, write) = streams.stream_pipe(file)?;
                (!write).then_some(pipe)
            })
    };
    if let Some(pipe) = pipe {
        run_pending_writer_for_pipe(state, &pipe, memory);
    }
}

/// The stream half of the pipe trigger: a CRT stream reads through its
/// descriptor, so resolving the file to the descriptor and firing the
/// descriptor trigger runs the deferred child feeding it, exactly as the
/// `_read` wiring does. The real CRT pulls stream input through `_read`;
/// Xenora's stream reads go straight to the descriptor layer, so the
/// trigger fires here instead.
pub(crate) fn run_pending_writer_for_stream(
    state: &Arc<ServicesState>,
    file: u64,
    memory: &mut GuestMemory,
) {
    // A pipe-backed `_fdopen` stream drains its pipe directly; anything
    // else resolves through the descriptor exactly as `_read` does.
    let direct = {
        let streams = state.crt_streams();
        streams
            .stream_pipe(file)
            .and_then(|(pipe, write)| (!write).then_some(pipe))
    };
    if let Some(pipe) = direct {
        run_pending_writer_for_pipe(state, &pipe, memory);
        return;
    }
    let fd = {
        let mut streams = state.crt_streams();
        match streams.descriptor_of(file) {
            Ok(Ok(fd)) => fd,
            _ => return,
        }
    };
    if fd >= 0 {
        run_pending_writer_for_fd(state, fd as u32, memory);
    }
}

/// `_cwait`: collect a `_P_NOWAIT` child. The child finished inside its
/// spawn, so the wait never blocks: the status is either already there or
/// the handle is not a child, the documented EINVAL. The return is the
/// handle itself, as the CRT contract states.
pub(super) fn cwait_collect(
    state: &ServicesState,
    memory: &mut GuestMemory,
    teb: u64,
    status_ptr: u64,
    handle: u64,
) -> Result<u64, ExitReason> {
    const EINVAL: u32 = 22;
    match state.collect_spawn_child(handle) {
        Some(status) => {
            if status_ptr != 0 {
                memory
                    .write_u32(status_ptr, status)
                    .map_err(ExitReason::MemoryFault)?;
            }
            Ok(handle)
        }
        None => {
            set_errno(memory, teb, EINVAL)?;
            Ok(u64::MAX)
        }
    }
}
