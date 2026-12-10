// SPDX-License-Identifier: GPL-3.0-or-later

//! C-boundary contract tests for the session and frame-loop exports.
//!
//! These tests exercise the `extern "C"` surface the way a native host does:
//! null pointers, wrong ABI versions, stale handles, buffer capacities around
//! the frame size, invalid XInput wire shapes and rapid create/destroy churn.
//! They deliberately do not start a frame loop, so they run without a GPU and
//! without touching Metal; the GPU-gated loop tests live in `interactive.rs`
//! and `frame_loop.rs`.
//!
//! The process-wide session table is shared by every test in this binary, so
//! each test uses its own sessions and only asserts contracts the table
//! guarantees independently per slot.

use std::ptr::{null, null_mut};
use xenora_ffi::*;

const FRAME_BYTES: u64 = (XENORA_FIXTURE_FRAME_WIDTH * XENORA_FIXTURE_FRAME_HEIGHT * 4) as u64;

fn create() -> u64 {
    let mut session = 0;
    assert_eq!(
        unsafe { xenora_session_create(XENORA_ABI_VERSION, &mut session) },
        XENORA_OK
    );
    assert_ne!(session, 0);
    session
}

fn input() -> xenora_input_state {
    xenora_input_state {
        buttons: 0,
        stick_x: 0,
        stick_y: 0,
        mouse_dx: 0,
        mouse_dy: 0,
        mouse_buttons: 0,
        connected: 1,
        reserved: 0,
    }
}

fn xinput() -> xenora_xinput_state {
    xenora_xinput_state {
        buttons: 0,
        left_trigger: 0,
        right_trigger: 0,
        left_x: 0,
        left_y: 0,
        right_x: 0,
        right_y: 0,
        connected: 1,
        features: XENORA_XINPUT_FEATURE_VIBRATION,
        reserved: [0; 2],
    }
}

#[test]
fn abi_version_is_one() {
    assert_eq!(xenora_abi_version(), XENORA_ABI_VERSION);
}

#[test]
fn create_validates_the_output_pointer_and_version() {
    assert_eq!(
        unsafe { xenora_session_create(XENORA_ABI_VERSION, null_mut()) },
        XENORA_INVALID_ARGUMENT
    );
    let mut session = 0u64;
    assert_eq!(
        unsafe { xenora_session_create(XENORA_ABI_VERSION + 1, &mut session) },
        XENORA_VERSION_MISMATCH
    );
    assert_eq!(session, 0, "a refused create must not write a handle");
    assert_eq!(
        unsafe { xenora_session_create(0, &mut session) },
        XENORA_VERSION_MISMATCH
    );

    let live = create();
    assert_eq!(xenora_session_destroy(live), XENORA_OK);
}

#[test]
fn stale_and_unknown_handles_are_refused() {
    assert_eq!(xenora_session_destroy(0), XENORA_INVALID_HANDLE);
    assert_eq!(
        xenora_session_destroy(u64::MAX),
        XENORA_INVALID_HANDLE,
        "an arbitrary handle must never reach a slot"
    );

    let first = create();
    assert_eq!(xenora_session_destroy(first), XENORA_OK);
    assert_eq!(
        xenora_session_destroy(first),
        XENORA_INVALID_HANDLE,
        "the same handle cannot be destroyed twice"
    );

    // The freed slot may be reused; the old generation must stay invalid.
    let second = create();
    assert_ne!(first, second);
    assert_eq!(
        xenora_session_destroy(first),
        XENORA_INVALID_HANDLE,
        "a replaced generation stays stale"
    );
    assert_eq!(xenora_session_destroy(second), XENORA_OK);
}

