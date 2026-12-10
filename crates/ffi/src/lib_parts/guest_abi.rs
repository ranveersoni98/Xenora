#[unsafe(no_mangle)]
pub extern "C" fn xenora_abi_version() -> u32 {
    XENORA_ABI_VERSION
}

/// # Safety
/// `out_session` must be null or valid for one aligned `u64` write.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn xenora_session_create(abi_version: u32, out_session: *mut u64) -> i32 {
    guarded(|| {
        if out_session.is_null() {
            return XENORA_INVALID_ARGUMENT;
        }
        if abi_version != XENORA_ABI_VERSION {
            return XENORA_VERSION_MISMATCH;
        }
        let Ok(mut slots) = SESSIONS.lock() else {
            return XENORA_INTERNAL_ERROR;
        };
        let index = match slots.iter().position(|slot| slot.generation % 2 == 0) {
            Some(index) => index,
            None if slots.len() < MAX_SESSIONS => {
                slots.push(Slot {
                    generation: 0,
                    frame_loop: None,
                    input: input::InputHost::default(),
                    resources: Vec::new(),
                    audio: AudioSubsystem::default(),
                    vfs: VfsSubsystem::default(),
                    staged_asset: Vec::new(),
                });
                slots.len() - 1
            }
            None => return XENORA_LIMIT_EXCEEDED,
        };
        let slot = &mut slots[index];
        slot.input = input::InputHost::default();
        slot.resources.clear();
        slot.audio = AudioSubsystem::default();
        slot.vfs = VfsSubsystem::default();
        slot.staged_asset.clear();
        // ponytail: a slot retires after 2^31 reuses instead of wrapping its generation.
        let Some(generation) = slot.generation.checked_add(1) else {
            return XENORA_LIMIT_EXCEEDED;
        };
        slot.generation = generation;
        // SAFETY: checked non-null above; the caller guarantees validity.
        unsafe { out_session.write((u64::from(generation) << 32) | index as u64) };
        XENORA_OK
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn xenora_session_destroy(session: u64) -> i32 {
    guarded(|| {
        let Ok(mut slots) = SESSIONS.lock() else {
            return XENORA_INTERNAL_ERROR;
        };
        if !is_live(&slots, session) {
            return XENORA_INVALID_HANDLE;
        }
        let slot = &mut slots[split(session).0];
        slot.generation += 1;
        let running = slot.frame_loop.take();
        slot.input = input::InputHost::default();
        slot.resources.clear();
        slot.audio = AudioSubsystem::default();
        slot.vfs = VfsSubsystem::default();
        slot.staged_asset.clear();
        drop(slots);
        // Stop and join the guest thread without holding the session table.
        if let Some(running) = running {
            running.stop();
        }
        XENORA_OK
    })
}

/// The live session's frame loop, or the status to return.
fn session_loop(session: u64) -> Result<Option<Arc<FrameLoop>>, i32> {
    let slots = SESSIONS.lock().map_err(|_| XENORA_INTERNAL_ERROR)?;
    if !is_live(&slots, session) {
        return Err(XENORA_INVALID_HANDLE);
    }
    Ok(slots[split(session).0].frame_loop.clone())
}

#[unsafe(no_mangle)]
pub extern "C" fn xenora_session_start_frame_loop(session: u64, frame_count: u32) -> i32 {
    guarded(|| {
        if !(1..=XENORA_FRAME_LOOP_MAX_FRAMES).contains(&frame_count) {
            return XENORA_INVALID_ARGUMENT;
        }
        let Ok(mut slots) = SESSIONS.lock() else {
            return XENORA_INTERNAL_ERROR;
        };
        if !is_live(&slots, session) {
            return XENORA_INVALID_HANDLE;
        }
        let slot = &mut slots[split(session).0];
        if slot.frame_loop.is_some() {
            return XENORA_INVALID_STATE;
        }
        slot.frame_loop = Some(FrameLoop::start(frame_count, false));
        XENORA_OK
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn xenora_session_start_interactive_loop(session: u64, frame_count: u32) -> i32 {
    guarded(|| {
        if !(1..=XENORA_FRAME_LOOP_MAX_FRAMES).contains(&frame_count) {
            return XENORA_INVALID_ARGUMENT;
        }
        let Ok(mut slots) = SESSIONS.lock() else {
            return XENORA_INTERNAL_ERROR;
        };
        if !is_live(&slots, session) {
            return XENORA_INVALID_HANDLE;
        }
        let slot = &mut slots[split(session).0];
        if slot.frame_loop.is_some() {
            return XENORA_INVALID_STATE;
        }
        slot.frame_loop = Some(FrameLoop::start(frame_count, true));
        XENORA_OK
    })
}

/// # Safety
/// `input` must be a valid pointer to an initialized `xenora_input_state`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn xenora_session_send_input(
    session: u64,
    input: *const frame_loop::InputState,
) -> i32 {
    guarded(|| {
        if input.is_null() {
            return XENORA_INVALID_ARGUMENT;
        }
        let input_val = unsafe { *input };
        match session_loop(session) {
            Ok(Some(running)) => {
                running.send_input(input_val);
                XENORA_OK
            }
            Ok(None) => XENORA_INVALID_STATE,
            Err(status) => status,
        }
    })
}

/// # Safety
/// `input` must be a valid pointer to an initialized `xenora_controller_input`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn xenora_session_send_controller_input(
    session: u64,
    input: *const frame_loop::ControllerInput,
) -> i32 {
    guarded(|| {
        if input.is_null() {
            return XENORA_INVALID_ARGUMENT;
        }
        let input = unsafe { *input };
        match session_loop(session) {
            Ok(Some(running)) => {
                running.send_controller_input(input);
                XENORA_OK
            }
            Ok(None) => XENORA_INVALID_STATE,
            Err(status) => status,
        }
    })
}

/// # Safety
/// `input` must be a valid pointer to an initialized `xenora_xinput_state`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn xenora_session_send_xinput_state(
    session: u64,
    user_index: u32,
    input: *const frame_loop::XInputSnapshot,
) -> i32 {
    guarded(|| {
        if input.is_null() {
            return XENORA_INVALID_ARGUMENT;
        }
        let input = unsafe { *input };
        if user_index >= 4 || !input.valid_wire_shape() {
            return XENORA_INVALID_ARGUMENT;
        }
        match session_loop(session) {
            Ok(Some(running)) if running.send_xinput(user_index, input) => XENORA_OK,
            Ok(_) => XENORA_INVALID_STATE,
            Err(status) => status,
        }
    })
}

/// Atomically replace one XInput snapshot and its host battery evidence.
///
/// # Safety
/// `input` and `battery` must be valid pointers to initialized structures.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn xenora_session_send_xinput_state_with_battery(
    session: u64,
    user_index: u32,
    input: *const frame_loop::XInputSnapshot,
    battery: *const frame_loop::XInputBattery,
) -> i32 {
    guarded(|| {
        if input.is_null() || battery.is_null() {
            return XENORA_INVALID_ARGUMENT;
        }
        let input = unsafe { *input };
        let battery = unsafe { *battery };
        if user_index >= 4 || !input.valid_wire_shape() || !battery.valid_wire_shape() {
            return XENORA_INVALID_ARGUMENT;
        }
        match session_loop(session) {
            Ok(Some(running)) if running.send_xinput_with_battery(user_index, input, battery) => {
                XENORA_OK
            }
            Ok(_) => XENORA_INVALID_STATE,
            Err(status) => status,
        }
    })
}

/// # Safety
/// `output` must be a valid pointer to one writable `xenora_xinput_vibration`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn xenora_session_poll_xinput_vibration(
    session: u64,
    user_index: u32,
    output: *mut frame_loop::XInputVibration,
) -> i32 {
    guarded(|| {
        if output.is_null() || user_index >= 4 {
            return XENORA_INVALID_ARGUMENT;
        }
        match session_loop(session) {
            Ok(Some(running)) => {
                let Some(command) = running.xinput_vibration(user_index) else {
                    return XENORA_INVALID_ARGUMENT;
                };
                unsafe { output.write(command) };
                XENORA_OK
            }
            Ok(None) => XENORA_INVALID_STATE,
            Err(status) => status,
        }
    })
}

