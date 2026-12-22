    #[test]
    fn gameui_class_is_served_and_profile_card_completes_at_once() {
        let (_state, registry, _private, mut memory) = setup();
        let object = acquire_pair(&registry, &mut memory, &GAMEUI_CLASS, &GAMEUI_IID);
        assert_vtable_complete(&memory, object, GAMEUI_VTABLE_SLOTS);
        // Slot 7 (0x38) profile-card async completes S_OK; slot 8 reports it.
        assert_eq!(
            dispatch_slot(
                &registry,
                &mut memory,
                object,
                7,
                0x10180,
                0,
                0x1234_5678_9abc_def0,
                0
            ),
            S_OK
        );
        assert_eq!(
            dispatch_slot(&registry, &mut memory, object, 8, 0x10180, 0, 0, 0),
            S_OK
        );
        // Slot 17 text entry completes cancelled (no host dialog here).
        assert_eq!(
            dispatch_slot(&registry, &mut memory, object, 17, 0x10188, 0, 0, 0),
            S_OK
        );
        assert_eq!(
            dispatch_slot(&registry, &mut memory, object, 18, 0x10188, 0x10110, 0, 0),
            E_ABORT
        );
    }

    #[test]
    fn gameui_notification_position_hint_is_accepted_and_bounded() {
        let (_state, registry, _private, mut memory) = setup();
        let object = acquire_pair(&registry, &mut memory, &GAMEUI_CLASS, &GAMEUI_IID);
        // Slot 16 (0x80): every documented XGameUiNotificationPositionHint
        // value is accepted. The hint has no effect because Xenora shows no
        // toast notifications, which the API documents as allowed.
        for position in 0..=5 {
            assert_eq!(
                dispatch_slot(&registry, &mut memory, object, 16, position, 0, 0, 0),
                S_OK,
                "position {position}"
            );
        }
        assert_eq!(
            dispatch_slot(&registry, &mut memory, object, 16, 6, 0, 0, 0),
            E_INVALIDARG
        );
    }

    #[test]
    fn gameui_player_picker_completes_with_the_offline_user() {
        let (state, registry, _private, mut memory) = setup();
        let object = acquire_pair(&registry, &mut memory, &GAMEUI_CLASS, &GAMEUI_IID);
        assert_vtable_complete(&memory, object, GAMEUI_VTABLE_SLOTS);
        let handle = state
            .xusers
            .lock()
            .unwrap()
            .find_for_device_handle()
            .unwrap();
        assert_ne!(handle, 0);
        // Picker entries are XUIDs (compared against `XUserGetId`), not
        // the user handle find-for-device returns.
        let expected_xuid: u64 = 0x5845_4e4f_0000_0001;
        // Default fixture is the legacy profile, whose XUID derivation
        // is the literal below (synthetic_id legacy branch, local id 1).
        assert_ne!(expected_xuid, handle);
        // A menu registers for user change events before showing the
        // picker; the picker's selection is the engagement event it waits
        // for. Nothing is pending before the pick.
        let user_object = acquire_pair(&registry, &mut memory, &USER_CLASS, &USER_IID);
        assert_eq!(
            dispatch_slot(
                &registry,
                &mut memory,
                user_object,
                33,
                0,
                0xabc,
                0x5000,
                0x10110
            ),
            S_OK
        );
        let change_token = memory.read_u64(0x10110).unwrap();
        assert_ne!(change_token, 0);
        assert_eq!(state.xusers.lock().unwrap().change_pending(change_token), 0);
        // Slot 11 (0x58) picker async completes at once; no player list is
        // supplied, so the request is answered for the offline user.
        assert_eq!(
            dispatch_slot(&registry, &mut memory, object, 11, 0x10180, 0, 0, 0),
            S_OK
        );
        // The pick signs the offline user in and queues the registered
        // change callback (`SignedInAgain`), which is what lets the menu
        // mark itself engaged.
        assert_eq!(state.xusers.lock().unwrap().change_pending(change_token), 1);
        // Slot 12 (0x60) result count: the one picked player.
        assert_eq!(
            dispatch_slot(&registry, &mut memory, object, 12, 0x10180, 0x10190, 0, 0),
            S_OK
        );
        assert_eq!(memory.read_u32(0x10190).unwrap(), 1);
        // Slot 13 (0x68) result: buffer holds the offline user's
        // synthetic XUID (not its handle) and used reports one entry.
        assert_eq!(
            dispatch_slot(
                &registry,
                &mut memory,
                object,
                13,
                0x10180,
                1,
                0x10198,
                0x101a0
            ),
            S_OK
        );
        assert_eq!(memory.read_u64(0x10198).unwrap(), expected_xuid);
        assert_eq!(memory.read_u32(0x101a0).unwrap(), 1);
        // A zero-entry buffer writes nothing and reports zero used.
        memory.write_u64(0x10198, 0xdead_beef).unwrap();
        assert_eq!(
            dispatch_slot(
                &registry,
                &mut memory,
                object,
                13,
                0x10180,
                0,
                0x10198,
                0x101a0
            ),
            S_OK
        );
        assert_eq!(memory.read_u64(0x10198).unwrap(), 0xdead_beef);
        assert_eq!(memory.read_u32(0x101a0).unwrap(), 0);
    }

    /// The picker's selection must come from the set the title offered:
    /// confirming a XUID the title never presented would hand it a player it
    /// cannot resolve. With no offered match and no preselection the
    /// documented cancelled shape (zero results) is returned instead.
    #[test]
    fn gameui_player_picker_stays_within_the_titles_player_set() {
        let (state, registry, _private, mut memory) = setup();
        let object = acquire_pair(&registry, &mut memory, &GAMEUI_CLASS, &GAMEUI_IID);
        let offline_xuid = {
            let mut users = state.xusers.lock().unwrap();
            let handle = users.find_for_device_handle().unwrap();
            let xuid = users
                .user(handle)
                .and_then(crate::services::xuser::synthetic_id)
                .unwrap();
            users.release_handle(handle);
            xuid
        };
        // Slot 11 stack arguments: selectable count/list, preselected
        // count/list, minimum and maximum selection.
        let begin = |registry: &ImportRegistry,
                     memory: &mut GuestMemory,
                     block: u64,
                     select_count: u64,
                     select_list: u64,
                     preselected_count: u64,
                     preselected_list: u64| {
            dispatch_slot_stack(
                registry,
                memory,
                object,
                11,
                block,
                0,
                0,
                &[
                    select_count,
                    select_list,
                    preselected_count,
                    preselected_list,
                    0,
                    1,
                ],
            )
        };
        let count = |registry: &ImportRegistry, memory: &mut GuestMemory, block: u64, out: u64| {
            assert_eq!(
                dispatch_slot(registry, memory, object, 12, block, out, 0, 0),
                S_OK
            );
            memory.read_u32(out).unwrap()
        };
        let result = |registry: &ImportRegistry, memory: &mut GuestMemory, block: u64, out: u64| {
            assert_eq!(
                dispatch_slot(registry, memory, object, 13, block, 1, out + 8, out),
                S_OK
            );
            (
                memory.read_u64(out + 8).unwrap(),
                memory.read_u32(out).unwrap(),
            )
        };

        // The title offers two players, neither of them the offline user,
        // and preselects nobody: nothing is selected.
        memory.write_u64(0x10500, 0x1111).unwrap();
        memory.write_u64(0x10508, 0x2222).unwrap();
        memory.write_u64(0x10618, 0xdead_beef).unwrap();
        assert_eq!(
            begin(&registry, &mut memory, 0x10400, 2, 0x10500, 0, 0),
            S_OK
        );
        assert_eq!(count(&registry, &mut memory, 0x10400, 0x10600), 0);
        assert_eq!(
            result(&registry, &mut memory, 0x10400, 0x10610),
            (0xdead_beef, 0)
        );

        // The offline user is selected when the title offered it.
        memory.write_u64(0x10510, 0x1111).unwrap();
        memory.write_u64(0x10518, offline_xuid).unwrap();
        assert_eq!(
            begin(&registry, &mut memory, 0x10440, 2, 0x10510, 0, 0),
            S_OK
        );
        assert_eq!(count(&registry, &mut memory, 0x10440, 0x10600), 1);
        assert_eq!(
            result(&registry, &mut memory, 0x10440, 0x10610),
            (offline_xuid, 1)
        );

        // A preselection the title offered wins when the offline user is
        // absent from the list.
        memory.write_u64(0x10520, 0x1111).unwrap();
        memory.write_u64(0x10528, 0x2222).unwrap();
        memory.write_u64(0x10530, 0x2222).unwrap();
        assert_eq!(
            begin(&registry, &mut memory, 0x10480, 2, 0x10520, 1, 0x10530),
            S_OK
        );
        assert_eq!(count(&registry, &mut memory, 0x10480, 0x10600), 1);
        assert_eq!(
            result(&registry, &mut memory, 0x10480, 0x10610),
            (0x2222, 1)
        );

        // A list past the bound is refused instead of truncated.
        assert_eq!(
            begin(
                &registry,
                &mut memory,
                0x104c0,
                PICKER_MAX_PLAYERS as u64 + 1,
                0x10500,
                0,
                0
            ),
            E_INVALIDARG
        );
        // A requesting user that is not a live handle is refused too.
        assert_eq!(
            dispatch_slot_stack(
                &registry,
                &mut memory,
                object,
                11,
                0x104c0,
                0xdead,
                0,
                &[0, 0, 0, 0, 0, 1]
            ),
            E_INVALIDARG
        );
    }

