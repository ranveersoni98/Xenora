impl PrivateRuntimeApi {
    fn bind_game_title_slots(&self, registry: &mut ImportRegistry) -> Result<(), &'static str> {
        // Slot 3 (0x18): title id (synthetic session value). Slot 4 is
        // launch-new-game, which relaunches the host process in the
        // reference model; Xenora never does that, so it stays a stub.
        self.bind_new_class_slots(
            registry,
            GAME_TITLE_SLOTS,
            "XGameTitleSlot",
            GAME_TITLE_VTABLE_SLOTS,
            InterfaceClass::GameTitle,
            |registry, slot, name, shared| match slot {
                3 => {
                    registry.register_with_status(
                        GAME_TITLE_SLOTS,
                        name,
                        ServiceStatus::Partial,
                        move |args, _, memory| game_title_id(&shared, args, memory),
                    );
                    Ok(())
                }
                _ => {
                    register_stub_slot(registry, GAME_TITLE_SLOTS, name, shared);
                    Ok(())
                }
            },
        )
    }

    fn bind_game_features_slots(&self, registry: &mut ImportRegistry) -> Result<(), &'static str> {
        self.bind_new_class_slots(
            registry,
            GAME_FEATURES_SLOTS,
            "XGameFeaturesSlot",
            GAME_FEATURES_VTABLE_SLOTS,
            InterfaceClass::GameFeatures,
            |registry, slot, name, shared| match slot {
                3 => {
                    registry.register_with_status(
                        GAME_FEATURES_SLOTS,
                        name,
                        ServiceStatus::Partial,
                        move |args, _, _| Ok(game_feature_available(&shared, args)),
                    );
                    Ok(())
                }
                _ => {
                    register_stub_slot(registry, GAME_FEATURES_SLOTS, name, shared);
                    Ok(())
                }
            },
        )
    }

    fn bind_game_invites_slots(&self, registry: &mut ImportRegistry) -> Result<(), &'static str> {
        // Register/unregister for invite-received: token only, the callback
        // never runs (no invite arrives offline).
        self.bind_new_class_slots(
            registry,
            GAME_INVITES_SLOTS,
            "XGameInvitesSlot",
            GAME_INVITES_VTABLE_SLOTS,
            InterfaceClass::GameInvites,
            |registry, slot, name, shared| match slot {
                3 => {
                    registry.register_with_status(
                        GAME_INVITES_SLOTS,
                        name,
                        ServiceStatus::Partial,
                        move |args, _, memory| register_token_at(&shared, args, memory, 4),
                    );
                    Ok(())
                }
                4 => {
                    registry.register_with_status(
                        GAME_INVITES_SLOTS,
                        name,
                        ServiceStatus::Partial,
                        move |args, _, _| Ok(slot_unregister(&shared, args)),
                    );
                    Ok(())
                }
                _ => {
                    register_stub_slot(registry, GAME_INVITES_SLOTS, name, shared);
                    Ok(())
                }
            },
        )
    }

    fn bind_game_events_slots(&self, registry: &mut ImportRegistry) -> Result<(), &'static str> {
        // Slot 3 (0x18): write-event — accepted and dropped, as offline.
        self.bind_new_class_slots(
            registry,
            GAME_EVENTS_SLOTS,
            "XGameEventsSlot",
            GAME_EVENTS_VTABLE_SLOTS,
            InterfaceClass::GameEvents,
            |registry, slot, name, shared| match slot {
                3 => {
                    registry.register_with_status(
                        GAME_EVENTS_SLOTS,
                        name,
                        ServiceStatus::Partial,
                        move |args, _, _| Ok(slot_ok(&shared, args)),
                    );
                    Ok(())
                }
                _ => {
                    register_stub_slot(registry, GAME_EVENTS_SLOTS, name, shared);
                    Ok(())
                }
            },
        )
    }

    fn bind_display_shell_slots(&self, registry: &mut ImportRegistry) -> Result<(), &'static str> {
        // Slot 3 (0x18): launch URI — no store/browser/console app exists
        // here, so not-supported, as in the reference model. Slot 4
        // (0x20): acquire display deferral — an opaque sentinel instead of
        // a host power request (shortcut: no host display is held).
        // Slot 5 (0x28): close deferral, accepted.
        self.bind_new_class_slots(
            registry,
            DISPLAY_SHELL_SLOTS,
            "XDisplayShellSlot",
            DISPLAY_SHELL_VTABLE_SLOTS,
            InterfaceClass::DisplayShell,
            |registry, slot, name, shared| match slot {
                3 => {
                    registry.register_with_status(
                        DISPLAY_SHELL_SLOTS,
                        name,
                        ServiceStatus::Partial,
                        move |args, _, _| Ok(slot_not_supported(&shared, args)),
                    );
                    Ok(())
                }
                4 => {
                    registry.register_with_status(
                        DISPLAY_SHELL_SLOTS,
                        name,
                        ServiceStatus::Partial,
                        move |args, _, memory| {
                            write_opaque_handle(
                                &shared,
                                args,
                                memory,
                                DISPLAY_DEFERRAL_HANDLE,
                                args.rdx,
                            )
                        },
                    );
                    Ok(())
                }
                5 => {
                    registry.register_with_status(
                        DISPLAY_SHELL_SLOTS,
                        name,
                        ServiceStatus::Partial,
                        move |args, _, _| Ok(slot_ok(&shared, args)),
                    );
                    Ok(())
                }
                _ => {
                    register_stub_slot(registry, DISPLAY_SHELL_SLOTS, name, shared);
                    Ok(())
                }
            },
        )
    }

    fn bind_display_capture_slots(
        &self,
        registry: &mut ImportRegistry,
    ) -> Result<(), &'static str> {
        // Slot 5 (0x28): take screenshot — capture is unavailable here, so
        // not-supported, as in the reference model. Slots 3/4 (diagnostic
        // screenshot/clip) stay stubs there too.
        self.bind_new_class_slots(
            registry,
            DISPLAY_CAPTURE_SLOTS,
            "XDisplayCaptureSlot",
            DISPLAY_CAPTURE_VTABLE_SLOTS,
            InterfaceClass::DisplayCapture,
            |registry, slot, name, shared| match slot {
                5 => {
                    registry.register_with_status(
                        DISPLAY_CAPTURE_SLOTS,
                        name,
                        ServiceStatus::Partial,
                        move |args, _, _| Ok(slot_not_supported(&shared, args)),
                    );
                    Ok(())
                }
                _ => {
                    register_stub_slot(registry, DISPLAY_CAPTURE_SLOTS, name, shared);
                    Ok(())
                }
            },
        )
    }

    fn bind_user_gamertag_slots(&self, registry: &mut ImportRegistry) -> Result<(), &'static str> {
        // Slot 3 (0x18): `XUserGetGamertag` — alias the same-named
        // `xgameruntime.dll` export when a session registration provides
        // it (arity 5 after `this`, as in `USER_ALIASES`); otherwise an
        // error stub. The guard keeps the gamertag object authoritative.
        self.bind_new_class_slots(
            registry,
            USER_GAMERTAG_SLOTS,
            "XUserGamertagSlot",
            USER_GAMERTAG_VTABLE_SLOTS,
            InterfaceClass::UserGamertag,
            |registry, slot, name, shared| match slot {
                3 if registry.service_index(DLL, "XUserGetGamertag").is_some() => {
                    let guard = object_guard(&shared);
                    registry
                        .register_method_alias(
                            USER_GAMERTAG_SLOTS,
                            name,
                            DLL,
                            "XUserGetGamertag",
                            5,
                            guard,
                        )
                        .map_err(|_| "interface slot registration conflict")?;
                    Ok(())
                }
                _ => {
                    register_stub_slot(registry, USER_GAMERTAG_SLOTS, name, shared);
                    Ok(())
                }
            },
        )
    }
}