#[test]
fn session_operations_refuse_a_stale_handle() {
    let session = create();
    assert_eq!(xenora_session_destroy(session), XENORA_OK);

    assert_eq!(xenora_session_destroy(session), XENORA_INVALID_HANDLE);
    assert_eq!(
        xenora_session_start_frame_loop(session, 1),
        XENORA_INVALID_HANDLE
    );
    assert_eq!(
        xenora_session_pause_frame_loop(session),
        XENORA_INVALID_HANDLE
    );
    assert_eq!(
        xenora_session_stop_frame_loop(session),
        XENORA_INVALID_HANDLE
    );
    assert_eq!(
        unsafe { xenora_session_send_input(session, &input()) },
        XENORA_INVALID_HANDLE
    );
    assert_eq!(
        unsafe { xenora_session_queue_input(session, &input()) },
        XENORA_INVALID_HANDLE
    );
    assert_eq!(
        unsafe { xenora_session_send_xinput_state(session, 0, &xinput()) },
        XENORA_INVALID_HANDLE
    );
    let mut state = 0u32;
    let mut completed = 0u32;
    let mut frame_id = 0u32;
    let mut rgba = [0u8; 48];
    assert_eq!(
        unsafe {
            xenora_session_frame_loop_status(
                session,
                &mut state,
                &mut completed,
                &mut frame_id,
                rgba.as_mut_ptr(),
                FRAME_BYTES,
            )
        },
        XENORA_INVALID_HANDLE
    );
}

#[test]
fn frame_loop_start_bounds_are_enforced() {
    let session = create();
    assert_eq!(
        xenora_session_start_frame_loop(session, 0),
        XENORA_INVALID_ARGUMENT,
        "a zero-frame loop is not a loop"
    );
    assert_eq!(
        xenora_session_start_interactive_loop(session, 0),
        XENORA_INVALID_ARGUMENT
    );
    assert_eq!(
        xenora_session_start_frame_loop(session, XENORA_FRAME_LOOP_MAX_FRAMES + 1),
        XENORA_INVALID_ARGUMENT
    );
    assert_eq!(
        xenora_session_start_interactive_loop(session, XENORA_FRAME_LOOP_MAX_FRAMES + 1),
        XENORA_INVALID_ARGUMENT
    );
    // The refused starts must not leave a loop behind.
    assert_eq!(
        xenora_session_pause_frame_loop(session),
        XENORA_INVALID_STATE
    );
    assert_eq!(xenora_session_destroy(session), XENORA_OK);
}

#[test]
fn loop_controls_require_a_running_loop() {
    let session = create();
    assert_eq!(
        xenora_session_pause_frame_loop(session),
        XENORA_INVALID_STATE
    );
    assert_eq!(
        xenora_session_resume_frame_loop(session),
        XENORA_INVALID_STATE
    );
    assert_eq!(
        xenora_session_stop_frame_loop(session),
        XENORA_INVALID_STATE
    );
    assert_eq!(xenora_session_destroy(session), XENORA_OK);
}

#[test]
fn status_validates_columns_and_preserves_the_buffer_without_a_loop() {
    let session = create();
    let mut state = 99u32;
    let mut completed = 99u32;
    let mut frame_id = 99u32;

    assert_eq!(
        unsafe {
            xenora_session_frame_loop_status(
                session,
                null_mut(),
                &mut completed,
                &mut frame_id,
                null_mut(),
                FRAME_BYTES,
            )
        },
        XENORA_INVALID_ARGUMENT
    );
    assert_eq!(
        unsafe {
            xenora_session_frame_loop_status(
                session,
                &mut state,
                &mut completed,
                &mut frame_id,
                null_mut(),
                FRAME_BYTES,
            )
        },
        XENORA_INVALID_ARGUMENT
    );
    // Capacity is checked before the session state but after the pointers.
    let mut rgba = [0u8; 48];
    assert_eq!(
        unsafe {
            xenora_session_frame_loop_status(
                session,
                &mut state,
                &mut completed,
                &mut frame_id,
                rgba.as_mut_ptr(),
                FRAME_BYTES - 1,
            )
        },
        XENORA_BUFFER_TOO_SMALL
    );

    rgba.fill(0xaa);
    assert_eq!(
        unsafe {
            xenora_session_frame_loop_status(
                session,
                &mut state,
                &mut completed,
                &mut frame_id,
                rgba.as_mut_ptr(),
                FRAME_BYTES,
            )
        },
        XENORA_OK
    );
    assert_eq!(state, XENORA_LOOP_NONE);
    assert_eq!(completed, 0);
    assert_eq!(frame_id, XENORA_NO_FRAME);
    assert!(
        rgba.iter().all(|&byte| byte == 0xaa),
        "no frame exists, so the output buffer must be untouched"
    );
    assert_eq!(xenora_session_destroy(session), XENORA_OK);
}

