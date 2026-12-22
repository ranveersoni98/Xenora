fn async_complete(
    inner: &Arc<Mutex<Inner>>,
    state_ref: &std::sync::Weak<ServicesState>,
    args: &Win64Args,
    memory: &mut GuestMemory,
    block: u64,
) -> Result<u64, ExitReason> {
    if !owned(inner, args.rcx) {
        return Ok(E_INVALIDARG);
    }
    let Some(state) = state_ref.upgrade() else {
        return Ok(E_HANDLE);
    };
    super::super::xasync::complete_native_offline(&state, memory, block, 0)
}

fn async_status(
    inner: &Arc<Mutex<Inner>>,
    state_ref: &std::sync::Weak<ServicesState>,
    args: &Win64Args,
    block: u64,
) -> u64 {
    if !owned(inner, args.rcx) {
        return E_INVALIDARG;
    }
    let Some(state) = state_ref.upgrade() else {
        return E_HANDLE;
    };
    super::super::xasync::native_offline_status(&state, block)
}

/// Complete an async slot with a specific result (the offline helpers
/// above complete with `S_OK` only).
fn async_complete_with(
    inner: &Arc<Mutex<Inner>>,
    state_ref: &std::sync::Weak<ServicesState>,
    args: &Win64Args,
    memory: &mut GuestMemory,
    block: u64,
    result: u64,
) -> Result<u64, ExitReason> {
    if !owned(inner, args.rcx) {
        return Ok(E_INVALIDARG);
    }
    let Some(state) = state_ref.upgrade() else {
        return Ok(E_HANDLE);
    };
    super::super::xasync::complete_native_offline(&state, memory, block, result)
}

/// Error-complete a ResolveIssue begin when no named export serves it.
/// The documented signature is `(user, url, block)` after `this`, so the
/// block is the third argument (`r8`), not the privilege pair's `r9`.
fn resolve_issue_fallback(
    inner: &Arc<Mutex<Inner>>,
    state_ref: &std::sync::Weak<ServicesState>,
    args: &Win64Args,
    memory: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    async_complete_with(inner, state_ref, args, memory, args.r8, E_NOTIMPL)
}

