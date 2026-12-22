/// Game-UI text-entry result size `(this, block, &u32 size)`: the failed
/// (cancelled) block's status, which is what the reference answers after a
/// dismissed dialog; a completed empty entry would report 1 (its NUL).
fn gameui_text_size(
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
    memory.check_write(args.r8, 4).map_err(fault)?;
    memory.write_u32(args.r8, 1).map_err(fault)?;
    Ok(S_OK)
}

/// Game-UI text-entry result `(this, block, size, buffer, &u32 used)`: the
/// cancelled block's status; Xenora shows no host dialog, so entry always
/// completes `E_ABORT` at the async slot.
fn gameui_text_result(
    inner: &Arc<Mutex<Inner>>,
    state_ref: &std::sync::Weak<ServicesState>,
    args: &Win64Args,
    memory: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    let status = async_status(inner, state_ref, args, args.rdx);
    if status != 0 {
        return Ok(status);
    }
    let used = args.get(4, memory).map_err(fault)?;
    if used != 0 {
        memory.check_write(used, 4).map_err(fault)?;
        memory.write_u32(used, 0).map_err(fault)?;
    }
    Ok(S_OK)
}

/// The signed-in offline user's XUID, derived exactly as `XUserGetId`
/// derives it (`xuser::synthetic_id`) so picker entries match. The
/// temporary find reference is released after the derivation.
fn offline_user_xuid(state_ref: &std::sync::Weak<ServicesState>) -> Result<u64, u64> {
    let Some(state) = state_ref.upgrade() else {
        return Err(E_HANDLE);
    };
    let mut users = state.xusers.lock().expect("XUser state");
    let handle = users.find_for_device_handle()?;
    let xuid = users
        .user(handle)
        .and_then(super::super::xuser::synthetic_id);
    users.release_handle(handle);
    xuid
}

/// The bounded answer one player-picker request gets.
enum PickerAnswer {
    /// The one XUID the synthetic no-UI picker selected.
    Selected(u64),
    /// Nothing selected, the documented shape of a cancelled picker.
    Nothing,
    /// The request cannot be answered honestly; the HRESULT is what the
    /// async slot returns.
    Refused(u64),
}

/// Read a caller-bounded XUID list from the guest. `count` is at most
/// `PICKER_MAX_PLAYERS` and a nonzero count always has a non-null list
/// (checked by the caller), so only guest-memory faults can fail here.
fn read_xuid_list(memory: &GuestMemory, count: u64, list: u64) -> Result<Vec<u64>, ExitReason> {
    let mut values = Vec::with_capacity(count as usize);
    for index in 0..count {
        let offset = index
            .checked_mul(8)
            .ok_or(ExitReason::MemoryFault(MemoryError::Overflow))?;
        let at = list
            .checked_add(offset)
            .ok_or(ExitReason::MemoryFault(MemoryError::Overflow))?;
        values.push(memory.read_u64(at).map_err(fault)?);
    }
    Ok(values)
}

/// Decide the synthetic no-UI picker's answer for one request. Documented
/// argument order (`XGameUiShowPlayerPickerAsync`): after `this`, block,
/// requesting user, prompt, then the selectable and preselected counts and
/// lists, minimum and maximum selection on the stack. Only the requesting
/// user and the two lists are inspected; the prompt and bounds are not
/// needed to answer.
fn picker_answer(
    state_ref: &std::sync::Weak<ServicesState>,
    args: &Win64Args,
    memory: &GuestMemory,
) -> Result<PickerAnswer, ExitReason> {
    let Some(state) = state_ref.upgrade() else {
        return Ok(PickerAnswer::Refused(E_HANDLE));
    };
    let select_count = args.get(4, memory).map_err(fault)?;
    let select_list = args.get(5, memory).map_err(fault)?;
    let preselected_count = args.get(6, memory).map_err(fault)?;
    let preselected_list = args.get(7, memory).map_err(fault)?;
    if select_count > PICKER_MAX_PLAYERS as u64 || preselected_count > PICKER_MAX_PLAYERS as u64 {
        return Ok(PickerAnswer::Refused(E_INVALIDARG));
    }
    if (select_count != 0 && select_list == 0) || (preselected_count != 0 && preselected_list == 0)
    {
        return Ok(PickerAnswer::Refused(E_INVALIDARG));
    }
    // The picker acts for the requesting user, so its XUID is the one
    // `XUserGetId` would return for that handle. No handle means the
    // default offline user, as in the find-for-device pairing.
    let xuid = if args.r8 != 0 {
        let users = state.xusers.lock().expect("XUser state");
        match users
            .user(args.r8)
            .and_then(super::super::xuser::synthetic_id)
        {
            Ok(xuid) => xuid,
            Err(_) => return Ok(PickerAnswer::Refused(E_INVALIDARG)),
        }
    } else {
        match offline_user_xuid(state_ref) {
            Ok(xuid) => xuid,
            Err(error) => return Ok(PickerAnswer::Refused(error)),
        }
    };
    let selectable = read_xuid_list(memory, select_count, select_list)?;
    let preselected = read_xuid_list(memory, preselected_count, preselected_list)?;
    // The title's own set is authoritative: confirm the offline user when
    // it was offered (or when no set was offered), else take the first
    // preselection the title itself offered, else select nothing.
    let chosen = if selectable.is_empty() || selectable.contains(&xuid) {
        Some(xuid)
    } else {
        preselected
            .into_iter()
            .find(|candidate| selectable.contains(candidate))
    };
    Ok(match chosen {
        Some(chosen) => PickerAnswer::Selected(chosen),
        None => PickerAnswer::Nothing,
    })
}

