impl PrivateRuntimeApi {
    fn bind_gamesave_slots(&self, registry: &mut ImportRegistry) -> Result<(), &'static str> {
        // The guest PE for this title binds no named `XGameSave*` export:
        // its import table has no `xgameruntime.dll` entry and no
        // `XGameSave*` name, while the statically linked
        // `xgameruntime.lib` thunk table carries the GameSave class and
        // 2026 interface GUIDs this class serves (see the audit note on
        // `GAMESAVE_CLASS`). The private slots therefore have to reach
        // save storage themselves or the title gets the former
        // sentinel-only model: provider/container/update constants no
        // store backs, enumeration that answers `S_OK` without ever
        // invoking its callback (an empty-enumeration illusion), and
        // async read/submit/delete begins error-completing `E_NOTIMPL`.
        //
        // The slots whose identity the measured reference signatures pin
        // down (initialize 4/5, close provider 6, quota 8/9, delete
        // 11/12, container info 13, enumerate containers 14 and by-name
        // 15, create container 16, close container 17, enumerate blobs
        // 18 and by-name 19, read blob data 20, async read 21/22,
        // create update 23, close update 24, submit write/delete/update
        // 25/26/27, submit async 28/29) alias the same-named
        // `xgameruntime.dll` exports whenever a session registration
        // provides them, exactly as the threading and user classes do.
        // `register_method_alias` drops `this`, validates the interface
        // object, and copies any callback task, so one implementation —
        // the real `xenora-save` store behind the named surface — backs
        // both entry points: real provider/container/update handles
        // flow through, enumeration invokes the guest callback once per
        // real container/blob, and a read of a missing blob
        // error-completes its block and answers
        // `E_GS_BLOB_NOT_FOUND` (0x8083_0008) from the read-result slot
        // instead of `E_NOTIMPL`. Arity is the number of arguments the
        // named export consumes after `this`; for the four-argument
        // exports the fifth guest argument arrives on the stack and the
        // alias shift reads it into r9 (read-result `&count`, the
        // enumeration callbacks, the async block).
        //
        // When no named export is registered (a session that binds the
        // private surface without the standard services) the former
        // sentinel behaviour remains as the fallback: initialize/quota
        // fixed answers, opaque handles, accepted closes and
        // error-completing read/delete/submit begins. Slots whose
        // private identity is not pinned by a measured signature (3, 7,
        // 10) keep their existing stub/accepted answers.
        let state_ref = self
            .inner
            .lock()
            .map_err(|_| "private runtime state poisoned")?
            .state
            .clone();
        let guard = object_guard(&self.inner);
        self.bind_new_class_slots(
            registry,
            GAMESAVE_SLOTS,
            "XGameSaveSlot",
            GAMESAVE_VTABLE_SLOTS,
            InterfaceClass::GameSave,
            |registry, slot, name, shared| {
                // Alias `name` to the named export `target` when one is
                // registered; report whether the alias was made so the
                // caller can fall back to the sentinel handler.
                let alias = |registry: &mut ImportRegistry,
                             target: &str,
                             arity: u8|
                 -> Result<bool, &'static str> {
                    if registry.service_index(DLL, target).is_none() {
                        return Ok(false);
                    }
                    registry
                        .register_method_alias(
                            GAMESAVE_SLOTS,
                            name,
                            DLL,
                            target,
                            arity,
                            Arc::clone(&guard),
                        )
                        .map_err(|_| "interface slot registration conflict")?;
                    Ok(true)
                };
                match slot {
                    // InitializeAsync(user, config, sync, block): block is
                    // overall argument 4 (first stack slot after `this`).
                    4 => {
                        if alias(registry, "XGameSaveInitializeProviderAsync", 4)? {
                            return Ok(());
                        }
                        let state_ref = state_ref.clone();
                        registry.register_with_status(
                            GAMESAVE_SLOTS,
                            name,
                            ServiceStatus::Partial,
                            move |args, _, memory| {
                                let block = args.get(4, memory).map_err(fault)?;
                                async_complete(&shared, &state_ref, args, memory, block)
                            },
                        );
                        Ok(())
                    }
                    5 => {
                        if alias(registry, "XGameSaveInitializeProviderResult", 2)? {
                            return Ok(());
                        }
                        let state_ref = state_ref.clone();
                        registry.register_with_status(
                            GAMESAVE_SLOTS,
                            name,
                            ServiceStatus::Partial,
                            move |args, _, memory| {
                                gamesave_init_result(&shared, &state_ref, args, memory)
                            },
                        );
                        Ok(())
                    }
                    6 => {
                        if alias(registry, "XGameSaveCloseProvider", 1)? {
                            return Ok(());
                        }
                        registry.register_with_status(
                            GAMESAVE_SLOTS,
                            name,
                            ServiceStatus::Partial,
                            move |args, _, _| Ok(slot_ok(&shared, args)),
                        );
                        Ok(())
                    }
                    8 => {
                        if alias(registry, "XGameSaveGetRemainingQuotaAsync", 2)? {
                            return Ok(());
                        }
                        let state_ref = state_ref.clone();
                        registry.register_with_status(
                            GAMESAVE_SLOTS,
                            name,
                            ServiceStatus::Partial,
                            move |args, _, memory| {
                                async_complete(&shared, &state_ref, args, memory, args.r8)
                            },
                        );
                        Ok(())
                    }
                    9 => {
                        if alias(registry, "XGameSaveGetRemainingQuotaResult", 2)? {
                            return Ok(());
                        }
                        let state_ref = state_ref.clone();
                        registry.register_with_status(
                            GAMESAVE_SLOTS,
                            name,
                            ServiceStatus::Partial,
                            move |args, _, memory| {
                                gamesave_quota_result(&shared, &state_ref, args, memory)
                            },
                        );
                        Ok(())
                    }
                    // Create-container `(this, provider, name, &out)` and
                    // create-update `(this, container, display, &out)` put the
                    // out-pointer in r9 (victory-bygone `xgamesave.rs`
                    // `create_container`/`create_update` signatures). Writing
                    // to r8 overwrote the guest's name/display string with the
                    // sentinel handle and left `*out` untouched, corrupting
                    // the container the title then enumerated/wrote by name.
                    // The alias drops `this`, so the named export sees the
                    // same three arguments and writes through the same r9
                    // out-pointer with a real handle.
                    16 => {
                        if alias(registry, "XGameSaveCreateContainer", 3)? {
                            return Ok(());
                        }
                        registry.register_with_status(
                            GAMESAVE_SLOTS,
                            name,
                            ServiceStatus::Partial,
                            move |args, _, memory| {
                                write_opaque_handle(
                                    &shared,
                                    args,
                                    memory,
                                    GAMESAVE_CONTAINER_HANDLE,
                                    args.r9,
                                )
                            },
                        );
                        Ok(())
                    }
                    23 => {
                        if alias(registry, "XGameSaveCreateUpdate", 3)? {
                            return Ok(());
                        }
                        registry.register_with_status(
                            GAMESAVE_SLOTS,
                            name,
                            ServiceStatus::Partial,
                            move |args, _, memory| {
                                write_opaque_handle(
                                    &shared,
                                    args,
                                    memory,
                                    GAMESAVE_UPDATE_HANDLE,
                                    args.r9,
                                )
                            },
                        );
                        Ok(())
                    }
                    // Async begins whose block position the reference model's
                    // signatures pin down: delete (provider, name, block) =>
                    // r9; read (container, names, count, block) => first
                    // stack argument; submit (update, block) => r8. Each
                    // error-completes E_NOTIMPL in the fallback; the result
                    // slots (12/22/29) take `(this, block)` and report the
                    // stored status. Aliased, the begin runs the named
                    // operation against the real store: a missing blob
                    // completes the read block with `E_GS_BLOB_NOT_FOUND`
                    // for the result slot instead of `E_NOTIMPL`.
                    11 => {
                        if alias(registry, "XGameSaveDeleteContainerAsync", 3)? {
                            return Ok(());
                        }
                        let state_ref = state_ref.clone();
                        registry.register_with_status(
                            GAMESAVE_SLOTS,
                            name,
                            ServiceStatus::Partial,
                            move |args, _, memory| {
                                async_complete_with(
                                    &shared, &state_ref, args, memory, args.r9, E_NOTIMPL,
                                )
                            },
                        );
                        Ok(())
                    }
                    12 => {
                        if alias(registry, "XGameSaveDeleteContainerResult", 1)? {
                            return Ok(());
                        }
                        let state_ref = state_ref.clone();
                        registry.register_with_status(
                            GAMESAVE_SLOTS,
                            name,
                            ServiceStatus::Partial,
                            move |args, _, _| Ok(async_status(&shared, &state_ref, args, args.rdx)),
                        );
                        Ok(())
                    }
                    21 => {
                        if alias(registry, "XGameSaveReadBlobDataAsync", 4)? {
                            return Ok(());
                        }
                        let state_ref = state_ref.clone();
                        registry.register_with_status(
                            GAMESAVE_SLOTS,
                            name,
                            ServiceStatus::Partial,
                            move |args, _, memory| {
                                let block = args.get(4, memory).map_err(fault)?;
                                async_complete_with(
                                    &shared, &state_ref, args, memory, block, E_NOTIMPL,
                                )
                            },
                        );
                        Ok(())
                    }
                    22 => {
                        if alias(registry, "XGameSaveReadBlobDataResult", 4)? {
                            return Ok(());
                        }
                        let state_ref = state_ref.clone();
                        registry.register_with_status(
                            GAMESAVE_SLOTS,
                            name,
                            ServiceStatus::Partial,
                            move |args, _, _| Ok(async_status(&shared, &state_ref, args, args.rdx)),
                        );
                        Ok(())
                    }
                    28 => {
                        if alias(registry, "XGameSaveSubmitUpdateAsync", 2)? {
                            return Ok(());
                        }
                        let state_ref = state_ref.clone();
                        registry.register_with_status(
                            GAMESAVE_SLOTS,
                            name,
                            ServiceStatus::Partial,
                            move |args, _, memory| {
                                async_complete_with(
                                    &shared, &state_ref, args, memory, args.r8, E_NOTIMPL,
                                )
                            },
                        );
                        Ok(())
                    }
                    29 => {
                        if alias(registry, "XGameSaveSubmitUpdateResult", 1)? {
                            return Ok(());
                        }
                        let state_ref = state_ref.clone();
                        registry.register_with_status(
                            GAMESAVE_SLOTS,
                            name,
                            ServiceStatus::Partial,
                            move |args, _, _| Ok(async_status(&shared, &state_ref, args, args.rdx)),
                        );
                        Ok(())
                    }
                    // Container-info and blob enumeration slots
                    // (13/14/15, 18/19): the named exports are callback
                    // tasks, and `register_method_alias` copies the task,
                    // so the guest callback runs once per real entry
                    // instead of the former accepted-and-silent `S_OK`.
                    // The measured reference vtable order is
                    // EnumerateBlobInfo at 18 and its by-name form at 19.
                    13 => {
                        if alias(registry, "XGameSaveGetContainerInfo", 4)? {
                            return Ok(());
                        }
                        registry.register_with_status(
                            GAMESAVE_SLOTS,
                            name,
                            ServiceStatus::Partial,
                            move |args, _, _| Ok(slot_ok(&shared, args)),
                        );
                        Ok(())
                    }
                    14 => {
                        if alias(registry, "XGameSaveEnumerateContainerInfo", 3)? {
                            return Ok(());
                        }
                        registry.register_with_status(
                            GAMESAVE_SLOTS,
                            name,
                            ServiceStatus::Partial,
                            move |args, _, _| Ok(slot_ok(&shared, args)),
                        );
                        Ok(())
                    }
                    15 => {
                        if alias(registry, "XGameSaveEnumerateContainerInfoByName", 4)? {
                            return Ok(());
                        }
                        register_stub_slot(registry, GAMESAVE_SLOTS, name, shared);
                        Ok(())
                    }
                    18 => {
                        if alias(registry, "XGameSaveEnumerateBlobInfo", 3)? {
                            return Ok(());
                        }
                        registry.register_with_status(
                            GAMESAVE_SLOTS,
                            name,
                            ServiceStatus::Partial,
                            move |args, _, _| Ok(slot_ok(&shared, args)),
                        );
                        Ok(())
                    }
                    19 => {
                        if alias(registry, "XGameSaveEnumerateBlobInfoByName", 4)? {
                            return Ok(());
                        }
                        register_stub_slot(registry, GAMESAVE_SLOTS, name, shared);
                        Ok(())
                    }
                    // 20 read blob data: `(container, names, &count,
                    // capacity, output)`; the named export takes all five.
                    // 25/26/27 submit-write/delete/update on the update
                    // handle: the measured reference vtable order, proved
                    // against the Wine reference launcher's `xgamesave.rs` vtable. Without the
                    // aliases slot 25 hit the default stub, which checks
                    // the real save handle as if it were an interface
                    // object and answers E_INVALIDARG, aborting the
                    // title's save.
                    20 => {
                        if alias(registry, "XGameSaveReadBlobData", 5)? {
                            return Ok(());
                        }
                        register_stub_slot(registry, GAMESAVE_SLOTS, name, shared);
                        Ok(())
                    }
                    25 => {
                        if alias(registry, "XGameSaveSubmitBlobWrite", 4)? {
                            return Ok(());
                        }
                        register_stub_slot(registry, GAMESAVE_SLOTS, name, shared);
                        Ok(())
                    }
                    26 => {
                        if alias(registry, "XGameSaveSubmitBlobDelete", 2)? {
                            return Ok(());
                        }
                        register_stub_slot(registry, GAMESAVE_SLOTS, name, shared);
                        Ok(())
                    }
                    27 => {
                        if alias(registry, "XGameSaveSubmitUpdate", 1)? {
                            return Ok(());
                        }
                        register_stub_slot(registry, GAMESAVE_SLOTS, name, shared);
                        Ok(())
                    }
                    // 17 close container, 24 close update: aliased, they
                    // release the real store handle; fallback accepts.
                    17 => {
                        if alias(registry, "XGameSaveCloseContainer", 1)? {
                            return Ok(());
                        }
                        registry.register_with_status(
                            GAMESAVE_SLOTS,
                            name,
                            ServiceStatus::Partial,
                            move |args, _, _| Ok(slot_ok(&shared, args)),
                        );
                        Ok(())
                    }
                    24 => {
                        if alias(registry, "XGameSaveCloseUpdate", 1)? {
                            return Ok(());
                        }
                        registry.register_with_status(
                            GAMESAVE_SLOTS,
                            name,
                            ServiceStatus::Partial,
                            move |args, _, _| Ok(slot_ok(&shared, args)),
                        );
                        Ok(())
                    }
                    _ => {
                        register_stub_slot(registry, GAMESAVE_SLOTS, name, shared);
                        Ok(())
                    }
                }
            },
        )
    }
}
