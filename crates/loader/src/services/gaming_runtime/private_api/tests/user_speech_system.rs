    #[test]
    fn user_class_adds_a_user_and_reports_signed_in_through_its_vtable() {
        let (_state, registry, private, mut memory) = setup();
        // The standard user services carry the deterministic default fixture
        // user (no host profile selection in the test environment).

        // Foreign interface on the served user class is refused; the class
        // itself and its main interface id are served.
        memory.write_bytes(0x10000, &USER_CLASS).unwrap();
        memory.write_bytes(0x10010, &[0x5a; 16]).unwrap();
        memory.write_u64(0x10020, u64::MAX).unwrap();
        assert_eq!(
            call(
                &registry,
                &mut memory,
                "QueryApiImpl",
                [0x10000, 0x10010, 0x10020, 0]
            ),
            E_NOINTERFACE
        );
        assert_eq!(memory.read_u64(0x10020).unwrap(), 0);

        assert_eq!(
            call(
                &registry,
                &mut memory,
                "InitializeApiImplEx2",
                [10002, 7901, 2, 0]
            ),
            S_OK
        );
        memory.write_bytes(0x10010, &USER_CLASS).unwrap();
        assert_eq!(
            call(
                &registry,
                &mut memory,
                "QueryApiImpl",
                [0x10000, 0x10010, 0x10020, 0]
            ),
            S_OK
        );
        let object = memory.read_u64(0x10020).unwrap();
        assert_ne!(object, 0);
        let vtable = memory.read_u64(object).unwrap();
        for slot in 0..USER_VTABLE_SLOTS {
            assert_ne!(
                memory.read_u64(vtable + slot as u64 * 8).unwrap(),
                0,
                "slot {slot}"
            );
        }

        let mut cpu = CpuState::new(0x1000, 0x8000);
        let slot_call = |cpu: &mut CpuState, memory: &mut GuestMemory, slot: usize| {
            let method = memory.read_u64(vtable + slot as u64 * 8).unwrap();
            cpu.set(Register::Rsp, 0x10100);
            memory.write_u64(0x10100, RETURN).unwrap();
            registry.dispatch(method, cpu, memory).unwrap();
            assert_eq!(cpu.rip, RETURN);
            cpu.get(Register::Rax)
        };

        // Slot 7 XUserAddAsync(options=1, block): completes offline.
        cpu.set(Register::Rcx, object);
        cpu.set(Register::Rdx, 1);
        cpu.set(Register::R8, 0x10080);
        cpu.set(Register::R9, 0);
        assert_eq!(slot_call(&mut cpu, &mut memory, 7), S_OK);

        // Slot 8 XUserAddResult(block, &handle).
        cpu.set(Register::Rcx, object);
        cpu.set(Register::Rdx, 0x10080);
        cpu.set(Register::R8, 0x10090);
        cpu.set(Register::R9, 0);
        assert_eq!(slot_call(&mut cpu, &mut memory, 8), S_OK);
        let handle = memory.read_u64(0x10090).unwrap();
        assert_ne!(handle, 0);

        // Slot 14 XUserGetState(handle, &state): signed in (0), via the named
        // export when one is registered, else the state-validated local slot.
        cpu.set(Register::Rcx, object);
        cpu.set(Register::Rdx, handle);
        cpu.set(Register::R8, 0x10098);
        cpu.set(Register::R9, 0);
        assert_eq!(slot_call(&mut cpu, &mut memory, 14), S_OK);
        assert_eq!(memory.read_u32(0x10098).unwrap(), 0);

        // Slot 14 answers signed-in (0) for ANY handle: the reference model
        // ignores the handle, so a bogus handle reads the same state.
        cpu.set(Register::Rcx, object);
        cpu.set(Register::Rdx, 0xdead_beef);
        cpu.set(Register::R8, 0x10098);
        cpu.set(Register::R9, 0);
        assert_eq!(slot_call(&mut cpu, &mut memory, 14), S_OK);
        assert_eq!(memory.read_u32(0x10098).unwrap(), 0);

        // The local fallback (used when no named export is aliased) matches:
        // any handle answers signed-in, and only a null output is refused.
        assert_eq!(
            user_get_state(
                &private.inner,
                &Win64Args {
                    rcx: object,
                    rdx: 0xdead_beef,
                    r8: 0x10098,
                    r9: 0,
                    rsp: 0x10100,
                },
                &mut memory,
            )
            .unwrap(),
            S_OK
        );
        assert_eq!(memory.read_u32(0x10098).unwrap(), 0);
        assert_eq!(
            user_get_state(
                &private.inner,
                &Win64Args {
                    rcx: object,
                    rdx: 0xdead_beef,
                    r8: 0,
                    r9: 0,
                    rsp: 0x10100,
                },
                &mut memory,
            )
            .unwrap(),
            E_POINTER
        );

        // Slot 9 XUserGetLocalId(handle, &local_id).
        cpu.set(Register::Rcx, object);
        cpu.set(Register::Rdx, handle);
        cpu.set(Register::R8, 0x100a0);
        cpu.set(Register::R9, 0);
        assert_eq!(slot_call(&mut cpu, &mut memory, 9), S_OK);
        assert_ne!(memory.read_u64(0x100a0).unwrap(), 0);

        // Slot 5 XUserCompare(handle, handle) is the pure ordering: equal.
        cpu.set(Register::Rcx, object);
        cpu.set(Register::Rdx, handle);
        cpu.set(Register::R8, handle);
        cpu.set(Register::R9, 0);
        assert_eq!(slot_call(&mut cpu, &mut memory, 5), 0);

        // Slot 2 Release frees the user object.
        cpu.set(Register::Rcx, object);
        cpu.set(Register::Rdx, 0);
        cpu.set(Register::R8, 0);
        cpu.set(Register::R9, 0);
        assert_eq!(slot_call(&mut cpu, &mut memory, 2), 0);
        assert_eq!(private.inner.lock().unwrap().user_objects.len(), 0);
    }

    #[test]
    fn speech_class_is_served_and_answers_offline() {
        let (_state, registry, private, mut memory) = setup();
        assert_eq!(
            call(
                &registry,
                &mut memory,
                "InitializeApiImplEx2",
                [10002, 7901, 2, 0]
            ),
            S_OK
        );
        // The exact class/IID byte pair the title probed in the measured run.
        memory.write_bytes(0x10000, &SPEECH_CLASS).unwrap();
        memory.write_bytes(0x10010, &SPEECH_IID).unwrap();
        memory.write_u64(0x10020, u64::MAX).unwrap();
        assert_eq!(
            call(
                &registry,
                &mut memory,
                "QueryApiImpl",
                [0x10000, 0x10010, 0x10020, 0]
            ),
            S_OK
        );
        let object = memory.read_u64(0x10020).unwrap();
        assert_ne!(object, 0);
        let vtable = memory.read_u64(object).unwrap();
        for slot in 0..SPEECH_VTABLE_SLOTS {
            assert_ne!(
                memory.read_u64(vtable + slot as u64 * 8).unwrap(),
                0,
                "slot {slot}"
            );
        }

        let mut cpu = CpuState::new(0x1000, 0x8000);
        let slot_call = |cpu: &mut CpuState, memory: &mut GuestMemory, slot: usize| {
            let method = memory.read_u64(vtable + slot as u64 * 8).unwrap();
            cpu.set(Register::Rsp, 0x10100);
            memory.write_u64(0x10100, RETURN).unwrap();
            registry.dispatch(method, cpu, memory).unwrap();
            assert_eq!(cpu.rip, RETURN);
            cpu.get(Register::Rax)
        };

        // Slot 8 (0x40) enumerate voices: S_OK, callback never invoked.
        cpu.set(Register::Rcx, object);
        cpu.set(Register::Rdx, 0x10110);
        cpu.set(Register::R8, 0x10118);
        cpu.set(Register::R9, 0);
        assert_eq!(slot_call(&mut cpu, &mut memory, 8), S_OK);

        // Slot 9 (0x48) create synthesizer: opaque non-null handle in rdx out.
        cpu.set(Register::Rcx, object);
        cpu.set(Register::Rdx, 0x10120);
        cpu.set(Register::R8, 0);
        cpu.set(Register::R9, 0);
        assert_eq!(slot_call(&mut cpu, &mut memory, 9), S_OK);
        assert_eq!(memory.read_u64(0x10120).unwrap(), SPEECH_SYNTHESIZER);

        // Slot 13 (0x68) create stream from text: opaque handle, words unread.
        cpu.set(Register::Rcx, object);
        cpu.set(Register::Rdx, SPEECH_SYNTHESIZER);
        cpu.set(Register::R8, 0x10130);
        cpu.set(Register::R9, 0x10128);
        assert_eq!(slot_call(&mut cpu, &mut memory, 13), S_OK);
        assert_eq!(memory.read_u64(0x10128).unwrap(), SPEECH_STREAM);

        // Slot 15 (0x78) stream size: the silent WAVE length.
        cpu.set(Register::Rcx, object);
        cpu.set(Register::Rdx, SPEECH_STREAM);
        cpu.set(Register::R8, 0x10138);
        cpu.set(Register::R9, 0);
        assert_eq!(slot_call(&mut cpu, &mut memory, 15), S_OK);
        assert_eq!(memory.read_u64(0x10138).unwrap(), 44);

        // Slot 16 (0x80) stream data: copies the silent WAVE, reports used.
        cpu.set(Register::Rcx, object);
        cpu.set(Register::Rdx, SPEECH_STREAM);
        cpu.set(Register::R8, 44);
        cpu.set(Register::R9, 0x10140);
        memory.write_u64(0x10100 + 40, 0x10170).unwrap();
        assert_eq!(slot_call(&mut cpu, &mut memory, 16), S_OK);
        let mut wave = [0u8; 44];
        memory.read_bytes(0x10140, &mut wave).unwrap();
        assert_eq!(&wave, &SPEECH_SILENCE);
        assert_eq!(memory.read_u64(0x10170).unwrap(), 44);

        // Slot 2 Release frees the speech object.
        cpu.set(Register::Rcx, object);
        cpu.set(Register::Rdx, 0);
        cpu.set(Register::R8, 0);
        cpu.set(Register::R9, 0);
        assert_eq!(slot_call(&mut cpu, &mut memory, 2), 0);
        assert_eq!(private.inner.lock().unwrap().speech_objects.len(), 0);
    }

    #[test]
    fn system_class_is_served_and_answers_fixed_identity_strings() {
        let (_state, registry, _private, mut memory) = setup();
        let object = acquire_pair(&registry, &mut memory, &SYSTEM_CLASS, &SYSTEM_IID);
        assert_vtable_complete(&memory, object, SYSTEM_VTABLE_SLOTS);
        // Slot 4 (0x20) sandbox id: "RETAIL" plus NUL, used = 7.
        assert_eq!(
            dispatch_slot(&registry, &mut memory, object, 4, 7, 0x10110, 0x10118, 0),
            S_OK
        );
        let mut text = [0u8; 7];
        memory.read_bytes(0x10110, &mut text).unwrap();
        assert_eq!(&text, b"RETAIL\0");
        assert_eq!(memory.read_u64(0x10118).unwrap(), 7);
        // The 2026 interface id is served by the same object shape.
        let object_2026 = acquire_pair(&registry, &mut memory, &SYSTEM_CLASS, &SYSTEM_IID_2026);
        assert_vtable_complete(&memory, object_2026, SYSTEM_VTABLE_SLOTS);
    }

    #[test]
    fn analytics_class_is_served_and_answers_its_info_record() {
        let (_state, registry, _private, mut memory) = setup();
        let object = acquire_pair(&registry, &mut memory, &ANALYTICS_CLASS, &ANALYTICS_CLASS);
        assert_vtable_complete(&memory, object, ANALYTICS_VTABLE_SLOTS);
        // Slot 3 (0x18): returns the caller's buffer holding the record.
        assert_eq!(
            dispatch_slot(&registry, &mut memory, object, 3, 0x10110, 0, 0, 0),
            0x10110
        );
        assert_eq!(memory.read_u16(0x10110).unwrap(), 10);
        assert_eq!(memory.read_u16(0x10110 + 4).unwrap(), 22000);
        let mut family = [0u8; 4];
        memory.read_bytes(0x10110 + 16, &mut family).unwrap();
        assert_eq!(&family, b"Xbox");
    }

    /// The user class's change-event slots reach the same registration the
    /// named export stores (the menu's engagement path), instead of
    /// discarding the callback.
    #[test]
    fn user_change_event_slots_store_and_release_the_guest_registration() {
        let (state, registry, _private, mut memory) = setup();
        let object = acquire_pair(&registry, &mut memory, &USER_CLASS, &USER_IID);
        assert_vtable_complete(&memory, object, USER_VTABLE_SLOTS);
        let token_out = 0x10110;
        assert_eq!(
            dispatch_slot(
                &registry,
                &mut memory,
                object,
                33,
                0,
                0xabc,
                0x5000,
                token_out
            ),
            S_OK
        );
        let token = memory.read_u64(token_out).unwrap();
        assert_ne!(token, 0);
        {
            let users = state.xusers.lock().unwrap();
            assert_eq!(users.change_registration(token), Some((0x5000, 0xabc)));
        }
        assert_eq!(
            dispatch_slot(&registry, &mut memory, object, 34, token, 0, 0, 0),
            1
        );
        assert!(
            state
                .xusers
                .lock()
                .unwrap()
                .change_registration(token)
                .is_none()
        );
    }

