impl PrivateRuntimeApi {
    fn bind_store_slots(&self, registry: &mut ImportRegistry) -> Result<(), &'static str> {
        // Fixed answers only: context creation (opaque sentinel), the close
        // slots, empty product enumeration (`S_OK`, no callback; page two
        // is an illegal call), and the licence-changed registrations
        // (token only; licences never change here). Catalog, consumables,
        // purchase/update pages, licences and identifiers stay stubs.
        let state_ref = self
            .inner
            .lock()
            .map_err(|_| "private runtime state poisoned")?
            .state
            .clone();
        self.bind_new_class_slots(
            registry,
            STORE_SLOTS,
            "XStoreSlot",
            STORE_VTABLE_SLOTS,
            InterfaceClass::Store,
            |registry, slot, name, shared| match slot {
                3 => {
                    registry.register_with_status(
                        STORE_SLOTS,
                        name,
                        ServiceStatus::Partial,
                        move |args, _, memory| {
                            write_opaque_handle(
                                &shared,
                                args,
                                memory,
                                STORE_CONTEXT_HANDLE,
                                args.r8,
                            )
                        },
                    );
                    Ok(())
                }
                15 => {
                    registry.register_with_status(
                        STORE_SLOTS,
                        name,
                        ServiceStatus::Partial,
                        move |args, _, _| Ok(slot_ok(&shared, args)),
                    );
                    Ok(())
                }
                16 => {
                    registry.register_with_status(
                        STORE_SLOTS,
                        name,
                        ServiceStatus::Partial,
                        move |args, _, _| Ok(slot_false(&shared, args)),
                    );
                    Ok(())
                }
                17 => {
                    let state_ref = state_ref.clone();
                    registry.register_with_status(
                        STORE_SLOTS,
                        name,
                        ServiceStatus::Partial,
                        move |args, _, memory| {
                            async_complete_with(
                                &shared,
                                &state_ref,
                                args,
                                memory,
                                args.r8,
                                E_ILLEGAL_METHOD_CALL,
                            )
                        },
                    );
                    Ok(())
                }
                66 | 68 => {
                    // RegisterForLicenceChanged / package-licence-lost:
                    // (this, context, queue, ctx, callback, &token).
                    registry.register_with_status(
                        STORE_SLOTS,
                        name,
                        ServiceStatus::Partial,
                        move |args, _, memory| register_token_at(&shared, args, memory, 5),
                    );
                    Ok(())
                }
                67 | 69 => {
                    registry.register_with_status(
                        STORE_SLOTS,
                        name,
                        ServiceStatus::Partial,
                        move |args, _, _| Ok(slot_unregister(&shared, args)),
                    );
                    Ok(())
                }
                // 4 close context, 19 close query, 23 close licence.
                4 | 19 | 23 => {
                    registry.register_with_status(
                        STORE_SLOTS,
                        name,
                        ServiceStatus::Partial,
                        move |args, _, _| Ok(slot_ok(&shared, args)),
                    );
                    Ok(())
                }
                _ => {
                    register_stub_slot(registry, STORE_SLOTS, name, shared);
                    Ok(())
                }
            },
        )
    }
}
