impl PrivateRuntimeApi {
    fn bind_user_device_slots(&self, registry: &mut ImportRegistry) -> Result<(), &'static str> {
        // Slots 3-5 (0x18/0x20/0x28) of the reference device vtable:
        // find-user-for-device (any device pairs with the offline
        // signed-in user, as on the reference "press A" screen), and
        // association-changed register/unregister. When the named
        // `XUserRegisterForDeviceAssociationChanged` export is
        // registered (the standard services), slots 4/5 alias it and
        // its unregister companion exactly as the gamertag slot above
        // aliases `XUserGetGamertag`: `register_method_alias` drops
        // `this`, so the named handler stores `(queue, context,
        // callback)` in the `XUsers` association registry and the
        // callback is queued `(context, change)` when a noted device
        // is associated at sign-in. Without the named exports the
        // former token-only fallback remains (its callback never
        // runs). The reference vtable has no duplicate/close/compare
        // slots — those are the main user vtable's slots 3-5, already
        // served by the user class above.
        let state_ref = self
            .inner
            .lock()
            .map_err(|_| "private runtime state poisoned")?
            .state
            .clone();
        self.bind_new_class_slots(
            registry,
            USER_DEVICE_SLOTS,
            "XUserDeviceSlot",
            USER_DEVICE_VTABLE_SLOTS,
            InterfaceClass::UserDevice,
            |registry, slot, name, shared| match slot {
                3 => {
                    xuserdev_bind_line("user-device", 3, "find", "local");
                    let state_ref = state_ref.clone();
                    registry.register_with_status(
                        USER_DEVICE_SLOTS,
                        name,
                        ServiceStatus::Partial,
                        move |args, _, memory| {
                            if xuserdev_claim_line() {
                                xuserdev_emit(format!(
                                    "[xuserdev] phase=entry class=user-device slot=3 op=find \
                                     path=local this={:#x} device={:#x} out={:#x}",
                                    args.rcx, args.rdx, args.r8
                                ));
                            }
                            let result = user_find_for_device(&shared, &state_ref, args, memory);
                            if xuserdev_claim_line() {
                                let handle = match &result {
                                    Ok(rc) if *rc == S_OK => memory.read_u64(args.r8).map_or_else(
                                        |_| "unreadable".to_owned(),
                                        |handle| format!("{handle:#x}"),
                                    ),
                                    _ => "none".to_owned(),
                                };
                                xuserdev_emit(format!(
                                    "[xuserdev] phase=exit class=user-device slot=3 op=find \
                                     path=local rc={} handle={}",
                                    xuserdev_rc(&result),
                                    handle
                                ));
                            }
                            result
                        },
                    );
                    Ok(())
                }
                // Slot 4 (0x20): `(this, queue, context, callback,
                // &token)` — the named export's four arguments after
                // `this`, with `&token` on the first stack slot (the
                // fallback's `register_token_at(..., 4)` token index).
                // Aliased, the callback/context/queue reach the
                // `XUsers` association registry instead of being
                // discarded, so a title waiting on the association
                // callback is woken when its device is associated.
                // The aliased slot is served by the logging wrapper
                // around the same named handler (see
                // `register_xuserdev_aliased_slot`); a named handler
                // dispatch treats specially (context/data service)
                // keeps the true method alias, unlogged.
                4 => {
                    let named = registry
                        .binding(DLL, "XUserRegisterForDeviceAssociationChanged")
                        .filter(|handler| !handler.context_service && !handler.data_import)
                        .map(|handler| (Arc::clone(&handler.handler), handler.status));
                    if let Some((handler, status)) = named {
                        xuserdev_bind_line("user-device", 4, "register", "aliased");
                        register_xuserdev_aliased_slot(
                            registry, name, status, handler, shared, 4, 4,
                        );
                        Ok(())
                    } else if registry
                        .service_index(DLL, "XUserRegisterForDeviceAssociationChanged")
                        .is_some()
                    {
                        xuserdev_bind_line("user-device", 4, "register", "alias-unlogged");
                        let guard = object_guard(&shared);
                        registry
                            .register_method_alias(
                                USER_DEVICE_SLOTS,
                                name,
                                DLL,
                                "XUserRegisterForDeviceAssociationChanged",
                                4,
                                guard,
                            )
                            .map_err(|_| "interface slot registration conflict")?;
                        Ok(())
                    } else {
                        xuserdev_bind_line("user-device", 4, "register", "fallback");
                        registry.register_with_status(
                            USER_DEVICE_SLOTS,
                            name,
                            ServiceStatus::Partial,
                            move |args, _, memory| {
                                let entry = xuserdev_claim_line();
                                let token_out = if entry {
                                    args.get(4, memory).ok()
                                } else {
                                    None
                                };
                                if entry {
                                    xuserdev_emit(format!(
                                        "[xuserdev] phase=entry class=user-device slot=4 \
                                         op=register path=fallback this={:#x} queue={:#x} \
                                         context={:#x} callback={:#x} token_out={}",
                                        args.rcx,
                                        args.rdx,
                                        args.r8,
                                        args.r9,
                                        xuserdev_opt_ptr(token_out)
                                    ));
                                }
                                let result = register_token_at(&shared, args, memory, 4);
                                if xuserdev_claim_line() {
                                    xuserdev_emit(format!(
                                        "[xuserdev] phase=exit class=user-device slot=4 \
                                         op=register path=fallback rc={} token={}",
                                        xuserdev_rc(&result),
                                        xuserdev_written_token(memory, token_out, &result)
                                    ));
                                }
                                result
                            },
                        );
                        Ok(())
                    }
                }
                // Slot 5 (0x28): `(this, token)`, the named unregister's
                // single argument after `this`. Aliased, it removes the
                // registration (cancelling any queued delivery) that
                // slot 4 stored, instead of leaving it live.
                5 => {
                    let named = registry
                        .binding(DLL, "XUserUnregisterForDeviceAssociationChanged")
                        .filter(|handler| !handler.context_service && !handler.data_import)
                        .map(|handler| (Arc::clone(&handler.handler), handler.status));
                    if let Some((handler, status)) = named {
                        xuserdev_bind_line("user-device", 5, "unregister", "aliased");
                        register_xuserdev_aliased_slot(
                            registry, name, status, handler, shared, 5, 1,
                        );
                        Ok(())
                    } else if registry
                        .service_index(DLL, "XUserUnregisterForDeviceAssociationChanged")
                        .is_some()
                    {
                        xuserdev_bind_line("user-device", 5, "unregister", "alias-unlogged");
                        let guard = object_guard(&shared);
                        registry
                            .register_method_alias(
                                USER_DEVICE_SLOTS,
                                name,
                                DLL,
                                "XUserUnregisterForDeviceAssociationChanged",
                                1,
                                guard,
                            )
                            .map_err(|_| "interface slot registration conflict")?;
                        Ok(())
                    } else {
                        xuserdev_bind_line("user-device", 5, "unregister", "fallback");
                        registry.register_with_status(
                            USER_DEVICE_SLOTS,
                            name,
                            ServiceStatus::Partial,
                            move |args, _, _| {
                                if xuserdev_claim_line() {
                                    xuserdev_emit(format!(
                                        "[xuserdev] phase=entry class=user-device slot=5 \
                                         op=unregister path=fallback this={:#x} token={:#x}",
                                        args.rcx, args.rdx
                                    ));
                                }
                                let rc = slot_unregister(&shared, args);
                                if xuserdev_claim_line() {
                                    xuserdev_emit(format!(
                                        "[xuserdev] phase=exit class=user-device slot=5 \
                                         op=unregister path=fallback rc={rc:#x}"
                                    ));
                                }
                                Ok(rc)
                            },
                        );
                        Ok(())
                    }
                }
                _ => {
                    register_stub_slot(registry, USER_DEVICE_SLOTS, name, shared);
                    Ok(())
                }
            },
        )
    }

    /// Register the shared `QueryInterface`/`AddRef`/`Release` slots under a
    /// class's slot module and append their trampolines to its vtable.
    fn register_iunknown_slots(
        &self,
        registry: &mut ImportRegistry,
        module: &str,
        vtable: &mut Vec<u64>,
    ) -> Result<(), &'static str> {
        let shared = Arc::clone(&self.inner);
        registry.register_with_status(
            module,
            "QueryInterface",
            ServiceStatus::Partial,
            move |args, _, memory| query_interface(&shared, args, memory),
        );
        vtable.push(expose(registry, module, "QueryInterface")?);
        let shared = Arc::clone(&self.inner);
        registry.register_with_status(
            module,
            "AddRef",
            ServiceStatus::Partial,
            move |args, _, memory| add_ref(&shared, args, memory),
        );
        vtable.push(expose(registry, module, "AddRef")?);
        let shared = Arc::clone(&self.inner);
        registry.register_with_status(
            module,
            "Release",
            ServiceStatus::Partial,
            move |args, _, memory| release(&shared, args, memory),
        );
        vtable.push(expose(registry, module, "Release")?);
        Ok(())
    }

    fn register_local_slot(
        &self,
        registry: &mut ImportRegistry,
        name: &'static str,
    ) -> Result<(), &'static str> {
        let shared = Arc::clone(&self.inner);
        match name {
            "XAsyncBeginAlloc" => {
                registry.register_with_status(
                    SLOTS,
                    name,
                    ServiceStatus::Stub,
                    move |args, _, _| Ok(not_implemented(&shared, args)),
                );
            }
            _ => return Err("unknown interface slot"),
        }
        Ok(())
    }
}

