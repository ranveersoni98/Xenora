/// `XPersistentLocalStorageGetPathSize(&size)`.
fn pls_path_size(
    inner: &Arc<Mutex<Inner>>,
    args: &Win64Args,
    memory: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    if !owned(inner, args.rcx) {
        return Ok(E_INVALIDARG);
    }
    if args.rdx == 0 {
        return Ok(E_POINTER);
    }
    memory.check_write(args.rdx, 8).map_err(fault)?;
    memory
        .write_u64(args.rdx, GUEST_DRIVE_ROOT.len() as u64 + 1)
        .map_err(fault)?;
    Ok(S_OK)
}

/// `XPersistentLocalStorageGetPath(size, buffer, &used)`.
fn pls_path(
    inner: &Arc<Mutex<Inner>>,
    args: &Win64Args,
    memory: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    if !owned(inner, args.rcx) {
        return Ok(E_INVALIDARG);
    }
    write_guest_cstr(memory, args.rdx, args.r8, args.r9, GUEST_DRIVE_ROOT)
}

/// `XPersistentLocalStorageGetSpaceInfo(&info)`: the whole synthetic quota
/// is free and nothing is used; the guest drive holds no PLS bytes here.
fn pls_space_info(
    inner: &Arc<Mutex<Inner>>,
    args: &Win64Args,
    memory: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    if !owned(inner, args.rcx) {
        return Ok(E_INVALIDARG);
    }
    if args.rdx == 0 {
        return Ok(E_POINTER);
    }
    memory.check_write(args.rdx, 32).map_err(fault)?;
    for (index, value) in [PLS_QUOTA_BYTES, PLS_QUOTA_BYTES, 0, PLS_QUOTA_BYTES]
        .into_iter()
        .enumerate()
    {
        memory
            .write_u64(args.rdx + index as u64 * 8, value)
            .map_err(fault)?;
    }
    Ok(S_OK)
}

/// `XPackageGetInstallationProgress(monitor, &progress)`: the running
/// package is fully installed — total, installed and launch bytes all read
/// the installed constant, and both flags are set.
fn pkg_progress(
    inner: &Arc<Mutex<Inner>>,
    args: &Win64Args,
    memory: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    if !owned(inner, args.rcx) {
        return Ok(E_INVALIDARG);
    }
    // (this, monitor, out): the progress record is the third argument.
    let output = args.r8;
    if output == 0 {
        return Ok(S_OK);
    }
    memory.check_write(output, 26).map_err(fault)?;
    for index in 0..3_u64 {
        memory
            .write_u64(output + index * 8, PACKAGE_INSTALLED_BYTES)
            .map_err(fault)?;
    }
    memory.write_bytes(output + 24, &[1, 1]).map_err(fault)?;
    Ok(S_OK)
}

/// `XPackageFindChunkAvailability(id, count, selectors, &availability)`:
/// every chunk is Ready (0), as for a fully installed package.
fn pkg_find_chunk_availability(
    inner: &Arc<Mutex<Inner>>,
    args: &Win64Args,
    memory: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    if !owned(inner, args.rcx) {
        return Ok(E_INVALIDARG);
    }
    let output = args.get(4, memory).map_err(fault)?;
    if output == 0 {
        return Ok(E_INVALIDARG);
    }
    memory.check_write(output, 4).map_err(fault)?;
    memory.write_u32(output, 0).map_err(fault)?;
    Ok(S_OK)
}

/// Shared monitor-out shape of `XPackageCreateInstallationMonitor` and
/// `XPackageInstallChunks`: hand back the session monitor token.
fn pkg_monitor_out(
    inner: &Arc<Mutex<Inner>>,
    args: &Win64Args,
    memory: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    if !owned(inner, args.rcx) {
        return Ok(E_INVALIDARG);
    }
    // (this, id, selector_count, selectors, interval_ms, queue, out):
    // the monitor out-pointer is overall argument 6.
    let output = args.get(6, memory).map_err(fault)?;
    if output != 0 {
        memory.check_write(output, 8).map_err(fault)?;
        memory.write_u64(output, MONITOR_TOKEN).map_err(fault)?;
    }
    Ok(S_OK)
}

/// `XPackageInstallChunksAsync(..., block)`: completes at once; the result
/// carries the session monitor token.
fn pkg_install_chunks_async(
    inner: &Arc<Mutex<Inner>>,
    state_ref: &std::sync::Weak<ServicesState>,
    args: &Win64Args,
    memory: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    let block = args.get(6, memory).map_err(fault)?;
    async_complete(inner, state_ref, args, memory, block)
}

/// `XPackageInstallChunksResult(block, &monitor)`.
fn pkg_install_chunks_result(
    inner: &Arc<Mutex<Inner>>,
    state_ref: &std::sync::Weak<ServicesState>,
    args: &Win64Args,
    memory: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    let status = async_status(inner, state_ref, args, args.rdx);
    if status != 0 {
        return Ok(status);
    }
    if args.r8 == 0 {
        return Ok(E_POINTER);
    }
    memory.check_write(args.r8, 8).map_err(fault)?;
    memory.write_u64(args.r8, MONITOR_TOKEN).map_err(fault)?;
    Ok(S_OK)
}

fn pkg_ok(inner: &Arc<Mutex<Inner>>, args: &Win64Args) -> u64 {
    if !owned(inner, args.rcx) {
        return E_INVALIDARG;
    }
    S_OK
}

fn pkg_false(inner: &Arc<Mutex<Inner>>, args: &Win64Args) -> u64 {
    if !owned(inner, args.rcx) {
        return E_INVALIDARG;
    }
    0
}

