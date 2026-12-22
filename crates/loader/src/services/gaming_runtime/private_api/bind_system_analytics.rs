impl PrivateRuntimeApi {
    /// Bind one of the newer classes: shared `IUnknown` slots plus slots
    /// `3..total_slots`, each registered by `register_slot` (which receives
    /// the slot index; reference-model names and offsets go in its match).
    /// Slot registry names are internal (`{prefix}{index}`), like the
    /// `XPackageSlot*` gaps above; only the vtable positions are guest-visible.
    fn bind_new_class_slots<F>(
        &self,
        registry: &mut ImportRegistry,
        module: &'static str,
        prefix: &'static str,
        total_slots: usize,
        class: InterfaceClass,
        mut register_slot: F,
    ) -> Result<(), &'static str>
    where
        F: FnMut(&mut ImportRegistry, usize, &str, Arc<Mutex<Inner>>) -> Result<(), &'static str>,
    {
        if registry.is_image_provider(module) {
            return Err("interface slot ownership conflict");
        }
        for slot in 3..total_slots {
            if registry.has_binding(module, &format!("{prefix}{slot}")) {
                return Err("interface slot ownership conflict");
            }
        }
        for name in ["QueryInterface", "AddRef", "Release"] {
            if registry.has_binding(module, name) {
                return Err("interface slot ownership conflict");
            }
        }
        let mut vtable = Vec::with_capacity(total_slots);
        self.register_iunknown_slots(registry, module, &mut vtable)?;
        for slot in 3..total_slots {
            let name = format!("{prefix}{slot}");
            let shared = Arc::clone(&self.inner);
            register_slot(registry, slot, &name, shared)?;
            vtable.push(expose(registry, module, &name)?);
        }
        let mut inner = self
            .inner
            .lock()
            .map_err(|_| "private runtime state poisoned")?;
        match class {
            InterfaceClass::Threading => inner.threading.vtable = vtable,
            InterfaceClass::User => inner.user.vtable = vtable,
            InterfaceClass::Storage => inner.storage.vtable = vtable,
            InterfaceClass::Package => inner.package.vtable = vtable,
            InterfaceClass::Networking => inner.networking.vtable = vtable,
            InterfaceClass::Display => inner.display.vtable = vtable,
            InterfaceClass::Speech => inner.speech.vtable = vtable,
            InterfaceClass::System => inner.system.vtable = vtable,
            InterfaceClass::Analytics => inner.analytics.vtable = vtable,
            InterfaceClass::GameUi => inner.gameui.vtable = vtable,
            InterfaceClass::GameSave => inner.gamesave.vtable = vtable,
            InterfaceClass::Store => inner.store.vtable = vtable,
            InterfaceClass::GameTitle => inner.game_title.vtable = vtable,
            InterfaceClass::GameFeatures => inner.game_features.vtable = vtable,
            InterfaceClass::GameInvites => inner.game_invites.vtable = vtable,
            InterfaceClass::GameEvents => inner.game_events.vtable = vtable,
            InterfaceClass::DisplayShell => inner.display_shell.vtable = vtable,
            InterfaceClass::DisplayCapture => inner.display_capture.vtable = vtable,
            InterfaceClass::UserGamertag => inner.user_gamertag.vtable = vtable,
            InterfaceClass::UserDevice => inner.user_device.vtable = vtable,
        }
        Ok(())
    }

    fn bind_system_slots(&self, registry: &mut ImportRegistry) -> Result<(), &'static str> {
        // Slots 3/4/5 (0x18/0x20/0x28): console id, sandbox, device id —
        // fixed offline strings in the reference model. The 2026 interface
        // calls the same three slots.
        self.bind_new_class_slots(
            registry,
            SYSTEM_SLOTS,
            "XSystemSlot",
            SYSTEM_VTABLE_SLOTS,
            InterfaceClass::System,
            |registry, slot, name, shared| match slot {
                3 => {
                    registry.register_with_status(
                        SYSTEM_SLOTS,
                        name,
                        ServiceStatus::Partial,
                        move |args, _, memory| {
                            system_put_string(&shared, args, memory, SYSTEM_CONSOLE_ID)
                        },
                    );
                    Ok(())
                }
                4 => {
                    registry.register_with_status(
                        SYSTEM_SLOTS,
                        name,
                        ServiceStatus::Partial,
                        move |args, _, memory| {
                            system_put_string(&shared, args, memory, SYSTEM_SANDBOX_ID)
                        },
                    );
                    Ok(())
                }
                5 => {
                    registry.register_with_status(
                        SYSTEM_SLOTS,
                        name,
                        ServiceStatus::Partial,
                        move |args, _, memory| {
                            system_put_string(&shared, args, memory, SYSTEM_DEVICE_ID)
                        },
                    );
                    Ok(())
                }
                _ => {
                    register_stub_slot(registry, SYSTEM_SLOTS, name, shared);
                    Ok(())
                }
            },
        )
    }

    fn bind_analytics_slots(&self, registry: &mut ImportRegistry) -> Result<(), &'static str> {
        // Slot 3 (0x18): analytics info into the caller's buffer.
        self.bind_new_class_slots(
            registry,
            ANALYTICS_SLOTS,
            "XAnalyticsSlot",
            ANALYTICS_VTABLE_SLOTS,
            InterfaceClass::Analytics,
            |registry, slot, name, shared| match slot {
                3 => {
                    registry.register_with_status(
                        ANALYTICS_SLOTS,
                        name,
                        ServiceStatus::Partial,
                        move |args, _, memory| analytics_info(&shared, args, memory),
                    );
                    Ok(())
                }
                _ => {
                    register_stub_slot(registry, ANALYTICS_SLOTS, name, shared);
                    Ok(())
                }
            },
        )
    }
}