#[test]
fn recorded_frames_validate_buffers_before_state() {
    let session = create();
    let mut frame_id = 0u32;
    let mut rgba = [0u8; 48];
    assert_eq!(
        unsafe {
            xenora_session_get_recorded_frame(
                session,
                0,
                null_mut(),
                rgba.as_mut_ptr(),
                FRAME_BYTES,
            )
        },
        XENORA_INVALID_ARGUMENT
    );
    assert_eq!(
        unsafe {
            xenora_session_get_recorded_frame(
                session,
                0,
                &mut frame_id,
                rgba.as_mut_ptr(),
                FRAME_BYTES - 1,
            )
        },
        XENORA_BUFFER_TOO_SMALL
    );
    assert_eq!(
        unsafe {
            xenora_session_get_recorded_frame(
                session,
                0,
                &mut frame_id,
                rgba.as_mut_ptr(),
                FRAME_BYTES,
            )
        },
        XENORA_INVALID_STATE,
        "there is no loop to record frames"
    );
    assert_eq!(xenora_session_destroy(session), XENORA_OK);
}

#[test]
fn journal_query_requires_an_output_and_a_loop() {
    let session = create();
    let mut required = 77u64;
    assert_eq!(
        unsafe { xenora_session_frame_loop_journal(session, null_mut(), 0, null_mut()) },
        XENORA_INVALID_ARGUMENT
    );
    assert_eq!(
        unsafe { xenora_session_frame_loop_journal(session, null_mut(), 4, &mut required) },
        XENORA_INVALID_ARGUMENT
    );
    required = 77;
    assert_eq!(
        unsafe { xenora_session_frame_loop_journal(session, null_mut(), 0, &mut required) },
        XENORA_INVALID_STATE
    );
    assert_eq!(required, 0, "a failed query still reports the empty size");
    assert_eq!(xenora_session_destroy(session), XENORA_OK);
}

#[test]
fn input_exports_reject_null_pointers_and_idle_sessions() {
    let session = create();
    assert_eq!(
        unsafe { xenora_session_send_input(session, null()) },
        XENORA_INVALID_ARGUMENT
    );
    assert_eq!(
        unsafe { xenora_session_queue_input(session, null()) },
        XENORA_INVALID_ARGUMENT
    );
    assert_eq!(
        unsafe { xenora_session_send_controller_input(session, null()) },
        XENORA_INVALID_ARGUMENT
    );
    let controller = xenora_controller_input {
        state: input(),
        left_trigger: 0,
        right_trigger: 0,
    };
    assert_eq!(
        unsafe { xenora_session_send_controller_input(session, &controller) },
        XENORA_INVALID_STATE
    );
    assert_eq!(
        unsafe { xenora_session_send_input(session, &input()) },
        XENORA_INVALID_STATE
    );
    assert_eq!(
        unsafe { xenora_session_queue_input(session, &input()) },
        XENORA_INVALID_STATE
    );
    assert_eq!(xenora_session_destroy(session), XENORA_OK);
}

#[test]
fn xinput_wire_shapes_are_validated_before_the_session() {
    let session = create();
    assert_eq!(
        unsafe { xenora_session_send_xinput_state(session, 0, null()) },
        XENORA_INVALID_ARGUMENT
    );
    assert_eq!(
        unsafe { xenora_session_send_xinput_state(session, 4, &xinput()) },
        XENORA_INVALID_ARGUMENT,
        "XInput has four user slots"
    );
    let mut bad = xinput();
    bad.connected = 2;
    assert_eq!(
        unsafe { xenora_session_send_xinput_state(session, 0, &bad) },
        XENORA_INVALID_ARGUMENT
    );
    let mut bad = xinput();
    bad.features = 0x80;
    assert_eq!(
        unsafe { xenora_session_send_xinput_state(session, 0, &bad) },
        XENORA_INVALID_ARGUMENT
    );
    let mut bad = xinput();
    bad.reserved = [1, 0];
    assert_eq!(
        unsafe { xenora_session_send_xinput_state(session, 0, &bad) },
        XENORA_INVALID_ARGUMENT
    );

    let battery = xenora_xinput_battery {
        present: 1,
        state: XENORA_XINPUT_BATTERY_STATE_FULL,
        level: 100,
        reserved: 0,
    };
    assert_eq!(
        unsafe { xenora_session_send_xinput_state_with_battery(session, 0, &xinput(), null()) },
        XENORA_INVALID_ARGUMENT
    );
    let mut bad = battery;
    bad.level = 101;
    assert_eq!(
        unsafe { xenora_session_send_xinput_state_with_battery(session, 0, &xinput(), &bad) },
        XENORA_INVALID_ARGUMENT
    );
    let mut bad = battery;
    bad.present = 0;
    bad.state = XENORA_XINPUT_BATTERY_STATE_FULL;
    assert_eq!(
        unsafe { xenora_session_send_xinput_state_with_battery(session, 0, &xinput(), &bad) },
        XENORA_INVALID_ARGUMENT,
        "an absent battery requires the canonical zero state and level"
    );

    assert_eq!(
        unsafe { xenora_session_send_xinput_state(session, 0, &xinput()) },
        XENORA_INVALID_STATE
    );
    assert_eq!(
        unsafe { xenora_session_send_xinput_state_with_battery(session, 0, &xinput(), &battery) },
        XENORA_INVALID_STATE
    );
    assert_eq!(xenora_session_destroy(session), XENORA_OK);
}

