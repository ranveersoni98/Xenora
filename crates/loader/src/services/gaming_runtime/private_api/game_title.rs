/// `XGameGetTitleId(&u32)` slot: the synthetic session identifier (see
/// `SYNTHETIC_TITLE_ID`); null out is `E_INVALIDARG`, as the reference
/// `put` answers. The relaunch slot beside it stays a stub: Xenora never
/// relaunches the guest process.
fn game_title_id(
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
    memory.check_write(args.rdx, 4).map_err(fault)?;
    memory
        .write_u32(args.rdx, SYNTHETIC_TITLE_ID)
        .map_err(fault)?;
    Ok(S_OK)
}

/// `XGameIsFeatureAvailable(feature)`: 1 only for the reference model's
/// advertised list (`FEATURE_AVAILABLE`).
fn game_feature_available(inner: &Arc<Mutex<Inner>>, args: &Win64Args) -> u64 {
    if !owned(inner, args.rcx) {
        return E_INVALIDARG;
    }
    u64::from(FEATURE_AVAILABLE.contains(&(args.rdx as u32)))
}

/// `XUserFindUserForDevice(device, &user)` (device-class slot 3):
/// returns the offline signed-in user for *any* device. In the reference
/// offline model (macbox/xcl) the "press A" screen pairs any device to
/// the sole signed-in user, so the former documented not-found answer
/// (`0x89245104`, out untouched) stranded titles polling association
/// before their first press; the device argument is never dereferenced.
/// The handle comes from the same `XUsers` state the named
/// `XUserFindUserForDevice` export serves, so both paths return the
/// same singleton handle. A null out-pointer is `E_POINTER`, as in the
/// sibling private getters.
fn user_find_for_device(
    inner: &Arc<Mutex<Inner>>,
    state_ref: &std::sync::Weak<ServicesState>,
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
    memory.check_write(output, 8).map_err(fault)?;
    let Some(state) = state_ref.upgrade() else {
        return Ok(E_HANDLE);
    };
    let handle = {
        let mut users = state.xusers.lock().expect("XUser state");
        match users.find_for_device_handle() {
            Ok(handle) => handle,
            Err(error) => return Ok(error),
        }
    };
    memory.write_u64(output, handle).map_err(fault)?;
    Ok(S_OK)
}

