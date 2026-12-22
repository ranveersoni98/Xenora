impl PrivateRuntimeApi {
    fn bind_gameui_slots(&self, registry: &mut ImportRegistry) -> Result<(), &'static str> {
        // Slots 7/8 (0x38/0x40): profile card completes at once (nothing to
        // show) and its result is the block status. Slots 11-13
        // (0x58/0x60/0x68): player picker — no host dialog, so the picker
        // completes at once with Xenora's one signed-in offline user as
        // the sole picked player (the thunk table's Async/ResultCount/
        // Result order at these offsets). Slots 17-19 (0x88/0x90/0x98):
        // text entry — Xenora shows no host dialog, so entry completes
        // `E_ABORT` (cancelled), as a dismissed dialog does in the
        // reference model. All other dialog slots stay stubs.
        let state_ref = self
            .inner
            .lock()
            .map_err(|_| "private runtime state poisoned")?
            .state
            .clone();
        self.bind_new_class_slots(
            registry,
            GAMEUI_SLOTS,
            "XGameUiSlot",
            GAMEUI_VTABLE_SLOTS,
            InterfaceClass::GameUi,
            |registry, slot, name, shared| match slot {
                7 => {
                    let state_ref = state_ref.clone();
                    registry.register_with_status(
                        GAMEUI_SLOTS,
                        name,
                        ServiceStatus::Partial,
                        move |args, _, memory| {
                            async_complete(&shared, &state_ref, args, memory, args.rdx)
                        },
                    );
                    Ok(())
                }
                8 => {
                    let state_ref = state_ref.clone();
                    registry.register_with_status(
                        GAMEUI_SLOTS,
                        name,
                        ServiceStatus::Partial,
                        move |args, _, _| Ok(async_status(&shared, &state_ref, args, args.rdx)),
                    );
                    Ok(())
                }
                11 => {
                    xuserdev_bind_line("game-ui", 11, "picker-async", "local");
                    let state_ref = state_ref.clone();
                    registry.register_with_status(
                        GAMEUI_SLOTS,
                        name,
                        ServiceStatus::Partial,
                        move |args, _, memory| {
                            if xuserdev_claim_line() {
                                xuserdev_emit(format!(
                                    "[xuserdev] phase=entry class=game-ui slot=11 \
                                     op=picker-async this={:#x} block={:#x} r8={:#x} r9={:#x}",
                                    args.rcx, args.rdx, args.r8, args.r9
                                ));
                            }
                            let result = gameui_picker_begin(&shared, &state_ref, args, memory);
                            if matches!(result, Ok(0))
                                && picker_selected_offline_user(&shared, &state_ref, args.rdx)
                                && let Some(state) = state_ref.upgrade()
                            {
                                // The picker is the engagement path: the
                                // picked offline user becomes signed in and
                                // the association/change callbacks a menu
                                // registered are delivered (idempotent with
                                // the XUserAddResult trigger). A picker that
                                // selected nobody is a cancel, not engagement.
                                let (associations, changes) = state
                                    .xusers
                                    .lock()
                                    .expect("XUser state")
                                    .note_picker_selection();
                                super::super::xuser::submit_association_deliveries(
                                    &state,
                                    memory,
                                    associations,
                                );
                                super::super::xuser::submit_change_deliveries(&state, changes);
                            }
                            if xuserdev_claim_line() {
                                xuserdev_emit(format!(
                                    "[xuserdev] phase=exit class=game-ui slot=11 \
                                     op=picker-async rc={}",
                                    xuserdev_rc(&result)
                                ));
                            }
                            result
                        },
                    );
                    Ok(())
                }
                12 => {
                    xuserdev_bind_line("game-ui", 12, "picker-count", "local");
                    let state_ref = state_ref.clone();
                    registry.register_with_status(
                        GAMEUI_SLOTS,
                        name,
                        ServiceStatus::Partial,
                        move |args, _, memory| {
                            if xuserdev_claim_line() {
                                xuserdev_emit(format!(
                                    "[xuserdev] phase=entry class=game-ui slot=12 \
                                     op=picker-count this={:#x} block={:#x} count_out={:#x}",
                                    args.rcx, args.rdx, args.r8
                                ));
                            }
                            let result = gameui_picker_count(&shared, &state_ref, args, memory);
                            if xuserdev_claim_line() {
                                xuserdev_emit(format!(
                                    "[xuserdev] phase=exit class=game-ui slot=12 \
                                     op=picker-count rc={}",
                                    xuserdev_rc(&result)
                                ));
                            }
                            result
                        },
                    );
                    Ok(())
                }
                13 => {
                    xuserdev_bind_line("game-ui", 13, "picker-result", "local");
                    let state_ref = state_ref.clone();
                    registry.register_with_status(
                        GAMEUI_SLOTS,
                        name,
                        ServiceStatus::Partial,
                        move |args, _, memory| {
                            let entry = xuserdev_claim_line();
                            let used = if entry {
                                args.get(4, memory).ok()
                            } else {
                                None
                            };
                            if entry {
                                xuserdev_emit(format!(
                                    "[xuserdev] phase=entry class=game-ui slot=13 \
                                     op=picker-result this={:#x} block={:#x} \
                                     buffer_count={:#x} buffer={:#x} used={}",
                                    args.rcx,
                                    args.rdx,
                                    args.r8,
                                    args.r9,
                                    xuserdev_opt_ptr(used)
                                ));
                            }
                            let result = gameui_picker_result(&shared, &state_ref, args, memory);
                            if xuserdev_claim_line() {
                                xuserdev_emit(format!(
                                    "[xuserdev] phase=exit class=game-ui slot=13 \
                                     op=picker-result rc={}",
                                    xuserdev_rc(&result)
                                ));
                            }
                            result
                        },
                    );
                    Ok(())
                }
                16 => {
                    registry.register_with_status(
                        GAMEUI_SLOTS,
                        name,
                        ServiceStatus::Partial,
                        move |args, _, _| Ok(gameui_notification_position(&shared, args)),
                    );
                    Ok(())
                }
                17 => {
                    let state_ref = state_ref.clone();
                    registry.register_with_status(
                        GAMEUI_SLOTS,
                        name,
                        ServiceStatus::Partial,
                        move |args, _, memory| {
                            async_complete_with(
                                &shared, &state_ref, args, memory, args.rdx, E_ABORT,
                            )
                        },
                    );
                    Ok(())
                }
                18 => {
                    let state_ref = state_ref.clone();
                    registry.register_with_status(
                        GAMEUI_SLOTS,
                        name,
                        ServiceStatus::Partial,
                        move |args, _, memory| gameui_text_size(&shared, &state_ref, args, memory),
                    );
                    Ok(())
                }
                19 => {
                    let state_ref = state_ref.clone();
                    registry.register_with_status(
                        GAMEUI_SLOTS,
                        name,
                        ServiceStatus::Partial,
                        move |args, _, memory| {
                            gameui_text_result(&shared, &state_ref, args, memory)
                        },
                    );
                    Ok(())
                }
                _ => {
                    register_stub_slot(registry, GAMEUI_SLOTS, name, shared);
                    Ok(())
                }
            },
        )
    }
}
