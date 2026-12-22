impl PrivateRuntimeApi {
    /// Bind the user class's 35 slots. Implemented slots alias the same-named
    /// `xgameruntime.dll` exports when those exist; the pure compare and
    /// change-event registration are local; `XUserGetState` aliases when a
    /// named export provides it and otherwise answers signed-in (0) for any
    /// handle (the reference model ignores the handle). Remaining slots are
    /// error-complete `E_NOTIMPL` stubs, so a title probing them fails
    /// instead of waiting.
    fn bind_user_slots(&self, registry: &mut ImportRegistry) -> Result<(), &'static str> {
        if registry.is_image_provider(USER_SLOTS) {
            return Err("interface slot ownership conflict");
        }
        for name in ["QueryInterface", "AddRef", "Release"]
            .into_iter()
            .chain(USER_SLOTS_NAMES)
        {
            if registry.has_binding(USER_SLOTS, name) {
                return Err("interface slot ownership conflict");
            }
        }

        let mut vtable = Vec::with_capacity(USER_VTABLE_SLOTS);
        {
            let shared = Arc::clone(&self.inner);
            registry.register_with_status(
                USER_SLOTS,
                "QueryInterface",
                ServiceStatus::Partial,
                move |args, _, memory| query_interface(&shared, args, memory),
            );
            vtable.push(expose(registry, USER_SLOTS, "QueryInterface")?);
        }
        {
            let shared = Arc::clone(&self.inner);
            registry.register_with_status(
                USER_SLOTS,
                "AddRef",
                ServiceStatus::Partial,
                move |args, _, memory| add_ref(&shared, args, memory),
            );
            vtable.push(expose(registry, USER_SLOTS, "AddRef")?);
        }
        {
            let shared = Arc::clone(&self.inner);
            registry.register_with_status(
                USER_SLOTS,
                "Release",
                ServiceStatus::Partial,
                move |args, _, memory| release(&shared, args, memory),
            );
            vtable.push(expose(registry, USER_SLOTS, "Release")?);
        }

        let guard = object_guard(&self.inner);
        let state_ref = || {
            self.inner
                .lock()
                .map_err(|_| "private runtime state poisoned")
                .map(|inner| inner.state.clone())
        };
        for name in USER_SLOTS_NAMES {
            let index = match name {
                "XUserCompare" => {
                    let shared = Arc::clone(&self.inner);
                    let state_ref = state_ref()?;
                    registry.register_with_status(
                        USER_SLOTS,
                        name,
                        ServiceStatus::Partial,
                        move |args, _, _| Ok(user_compare(&shared, &state_ref, args)),
                    );
                    registry
                        .service_index(USER_SLOTS, name)
                        .ok_or("interface slot registration missing")?
                }
                "XUserRegisterForChangeEvent" if registry.service_index(DLL, name).is_some() => {
                    // The named export stores the callback and delivers the
                    // sign-in change event; the slot shape is the same four
                    // arguments after `this` (queue, context, callback,
                    // &token), so alias instead of discarding them.
                    registry
                        .register_method_alias(USER_SLOTS, name, DLL, name, 4, Arc::clone(&guard))
                        .map_err(|_| "interface slot registration conflict")?
                }
                "XUserUnregisterForChangeEvent" if registry.service_index(DLL, name).is_some() => {
                    registry
                        .register_method_alias(USER_SLOTS, name, DLL, name, 2, Arc::clone(&guard))
                        .map_err(|_| "interface slot registration conflict")?
                }
                "XUserRegisterForChangeEvent" => {
                    let shared = Arc::clone(&self.inner);
                    registry.register_with_status(
                        USER_SLOTS,
                        name,
                        ServiceStatus::Partial,
                        move |args, _, memory| register_change_event(&shared, args, memory),
                    );
                    registry
                        .service_index(USER_SLOTS, name)
                        .ok_or("interface slot registration missing")?
                }
                "XUserUnregisterForChangeEvent" => {
                    let shared = Arc::clone(&self.inner);
                    registry.register_with_status(
                        USER_SLOTS,
                        name,
                        ServiceStatus::Partial,
                        move |args, _, _| Ok(if owned(&shared, args.rcx) { 1 } else { 0 }),
                    );
                    registry
                        .service_index(USER_SLOTS, name)
                        .ok_or("interface slot registration missing")?
                }
                "XUserGetState" if registry.service_index(DLL, name).is_none() => {
                    let shared = Arc::clone(&self.inner);
                    registry.register_with_status(
                        USER_SLOTS,
                        name,
                        ServiceStatus::Partial,
                        move |args, _, memory| user_get_state(&shared, args, memory),
                    );
                    registry
                        .service_index(USER_SLOTS, name)
                        .ok_or("interface slot registration missing")?
                }
                // R4 hardening (U3a spec): when the named ResolveIssue
                // exports are absent, error-complete the block instead
                // of the synchronous E_NOTIMPL stub (which would leave
                // pollers pending forever). Deferral-safe: complete with
                // E_NOTIMPL through the offline async machinery.
                "XUserResolveIssueWithUiAsync" | "XUserResolveIssueWithUiUtf16Async"
                    if registry.service_index(DLL, name).is_none() =>
                {
                    let shared = Arc::clone(&self.inner);
                    let state_ref = state_ref()?;
                    registry.register_with_status(
                        USER_SLOTS,
                        name,
                        ServiceStatus::Partial,
                        move |args, _, memory| {
                            resolve_issue_fallback(&shared, &state_ref, args, memory)
                        },
                    );
                    registry
                        .service_index(USER_SLOTS, name)
                        .ok_or("interface slot registration missing")?
                }
                "XUserResolveIssueWithUiResult" | "XUserResolveIssueWithUiUtf16Result"
                    if registry.service_index(DLL, name).is_none() =>
                {
                    let shared = Arc::clone(&self.inner);
                    let state_ref = state_ref()?;
                    registry.register_with_status(
                        USER_SLOTS,
                        name,
                        ServiceStatus::Partial,
                        move |args, _, _| Ok(async_status(&shared, &state_ref, args, args.rdx)),
                    );
                    registry
                        .service_index(USER_SLOTS, name)
                        .ok_or("interface slot registration missing")?
                }
                // R4 continuation: gamer-picture begin has the public
                // `(user, gamertag, block)` shape, so the block is r9 once
                // `this` is dropped. Error-complete it with E_NOTIMPL
                // instead of the synchronous stub (which would leave
                // pollers pending forever); its size/result companions
                // then report the stored status.
                "XUserGetGamerPictureAsync" if registry.service_index(DLL, name).is_none() => {
                    let shared = Arc::clone(&self.inner);
                    let state_ref = state_ref()?;
                    registry.register_with_status(
                        USER_SLOTS,
                        name,
                        ServiceStatus::Partial,
                        move |args, _, memory| {
                            async_complete_with(
                                &shared, &state_ref, args, memory, args.r9, E_NOTIMPL,
                            )
                        },
                    );
                    registry
                        .service_index(USER_SLOTS, name)
                        .ok_or("interface slot registration missing")?
                }
                "XUserGetGamerPictureResultSize" | "XUserGetGamerPictureResult"
                    if registry.service_index(DLL, name).is_none() =>
                {
                    let shared = Arc::clone(&self.inner);
                    let state_ref = state_ref()?;
                    registry.register_with_status(
                        USER_SLOTS,
                        name,
                        ServiceStatus::Partial,
                        move |args, _, _| Ok(async_status(&shared, &state_ref, args, args.rdx)),
                    );
                    registry
                        .service_index(USER_SLOTS, name)
                        .ok_or("interface slot registration missing")?
                }
                // Resolve-privilege pair: the named exports complete the
                // block at once with S_OK (xuser.rs: the offline user is
                // granted privileges 254/203, the same answer
                // XUserCheckPrivilege writes as a granted flag). Absent
                // those exports the slot shape `(this, handle, options,
                // privilege, block)` puts the block on the first stack
                // argument, so complete it here
                // instead of the synchronous stub (which would strand
                // pollers pending forever); the result slot reports the
                // stored status. This is the account/profile gate a
                // title resolves after the picker, before gameplay.
                "XUserResolvePrivilegeAsync" if registry.service_index(DLL, name).is_none() => {
                    let shared = Arc::clone(&self.inner);
                    let state_ref = state_ref()?;
                    registry.register_with_status(
                        USER_SLOTS,
                        name,
                        ServiceStatus::Partial,
                        move |args, _, memory| {
                            let block = args.get(4, memory).map_err(fault)?;
                            async_complete(&shared, &state_ref, args, memory, block)
                        },
                    );
                    registry
                        .service_index(USER_SLOTS, name)
                        .ok_or("interface slot registration missing")?
                }
                "XUserResolvePrivilegeResult" if registry.service_index(DLL, name).is_none() => {
                    let shared = Arc::clone(&self.inner);
                    let state_ref = state_ref()?;
                    registry.register_with_status(
                        USER_SLOTS,
                        name,
                        ServiceStatus::Partial,
                        move |args, _, _| Ok(async_status(&shared, &state_ref, args, args.rdx)),
                    );
                    registry
                        .service_index(USER_SLOTS, name)
                        .ok_or("interface slot registration missing")?
                }
                _ if user_alias_arity(name).is_some()
                    && registry.service_index(DLL, name).is_some() =>
                {
                    registry
                        .register_method_alias(
                            USER_SLOTS,
                            name,
                            DLL,
                            name,
                            user_alias_arity(name).expect("checked above"),
                            Arc::clone(&guard),
                        )
                        .map_err(|_| "interface slot registration conflict")?
                }
                _ => {
                    let shared = Arc::clone(&self.inner);
                    registry.register_with_status(
                        USER_SLOTS,
                        name,
                        ServiceStatus::Stub,
                        move |args, _, _| Ok(not_implemented(&shared, args)),
                    );
                    registry
                        .service_index(USER_SLOTS, name)
                        .ok_or("interface slot registration missing")?
                }
            };
            vtable.push(registry.dynamic_trampolines().expose(index));
        }

        let mut inner = self
            .inner
            .lock()
            .map_err(|_| "private runtime state poisoned")?;
        inner.user.vtable = vtable;
        Ok(())
    }
}