/// The selection remembered for one completed picker block, if any.
fn picker_selection(inner: &Arc<Mutex<Inner>>, block: u64) -> Option<Option<u64>> {
    inner
        .lock()
        .expect("private runtime objects")
        .picker_results
        .get(&block)
        .copied()
}

/// Whether the remembered selection is the offline user itself, so only that
/// pick counts as engagement: a friend chosen from a multiplayer list must
/// not sign anyone in.
fn picker_selected_offline_user(
    inner: &Arc<Mutex<Inner>>,
    state_ref: &std::sync::Weak<ServicesState>,
    block: u64,
) -> bool {
    let Some(Some(selected)) = picker_selection(inner, block) else {
        return false;
    };
    matches!(offline_user_xuid(state_ref), Ok(xuid) if xuid == selected)
}

/// Game-UI player-picker async `(this, block, requesting user, prompt,
/// selectable count/list, preselected count/list, min, max)`: reads the
/// bounded lists, remembers the one-player synthetic answer and completes
/// the block at once. A request outside the model (unbounded list, unknown
/// requesting user) is refused from the begin call instead of completing.
fn gameui_picker_begin(
    inner: &Arc<Mutex<Inner>>,
    state_ref: &std::sync::Weak<ServicesState>,
    args: &Win64Args,
    memory: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    if !owned(inner, args.rcx) {
        return Ok(E_INVALIDARG);
    }
    let block = args.rdx;
    if block == 0 {
        return Ok(E_INVALIDARG);
    }
    let selection = match picker_answer(state_ref, args, memory)? {
        PickerAnswer::Selected(xuid) => Some(xuid),
        PickerAnswer::Nothing => None,
        PickerAnswer::Refused(error) => return Ok(error),
    };
    {
        let mut state = inner.lock().expect("private runtime state");
        if !state.picker_results.contains_key(&block)
            && state.picker_results.len() >= PICKER_MAX_RESULTS
            && let Some(oldest) = state.picker_results.keys().next().copied()
        {
            state.picker_results.remove(&oldest);
        }
        state.picker_results.insert(block, selection);
    }
    async_complete(inner, state_ref, args, memory, block)
}

/// Game-UI player-picker result count `(this, block, &u32 count)`: the
/// number of players the synthetic picker selected for this block (0 or
/// 1), as remembered by slot 11. A block the picker never began is
/// `E_INVALIDARG`.
fn gameui_picker_count(
    inner: &Arc<Mutex<Inner>>,
    state_ref: &std::sync::Weak<ServicesState>,
    args: &Win64Args,
    memory: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    let status = async_status(inner, state_ref, args, args.rdx);
    if status != 0 {
        return Ok(status);
    }
    let Some(selection) = picker_selection(inner, args.rdx) else {
        return Ok(E_INVALIDARG);
    };
    if args.r8 == 0 {
        return Ok(E_POINTER);
    }
    memory.check_write(args.r8, 4).map_err(fault)?;
    memory
        .write_u32(args.r8, u32::from(selection.is_some()))
        .map_err(fault)?;
    Ok(S_OK)
}

/// Game-UI player-picker result
/// `(this, block, buffer_count, buffer, &u32 used)`: the selected player
/// XUIDs (the values `XUserGetId` returns, not handles) from the answer
/// slot 11 remembered, written up to the caller's buffer count; `used`
/// (optional) reports how many entries were written.
fn gameui_picker_result(
    inner: &Arc<Mutex<Inner>>,
    state_ref: &std::sync::Weak<ServicesState>,
    args: &Win64Args,
    memory: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    let status = async_status(inner, state_ref, args, args.rdx);
    if status != 0 {
        return Ok(status);
    }
    let Some(selection) = picker_selection(inner, args.rdx) else {
        return Ok(E_INVALIDARG);
    };
    let mut written: u32 = 0;
    if args.r8 > 0 {
        if args.r9 == 0 {
            return Ok(E_POINTER);
        }
        if let Some(xuid) = selection {
            memory.check_write(args.r9, 8).map_err(fault)?;
            memory.write_u64(args.r9, xuid).map_err(fault)?;
            written = 1;
        }
    }
    let used = args.get(4, memory).map_err(fault)?;
    if used != 0 {
        memory.check_write(used, 4).map_err(fault)?;
        memory.write_u32(used, written).map_err(fault)?;
    }
    Ok(S_OK)
}

/// Game-UI notification position hint `(this, position)`: the documented
/// enum (`XGameUiNotificationPositionHint`, 0-5) is accepted. Xenora shows
/// no toast notifications, so the hint has no effect - the API documents
/// that the system may ignore it - and a value outside the enum is refused.
fn gameui_notification_position(inner: &Arc<Mutex<Inner>>, args: &Win64Args) -> u64 {
    if !owned(inner, args.rcx) {
        return E_INVALIDARG;
    }
    if args.rdx > 5 {
        return E_INVALIDARG;
    }
    S_OK
}