/// # Safety
/// `input` must be a valid pointer to an initialized `xenora_input_state`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn xenora_session_queue_input(
    session: u64,
    input: *const frame_loop::InputState,
) -> i32 {
    guarded(|| {
        if input.is_null() {
            return XENORA_INVALID_ARGUMENT;
        }
        let input_val = unsafe { *input };
        match session_loop(session) {
            Ok(Some(running)) => {
                running.queue_input(input_val);
                XENORA_OK
            }
            Ok(None) => XENORA_INVALID_STATE,
            Err(status) => status,
        }
    })
}

fn set_paused(session: u64, paused: bool) -> i32 {
    guarded(|| match session_loop(session) {
        Ok(Some(running)) if running.set_paused(paused) => XENORA_OK,
        Ok(_) => XENORA_INVALID_STATE,
        Err(status) => status,
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn xenora_session_pause_frame_loop(session: u64) -> i32 {
    set_paused(session, true)
}

#[unsafe(no_mangle)]
pub extern "C" fn xenora_session_resume_frame_loop(session: u64) -> i32 {
    set_paused(session, false)
}

#[unsafe(no_mangle)]
pub extern "C" fn xenora_session_stop_frame_loop(session: u64) -> i32 {
    guarded(|| match session_loop(session) {
        Ok(Some(running)) => {
            running.stop();
            XENORA_OK
        }
        Ok(None) => XENORA_INVALID_STATE,
        Err(status) => status,
    })
}

/// # Safety
/// Each `u32` output must be null or valid for one aligned write; `out_rgba` must be
/// null or valid for `capacity` byte writes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn xenora_session_frame_loop_status(
    session: u64,
    out_state: *mut u32,
    out_completed: *mut u32,
    out_frame_id: *mut u32,
    out_rgba: *mut u8,
    capacity: u64,
) -> i32 {
    guarded(|| {
        if out_state.is_null()
            || out_completed.is_null()
            || out_frame_id.is_null()
            || out_rgba.is_null()
        {
            return XENORA_INVALID_ARGUMENT;
        }
        if capacity < frame_loop::FRAME_BYTES as u64 {
            return XENORA_BUFFER_TOO_SMALL;
        }
        let running = match session_loop(session) {
            Ok(running) => running,
            Err(status) => return status,
        };
        let (state, completed, latest) = match running {
            Some(running) => {
                let snapshot = running.snapshot();
                (snapshot.status, snapshot.completed, snapshot.latest)
            }
            None => (XENORA_LOOP_NONE, 0, None),
        };
        // SAFETY: all outputs checked non-null and `out_rgba` at least FRAME_BYTES long.
        unsafe {
            out_state.write(state);
            out_completed.write(completed);
            match latest {
                Some((id, pixels)) => {
                    out_frame_id.write(id);
                    std::ptr::copy_nonoverlapping(
                        pixels.as_ptr(),
                        out_rgba,
                        frame_loop::FRAME_BYTES,
                    );
                }
                None => out_frame_id.write(XENORA_NO_FRAME),
            }
        }
        XENORA_OK
    })
}

/// # Safety
/// `out_frame_id` must be valid for one aligned write; `out_rgba` must be valid
/// for `capacity` byte writes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn xenora_session_get_recorded_frame(
    session: u64,
    frame_index: u32,
    out_frame_id: *mut u32,
    out_rgba: *mut u8,
    capacity: u64,
) -> i32 {
    guarded(|| {
        if out_frame_id.is_null() || out_rgba.is_null() {
            return XENORA_INVALID_ARGUMENT;
        }
        if capacity < frame_loop::FRAME_BYTES as u64 {
            return XENORA_BUFFER_TOO_SMALL;
        }
        let running = match session_loop(session) {
            Ok(Some(running)) => running,
            Ok(None) => return XENORA_INVALID_STATE,
            Err(status) => return status,
        };
        let Some((id, pixels)) = running.get_recorded_frame(frame_index as usize) else {
            return XENORA_INVALID_ARGUMENT;
        };
        // SAFETY: checked non-null and capacity >= FRAME_BYTES
        unsafe {
            out_frame_id.write(id);
            std::ptr::copy_nonoverlapping(pixels.as_ptr(), out_rgba, frame_loop::FRAME_BYTES);
        }
        XENORA_OK
    })
}

/// # Safety
/// `out_required` must be valid for an aligned write. `out_records` may be null
/// only for a zero-capacity query. Otherwise it must be valid for `capacity`
/// byte writes and not overlap `out_required`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn xenora_session_frame_loop_journal(
    session: u64,
    out_records: *mut u8,
    capacity: u64,
    out_required: *mut u64,
) -> i32 {
    guarded(|| {
        if out_required.is_null() || (capacity != 0 && out_records.is_null()) {
            return XENORA_INVALID_ARGUMENT;
        }
        // SAFETY: out_required is non-null and the caller guarantees validity.
        unsafe { out_required.write(0) };
        let running = match session_loop(session) {
            Ok(Some(running)) => running,
            Ok(None) => return XENORA_INVALID_STATE,
            Err(status) => return status,
        };
        let Some(records) = running.verified_journal() else {
            return XENORA_INVALID_STATE;
        };
        let length = records.len();
        // SAFETY: the same output pointer was checked above.
        unsafe { out_required.write(length as u64) };
        if capacity < length as u64 {
            return XENORA_BUFFER_TOO_SMALL;
        }
        if length != 0 {
            // SAFETY: for a nonempty copy capacity is sufficient and out_records is non-null.
            unsafe { std::ptr::copy_nonoverlapping(records.as_ptr(), out_records, length) };
        }
        XENORA_OK
    })
}