fn pkg_true(inner: &Arc<Mutex<Inner>>, args: &Win64Args) -> u64 {
    if !owned(inner, args.rcx) {
        return E_INVALIDARG;
    }
    1
}

/// `XPackageGetMountPathSize(handle, &size)`: the mount is the guest drive
/// root, the same synthetic folder as persistent local storage.
fn pkg_mount_path_size(
    inner: &Arc<Mutex<Inner>>,
    args: &Win64Args,
    memory: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    if !owned(inner, args.rcx) {
        return Ok(E_INVALIDARG);
    }
    if args.r8 == 0 {
        return Ok(E_POINTER);
    }
    memory.check_write(args.r8, 8).map_err(fault)?;
    memory
        .write_u64(args.r8, GUEST_DRIVE_ROOT.len() as u64 + 1)
        .map_err(fault)?;
    Ok(S_OK)
}

/// `XPackageGetMountPath(handle, size, buffer, &used)`.
fn pkg_mount_path(
    inner: &Arc<Mutex<Inner>>,
    args: &Win64Args,
    memory: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    if !owned(inner, args.rcx) {
        return Ok(E_INVALIDARG);
    }
    // (this, handle, size, buffer): no used-out argument; the next
    // stack slot is caller data and must not be written through.
    write_guest_cstr(memory, args.r8, args.r9, 0, GUEST_DRIVE_ROOT)
}

/// `XPackageRegisterInstallationProgressChanged(monitor, ctx, cb, &token)`:
/// progress never changes in this session, so the callback never fires.
fn pkg_register_progress(
    inner: &Arc<Mutex<Inner>>,
    args: &Win64Args,
    memory: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    if !owned(inner, args.rcx) {
        return Ok(E_INVALIDARG);
    }
    let output = args.get(4, memory).map_err(fault)?;
    if output != 0 {
        memory.check_write(output, 8).map_err(fault)?;
        memory.write_u64(output, 1).map_err(fault)?;
    }
    Ok(S_OK)
}

/// `XPackageGetWriteStats(&stats)`: nothing is measured here.
fn pkg_write_stats(
    inner: &Arc<Mutex<Inner>>,
    args: &Win64Args,
    memory: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    if !owned(inner, args.rcx) {
        return Ok(E_INVALIDARG);
    }
    if args.rdx == 0 {
        return Ok(E_INVALIDARG);
    }
    memory.check_write(args.rdx, 32).map_err(fault)?;
    for index in 0..4_u64 {
        memory.write_u64(args.rdx + index * 8, 0).map_err(fault)?;
    }
    Ok(S_OK)
}

/// `XPackageEstimateDownloadSize(id, count, sel, &size, &needs_confirm)`:
/// nothing to download for an installed package.
fn pkg_estimate_download_size(
    inner: &Arc<Mutex<Inner>>,
    args: &Win64Args,
    memory: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    if !owned(inner, args.rcx) {
        return Ok(E_INVALIDARG);
    }
    let size = args.get(4, memory).map_err(fault)?;
    if size != 0 {
        memory.check_write(size, 8).map_err(fault)?;
        memory.write_u64(size, 0).map_err(fault)?;
    }
    let confirm = args.get(5, memory).map_err(fault)?;
    if confirm != 0 {
        memory.check_write(confirm, 1).map_err(fault)?;
        memory.write_bytes(confirm, &[0]).map_err(fault)?;
    }
    Ok(S_OK)
}

/// `XPackageGetCurrentProcessPackageIdentifier(size, buffer)`:
/// the synthetic session identifier; a too-small or null buffer fails
/// with `E_NOT_SUFFICIENT_BUFFER` (no used-out argument exists).
fn pkg_current_identifier(
    inner: &Arc<Mutex<Inner>>,
    args: &Win64Args,
    memory: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    if !owned(inner, args.rcx) {
        return Ok(E_INVALIDARG);
    }
    let text = SYNTHETIC_PACKAGE_IDENTIFIER;
    let required = text.len() as u64 + 1;
    // Only (size, buffer) follow `this`: there is no used-out pointer,
    // and r9 is caller garbage here (writing it faulted the guest).
    if args.r8 == 0 || args.rdx < required {
        return Ok(E_NOT_SUFFICIENT_BUFFER);
    }
    memory
        .check_write(args.r8, required as usize)
        .map_err(fault)?;
    memory
        .write_bytes(args.r8, text.as_bytes())
        .and_then(|_| memory.write_bytes(args.r8 + text.len() as u64, &[0]))
        .map_err(fault)?;
    Ok(S_OK)
}

/// Generic slot acceptors for the new classes: owned object or
/// `E_INVALIDARG`, then the fixed answer.
fn slot_ok(inner: &Arc<Mutex<Inner>>, args: &Win64Args) -> u64 {
    if owned(inner, args.rcx) {
        S_OK
    } else {
        E_INVALIDARG
    }
}

fn slot_false(inner: &Arc<Mutex<Inner>>, args: &Win64Args) -> u64 {
    if owned(inner, args.rcx) {
        0
    } else {
        E_INVALIDARG
    }
}

/// Unregister slots in this module's house shape: true (1) for a live
/// object, 0 otherwise. The callback was never registered for firing.
fn slot_unregister(inner: &Arc<Mutex<Inner>>, args: &Win64Args) -> u64 {
    if owned(inner, args.rcx) { 1 } else { 0 }
}

fn slot_not_supported(inner: &Arc<Mutex<Inner>>, args: &Win64Args) -> u64 {
    if owned(inner, args.rcx) {
        ERROR_NOT_SUPPORTED
    } else {
        E_INVALIDARG
    }
}

