/// `XUserCompare(user_a, user_b)`: the public API's 32-bit `int` ordering
/// (-1/0/1). Handles for the same user compare equal by local id, exactly
/// as the named export does; handles this process does not know fall back
/// to raw handle ordering.
fn user_compare(
    inner: &Arc<Mutex<Inner>>,
    state_ref: &std::sync::Weak<ServicesState>,
    args: &Win64Args,
) -> u64 {
    if !owned(inner, args.rcx) {
        return E_INVALIDARG;
    }
    let Some(state) = state_ref.upgrade() else {
        return E_HANDLE;
    };
    state
        .xusers
        .lock()
        .expect("XUser state")
        .compare_handles(args.rdx, args.r8)
}

/// `XUserRegisterForChangeEvent(queue, context, callback, &token)`: hands
/// back a token. Xenora never changes its local user set underneath a title,
/// so the callback is never invoked, matching the references' offline rule.
fn register_change_event(
    inner: &Arc<Mutex<Inner>>,
    args: &Win64Args,
    memory: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    register_token_at(inner, args, memory, 4)
}

/// Shared register-for-change shape: the token out-pointer sits at argument
/// `out_index` (0 = `this`). The callback is never invoked, because the
/// thing it watches never changes in this session.
fn register_token_at(
    inner: &Arc<Mutex<Inner>>,
    args: &Win64Args,
    memory: &mut GuestMemory,
    out_index: usize,
) -> Result<u64, ExitReason> {
    if !owned(inner, args.rcx) {
        return Ok(E_INVALIDARG);
    }
    let output = args.get(out_index, memory).map_err(fault)?;
    if output == 0 {
        return Ok(E_POINTER);
    }
    memory.check_write(output, 8).map_err(fault)?;
    let token = {
        let mut inner = inner.lock().expect("private runtime state");
        let token = inner.next_token;
        inner.next_token = token.wrapping_add(1).max(1);
        token
    };
    memory.write_u64(output, token).map_err(fault)?;
    Ok(S_OK)
}

/// `XUserGetState(user, &state)`: 0 (signed in) for any handle — the
/// reference model ignores the handle entirely, and only a null output
/// pointer is refused (`E_POINTER`). No user-table presence is claimed.
fn user_get_state(
    inner: &Arc<Mutex<Inner>>,
    args: &Win64Args,
    memory: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    if !owned(inner, args.rcx) {
        return Ok(E_INVALIDARG);
    }
    let output = args.r8;
    if output == 0 {
        return Ok(E_POINTER);
    }
    memory.check_write(output, 4).map_err(fault)?;
    memory.write_u32(output, 0).map_err(fault)?;
    Ok(S_OK)
}

/// Write a NUL-terminated string the way the runtime's path getters do:
/// report the required size through `used` when supplied, and fail with
/// `E_NOT_SUFFICIENT_BUFFER` when the buffer cannot hold text plus NUL.
fn write_guest_cstr(
    memory: &mut GuestMemory,
    size: u64,
    buffer: u64,
    used: u64,
    text: &str,
) -> Result<u64, ExitReason> {
    let required = text.len() as u64 + 1;
    if used != 0 {
        memory.check_write(used, 8).map_err(fault)?;
        memory.write_u64(used, required).map_err(fault)?;
    }
    if buffer == 0 {
        return Ok(E_INVALIDARG);
    }
    if size < required {
        return Ok(E_NOT_SUFFICIENT_BUFFER);
    }
    memory
        .check_write(buffer, required as usize)
        .map_err(fault)?;
    memory
        .write_bytes(buffer, text.as_bytes())
        .and_then(|_| memory.write_bytes(buffer + text.len() as u64, &[0]))
        .map_err(fault)?;
    Ok(S_OK)
}

