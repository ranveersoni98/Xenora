/// Fallback game-save initialize result `(this, block, &provider)`: the
/// opaque provider sentinel, used only when no named
/// `XGameSaveInitializeProviderResult` export is registered. When it is,
/// slot 5 aliases it and the real store provider handle flows through.
fn gamesave_init_result(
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
    memory
        .write_u64(args.r8, GAMESAVE_PROVIDER_HANDLE)
        .map_err(fault)?;
    Ok(S_OK)
}

/// Fallback game-save remaining-quota result `(this, block, &i64)`: the
/// documented quota, all free for the empty opaque provider. Used only
/// when no named `XGameSaveGetRemainingQuotaResult` export is registered;
/// aliased, the result reports the real provider's remaining quota.
fn gamesave_quota_result(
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
    memory
        .write_u64(args.r8, GAMESAVE_QUOTA_BYTES)
        .map_err(fault)?;
    Ok(S_OK)
}

