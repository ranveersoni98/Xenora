/// The caller has validated the destination and clamped the range to EOF.
/// Keep host reads and scratch space bounded for the full u32 request range.
fn read_stream_chunks(
    memory: &mut GuestMemory,
    file: &std::fs::File,
    buffer: u64,
    position: u64,
    transferred: usize,
) -> std::io::Result<CxiiiGuestRead> {
    let mut scratch = Vec::new();
    for done in (0..transferred).step_by(MAX_TRANSFER) {
        #[cfg(target_os = "macos")]
        if let Some((start, length)) = stream_advice(done, transferred)
            && let Ok(ra_offset) = i64::try_from(position + start as u64)
        {
            use std::os::fd::AsRawFd;
            let advice = libc::radvisory {
                ra_offset,
                ra_count: length as i32,
            };
            // SAFETY: the borrowed descriptor and Darwin's input structure
            // live through fcntl. Unsupported filesystems may reject this
            // hint; only the exact preads below determine guest results.
            unsafe {
                libc::fcntl(file.as_raw_fd(), libc::F_RDADVISE, &advice);
            }
        }
        let len = (transferred - done).min(MAX_TRANSFER);
        let dst = buffer + done as u64;
        let offset = position + done as u64;
        if cxiii_read_into_guest(memory, dst, len, Some(file), None, offset)?
            == CxiiiGuestRead::NotDense
        {
            stage_stream_chunk(memory, file, dst, offset, len, &mut scratch)?;
        }
    }
    Ok(CxiiiGuestRead::Landed)
}

// Keep the common 4 KiB staging buffer off the dense read's stack frame.
// Once a large chunk has allocated scratch, reuse it even for a small tail.
#[inline(never)]
fn stage_stream_chunk(
    memory: &mut GuestMemory,
    file: &std::fs::File,
    dst: u64,
    offset: u64,
    len: usize,
    scratch: &mut Vec<u8>,
) -> std::io::Result<()> {
    let mut page;
    let output = if len <= 4096 && scratch.capacity() == 0 {
        page = [0; 4096];
        &mut page[..len]
    } else {
        scratch.resize(len, 0);
        scratch.as_mut_slice()
    };
    cxiii_read_exact_inner(Some(file), None, offset, output)?;
    memory
        .write_bytes(dst, output)
        .map_err(|_| std::io::Error::other("failed to write validated guest stream destination"))
}