#[test]
fn vibration_poll_validates_pointer_and_slot() {
    let session = create();
    let mut vibration = xenora_xinput_vibration::default();
    assert_eq!(
        unsafe { xenora_session_poll_xinput_vibration(session, 0, null_mut()) },
        XENORA_INVALID_ARGUMENT
    );
    assert_eq!(
        unsafe { xenora_session_poll_xinput_vibration(session, 4, &mut vibration) },
        XENORA_INVALID_ARGUMENT
    );
    assert_eq!(
        unsafe { xenora_session_poll_xinput_vibration(session, 0, &mut vibration) },
        XENORA_INVALID_STATE
    );
    assert_eq!(xenora_session_destroy(session), XENORA_OK);
}

#[test]
fn audio_reinit_preserves_controls_and_total() {
    let session = create();
    assert_eq!(
        xenora_session_audio_init(session, 48_000, 2, XENORA_AUDIO_FORMAT_PCM_S16LE),
        XENORA_OK
    );
    let pcm = [1u8, 0, 2, 0, 3, 0, 4, 0];
    assert_eq!(
        unsafe { xenora_session_audio_submit(session, pcm.as_ptr(), pcm.len() as u64) },
        XENORA_OK
    );
    assert_eq!(xenora_session_audio_set_volume(session, 0.25, 1), XENORA_OK);
    let (mut queued, mut underruns, mut total) = (0u32, 0u32, 0u64);
    assert_eq!(
        unsafe { xenora_session_audio_status(session, &mut queued, &mut underruns, &mut total) },
        XENORA_OK
    );
    assert_eq!((queued, total), (8, 8));

    // Re-initialization discards queued PCM and resets the underrun count,
    // but preserves volume, mute state and the cumulative submitted-byte
    // total, as documented in xenora.h.
    assert_eq!(
        xenora_session_audio_init(session, 44_100, 1, XENORA_AUDIO_FORMAT_PCM_S16LE),
        XENORA_OK
    );
    (queued, underruns, total) = (9, 9, 9);
    assert_eq!(
        unsafe { xenora_session_audio_status(session, &mut queued, &mut underruns, &mut total) },
        XENORA_OK
    );
    assert_eq!((queued, underruns, total), (0, 0, 8));

    assert_eq!(
        unsafe { xenora_session_audio_submit(session, pcm.as_ptr(), 4) },
        XENORA_OK
    );
    let mut out = [0u8; 4];
    let mut supplied = 0u64;
    assert_eq!(
        unsafe { xenora_session_audio_render(session, out.as_mut_ptr(), 4, &mut supplied) },
        XENORA_OK
    );
    assert_eq!(supplied, 4);
    assert_eq!(out, [0, 0, 0, 0], "re-init must preserve the previous mute");
    assert_eq!(xenora_session_destroy(session), XENORA_OK);
}

#[test]
fn rapid_create_destroy_churn_keeps_generations_distinct() {
    let mut previous = 0u64;
    for _ in 0..256 {
        let session = create();
        assert_ne!(session, previous, "a reused slot must bump its generation");
        assert_eq!(xenora_session_destroy(session), XENORA_OK);
        assert_eq!(xenora_session_destroy(session), XENORA_INVALID_HANDLE);
        previous = session;
    }
}
