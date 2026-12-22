    #[test]
    fn stubbed_async_begins_error_complete_so_pollers_terminate() {
        let (_state, registry, _private, mut memory) = setup();

        // User slot 16 gamer-picture begin (block = r9), then its
        // size/result companions (block = rdx) report the stored error
        // instead of leaving the block pending.
        let user = acquire_pair(&registry, &mut memory, &USER_CLASS, &USER_CLASS);
        assert_eq!(
            dispatch_slot(&registry, &mut memory, user, 16, 0xdead_beef, 0, 0x10900, 0),
            S_OK
        );
        assert_eq!(
            dispatch_slot(&registry, &mut memory, user, 17, 0x10900, 0x10910, 0, 0),
            E_NOTIMPL
        );
        assert_eq!(
            dispatch_slot(&registry, &mut memory, user, 18, 0x10900, 0, 0x10910, 0),
            E_NOTIMPL
        );

        // Package slots 37/38 mount-with-UI (block = r8 at begin).
        let package = acquire_pair(&registry, &mut memory, &PACKAGE_CLASS, &PACKAGE_IID);
        assert_eq!(
            dispatch_slot(&registry, &mut memory, package, 37, 0, 0x10940, 0, 0),
            S_OK
        );
        assert_eq!(
            dispatch_slot(&registry, &mut memory, package, 38, 0x10940, 0x10950, 0, 0),
            E_NOTIMPL
        );

        // GameSave async begins (delete 11, read 21, submit 28) no
        // longer belong here: they alias the named exports against the
        // real store (a missing blob answers blob-not-found, not
        // E_NOTIMPL) and are covered by
        // `gamesave_private_read_and_enumeration_use_the_named_store`.
    }

    #[test]
    fn resolve_privilege_slots_complete_at_once() {
        let (_state, registry, _private, mut memory) = setup();
        // User slots 21/22 (XUserResolvePrivilegeAsync/Result): slot
        // shape `(this, handle, options, privilege, block)` puts the
        // block on the first stack argument. The begin completes S_OK
        // (privilege 254 granted, as XUserCheckPrivilege answers) and
        // the result slot reports the stored status.
        let user = acquire_pair(&registry, &mut memory, &USER_CLASS, &USER_CLASS);
        assert_eq!(
            dispatch_slot(
                &registry,
                &mut memory,
                user,
                21,
                0xdead_beef,
                0,
                254,
                0x10b00
            ),
            S_OK
        );
        assert_eq!(
            dispatch_slot(&registry, &mut memory, user, 22, 0x10b00, 0, 0, 0),
            S_OK
        );
    }

    #[test]
    fn store_class_is_served_with_opaque_context_and_no_more_pages() {
        let (_state, registry, _private, mut memory) = setup();
        let object = acquire_pair(&registry, &mut memory, &STORE_CLASS, &STORE_IID_2026);
        assert_vtable_complete(&memory, object, STORE_VTABLE_SLOTS);
        let durables = acquire_pair(&registry, &mut memory, &STORE_CLASS, &STORE_DURABLES_IID);
        assert_vtable_complete(&memory, durables, STORE_VTABLE_SLOTS);
        // Slot 3 (0x18) create context through the user out-pointer.
        assert_eq!(
            dispatch_slot(&registry, &mut memory, object, 3, 0, 0x10110, 0, 0),
            S_OK
        );
        let context = memory.read_u64(0x10110).unwrap();
        assert_eq!(context, STORE_CONTEXT_HANDLE);
        // Slot 16 (0x80) has-more-pages: empty enumeration, false.
        assert_eq!(
            dispatch_slot(&registry, &mut memory, object, 16, context, 0, 0, 0),
            0
        );
    }

    #[test]
    fn game_title_class_is_served_and_reports_the_synthetic_title_id() {
        let (_state, registry, _private, mut memory) = setup();
        let object = acquire_pair(&registry, &mut memory, &GAME_TITLE_CLASS, &GAME_TITLE_IID);
        assert_vtable_complete(&memory, object, GAME_TITLE_VTABLE_SLOTS);
        // Slot 3 (0x18) title id.
        assert_eq!(
            dispatch_slot(&registry, &mut memory, object, 3, 0x10110, 0, 0, 0),
            S_OK
        );
        assert_eq!(memory.read_u32(0x10110).unwrap(), SYNTHETIC_TITLE_ID);
    }

    #[test]
    fn game_features_class_is_served_and_advertises_the_reference_list() {
        let (_state, registry, _private, mut memory) = setup();
        let object = acquire_pair(
            &registry,
            &mut memory,
            &GAME_FEATURES_CLASS,
            &GAME_FEATURES_CLASS,
        );
        assert_vtable_complete(&memory, object, GAME_FEATURES_VTABLE_SLOTS);
        // Slot 3 (0x18) is-feature-available, reference advertising list.
        for (feature, expected) in [(5_u64, 1_u64), (13, 1), (17, 0), (20, 1), (21, 0)] {
            assert_eq!(
                dispatch_slot(&registry, &mut memory, object, 3, feature, 0, 0, 0),
                expected,
                "feature {feature}"
            );
        }
    }

    #[test]
    fn game_invites_class_is_served_and_registers_a_token() {
        let (_state, registry, _private, mut memory) = setup();
        let object = acquire_pair(
            &registry,
            &mut memory,
            &GAME_INVITES_CLASS,
            &GAME_INVITES_CLASS,
        );
        assert_vtable_complete(&memory, object, GAME_INVITES_VTABLE_SLOTS);
        // Slot 3 (0x18) register: token out is the first stack argument.
        assert_eq!(
            dispatch_slot(&registry, &mut memory, object, 3, 0, 0, 0, 0x10110),
            S_OK
        );
        let token = memory.read_u64(0x10110).unwrap();
        assert_ne!(token, 0);
        // Slot 4 (0x20) unregister: true for a live object.
        assert_eq!(
            dispatch_slot(&registry, &mut memory, object, 4, token, 1, 0, 0),
            1
        );
    }

    #[test]
    fn game_events_class_is_served_and_accepts_written_events() {
        let (_state, registry, _private, mut memory) = setup();
        let object = acquire_pair(
            &registry,
            &mut memory,
            &GAME_EVENTS_CLASS,
            &GAME_EVENTS_CLASS,
        );
        assert_vtable_complete(&memory, object, GAME_EVENTS_VTABLE_SLOTS);
        // Slot 3 (0x18) write-event: accepted and dropped offline.
        assert_eq!(
            dispatch_slot(&registry, &mut memory, object, 3, 0, 0, 0, 0),
            S_OK
        );
    }

    #[test]
    fn display_shell_class_is_served_and_refuses_uri_launch() {
        let (_state, registry, _private, mut memory) = setup();
        let object = acquire_pair(
            &registry,
            &mut memory,
            &DISPLAY_SHELL_CLASS,
            &DISPLAY_SHELL_CLASS,
        );
        assert_vtable_complete(&memory, object, DISPLAY_SHELL_VTABLE_SLOTS);
        // Slot 3 (0x18) launch URI: not-supported in this model.
        assert_eq!(
            dispatch_slot(&registry, &mut memory, object, 3, 0, 0x10110, 0, 0),
            ERROR_NOT_SUPPORTED
        );
        // Slot 4 (0x20) acquire deferral: opaque handle out.
        assert_eq!(
            dispatch_slot(&registry, &mut memory, object, 4, 0x10110, 0, 0, 0),
            S_OK
        );
        assert_eq!(memory.read_u64(0x10110).unwrap(), DISPLAY_DEFERRAL_HANDLE);
    }

    #[test]
    fn display_capture_class_is_served_and_refuses_screenshots() {
        let (_state, registry, _private, mut memory) = setup();
        let object = acquire_pair(
            &registry,
            &mut memory,
            &DISPLAY_CAPTURE_CLASS,
            &DISPLAY_CAPTURE_IID_2026,
        );
        assert_vtable_complete(&memory, object, DISPLAY_CAPTURE_VTABLE_SLOTS);
        // Slot 5 (0x28) take screenshot: capture unavailable here.
        assert_eq!(
            dispatch_slot(&registry, &mut memory, object, 5, 0, 0, 0, 0),
            ERROR_NOT_SUPPORTED
        );
    }

    #[test]
    fn user_gamertag_class_is_served_as_a_four_slot_object() {
        let (_state, registry, _private, mut memory) = setup();
        let object = acquire_pair(&registry, &mut memory, &USER_CLASS, &USER_GAMERTAG_IID);
        assert_vtable_complete(&memory, object, USER_GAMERTAG_VTABLE_SLOTS);
    }

    #[test]
    fn user_device_class_is_served_and_pairs_any_device_with_the_offline_user() {
        let (state, registry, _private, mut memory) = setup();
        let object = acquire_pair(&registry, &mut memory, &USER_DEVICE_CLASS, &USER_DEVICE_IID);
        assert_vtable_complete(&memory, object, USER_DEVICE_VTABLE_SLOTS);
        // Slot 3 (0x18) find-user-for-device: any device — here an
        // arbitrary unmapped pointer value, never dereferenced — pairs
        // with the offline user (the reference "press A" model), so the
        // out handle is written and `S_OK` returned instead of the
        // former not-found error. A repeat find returns the same
        // singleton handle, and a null out-pointer is `E_POINTER`.
        assert_eq!(
            dispatch_slot(
                &registry,
                &mut memory,
                object,
                3,
                0xdead_0000,
                0x10110,
                0,
                0
            ),
            S_OK
        );
        let paired = memory.read_u64(0x10110).unwrap();
        assert_ne!(paired, 0);
        assert_eq!(
            dispatch_slot(&registry, &mut memory, object, 3, 0, 0x10118, 0, 0),
            S_OK
        );
        assert_eq!(memory.read_u64(0x10118).unwrap(), paired);
        assert_eq!(
            dispatch_slot(&registry, &mut memory, object, 3, 0, 0, 0, 0),
            E_POINTER
        );
        // Slot 4 (0x20) register association-changed:
        // `(this, queue, context, callback, &token)`. With the named
        // export registered (the standard services in `setup`), the
        // slot aliases it, so a null callback is the named handler's
        // `E_INVALIDARG` and a real `(queue, context, callback)` is
        // stored in the `XUsers` association registry — not discarded
        // behind a token-only stub.
        assert_eq!(
            dispatch_slot(&registry, &mut memory, object, 4, 0, 0xabc, 0, 0x10120),
            E_INVALIDARG
        );
        assert_eq!(
            dispatch_slot(&registry, &mut memory, object, 4, 0, 0xabc, 0x5000, 0x10120),
            S_OK
        );
        let token = memory.read_u64(0x10120).unwrap();
        assert_ne!(token, 0);

        // The stored callback fires on association: noting a device
        // before sign-in only records it (no user to associate yet,
        // nothing queued), then the named sign-in (`XUserAddResult`)
        // associates the noted device and queues the delivery.
        let port_empty = |state: &ServicesState| {
            let mut queues = state.gdk_queues.lock().unwrap();
            let queue = queues.ensure_process_queue();
            queues.port_is_empty(queue, 1).unwrap()
        };
        assert!(
            state
                .xusers
                .lock()
                .unwrap()
                .note_gamepad_device([7u8; 32])
                .is_empty()
        );
        assert!(port_empty(&state));
        let block = 0x10300;
        let output = 0x10380;
        memory.write_u64(block, 0).unwrap();
        assert_eq!(
            call(&registry, &mut memory, "XUserAddAsync", [0, block, 0, 0]),
            S_OK
        );
        assert_eq!(
            call(
                &registry,
                &mut memory,
                "XUserAddResult",
                [block, output, 0, 0]
            ),
            S_OK
        );
        assert!(!port_empty(&state));

        // Slot 5 (0x28) unregister association-changed: `(this,
        // token)` aliases the named unregister, which removes the
        // registration and cancels its still-queued delivery.
        assert_eq!(
            dispatch_slot(&registry, &mut memory, object, 5, token, 0, 0, 0),
            1
        );
        assert!(port_empty(&state));
    }

    #[test]
    fn xuserdev_log_gate_accepts_only_the_literal_one() {
        assert!(xuserdev_log_value(Some(std::ffi::OsStr::new("1"))));
        assert!(!xuserdev_log_value(Some(std::ffi::OsStr::new("0"))));
        assert!(!xuserdev_log_value(Some(std::ffi::OsStr::new("true"))));
        assert!(!xuserdev_log_value(None));
    }

    /// With the `[xuserdev]` gate forced on in-process, slots 3/4/5 and
    /// game-UI slots 11-13 answer exactly as the unset-gate test above
    /// (`user_device_class_is_served_and_pairs_any_device_with_the_
    /// offline_user` and `gameui_player_picker_completes_with_the_
    /// offline_user`) expects: the logging wrappers (including the
    /// aliased-handler wrapper for slots 4/5) change no return value,
    /// written handle/token, or picker result. The env gate latches on
    /// first use process-wide, so the test drives the same atomic the
    /// gate reads instead of mutating the environment; lines go to the
    /// test capture, and the assertions are on returns only, so other
    /// tests running in parallel during the forced-on window cannot
    /// disturb them (their lines merely claim cap budget).
    #[test]
    fn xuserdev_logging_does_not_alter_slot_returns() {
        XUSERDEV_LOG_STATE.store(2, Ordering::Relaxed);
        XUSERDEV_LOG_LINES.store(0, Ordering::Relaxed);
        let (_state, registry, _private, mut memory) = setup();
        let object = acquire_pair(&registry, &mut memory, &USER_DEVICE_CLASS, &USER_DEVICE_IID);
        assert_eq!(
            dispatch_slot(
                &registry,
                &mut memory,
                object,
                3,
                0xdead_0000,
                0x10110,
                0,
                0
            ),
            S_OK
        );
        let paired = memory.read_u64(0x10110).unwrap();
        assert_ne!(paired, 0);
        assert_eq!(
            dispatch_slot(&registry, &mut memory, object, 4, 0, 0xabc, 0, 0x10120),
            E_INVALIDARG
        );
        assert_eq!(
            dispatch_slot(&registry, &mut memory, object, 4, 0, 0xabc, 0x5000, 0x10120),
            S_OK
        );
        let token = memory.read_u64(0x10120).unwrap();
        assert_ne!(token, 0);
        assert_eq!(
            dispatch_slot(&registry, &mut memory, object, 5, token, 0, 0, 0),
            1
        );
        let ui_object = acquire_pair(&registry, &mut memory, &GAMEUI_CLASS, &GAMEUI_IID);
        assert_eq!(
            dispatch_slot(&registry, &mut memory, ui_object, 11, 0x10180, 0, 0, 0),
            S_OK
        );
        assert_eq!(
            dispatch_slot(
                &registry,
                &mut memory,
                ui_object,
                12,
                0x10180,
                0x10190,
                0,
                0
            ),
            S_OK
        );
        assert_eq!(memory.read_u32(0x10190).unwrap(), 1);
        assert_eq!(
            dispatch_slot(
                &registry,
                &mut memory,
                ui_object,
                13,
                0x10180,
                1,
                0x10198,
                0x101a0
            ),
            S_OK
        );
        assert_eq!(memory.read_u32(0x101a0).unwrap(), 1);
        // The six bind lines (user-device 3/4/5, game-UI 11/12/13)
        // claimed at `setup()` plus entry+exit lines for every
        // dispatched call above (7 calls) claimed at least 20 lines.
        assert!(
            XUSERDEV_LOG_LINES.load(Ordering::Relaxed) >= 20,
            "logging claims were not taken"
        );
        XUSERDEV_LOG_STATE.store(1, Ordering::Relaxed);
    }