#[cfg(all(test, target_os = "macos"))]
#[test]
fn stream_advice_stays_inside_request_and_covers_tail_once() {
    let chunk = MAX_TRANSFER;
    assert_eq!(stream_advice(0, chunk), None);
    let total = 5 * chunk + 7;
    let ranges: Vec<_> = (0..total)
        .step_by(chunk)
        .filter_map(|done| stream_advice(done, total))
        .collect();
    assert_eq!(ranges, [(chunk, 4 * chunk), (5 * chunk, 7)]);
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
    // Large reads are limited to admitted, read-only host files.
    if count > MAX_TRANSFER && writing {
        return state.fail(teb, ERROR_NOT_SUPPORTED, 0);
    }
    let pipe_end = {
        let objects = state.objects.lock().expect("guest object state");
        if count > MAX_TRANSFER
            && !matches!(objects.handles.get(&handle), Some(GuestObject::File(file))
                if objects.cxiii_streams.contains_key(&file.path) && file.completion.is_none())
        {
            return state.fail(teb, ERROR_NOT_SUPPORTED, 0);
        }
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
    let mut objects = state.objects.lock().expect("guest object state");
    let now = if writing { objects.stamp_now() } else { 0 };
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
    // A streamed file is read-only: writes stay refused. Overlapped
    // reads are served by the immediate-completion branch below (or
    // the IOCP branch when associated), never by dereferencing a
    // stream as writable drive storage.
    if stream.is_some() && writing {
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
    // An overlapped read with no IOCP association completes immediately too:
    // its OVERLAPPED carries the offset, Internal/InternalHigh are filled
    // before return, and a nonzero hEvent is signaled on success. A caller
    // that polls the OVERLAPPED (or retries while ReadFile reports an
    // unhandled error) must see a completion, never a permanent refusal:
    // the guest's synchronous wrapper at 0x140314200 retries every error
    // except ERROR_INVALID_HANDLE/EOF/INVALID_PARAMETER with Sleep(1), so a
    // persistent ERROR_NOT_SUPPORTED parks it forever. The IOCP branch
    // below still owns reads that have a completion port.
    if overlapped != 0
        && !writing
        && !is_nul_path(&file.path)
        && !file.reparse
        && (!file.overlapped || file.completion.is_none())
    {
        if transferred_out != 0 {
            if memory.check_write(transferred_out, 4).is_err() {
                return state.fail(teb, ERROR_NOACCESS, 0);
            }
            memory
                .write_u32(transferred_out, 0)
                .map_err(ExitReason::MemoryFault)?;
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
        // A synchronous handle bearing an event or an IOCP association
        // stays refused. Only the streamed overlapped shape admitted
        // above may carry an event, and it is signaled at completion.
        if file.completion.is_some() || (event != 0 && !file.overlapped) {
            return state.fail(teb, ERROR_NOT_SUPPORTED, 0);
        }
        if file.no_buffering
            && count != 0
            && (position % CVIII_SECTOR != 0
                || count as u64 % CVIII_SECTOR != 0
                || buffer % CVIII_SECTOR != 0)
        {
            return state.fail(teb, ERROR_INVALID_PARAMETER, 0);
        }
        let Some(data) = files.get(&file.path) else {
            return state.fail(teb, FILE_NOT_FOUND, 0);
        };
        // Brief lock for the length (a stream entry holds length only);
        // the fill takes the lock again only on the sparse branch — the
        // stream pread runs unlocked.
        let file_len = data.lock().expect("synthetic file").len();
        let transferred = usize::try_from(file_len.saturating_sub(position))
            .unwrap_or(usize::MAX)
            .min(count);
        if count != 0 && transferred == 0 {
            memory
                .write_u64(overlapped, 0xc0000011)
                .map_err(ExitReason::MemoryFault)?;
            memory
                .write_u64(overlapped + 8, 0)
                .map_err(ExitReason::MemoryFault)?;
            if std::env::var_os("XENORA_CXI_IO_TRACE").is_some() {
                eprintln!(
                    "[phoenix-cxi] ReadFile EOF handle={handle:#x} path={:?} offset={position:#x} requested={count}",
                    file.path
                );
            }
            trace_bink_file_io(&file.path, handle, position, count as u64, 0, false, true);
            return state.fail(teb, 38, 0); // ERROR_HANDLE_EOF
        }
        if transferred != 0 {
            let landed = if let Some(file) = stream.filter(|_| transferred <= MAX_TRANSFER) {
                let Some(result) =
                    try_guest_read(memory, buffer, transferred, Some(file), None, position)
                else {
                    return state.fail(teb, ERROR_NOACCESS, 0);
                };
                result
            } else if buffer == 0 || memory.check_write(buffer, transferred).is_err() {
                return state.fail(teb, ERROR_NOACCESS, 0);
            } else if let Some(file) = stream {
                read_stream_chunks(memory, file, buffer, position, transferred)
            } else {
                let data = data.lock().expect("synthetic file");
                cxiii_read_into_guest(&memory, buffer, transferred, None, Some(&data), position)
            };
            let read_error = match (landed, stream) {
                (Ok(CxiiiGuestRead::Landed), _) => None,
                (Ok(CxiiiGuestRead::NotDense), Some(file)) => {
                    stage_stream_chunk(memory, file, buffer, position, transferred, &mut Vec::new())
                        .err()
                }
                (Ok(CxiiiGuestRead::NotDense), None) => {
                    let mut output = vec![0; transferred];
                    let read = {
                        let data = data.lock().expect("synthetic file");
                        cxiii_read_exact(None, &data, position, &mut output)
                    };
                    if let Err(error) = read {
                        Some(error)
                    } else {
                        memory
                            .write_bytes(buffer, &output)
                            .map_err(ExitReason::MemoryFault)?;
                        None
                    }
                }
                (Err(error), _) => Some(error),
            };
            if let Some(error) = read_error {
                eprintln!(
                    "[phoenix-cxiii] host-read-failed path={:?} offset={position:#x} error={error}",
                    file.path
                );
                memory
                    .write_u64(overlapped, 0xc0000185)
                    .map_err(ExitReason::MemoryFault)?;
                memory
                    .write_u64(overlapped + 8, 0)
                    .map_err(ExitReason::MemoryFault)?;
                return state.fail(teb, 30, 0); // ERROR_READ_FAULT
            }
        }
        let next = position
            .checked_add(transferred as u64)
            .ok_or(ExitReason::MemoryFault(MemoryError::Overflow))?;
        memory
            .write_u64(overlapped, 0)
            .map_err(ExitReason::MemoryFault)?;
        memory
            .write_u64(overlapped + 8, transferred as u64)
            .map_err(ExitReason::MemoryFault)?;
        // Synchronous offset reads advance the offset.
        // Asynchronous requests retain their caller-owned offset.
        if !file.overlapped {
            memory
                .write_u64(overlapped + 16, next)
                .map_err(ExitReason::MemoryFault)?;
        }
        if transferred_out != 0 {
            memory
                .write_u32(transferred_out, transferred as u32)
                .map_err(ExitReason::MemoryFault)?;
        }
        if !file.overlapped {
            file.position.store(next, Ordering::Relaxed);
        }
        if std::env::var_os("XENORA_CXI_IO_TRACE").is_some() {
            // Thousands of small archive reads can run under the object lock.
            // Give unbuffered stderr one complete line per read, including
            // the newline, instead of writing each formatted field separately.
            let line = format!(
                "[phoenix-cxi] ReadFile handle={handle:#x} path={:?} offset={position:#x} requested={count} transferred={transferred} next={next:#x} event={event:#x} overlapped={overlapped:#x} teb={teb:#x}\n",
                file.path
            );
            eprint!("{line}");
        }
        trace_bink_file_io(
            &file.path,
            handle,
            position,
            count as u64,
            transferred as u64,
            false,
            true,
        );
        if event != 0 {
            // Signal under no object lock: `signal_event_handle` takes
            // the object table itself. The transfer is already landed
            // and the OVERLAPPED fields filled above.
            drop(objects);
            super::events::signal_event_handle(state, event);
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
    let position = overlapped_transfer.as_ref().map_or_else(
        || file.position.load(Ordering::Relaxed),
        |(offset, _)| *offset,
    );
    if file.no_buffering
        && (writing
            || (count != 0
                && (position % CVIII_SECTOR != 0
                    || count as u64 % CVIII_SECTOR != 0
                    || buffer % CVIII_SECTOR != 0)))
    {
        if transferred_out != 0 {
            memory
                .write_u32(transferred_out, 0)
                .map_err(ExitReason::MemoryFault)?;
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
            let mut file_data = data.lock().expect("synthetic file");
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
        // Brief lock for the length (a stream entry holds length only);
        // the fill takes the lock again only on the sparse branch — the
        // stream pread runs unlocked. A non-dense guest span keeps the
        // old Vec path, including its ordering (host read first, guest
        // buffer check second).
        let file_len = data.lock().expect("synthetic file").len();
        let transferred = usize::try_from(file_len.saturating_sub(position))
            .unwrap_or(usize::MAX)
            .min(count);
        if transferred != 0 {
            let landed = if transferred > MAX_TRANSFER {
                let Some(file) = stream else {
                    return state.fail(teb, ERROR_NOT_SUPPORTED, 0);
                };
                if buffer == 0 || memory.check_write(buffer, transferred).is_err() {
                    return state.fail(teb, ERROR_NOACCESS, 0);
                }
                read_stream_chunks(memory, file, buffer, position, transferred)
            } else if let Some(file) = stream {
                cxiii_read_into_guest(&memory, buffer, transferred, Some(file), None, position)
            } else {
                let file_data = data.lock().expect("synthetic file");
                cxiii_read_into_guest(
                    &memory,
                    buffer,
                    transferred,
                    None,
                    Some(&file_data),
                    position,
                )
            };
            let read_error = match landed {
                Ok(CxiiiGuestRead::Landed) => None,
                Ok(CxiiiGuestRead::NotDense) => {
                    let mut output = vec![0; transferred];
                    let read = if let Some(file) = stream {
                        cxiii_read_exact_inner(Some(file), None, position, &mut output)
                    } else {
                        let file_data = data.lock().expect("synthetic file");
                        cxiii_read_exact(stream, &file_data, position, &mut output)
                    };
                    match read {
                        Ok(()) => {
                            if buffer == 0 || memory.write_bytes(buffer, &output).is_err() {
                                return state.fail(teb, ERROR_NOACCESS, 0);
                            }
                            None
                        }
                        Err(error) => Some(error),
                    }
                }
                Err(error) => Some(error),
            };
            if let Some(error) = read_error {
                eprintln!(
                    "[phoenix-cxiii] host-read-failed path={:?} offset={position:#x} error={error}",
                    file.path
                );
                if transferred_out != 0 {
                    memory
                        .write_u32(transferred_out, 0)
                        .map_err(ExitReason::MemoryFault)?;
                }
                return state.fail(teb, 30, 0); // ERROR_READ_FAULT
            }
        }
        transferred
    };
    if file.no_buffering && std::env::var_os("XENORA_MODULE_TRACE").is_some() {
        eprintln!(
            "[phoenix-cviii] ReadFile handle={handle:#x} offset={position:#x} requested={count} transferred={transferred}"
        );
    }
    if transferred_out != 0 {
        memory
            .write_u32(transferred_out, transferred as u32)
            .map_err(ExitReason::MemoryFault)?;
    }
    let was_overlapped = overlapped_transfer.is_some();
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
    trace_bink_file_io(
        &file.path,
        handle,
        position,
        count as u64,
        transferred as u64,
        writing,
        was_overlapped,
    );
    if writing && transferred > 0 {
        // Write-through host persistence for the opt-in guest-drive
        // subtree (see `persist_guest_file_from_env` in files.rs): a
        // guest that writes its settings file and closes it without an
        // explicit flush still leaves a host image behind. The path is
        // cloned so its borrow of the object table ends before the
        // helper re-borrows the table to read the file back.
        let persisted_path = file.path.clone();
        persist_guest_file_from_env_traced(&objects, &persisted_path);
    }
    Ok(1)
}

/// Advise only bytes already requested and validated. Keep at most four
/// chunks ahead of the current read, including the short final chunk.
#[cfg(target_os = "macos")]
fn stream_advice(done: usize, transferred: usize) -> Option<(usize, usize)> {
    const WINDOW: usize = 4 * MAX_TRANSFER;
    if !done.is_multiple_of(WINDOW) {
        return None;
    }
    let start = done.checked_add(MAX_TRANSFER)?;
    let length = transferred.checked_sub(start)?.min(WINDOW);
    (length != 0).then_some((start, length))
}
