    #[test]
    fn gamesave_class_is_served_with_real_provider_and_full_quota() {
        use crate::imports::{CallbackStart, CallbackStep};
        let (state, registry, _private, mut memory) = setup();
        let root = std::env::temp_dir().join(format!(
            "xenora-private-gamesave-{}-served",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        assert!(state.set_save_root(root.clone()));
        let user = state
            .xusers
            .lock()
            .unwrap()
            .find_for_device_handle()
            .unwrap();
        let object = acquire_pair(&registry, &mut memory, &GAMESAVE_CLASS, &GAMESAVE_CLASS);
        assert_vtable_complete(&memory, object, GAMESAVE_VTABLE_SLOTS);
        let object_2026 = acquire_pair(&registry, &mut memory, &GAMESAVE_CLASS, &GAMESAVE_IID_2026);
        assert_vtable_complete(&memory, object_2026, GAMESAVE_VTABLE_SLOTS);
        memory.write_bytes(0x10400, b"test-config\0").unwrap();
        // Slot 4 initialize async (user, config, sync, block on stack):
        // aliased to the named export, it opens a real provider.
        assert_eq!(
            dispatch_slot(&registry, &mut memory, object, 4, user, 0x10400, 0, 0x10180),
            S_OK
        );
        // Slot 5 initialize result hands back the real provider handle,
        // not the fallback sentinel.
        assert_eq!(
            dispatch_slot(&registry, &mut memory, object, 5, 0x10180, 0x10190, 0, 0),
            S_OK
        );
        let provider = memory.read_u64(0x10190).unwrap();
        assert_ne!(provider, 0);
        assert_ne!(provider, GAMESAVE_PROVIDER_HANDLE);
        // Slots 8/9: remaining quota is the documented quota, all free
        // for this fresh provider.
        assert_eq!(
            dispatch_slot(&registry, &mut memory, object, 8, provider, 0x10188, 0, 0),
            S_OK
        );
        assert_eq!(
            dispatch_slot(&registry, &mut memory, object, 9, 0x10188, 0x10198, 0, 0),
            S_OK
        );
        assert_eq!(memory.read_u64(0x10198).unwrap(), GAMESAVE_QUOTA_BYTES);
        // Slots 16/23: real container/update handles through the r9
        // out-pointer, never over the r8 name/display string.
        memory.write_bytes(0x101a0, b"Slot_1\0").unwrap();
        assert_eq!(
            dispatch_slot(
                &registry,
                &mut memory,
                object,
                16,
                provider,
                0x101a0,
                0x101b0,
                0
            ),
            S_OK
        );
        let container = memory.read_u64(0x101b0).unwrap();
        assert_ne!(container, 0);
        assert_ne!(container, GAMESAVE_CONTAINER_HANDLE);
        let mut name = [0u8; 7];
        memory.read_bytes(0x101a0, &mut name).unwrap();
        assert_eq!(&name, b"Slot_1\0");
        memory.write_bytes(0x101a8, b"Chapter 1\0").unwrap();
        assert_eq!(
            dispatch_slot(
                &registry,
                &mut memory,
                object,
                23,
                container,
                0x101a8,
                0x101b8,
                0
            ),
            S_OK
        );
        let update = memory.read_u64(0x101b8).unwrap();
        assert_ne!(update, 0);
        assert_ne!(update, GAMESAVE_UPDATE_HANDLE);
        let mut display = [0u8; 10];
        memory.read_bytes(0x101a8, &mut display).unwrap();
        assert_eq!(&display, b"Chapter 1\0");
        // Close slots release the real handles (24 update, 17
        // container, 6 provider).
        assert_eq!(
            dispatch_slot(&registry, &mut memory, object, 24, update, 0, 0, 0),
            S_OK
        );
        // Slots 25/26/27 are submit-write/delete/update on the update
        // handle (the measured reference vtable order), and slot 20 reads
        // blob data back. Slot 25 formerly hit the default stub, which
        // checked the real save handle as an interface object and
        // answered E_INVALIDARG, aborting the title's save.
        assert_eq!(
            dispatch_slot(
                &registry,
                &mut memory,
                object,
                23,
                container,
                0x101a8,
                0x101c8,
                0
            ),
            S_OK
        );
        let update2 = memory.read_u64(0x101c8).unwrap();
        assert_ne!(update2, 0);
        memory.write_bytes(0x101c0, b"wave101\0").unwrap();
        memory.write_bytes(0x101d0, b"payload").unwrap();
        // Slot 25 (this, update, name, data, size on stack).
        assert_eq!(
            dispatch_slot(
                &registry,
                &mut memory,
                object,
                25,
                update2,
                0x101c0,
                0x101d0,
                7
            ),
            S_OK
        );
        // Slot 27 submits the update.
        assert_eq!(
            dispatch_slot(&registry, &mut memory, object, 27, update2, 0, 0, 0),
            S_OK
        );
        // Slot 20 read blob data: (container, names, &count, capacity,
        // output on stack).
        memory.write_u64(0x101e0, 0x101c0).unwrap();
        memory.write_u32(0x101e8, 1).unwrap();
        memory.write_u64(0x10130, 0x10200).unwrap();
        assert_eq!(
            dispatch_slot(
                &registry,
                &mut memory,
                object,
                20,
                container,
                0x101e0,
                0x101e8,
                0x1000
            ),
            S_OK
        );
        assert_eq!(memory.read_u32(0x101e8).unwrap(), 1);
        assert_eq!(
            read_guest_cstr(&memory, memory.read_u64(0x10200).unwrap()),
            "wave101"
        );
        assert_eq!(memory.read_u32(0x10208).unwrap(), 7);
        let data = memory.read_u64(0x10210).unwrap();
        let mut bytes = [0u8; 7];
        memory.read_bytes(data, &mut bytes).unwrap();
        assert_eq!(&bytes, b"payload");
        // Slot 19 is enumerate-blob-by-name: the prefix selects the one
        // blob and the callback receives its info.
        memory.write_bytes(0x10280, b"wave\0").unwrap();
        match registry
            .start_callback_task(
                GAMESAVE_SLOTS,
                &ImportName::Name("XGameSaveSlot19".to_owned()),
                &Win64Args {
                    rcx: container,
                    rdx: 0x10280,
                    r8: 0,
                    r9: 0x11f00,
                    rsp: 0,
                },
                0,
                &mut memory,
                0x11f80,
            )
            .unwrap()
        {
            CallbackStart::Call {
                mut task,
                entry,
                args,
            } => {
                assert_eq!(entry, 0x11f00);
                assert_eq!(
                    read_guest_cstr(&memory, memory.read_u64(args[0]).unwrap()),
                    "wave101"
                );
                match task.resume(1, 0, &mut memory).unwrap() {
                    CallbackStep::Return(value) => assert_eq!(value, S_OK),
                    CallbackStep::Call { .. } => panic!("only one blob exists"),
                }
            }
            CallbackStart::Return(value) => panic!("enumeration must call back, got {value:#x}"),
        }
        // Slot 26 deletes a blob from another update; the update is then
        // submitted through slot 27.
        assert_eq!(
            dispatch_slot(
                &registry,
                &mut memory,
                object,
                23,
                container,
                0x101a8,
                0x101d8,
                0
            ),
            S_OK
        );
        let update3 = memory.read_u64(0x101d8).unwrap();
        assert_eq!(
            dispatch_slot(&registry, &mut memory, object, 26, update3, 0x101c0, 0, 0),
            S_OK
        );
        assert_eq!(
            dispatch_slot(&registry, &mut memory, object, 27, update3, 0, 0, 0),
            S_OK
        );
        assert_eq!(
            dispatch_slot(&registry, &mut memory, object, 17, container, 0, 0, 0),
            S_OK
        );
        assert_eq!(
            dispatch_slot(&registry, &mut memory, object, 6, provider, 0, 0, 0),
            S_OK
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn gamesave_private_read_and_enumeration_use_the_named_store() {
        use crate::imports::{CallbackStart, CallbackStep, CallbackTask};
        let (state, registry, _private, mut memory) = setup();
        let root = std::env::temp_dir().join(format!(
            "xenora-private-gamesave-{}-read",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        assert!(state.set_save_root(root.clone()));
        let user = state
            .xusers
            .lock()
            .unwrap()
            .find_for_device_handle()
            .unwrap();
        let object = acquire_pair(&registry, &mut memory, &GAMESAVE_CLASS, &GAMESAVE_CLASS);
        // Guest strings and out-cells (region 0x10000..0x12000 is mapped).
        memory.write_bytes(0x10400, b"test-config\0").unwrap();
        memory.write_bytes(0x10440, b"slot1\0").unwrap();
        memory.write_bytes(0x10480, b"Slot One\0").unwrap();
        memory.write_bytes(0x104c0, b"player\0").unwrap();
        memory.write_bytes(0x10500, b"0123456789abcdef").unwrap();
        memory.write_bytes(0x10540, b"absent\0").unwrap();
        memory.write_bytes(0x10580, b"settings\0").unwrap();
        memory.write_bytes(0x105c0, b"ab").unwrap();
        memory.write_u64(0x10700, 0x104c0).unwrap();
        memory.write_u64(0x10720, 0x10540).unwrap();
        memory.write_u64(0x10740, 0x10580).unwrap();
        // Private initialize (4/5) and create container (16).
        assert_eq!(
            dispatch_slot(&registry, &mut memory, object, 4, user, 0x10400, 0, 0x10180),
            S_OK
        );
        assert_eq!(
            dispatch_slot(&registry, &mut memory, object, 5, 0x10180, 0x10600, 0, 0),
            S_OK
        );
        let provider = memory.read_u64(0x10600).unwrap();
        assert_eq!(
            dispatch_slot(
                &registry,
                &mut memory,
                object,
                16,
                provider,
                0x10440,
                0x10608,
                0
            ),
            S_OK
        );
        let container = memory.read_u64(0x10608).unwrap();
        // Seed one blob through the named surface (the same store).
        assert_eq!(
            call_named(
                &registry,
                &mut memory,
                "XGameSaveCreateUpdate",
                [container, 0x10480, 0x10618, 0,]
            ),
            S_OK
        );
        let update = memory.read_u64(0x10618).unwrap();
        assert_eq!(
            call_named(
                &registry,
                &mut memory,
                "XGameSaveSubmitBlobWrite",
                [update, 0x104c0, 0x10500, 16,]
            ),
            S_OK
        );
        assert_eq!(
            call_named(
                &registry,
                &mut memory,
                "XGameSaveSubmitUpdate",
                [update, 0, 0, 0]
            ),
            S_OK
        );
        // Private read (21/22): block on the stack at the begin, &count
        // on the stack at the result. Packed header is
        // (name ptr, size u32, data ptr) per blob.
        assert_eq!(
            dispatch_slot(
                &registry,
                &mut memory,
                object,
                21,
                container,
                0x10700,
                1,
                0x10200
            ),
            S_OK
        );
        assert_eq!(
            dispatch_slot(
                &registry,
                &mut memory,
                object,
                22,
                0x10200,
                4096,
                0x10800,
                0x10620
            ),
            S_OK
        );
        assert_eq!(memory.read_u32(0x10620).unwrap(), 1);
        let name_ptr = memory.read_u64(0x10800).unwrap();
        assert_eq!(read_guest_cstr(&memory, name_ptr), "player");
        assert_eq!(memory.read_u32(0x10808).unwrap(), 16);
        let data_ptr = memory.read_u64(0x10810).unwrap();
        let mut data = [0u8; 16];
        memory.read_bytes(data_ptr, &mut data).unwrap();
        assert_eq!(&data, b"0123456789abcdef");
        // Missing blob: the begin completes and the result answers
        // blob-not-found, never E_NOTIMPL.
        assert_eq!(
            dispatch_slot(
                &registry,
                &mut memory,
                object,
                21,
                container,
                0x10720,
                1,
                0x10280
            ),
            S_OK
        );
        assert_eq!(
            dispatch_slot(
                &registry,
                &mut memory,
                object,
                22,
                0x10280,
                4096,
                0x10800,
                0x10624
            ),
            E_GS_BLOB_NOT_FOUND
        );
        assert_ne!(E_GS_BLOB_NOT_FOUND, E_NOTIMPL);
        // Enumerate containers (slot 14 callback task): one real entry,
        // callback invoked with its info, continuation returns S_OK.
        let enum_args = Win64Args {
            rcx: provider,
            rdx: 0x11800,
            r8: 0x11f00,
            r9: 0,
            rsp: 0,
        };
        match registry
            .start_callback_task(
                GAMESAVE_SLOTS,
                &ImportName::Name("XGameSaveSlot14".to_owned()),
                &enum_args,
                0,
                &mut memory,
                0x11f80,
            )
            .unwrap()
        {
            CallbackStart::Call {
                mut task,
                entry,
                args,
            } => {
                assert_eq!(entry, 0x11f00);
                assert_eq!(args[1], 0x11800);
                let info_name = memory.read_u64(args[0]).unwrap();
                assert_eq!(read_guest_cstr(&memory, info_name), "slot1");
                match task.resume(1, 0, &mut memory).unwrap() {
                    CallbackStep::Return(value) => assert_eq!(value, S_OK),
                    CallbackStep::Call { .. } => panic!("only one container seeded"),
                }
            }
            CallbackStart::Return(value) => panic!("enumeration must call back, got {value:#x}"),
        }
        // Enumerate blobs (slot 18): the one seeded blob.
        let enum_blobs_args = Win64Args {
            rcx: container,
            rdx: 0x11810,
            r8: 0x11f00,
            r9: 0,
            rsp: 0,
        };
        match registry
            .start_callback_task(
                GAMESAVE_SLOTS,
                &ImportName::Name("XGameSaveSlot18".to_owned()),
                &enum_blobs_args,
                0,
                &mut memory,
                0x11f80,
            )
            .unwrap()
        {
            CallbackStart::Call {
                mut task,
                entry,
                args,
            } => {
                assert_eq!(entry, 0x11f00);
                let info_name = memory.read_u64(args[0]).unwrap();
                assert_eq!(read_guest_cstr(&memory, info_name), "player");
                assert_eq!(memory.read_u32(args[0] + 8).unwrap(), 16);
                match task.resume(1, 0, &mut memory).unwrap() {
                    CallbackStep::Return(value) => assert_eq!(value, S_OK),
                    CallbackStep::Call { .. } => panic!("only one blob seeded"),
                }
            }
            CallbackStart::Return(value) => panic!("enumeration must call back, got {value:#x}"),
        }
        // Private submit (23/28/29): create an update, seed a second
        // blob through the named write, submit through the private
        // slots, then read it back through the private read slots.
        assert_eq!(
            dispatch_slot(
                &registry,
                &mut memory,
                object,
                23,
                container,
                0x10480,
                0x10630,
                0
            ),
            S_OK
        );
        let update2 = memory.read_u64(0x10630).unwrap();
        assert_eq!(
            call_named(
                &registry,
                &mut memory,
                "XGameSaveSubmitBlobWrite",
                [update2, 0x10580, 0x105c0, 2,]
            ),
            S_OK
        );
        assert_eq!(
            dispatch_slot(&registry, &mut memory, object, 28, update2, 0x10300, 0, 0),
            S_OK
        );
        assert_eq!(
            dispatch_slot(&registry, &mut memory, object, 29, 0x10300, 0, 0, 0),
            S_OK
        );
        assert_eq!(
            dispatch_slot(
                &registry,
                &mut memory,
                object,
                21,
                container,
                0x10740,
                1,
                0x103c0
            ),
            S_OK
        );
        assert_eq!(
            dispatch_slot(
                &registry,
                &mut memory,
                object,
                22,
                0x103c0,
                4096,
                0x10800,
                0x10628
            ),
            S_OK
        );
        assert_eq!(memory.read_u32(0x10628).unwrap(), 1);
        assert_eq!(memory.read_u32(0x10808).unwrap(), 2);
        let data_ptr = memory.read_u64(0x10810).unwrap();
        let mut data = [0u8; 2];
        memory.read_bytes(data_ptr, &mut data).unwrap();
        assert_eq!(&data, b"ab");
        // Close the container (17), then private delete (11/12) removes
        // it from the same store, and close provider (6) ends the flow.
        assert_eq!(
            dispatch_slot(&registry, &mut memory, object, 17, container, 0, 0, 0),
            S_OK
        );
        assert_eq!(
            dispatch_slot(
                &registry,
                &mut memory,
                object,
                11,
                provider,
                0x10440,
                0x10380,
                0
            ),
            S_OK
        );
        assert_eq!(
            dispatch_slot(&registry, &mut memory, object, 12, 0x10380, 0, 0, 0),
            S_OK
        );
        assert_eq!(
            dispatch_slot(&registry, &mut memory, object, 6, provider, 0, 0, 0),
            S_OK
        );
        let _ = std::fs::remove_dir_all(&root);
    }

