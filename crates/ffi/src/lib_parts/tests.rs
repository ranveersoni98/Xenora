    use super::*;
    use std::ptr::null_mut;

    /// The session table is process-global, so tests that fill or count it run one at a time.
    static SERIAL: Mutex<()> = Mutex::new(());

    fn serial() -> std::sync::MutexGuard<'static, ()> {
        SERIAL
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn create() -> u64 {
        let mut handle = 0;
        assert_eq!(
            unsafe { xenora_session_create(XENORA_ABI_VERSION, &mut handle) },
            XENORA_OK
        );
        assert_ne!(handle, 0);
        handle
    }

    fn inspect(handle: u64) -> (i32, u32, u32) {
        let (mut sections, mut entry) = (u32::MAX, u32::MAX);
        let status =
            unsafe { xenora_session_inspect_trusted_fixture(handle, &mut sections, &mut entry) };
        (status, sections, entry)
    }

    #[test]
    fn xinput_boundary_rejects_malformed_input_before_session_state() {
        let input = xenora_xinput_state {
            connected: 1,
            ..xenora_xinput_state::default()
        };
        assert_eq!(
            unsafe { xenora_session_send_xinput_state(0, 0, std::ptr::null()) },
            XENORA_INVALID_ARGUMENT
        );
        assert_eq!(
            unsafe { xenora_session_send_xinput_state(0, 4, &input) },
            XENORA_INVALID_ARGUMENT
        );
        let bad_connected = xenora_xinput_state {
            connected: 2,
            ..input
        };
        assert_eq!(
            unsafe { xenora_session_send_xinput_state(0, 0, &bad_connected) },
            XENORA_INVALID_ARGUMENT
        );
        let bad_reserved = xenora_xinput_state {
            reserved: [1, 0],
            ..input
        };
        assert_eq!(
            unsafe { xenora_session_send_xinput_state(0, 0, &bad_reserved) },
            XENORA_INVALID_ARGUMENT
        );
        let bad_features = xenora_xinput_state {
            features: 2,
            ..input
        };
        assert_eq!(
            unsafe { xenora_session_send_xinput_state(0, 0, &bad_features) },
            XENORA_INVALID_ARGUMENT
        );
        let battery = xenora_xinput_battery {
            present: 1,
            state: XENORA_XINPUT_BATTERY_STATE_DISCHARGING,
            level: 55,
            reserved: 0,
        };
        for bad in [
            xenora_xinput_battery {
                present: 2,
                ..battery
            },
            xenora_xinput_battery {
                state: 4,
                ..battery
            },
            xenora_xinput_battery {
                level: 101,
                ..battery
            },
            xenora_xinput_battery {
                reserved: 1,
                ..battery
            },
            xenora_xinput_battery {
                present: 0,
                level: 55,
                ..battery
            },
        ] {
            assert_eq!(
                unsafe { xenora_session_send_xinput_state_with_battery(0, 0, &input, &bad) },
                XENORA_INVALID_ARGUMENT
            );
        }
        assert_eq!(
            unsafe {
                xenora_session_send_xinput_state_with_battery(0, 0, &input, std::ptr::null())
            },
            XENORA_INVALID_ARGUMENT
        );
        let mut vibration = xenora_xinput_vibration::default();
        assert_eq!(
            unsafe { xenora_session_poll_xinput_vibration(0, 0, null_mut()) },
            XENORA_INVALID_ARGUMENT
        );
        assert_eq!(
            unsafe { xenora_session_poll_xinput_vibration(0, 4, &mut vibration) },
            XENORA_INVALID_ARGUMENT
        );
        assert_eq!(
            unsafe { xenora_session_poll_xinput_vibration(0, 0, &mut vibration) },
            XENORA_INVALID_HANDLE
        );
        assert_eq!(
            unsafe { xenora_session_send_xinput_state(0, 0, &input) },
            XENORA_INVALID_HANDLE
        );
    }

    #[test]
    fn xinput_vibration_polling_requires_a_running_loop() {
        let _serial = serial();
        let handle = create();
        let mut vibration = xenora_xinput_vibration {
            sequence: u32::MAX,
            left_motor: u16::MAX,
            right_motor: u16::MAX,
            connected: 1,
            enabled: 1,
            reserved: [1; 2],
        };
        assert_eq!(
            unsafe { xenora_session_poll_xinput_vibration(handle, 0, &mut vibration) },
            XENORA_INVALID_STATE
        );
        assert_eq!(vibration.sequence, u32::MAX);
        assert_eq!(xenora_session_destroy(handle), XENORA_OK);
    }

    #[test]
    fn host_vfs_read_errors_have_stable_statuses() {
        use std::io::ErrorKind;
        for (kind, expected) in [
            (ErrorKind::NotFound, XENORA_FILE_NOT_FOUND),
            (ErrorKind::NotADirectory, XENORA_FILE_NOT_FOUND),
            (ErrorKind::PermissionDenied, XENORA_ACCESS_DENIED),
            (ErrorKind::IsADirectory, XENORA_INVALID_ARGUMENT),
            (ErrorKind::OutOfMemory, XENORA_LIMIT_EXCEEDED),
            (ErrorKind::UnexpectedEof, XENORA_IO_ERROR),
        ] {
            assert_eq!(vfs_read_status(kind), expected);
        }
    }

    #[test]
    fn header_and_rust_constants_agree() {
        let header = include_str!("../../include/xenora.h");
        assert!(header.contains(&format!("#define XENORA_ABI_VERSION {XENORA_ABI_VERSION}u")));
        for (name, value) in [
            ("XENORA_OK", XENORA_OK),
            ("XENORA_INVALID_ARGUMENT", XENORA_INVALID_ARGUMENT),
            ("XENORA_INVALID_HANDLE", XENORA_INVALID_HANDLE),
            ("XENORA_VERSION_MISMATCH", XENORA_VERSION_MISMATCH),
            ("XENORA_INTERNAL_ERROR", XENORA_INTERNAL_ERROR),
            ("XENORA_PE_ERROR", XENORA_PE_ERROR),
            ("XENORA_LIMIT_EXCEEDED", XENORA_LIMIT_EXCEEDED),
            ("XENORA_BUFFER_TOO_SMALL", XENORA_BUFFER_TOO_SMALL),
            ("XENORA_EXECUTION_FAILED", XENORA_EXECUTION_FAILED),
            ("XENORA_INVALID_STATE", XENORA_INVALID_STATE),
            ("XENORA_FILE_NOT_FOUND", XENORA_FILE_NOT_FOUND),
            ("XENORA_ACCESS_DENIED", XENORA_ACCESS_DENIED),
            ("XENORA_IO_ERROR", XENORA_IO_ERROR),
            ("XENORA_LOOP_NONE", XENORA_LOOP_NONE as i32),
            ("XENORA_LOOP_RUNNING", XENORA_LOOP_RUNNING as i32),
            ("XENORA_LOOP_PAUSED", XENORA_LOOP_PAUSED as i32),
            ("XENORA_LOOP_FINISHED", XENORA_LOOP_FINISHED as i32),
            ("XENORA_LOOP_STOPPED", XENORA_LOOP_STOPPED as i32),
            ("XENORA_LOOP_FAILED", XENORA_LOOP_FAILED as i32),
        ] {
            assert!(header.contains(&format!("{name} = {value},")), "{name}");
        }
        for (name, value) in [
            (
                "XENORA_XINPUT_GAMEPAD_DPAD_UP",
                XENORA_XINPUT_GAMEPAD_DPAD_UP,
            ),
            (
                "XENORA_XINPUT_GAMEPAD_DPAD_DOWN",
                XENORA_XINPUT_GAMEPAD_DPAD_DOWN,
            ),
            (
                "XENORA_XINPUT_GAMEPAD_DPAD_LEFT",
                XENORA_XINPUT_GAMEPAD_DPAD_LEFT,
            ),
            (
                "XENORA_XINPUT_GAMEPAD_DPAD_RIGHT",
                XENORA_XINPUT_GAMEPAD_DPAD_RIGHT,
            ),
            ("XENORA_XINPUT_GAMEPAD_START", XENORA_XINPUT_GAMEPAD_START),
            ("XENORA_XINPUT_GAMEPAD_BACK", XENORA_XINPUT_GAMEPAD_BACK),
            (
                "XENORA_XINPUT_GAMEPAD_LEFT_THUMB",
                XENORA_XINPUT_GAMEPAD_LEFT_THUMB,
            ),
            (
                "XENORA_XINPUT_GAMEPAD_RIGHT_THUMB",
                XENORA_XINPUT_GAMEPAD_RIGHT_THUMB,
            ),
            (
                "XENORA_XINPUT_GAMEPAD_LEFT_SHOULDER",
                XENORA_XINPUT_GAMEPAD_LEFT_SHOULDER,
            ),
            (
                "XENORA_XINPUT_GAMEPAD_RIGHT_SHOULDER",
                XENORA_XINPUT_GAMEPAD_RIGHT_SHOULDER,
            ),
            ("XENORA_XINPUT_GAMEPAD_A", XENORA_XINPUT_GAMEPAD_A),
            ("XENORA_XINPUT_GAMEPAD_B", XENORA_XINPUT_GAMEPAD_B),
            ("XENORA_XINPUT_GAMEPAD_X", XENORA_XINPUT_GAMEPAD_X),
            ("XENORA_XINPUT_GAMEPAD_Y", XENORA_XINPUT_GAMEPAD_Y),
        ] {
            assert!(
                header.contains(&format!("#define {name} 0x{value:04x}u")),
                "{name}"
            );
        }
        assert!(header.contains(&format!(
            "XENORA_FIXTURE_FRAME_WIDTH {XENORA_FIXTURE_FRAME_WIDTH}u"
        )));
        assert!(header.contains(&format!(
            "XENORA_FIXTURE_FRAME_HEIGHT {XENORA_FIXTURE_FRAME_HEIGHT}u"
        )));
        assert!(header.contains(&format!(
            "XENORA_MAX_INSPECT_BYTES {XENORA_MAX_INSPECT_BYTES}u"
        )));
        assert!(header.contains(&format!(
            "XENORA_FRAME_LOOP_MAX_FRAMES {XENORA_FRAME_LOOP_MAX_FRAMES}u"
        )));
        assert!(header.contains("XENORA_NO_FRAME 0xFFFFFFFFu"));
        assert!(header.contains("XENORA_INPUT_NONE     0u"));
        assert!(header.contains("XENORA_INPUT_RIGHT    (1u << 0)"));
        assert!(header.contains("XENORA_INPUT_LEFT     (1u << 1)"));
        assert!(header.contains("XENORA_INPUT_UP       (1u << 2)"));
        assert!(header.contains("XENORA_INPUT_DOWN     (1u << 3)"));
        assert!(header.contains("XENORA_INPUT_ACTION_A (1u << 4)"));
        assert!(header.contains("XENORA_INPUT_ACTION_B (1u << 5)"));
    }

    #[test]
    fn session_inspects_the_trusted_fixture() {
        let _serial = serial();
        let handle = create();
        // Independent expectation: read straight from the fixture's COFF and optional headers.
        let lfanew = u32::from_le_bytes(FIXTURE[0x3C..0x40].try_into().unwrap()) as usize;
        let sections = u16::from_le_bytes(FIXTURE[lfanew + 6..lfanew + 8].try_into().unwrap());
        let entry = u32::from_le_bytes(FIXTURE[lfanew + 40..lfanew + 44].try_into().unwrap());
        assert_eq!(inspect(handle), (XENORA_OK, u32::from(sections), entry));
        assert_eq!(xenora_session_destroy(handle), XENORA_OK);
    }

    #[test]
    fn version_mismatch_and_null_outputs_are_rejected() {
        let _serial = serial();
        let mut handle = 7;
        assert_eq!(
            unsafe { xenora_session_create(2, &mut handle) },
            XENORA_VERSION_MISMATCH
        );
        assert_eq!(handle, 7, "output untouched on failure");
        assert_eq!(
            unsafe { xenora_session_create(1, null_mut()) },
            XENORA_INVALID_ARGUMENT
        );
        let live = create();
        let mut x = 0;
        assert_eq!(
            unsafe { xenora_session_inspect_trusted_fixture(live, null_mut(), &mut x) },
            XENORA_INVALID_ARGUMENT
        );
        xenora_session_destroy(live);
    }

    #[test]
    fn invalid_stale_and_double_destroyed_handles_are_rejected() {
        let _serial = serial();
        // 2 << 32 carries an even (retired) generation, which no live slot
        // can have; 1 << 32 would be slot 0's first-ever handle, valid
        // whenever that slot is live.
        for bogus in [0, u64::MAX, 0xFFFF_FFFF, 2 << 32] {
            assert_eq!(
                xenora_session_destroy(bogus),
                XENORA_INVALID_HANDLE,
                "{bogus:#x}"
            );
            assert_eq!(inspect(bogus), (XENORA_INVALID_HANDLE, u32::MAX, u32::MAX));
        }
        let handle = create();
        assert_eq!(xenora_session_destroy(handle), XENORA_OK);
        assert_eq!(xenora_session_destroy(handle), XENORA_INVALID_HANDLE);
        assert_eq!(inspect(handle).0, XENORA_INVALID_HANDLE);
        // Reusing the slot must not revive the old handle.
        let reused: Vec<u64> = (0..MAX_SESSIONS).map(|_| create()).collect();
        assert!(!reused.contains(&handle));
        assert_eq!(inspect(handle).0, XENORA_INVALID_HANDLE);
        for h in reused {
            xenora_session_destroy(h);
        }
    }

    #[test]
    fn repeated_and_concurrent_lifecycles_do_not_leak_slots() {
        let _serial = serial();
        let threads: Vec<_> = (0..8)
            .map(|_| {
                std::thread::spawn(|| {
                    for _ in 0..500 {
                        let mut handle = 0;
                        let status = unsafe { xenora_session_create(1, &mut handle) };
                        assert_eq!(status, XENORA_OK);
                        assert_eq!(inspect(handle).0, XENORA_OK);
                        assert_eq!(xenora_session_destroy(handle), XENORA_OK);
                    }
                })
            })
            .collect();
        for t in threads {
            t.join().unwrap();
        }
        assert!(sessions().len() <= MAX_SESSIONS);
    }

    #[test]
    fn panics_do_not_cross_the_boundary() {
        assert_eq!(guarded(|| panic!("injected")), XENORA_INTERNAL_ERROR);
    }

    #[test]
    fn fixture_run_rejects_bad_arguments_before_executing() {
        let _serial = serial();
        let handle = create();
        let (mut buf, mut w, mut h) = ([0u8; 48], 0u32, 0u32);
        let run = |session, buf: *mut u8, cap, w: *mut u32, h: *mut u32| unsafe {
            xenora_session_run_trusted_fixture(session, buf, cap, w, h)
        };
        assert_eq!(
            run(handle, buf.as_mut_ptr(), 47, &mut w, &mut h),
            XENORA_BUFFER_TOO_SMALL
        );
        assert_eq!(
            run(handle, null_mut(), 48, &mut w, &mut h),
            XENORA_INVALID_ARGUMENT
        );
        assert_eq!(
            run(handle, buf.as_mut_ptr(), 48, null_mut(), &mut h),
            XENORA_INVALID_ARGUMENT
        );
        xenora_session_destroy(handle);
        assert_eq!(
            run(handle, buf.as_mut_ptr(), 48, &mut w, &mut h),
            XENORA_INVALID_HANDLE
        );
        assert_eq!((w, h), (0, 0), "outputs untouched on failure");
        assert!(buf.iter().all(|&b| b == 0));
    }

    fn inspect_bytes(bytes: &[u8]) -> (i32, String) {
        let mut required = 0;
        let mut buf = vec![0 as std::ffi::c_char; 1];
        let status = unsafe {
            xenora_inspect_executable(
                bytes.as_ptr(),
                bytes.len() as u64,
                buf.as_mut_ptr(),
                1,
                &mut required,
            )
        };
        assert_eq!(status, XENORA_BUFFER_TOO_SMALL);
        assert_eq!(buf[0], 0, "nothing written when the buffer is too small");
        buf.resize(required as usize, 0);
        let status = unsafe {
            xenora_inspect_executable(
                bytes.as_ptr(),
                bytes.len() as u64,
                buf.as_mut_ptr(),
                required,
                &mut required,
            )
        };
        let text = unsafe { std::ffi::CStr::from_ptr(buf.as_ptr()) }
            .to_str()
            .unwrap()
            .to_owned();
        assert_eq!(text.len() as u64 + 1, required);
        (status, text)
    }

    fn compat_bytes(bytes: &[u8]) -> (i32, String) {
        let mut required = 0;
        let mut buf = vec![0 as std::ffi::c_char; 1];
        let status = unsafe {
            xenora_compat_report_executable(
                bytes.as_ptr(),
                bytes.len() as u64,
                buf.as_mut_ptr(),
                1,
                &mut required,
            )
        };
        assert_eq!(status, XENORA_BUFFER_TOO_SMALL);
        assert_eq!(buf[0], 0, "nothing written when the buffer is too small");
        buf.resize(required as usize, 0);
        let status = unsafe {
            xenora_compat_report_executable(
                bytes.as_ptr(),
                bytes.len() as u64,
                buf.as_mut_ptr(),
                required,
                &mut required,
            )
        };
        let text = unsafe { std::ffi::CStr::from_ptr(buf.as_ptr()) }
            .to_str()
            .unwrap()
            .to_owned();
        assert_eq!(text.len() as u64 + 1, required);
        (status, text)
    }

    #[test]
    fn compat_report_is_versioned_static_and_copyable() {
        let (status, json) = compat_bytes(FIXTURE);
        assert_eq!(status, XENORA_OK);
        assert!(json.starts_with("{\"schema_version\":1,"), "{json}");
        assert!(json.contains("\"status\":\"accepted\""), "{json}");
        assert!(json.contains("\"scope\":\"static_only\""), "{json}");
        assert!(
            json.contains("\"loader_validation\":\"accepted\""),
            "{json}"
        );
        assert!(json.contains("static potential blockers"), "{json}");
        assert!(!json.contains("/Users/"), "{json}");
    }

    #[test]
    fn compat_report_rejects_bad_bytes_as_structured_json() {
        let (status, json) = compat_bytes(b"not a pe file");
        assert_eq!(status, XENORA_OK, "a report was still produced");
        assert!(json.contains("\"status\":\"rejected\""), "{json}");
        assert!(
            json.contains("\"code\":\"static_probe_rejected\""),
            "{json}"
        );

        let (mut req, mut c) = (0u64, 0 as std::ffi::c_char);
        let one = [0u8];
        assert_eq!(
            unsafe {
                xenora_compat_report_executable(
                    one.as_ptr(),
                    XENORA_MAX_INSPECT_BYTES + 1,
                    &mut c,
                    1,
                    &mut req,
                )
            },
            XENORA_LIMIT_EXCEEDED
        );
        assert_eq!(
            unsafe { xenora_compat_report_executable(std::ptr::null(), 0, &mut c, 1, &mut req) },
            XENORA_INVALID_ARGUMENT
        );
    }

    #[test]
    fn inspection_reports_independently_read_facts_of_a_fixture() {
        let (status, text) = inspect_bytes(FIXTURE);
        assert_eq!(status, XENORA_OK);
        let lfanew = u32::from_le_bytes(FIXTURE[0x3C..0x40].try_into().unwrap()) as usize;
        let sections = u16::from_le_bytes(FIXTURE[lfanew + 6..lfanew + 8].try_into().unwrap());
        let entry = u32::from_le_bytes(FIXTURE[lfanew + 40..lfanew + 44].try_into().unwrap());
        assert!(text.contains(&format!("file_size: {} bytes", FIXTURE.len())));
        assert!(text.contains(&format!("entry_rva: {entry:#x}")));
        assert!(text.contains(&format!("sections ({sections}):")));
        assert!(text.contains("loader_validation: accepted"));
        assert!(
            text.contains("xenora.dll") || text.contains("1 provided by Xenora"),
            "{text}"
        );
        assert!(text.contains("nothing in this file was executed"));
        assert!(text.contains("experimental runner can attempt execution separately"));
    }

    #[test]
    fn inspection_rejects_malformed_and_oversized_input() {
        for bad in [&b""[..], b"not a pe file", &[0u8; 0x100]] {
            let (status, text) = inspect_bytes(bad);
            assert_eq!(status, XENORA_PE_ERROR, "{text}");
            assert!(text.contains("not a supported PE32+"), "{text}");
        }
        // Every truncation of a valid file yields a report and a deterministic status.
        // Some truncations currently hit a panic inside the loader's static probe
        // (probe.rs, #270); the boundary must turn it into a report.
        for len in (0..FIXTURE.len()).step_by(7) {
            let (status, text) = inspect_bytes(&FIXTURE[..len]);
            assert!(
                matches!(status, XENORA_OK | XENORA_PE_ERROR | XENORA_INTERNAL_ERROR),
                "len {len}"
            );
            assert_eq!(
                inspect_bytes(&FIXTURE[..len]),
                (status, text),
                "len {len} is deterministic"
            );
        }
        let (mut req, mut c) = (0u64, 0 as std::ffi::c_char);
        let one = [0u8];
        assert_eq!(
            unsafe {
                xenora_inspect_executable(
                    one.as_ptr(),
                    XENORA_MAX_INSPECT_BYTES + 1,
                    &mut c,
                    1,
                    &mut req,
                )
            },
            XENORA_LIMIT_EXCEEDED
        );
        assert_eq!(
            unsafe { xenora_inspect_executable(std::ptr::null(), 0, &mut c, 1, &mut req) },
            XENORA_INVALID_ARGUMENT
        );
    }

    #[test]
    fn frame_loop_rejects_bad_arguments_and_states() {
        let _serial = serial();
        let handle = create();
        assert_eq!(
            xenora_session_start_frame_loop(handle, 0),
            XENORA_INVALID_ARGUMENT
        );
        assert_eq!(
            xenora_session_start_interactive_loop(handle, 0),
            XENORA_INVALID_ARGUMENT
        );
        assert_eq!(
            xenora_session_start_frame_loop(handle, XENORA_FRAME_LOOP_MAX_FRAMES + 1),
            XENORA_INVALID_ARGUMENT
        );
        assert_eq!(
            xenora_session_start_interactive_loop(handle, XENORA_FRAME_LOOP_MAX_FRAMES + 1),
            XENORA_INVALID_ARGUMENT
        );
        assert_eq!(
            unsafe { xenora_session_send_input(handle, std::ptr::null()) },
            XENORA_INVALID_ARGUMENT
        );
        let dummy_input = xenora_input_state::default();
        assert_eq!(
            unsafe { xenora_session_send_input(handle, &dummy_input) },
            XENORA_INVALID_STATE
        );
        assert_eq!(
            unsafe { xenora_session_queue_input(handle, &dummy_input) },
            XENORA_INVALID_STATE
        );
        let mut rec_id = 0u32;
        let mut rec_rgba = [0u8; 48];
        assert_eq!(
            unsafe {
                xenora_session_get_recorded_frame(handle, 0, &mut rec_id, rec_rgba.as_mut_ptr(), 48)
            },
            XENORA_INVALID_STATE
        );
        assert_eq!(
            xenora_session_pause_frame_loop(handle),
            XENORA_INVALID_STATE
        );
        assert_eq!(
            xenora_session_resume_frame_loop(handle),
            XENORA_INVALID_STATE
        );
        assert_eq!(xenora_session_stop_frame_loop(handle), XENORA_INVALID_STATE);
        let (mut state, mut done, mut id, mut rgba) = (9, 9, 9, [0u8; 48]);
        let mut status = |h, cap| unsafe {
            xenora_session_frame_loop_status(
                h,
                &mut state,
                &mut done,
                &mut id,
                rgba.as_mut_ptr(),
                cap,
            )
        };
        assert_eq!(status(handle, 47), XENORA_BUFFER_TOO_SMALL);
        assert_eq!(status(handle, 48), XENORA_OK);
        xenora_session_destroy(handle);
        assert_eq!(status(handle, 48), XENORA_INVALID_HANDLE);
        assert_eq!((state, done, id), (XENORA_LOOP_NONE, 0, XENORA_NO_FRAME));
        assert_eq!(
            xenora_session_start_frame_loop(handle, 1),
            XENORA_INVALID_HANDLE
        );
        assert_eq!(
            xenora_session_pause_frame_loop(handle),
            XENORA_INVALID_HANDLE
        );
    }

    #[test]
    fn test_resource_management_lifecycle_and_validation() {
        let _guard = serial();
        let session = create();

        let mut res = 0u64;
        let initial = [
            255u8, 0, 0, 255, 0, 255, 0, 255, 0, 0, 255, 255, 255, 255, 255, 255,
        ];
        assert_eq!(
            unsafe { xenora_session_create_texture(session, 2, 2, initial.as_ptr(), &mut res) },
            XENORA_OK
        );
        assert_ne!(res, XENORA_NO_RESOURCE);

        // Invalid creation parameters
        let mut dummy = 0u64;
        assert_eq!(
            unsafe { xenora_session_create_texture(session, 0, 2, std::ptr::null(), &mut dummy) },
            XENORA_INVALID_ARGUMENT
        );
        assert_eq!(
            unsafe {
                xenora_session_create_texture(session, 2, 2, std::ptr::null(), std::ptr::null_mut())
            },
            XENORA_INVALID_ARGUMENT
        );

        // Query info
        let (mut r_type, mut r_w, mut r_h, mut r_flight) = (0u32, 0u32, 0u32, 0u32);
        assert_eq!(
            unsafe {
                xenora_session_resource_info(
                    session,
                    res,
                    &mut r_type,
                    &mut r_w,
                    &mut r_h,
                    &mut r_flight,
                )
            },
            XENORA_OK
        );
        assert_eq!(r_type, XENORA_RESOURCE_TYPE_TEXTURE_2D);
        assert_eq!(r_w, 2);
        assert_eq!(r_h, 2);
        assert_eq!(r_flight, 0);

        // Subregion update
        let update_pixel = [128u8, 128u8, 128u8, 255u8];
        assert_eq!(
            unsafe {
                xenora_session_update_texture(session, res, 1, 1, 1, 1, update_pixel.as_ptr(), 4)
            },
            XENORA_OK
        );

        // Out-of-bounds update
        assert_eq!(
            unsafe {
                xenora_session_update_texture(session, res, 2, 0, 1, 1, update_pixel.as_ptr(), 4)
            },
            XENORA_INVALID_ARGUMENT
        );
        assert_eq!(
            unsafe {
                xenora_session_update_texture(session, res, 0, 0, 2, 2, update_pixel.as_ptr(), 8)
            },
            XENORA_INVALID_ARGUMENT
        );

        // Destroy resource
        assert_eq!(xenora_session_destroy_resource(session, res), XENORA_OK);

        // Double destroy rejected
        assert_eq!(
            xenora_session_destroy_resource(session, res),
            XENORA_INVALID_HANDLE
        );
        // Stale handle queries rejected
        assert_eq!(
            unsafe {
                xenora_session_resource_info(
                    session,
                    res,
                    &mut r_type,
                    &mut r_w,
                    &mut r_h,
                    &mut r_flight,
                )
            },
            XENORA_INVALID_HANDLE
        );
        assert_eq!(
            unsafe {
                xenora_session_update_texture(session, res, 0, 0, 1, 1, update_pixel.as_ptr(), 4)
            },
            XENORA_INVALID_HANDLE
        );

        // Next allocation reuses slot with incremented generation
        let mut res2 = 0u64;
        assert_eq!(
            unsafe { xenora_session_create_texture(session, 4, 4, std::ptr::null(), &mut res2) },
            XENORA_OK
        );
        assert_eq!(split(res).0, split(res2).0);
        assert_ne!(split(res).1, split(res2).1);

        xenora_session_destroy(session);
    }

    #[test]
    fn test_deferred_resource_retirement_waits_for_in_flight() {
        let _guard = serial();
        let session = create();

        let mut res = 0u64;
        assert_eq!(
            unsafe { xenora_session_create_texture(session, 2, 2, std::ptr::null(), &mut res) },
            XENORA_OK
        );

        // Acquire an in-flight reference
        assert_eq!(test_acquire_resource_in_flight(session, res), Ok(()));

        let (mut r_type, mut r_w, mut r_h, mut r_flight) = (0u32, 0u32, 0u32, 0u32);
        assert_eq!(
            unsafe {
                xenora_session_resource_info(
                    session,
                    res,
                    &mut r_type,
                    &mut r_w,
                    &mut r_h,
                    &mut r_flight,
                )
            },
            XENORA_OK
        );
        assert_eq!(r_flight, 1);

        // Destroy while in flight -> marked retired
        assert_eq!(xenora_session_destroy_resource(session, res), XENORA_OK);

        // Subsequent user queries see handle as invalid
        assert_eq!(
            unsafe {
                xenora_session_resource_info(
                    session,
                    res,
                    &mut r_type,
                    &mut r_w,
                    &mut r_h,
                    &mut r_flight,
                )
            },
            XENORA_INVALID_HANDLE
        );
        assert_eq!(
            xenora_session_destroy_resource(session, res),
            XENORA_INVALID_HANDLE
        );

        // Release in flight -> slot is freed
        assert_eq!(test_release_resource_in_flight(session, res), Ok(()));

        // Slot can be reused now
        let mut res_reused = 0u64;
        assert_eq!(
            unsafe {
                xenora_session_create_texture(session, 2, 2, std::ptr::null(), &mut res_reused)
            },
            XENORA_OK
        );
        assert_eq!(split(res).0, split(res_reused).0);
        assert!(split(res_reused).1 > split(res).1);

        xenora_session_destroy(session);
    }

    fn test_slot_with_in_flight() -> Slot {
        Slot {
            generation: 3,
            frame_loop: None,
            input: input::InputHost::default(),
            resources: vec![ResourceSlot {
                generation: 1,
                resource_type: XENORA_RESOURCE_TYPE_TEXTURE_2D,
                width: 2,
                height: 2,
                pixels: vec![0; 16],
                metal_texture: None,
                in_flight: 1,
                retired: false,
            }],
            audio: AudioSubsystem::default(),
            vfs: VfsSubsystem::default(),
            staged_asset: Vec::new(),
        }
    }

    #[test]
    fn stale_release_does_not_retire_a_recreated_session_or_resource() {
        let session = 3u64 << 32;
        let resource = 1u64 << 32;
        let mut slots = vec![test_slot_with_in_flight()];

        // The slot was destroyed and recreated: the old session handle is stale.
        release_in_flight_resource(&mut slots, 1u64 << 32, resource);
        assert_eq!(slots[0].resources[0].in_flight, 1);

        // The resource slot was reused: the old resource handle is stale.
        release_in_flight_resource(&mut slots, session, 0);
        assert_eq!(slots[0].resources[0].in_flight, 1);

        // Matching handles release the reference exactly once.
        release_in_flight_resource(&mut slots, session, resource);
        assert_eq!(slots[0].resources[0].in_flight, 0);
        release_in_flight_resource(&mut slots, session, resource);
        assert_eq!(slots[0].resources[0].in_flight, 0);
    }

    #[test]
    fn in_flight_guard_releases_reference_when_render_panics() {
        let _guard = serial();
        let session = create();
        let mut resource = 0u64;
        assert_eq!(
            unsafe { xenora_session_create_texture(session, 2, 2, std::ptr::null(), &mut resource) },
            XENORA_OK
        );
        assert_eq!(test_acquire_resource_in_flight(session, resource), Ok(()));

        let panicked = std::panic::catch_unwind(|| {
            let _in_flight = InFlightGuard::new(session, resource);
            panic!("simulated render failure");
        });
        assert!(panicked.is_err());

        let (mut r_type, mut r_w, mut r_h, mut r_flight) = (0u32, 0u32, 0u32, u32::MAX);
        assert_eq!(
            unsafe {
                xenora_session_resource_info(
                    session,
                    resource,
                    &mut r_type,
                    &mut r_w,
                    &mut r_h,
                    &mut r_flight,
                )
            },
            XENORA_OK
        );
        assert_eq!(r_flight, 0);
        xenora_session_destroy(session);
    }

    #[test]
    fn poisoned_session_table_still_serves_calls() {
        let _guard = serial();
        let poisoner = std::thread::spawn(|| {
            let _slots = SESSIONS.lock().expect("session table lock");
            panic!("poison the session table");
        });
        assert!(poisoner.join().is_err());
        assert!(SESSIONS.is_poisoned());

        // Every lock now recovers the poisoned guard, so normal calls keep working.
        let session = create();
        let mut resource = 0u64;
        assert_eq!(
            unsafe { xenora_session_create_texture(session, 2, 2, std::ptr::null(), &mut resource) },
            XENORA_OK
        );
        assert_eq!(xenora_session_destroy(session), XENORA_OK);
    }

    #[test]
    fn pcm_queue_keeps_the_newest_complete_frames_after_wrap_and_overflow() {
        let _guard = serial();
        let session = create();
        assert_eq!(
            xenora_session_audio_init(session, 48_000, 2, XENORA_AUDIO_FORMAT_PCM_S16LE),
            XENORA_OK
        );
        const CAPACITY: usize = 256 * 1024;
        let source: Vec<u8> = (0..66_000_u32)
            .flat_map(|frame| [frame as u16, !(frame as u16)])
            .flat_map(u16::to_le_bytes)
            .collect();
        let (initial, additional) = source.split_at(CAPACITY);

        let submit = |bytes: &[u8]| {
            assert_eq!(
                unsafe { xenora_session_audio_submit(session, bytes.as_ptr(), bytes.len() as u64) },
                XENORA_OK
            );
        };
        let read = |output: &mut [u8]| {
            let mut actual = 0;
            assert_eq!(
                unsafe {
                    xenora_session_audio_read(
                        session,
                        output.as_mut_ptr(),
                        output.len() as u64,
                        &mut actual,
                    )
                },
                XENORA_OK
            );
            assert_eq!(actual, output.len() as u64);
        };

        submit(initial);
        let mut prefix = [0xaa; 8];
        read(&mut prefix);
        assert_eq!(prefix, source[..8]);
        submit(&additional[..16]);
        let mut output = vec![0; CAPACITY];
        read(&mut output);
        assert_eq!(output, source[16..CAPACITY + 16]);

        // A single oversized submission replaces a preexisting frame, and only
        // the source suffix survives. Total submitted counts the discarded bytes.
        submit(&initial[..4]);
        submit(&source);
        read(&mut output);
        assert_eq!(output, source[source.len() - CAPACITY..]);

        let (mut queued, mut underruns, mut total) = (99, 99, 0);
        assert_eq!(
            unsafe {
                xenora_session_audio_status(session, &mut queued, &mut underruns, &mut total)
            },
            XENORA_OK
        );
        assert_eq!(
            (queued, underruns, total),
            (0, 0, (CAPACITY + 20 + source.len()) as u64)
        );
        assert_eq!(xenora_session_destroy(session), XENORA_OK);
    }

    #[test]
    fn queued_s16_pcm_uses_controls_at_the_next_render() {
        let _guard = serial();
        let session = create();
        assert_eq!(
            xenora_session_audio_init(session, 48_000, 1, XENORA_AUDIO_FORMAT_PCM_S16LE),
            XENORA_OK
        );
        let pcm = [0xe8, 0x03, 0x18, 0xfc, 0xd0, 0x07]; // 1000, -1000, 2000
        assert_eq!(
            unsafe { xenora_session_audio_submit(session, pcm.as_ptr(), pcm.len() as u64) },
            XENORA_OK
        );

        let mut output = [0xaa; 2];
        let mut supplied = 0;
        for (gain, muted, expected) in [(1.0, 0, 1000i16), (1.0, 1, 0), (0.5, 0, 1000)] {
            assert_eq!(
                xenora_session_audio_set_volume(session, gain, muted),
                XENORA_OK
            );
            assert_eq!(
                unsafe {
                    xenora_session_audio_render(session, output.as_mut_ptr(), 2, &mut supplied)
                },
                XENORA_OK
            );
            assert_eq!(supplied, 2);
            assert_eq!(output, expected.to_le_bytes());
        }

        let (mut queued, mut underruns, mut total) = (99, 99, 0);
        assert_eq!(
            unsafe {
                xenora_session_audio_status(session, &mut queued, &mut underruns, &mut total)
            },
            XENORA_OK
        );
        assert_eq!((queued, underruns, total), (0, 0, 6));
        assert_eq!(xenora_session_destroy(session), XENORA_OK);
    }

    #[test]
    fn queued_float_pcm_retains_samples_submitted_while_muted() {
        let _guard = serial();
        let session = create();
        assert_eq!(
            xenora_session_audio_init(session, 48_000, 2, XENORA_AUDIO_FORMAT_PCM_F32LE),
            XENORA_OK
        );
        assert_eq!(xenora_session_audio_set_volume(session, 1.0, 1), XENORA_OK);
        let pcm: Vec<u8> = [0.75_f32, -0.5, f32::INFINITY, -4.0]
            .into_iter()
            .flat_map(f32::to_le_bytes)
            .collect();
        assert_eq!(
            unsafe { xenora_session_audio_submit(session, pcm.as_ptr(), pcm.len() as u64) },
            XENORA_OK
        );
        assert_eq!(xenora_session_audio_set_volume(session, 0.5, 0), XENORA_OK);

        let mut output = [0xaa; 17];
        let mut actual = 0;
        assert_eq!(
            unsafe { xenora_session_audio_read(session, output.as_mut_ptr(), 17, &mut actual) },
            XENORA_OK
        );
        assert_eq!(actual, 16);
        for (sample, expected) in output[..16]
            .as_chunks::<4>()
            .0
            .iter()
            .zip([0.375_f32, -0.25, 0.0, -1.0])
        {
            assert_eq!(*sample, expected.to_le_bytes());
        }
        assert_eq!(output[16], 0xaa);
        assert_eq!(xenora_session_destroy(session), XENORA_OK);
    }

    #[test]
    fn audio_reinit_clears_queue_and_underruns_but_preserves_controls_and_total() {
        let _guard = serial();
        let session = create();
        assert_eq!(
            xenora_session_audio_init(session, 48_000, 1, XENORA_AUDIO_FORMAT_PCM_S16LE),
            XENORA_OK
        );
        assert_eq!(xenora_session_audio_set_volume(session, 0.5, 0), XENORA_OK);
        let pcm = 1000i16.to_le_bytes();
        assert_eq!(
            unsafe { xenora_session_audio_submit(session, pcm.as_ptr(), pcm.len() as u64) },
            XENORA_OK
        );
        let mut output = [0xaa; 2];
        let mut actual = 0;
        assert_eq!(
            unsafe { xenora_session_audio_read(session, output.as_mut_ptr(), 2, &mut actual) },
            XENORA_OK
        );
        assert_eq!(actual, 2);
        assert_eq!(output, 500i16.to_le_bytes());

        let mut padding = [0xaa; 4];
        let mut supplied = 99;
        assert_eq!(
            unsafe { xenora_session_audio_render(session, padding.as_mut_ptr(), 4, &mut supplied) },
            XENORA_OK
        );
        assert_eq!(supplied, 0);
        let (mut queued, mut underruns, mut total) = (99, 99, 0);
        assert_eq!(
            unsafe {
                xenora_session_audio_status(session, &mut queued, &mut underruns, &mut total)
            },
            XENORA_OK
        );
        assert_eq!((queued, underruns, total), (0, 1, 2));

        // Reinitializing changes the frame size and clears queue/underruns; the
        // volume setting and cumulative submitted count survive.
        assert_eq!(
            xenora_session_audio_init(session, 48_000, 1, XENORA_AUDIO_FORMAT_PCM_F32LE),
            XENORA_OK
        );
        assert_eq!(
            unsafe {
                xenora_session_audio_status(session, &mut queued, &mut underruns, &mut total)
            },
            XENORA_OK
        );
        assert_eq!((queued, underruns, total), (0, 0, 2));
        let float = 1.0f32.to_le_bytes();
        assert_eq!(
            unsafe { xenora_session_audio_submit(session, float.as_ptr(), float.len() as u64) },
            XENORA_OK
        );
        let mut float_out = [0xaa; 4];
        assert_eq!(
            unsafe { xenora_session_audio_read(session, float_out.as_mut_ptr(), 4, &mut actual) },
            XENORA_OK
        );
        assert_eq!(actual, 4);
        assert_eq!(float_out, 0.5f32.to_le_bytes());

        // A second reinitialization preserves the mute state too.
        assert_eq!(xenora_session_audio_set_volume(session, 0.5, 1), XENORA_OK);
        assert_eq!(
            xenora_session_audio_init(session, 48_000, 1, XENORA_AUDIO_FORMAT_PCM_S16LE),
            XENORA_OK
        );
        assert_eq!(
            unsafe { xenora_session_audio_submit(session, pcm.as_ptr(), pcm.len() as u64) },
            XENORA_OK
        );
        assert_eq!(
            unsafe { xenora_session_audio_read(session, output.as_mut_ptr(), 2, &mut actual) },
            XENORA_OK
        );
        assert_eq!(actual, 2);
        assert_eq!(output, [0, 0]);
        assert_eq!(
            unsafe {
                xenora_session_audio_status(session, &mut queued, &mut underruns, &mut total)
            },
            XENORA_OK
        );
        assert_eq!((queued, underruns, total), (0, 0, 8));
        assert_eq!(xenora_session_destroy(session), XENORA_OK);
    }

    #[test]
    fn f32_stereo_oversized_submission_keeps_the_newest_whole_frames() {
        let _guard = serial();
        let session = create();
        assert_eq!(
            xenora_session_audio_init(session, 48_000, 2, XENORA_AUDIO_FORMAT_PCM_F32LE),
            XENORA_OK
        );
        const CAPACITY: usize = 256 * 1024;
        const FRAME: usize = 8;
        let source: Vec<u8> = (0..(CAPACITY / FRAME + 1) as u32)
            .flat_map(|frame| {
                let sample = frame as f32 / (CAPACITY / FRAME) as f32;
                [sample, -sample].into_iter().flat_map(f32::to_le_bytes)
            })
            .collect();
        assert_eq!(source.len(), CAPACITY + FRAME);
        assert_eq!(
            unsafe { xenora_session_audio_submit(session, source.as_ptr(), source.len() as u64) },
            XENORA_OK
        );
        let mut output = vec![0xaa; CAPACITY];
        let mut actual = 0;
        assert_eq!(
            unsafe {
                xenora_session_audio_read(
                    session,
                    output.as_mut_ptr(),
                    output.len() as u64,
                    &mut actual,
                )
            },
            XENORA_OK
        );
        assert_eq!(actual, CAPACITY as u64);
        assert_eq!(output, source[FRAME..]);
        let (mut queued, mut underruns, mut total) = (99, 99, 0);
        assert_eq!(
            unsafe {
                xenora_session_audio_status(session, &mut queued, &mut underruns, &mut total)
            },
            XENORA_OK
        );
        assert_eq!((queued, underruns, total), (0, 0, source.len() as u64));
        assert_eq!(xenora_session_destroy(session), XENORA_OK);
    }

    #[test]
    fn audio_render_pads_missing_frames_and_counts_only_render_shortfalls() {
        let _guard = serial();
        let session = create();
        assert_eq!(
            xenora_session_audio_init(session, 48000, 2, XENORA_AUDIO_FORMAT_PCM_S16LE),
            XENORA_OK
        );
        let frame = [1, 2, 3, 4];
        assert_eq!(
            unsafe { xenora_session_audio_submit(session, frame.as_ptr(), 4) },
            XENORA_OK
        );
        let mut output = [0xaa; 8];
        let mut supplied = 99;
        assert_eq!(
            unsafe { xenora_session_audio_render(session, output.as_mut_ptr(), 7, &mut supplied) },
            XENORA_INVALID_ARGUMENT
        );
        assert_eq!(output, [0xaa; 8]);
        assert_eq!(supplied, 99);
        assert_eq!(
            unsafe { xenora_session_audio_render(session, output.as_mut_ptr(), 8, &mut supplied) },
            XENORA_OK
        );
        assert_eq!(supplied, 4);
        assert_eq!(output, [1, 2, 3, 4, 0, 0, 0, 0]);
        assert_eq!(
            unsafe { xenora_session_audio_render(session, output.as_mut_ptr(), 8, &mut supplied) },
            XENORA_OK
        );
        assert_eq!(supplied, 0);
        assert_eq!(output, [0; 8]);
        let overflow = vec![0; 256 * 1024 + 4];
        assert_eq!(
            unsafe {
                xenora_session_audio_submit(session, overflow.as_ptr(), overflow.len() as u64)
            },
            XENORA_OK
        );
        let (mut queued, mut underruns, mut total) = (0, 0, 0);
        assert_eq!(
            unsafe {
                xenora_session_audio_status(session, &mut queued, &mut underruns, &mut total)
            },
            XENORA_OK
        );
        assert_eq!(queued, 256 * 1024);
        assert_eq!(underruns, 2);
        xenora_session_destroy(session);
    }

    #[test]
    fn float_pcm_applies_gain_and_preserves_stereo_frame_boundaries() {
        let _guard = serial();
        let session = create();
        assert_eq!(
            xenora_session_audio_init(session, 48000, 2, XENORA_AUDIO_FORMAT_PCM_F32LE),
            XENORA_OK
        );
        assert_eq!(xenora_session_audio_set_volume(session, 0.5, 0), XENORA_OK);
        let input: Vec<u8> = [1.0_f32, -0.5, f32::NAN, 4.0]
            .into_iter()
            .flat_map(f32::to_le_bytes)
            .collect();
        assert_eq!(
            unsafe { xenora_session_audio_submit(session, input.as_ptr(), 4) },
            XENORA_INVALID_ARGUMENT
        );
        assert_eq!(
            unsafe { xenora_session_audio_submit(session, input.as_ptr(), 16) },
            XENORA_OK
        );
        let mut output = [0xaa; 9];
        let mut count = 0;
        for expected in [[0.5_f32, -0.25], [0.0, 1.0]] {
            assert_eq!(
                unsafe { xenora_session_audio_read(session, output.as_mut_ptr(), 9, &mut count) },
                XENORA_OK
            );
            assert_eq!(count, 8);
            assert_eq!(&output[..4], &expected[0].to_le_bytes());
            assert_eq!(&output[4..8], &expected[1].to_le_bytes());
            assert_eq!(output[8], 0xaa);
        }
        xenora_session_destroy(session);
    }

    #[test]
    fn test_audio_subsystem_lifecycle_and_volume() {
        let _guard = serial();
        let session = create();

        assert_eq!(
            xenora_session_audio_init(session, 48000, 1, XENORA_AUDIO_FORMAT_PCM_S16LE),
            XENORA_OK
        );
        assert_eq!(
            xenora_session_audio_init(session, 0, 1, XENORA_AUDIO_FORMAT_PCM_S16LE),
            XENORA_INVALID_ARGUMENT
        );

        // Submit samples: 1000, -1000
        let pcm: [u8; 4] = [232, 3, 24, 252]; // 1000i16, -1000i16 in LE
        assert_eq!(
            unsafe { xenora_session_audio_submit(session, pcm.as_ptr(), 4) },
            XENORA_OK
        );

        let (mut q_bytes, mut underruns, mut total) = (0u32, 0u32, 0u64);
        assert_eq!(
            unsafe {
                xenora_session_audio_status(session, &mut q_bytes, &mut underruns, &mut total)
            },
            XENORA_OK
        );
        assert_eq!(q_bytes, 4);
        assert_eq!(total, 4);
        assert_eq!(underruns, 0);

        let mut read_buf = [0u8; 4];
        let mut read_count = 0u64;
        assert_eq!(
            unsafe {
                xenora_session_audio_read(session, read_buf.as_mut_ptr(), 4, &mut read_count)
            },
            XENORA_OK
        );
        assert_eq!(read_count, 4);
        assert_eq!(read_buf, pcm);

        // Volume attenuation: 50%
        assert_eq!(xenora_session_audio_set_volume(session, 0.5, 0), XENORA_OK);
        assert_eq!(
            unsafe { xenora_session_audio_submit(session, pcm.as_ptr(), 4) },
            XENORA_OK
        );
        assert_eq!(
            unsafe {
                xenora_session_audio_read(session, read_buf.as_mut_ptr(), 4, &mut read_count)
            },
            XENORA_OK
        );
        let s0 = i16::from_le_bytes([read_buf[0], read_buf[1]]);
        let s1 = i16::from_le_bytes([read_buf[2], read_buf[3]]);
        assert_eq!(s0, 500);
        assert_eq!(s1, -500);

        // Mute
        assert_eq!(xenora_session_audio_set_volume(session, 1.0, 1), XENORA_OK);
        assert_eq!(
            unsafe { xenora_session_audio_submit(session, pcm.as_ptr(), 4) },
            XENORA_OK
        );
        assert_eq!(
            unsafe {
                xenora_session_audio_read(session, read_buf.as_mut_ptr(), 4, &mut read_count)
            },
            XENORA_OK
        );
        assert_eq!(read_buf, [0, 0, 0, 0]);

        xenora_session_destroy(session);
    }

    #[test]
    fn test_vfs_sandboxing_traversal_rejection_and_file_ops() {
        let _guard = serial();
        let session = create();

        let mut file = 0u64;
        // Directory traversal rejection
        let bad_path = std::ffi::CString::new("../secret.txt").unwrap();
        assert_eq!(
            unsafe { xenora_session_vfs_open(session, bad_path.as_ptr(), 0, &mut file) },
            XENORA_INVALID_ARGUMENT
        );

        let abs_path = std::ffi::CString::new("/etc/passwd").unwrap();
        assert_eq!(
            unsafe { xenora_session_vfs_open(session, abs_path.as_ptr(), 0, &mut file) },
            XENORA_INVALID_ARGUMENT
        );

        // Open real asset fixture
        let good_path = std::ffi::CString::new("asset.bin").unwrap();
        assert_eq!(
            unsafe { xenora_session_vfs_open(session, good_path.as_ptr(), 0, &mut file) },
            XENORA_OK
        );
        assert_ne!(file, XENORA_NO_FILE);

        // Read header (4B magic 'XAST')
        let mut magic = [0u8; 4];
        let mut read_bytes = 0u64;
        assert_eq!(
            unsafe {
                xenora_session_vfs_read(session, file, magic.as_mut_ptr(), 4, &mut read_bytes)
            },
            XENORA_OK
        );
        assert_eq!(read_bytes, 4);
        assert_eq!(&magic, b"XAST");

        // Seek forward
        let mut new_pos = 0u64;
        assert_eq!(
            unsafe { xenora_session_vfs_seek(session, file, 16, XENORA_SEEK_CUR, &mut new_pos) },
            XENORA_OK
        );
        assert_eq!(new_pos, 20);

        // Close file
        assert_eq!(xenora_session_vfs_close(session, file), XENORA_OK);

        // Double close rejected
        assert_eq!(
            xenora_session_vfs_close(session, file),
            XENORA_INVALID_HANDLE
        );

        // Read on closed file rejected
        assert_eq!(
            unsafe {
                xenora_session_vfs_read(session, file, magic.as_mut_ptr(), 4, &mut read_bytes)
            },
            XENORA_INVALID_HANDLE
        );

        xenora_session_destroy(session);
    }
