impl PrivateRuntimeApi {
    /// Bind every served class's slots (threading, user and its gamertag /
    /// device objects, storage, package, networking, display HDR/shell/
    /// capture, speech, system/analytics, game UI, game saves, store, and
    /// game title/features/invites/events) and expose their trampolines.
    ///
    /// Call after the standard services registered the named exports this
    /// forwards to, and before guest execution starts.
    pub fn bind_interface_slots(&self, registry: &mut ImportRegistry) -> Result<(), &'static str> {
        if self
            .inner
            .lock()
            .map_err(|_| "private runtime state poisoned")?
            .threading
            .vtable
            .is_empty()
        {
            self.bind_threading_slots(registry)?;
        }
        if self
            .inner
            .lock()
            .map_err(|_| "private runtime state poisoned")?
            .user
            .vtable
            .is_empty()
        {
            self.bind_user_slots(registry)?;
        }
        if self
            .inner
            .lock()
            .map_err(|_| "private runtime state poisoned")?
            .storage
            .vtable
            .is_empty()
        {
            self.bind_storage_slots(registry)?;
        }
        if self
            .inner
            .lock()
            .map_err(|_| "private runtime state poisoned")?
            .package
            .vtable
            .is_empty()
        {
            self.bind_package_slots(registry)?;
        }
        if self
            .inner
            .lock()
            .map_err(|_| "private runtime state poisoned")?
            .networking
            .vtable
            .is_empty()
        {
            self.bind_networking_slots(registry)?;
        }
        if self
            .inner
            .lock()
            .map_err(|_| "private runtime state poisoned")?
            .display
            .vtable
            .is_empty()
        {
            self.bind_display_slots(registry)?;
        }
        if self
            .inner
            .lock()
            .map_err(|_| "private runtime state poisoned")?
            .speech
            .vtable
            .is_empty()
        {
            self.bind_speech_slots(registry)?;
        }
        if self
            .inner
            .lock()
            .map_err(|_| "private runtime state poisoned")?
            .system
            .vtable
            .is_empty()
        {
            self.bind_system_slots(registry)?;
        }
        if self
            .inner
            .lock()
            .map_err(|_| "private runtime state poisoned")?
            .analytics
            .vtable
            .is_empty()
        {
            self.bind_analytics_slots(registry)?;
        }
        if self
            .inner
            .lock()
            .map_err(|_| "private runtime state poisoned")?
            .gameui
            .vtable
            .is_empty()
        {
            self.bind_gameui_slots(registry)?;
        }
        if self
            .inner
            .lock()
            .map_err(|_| "private runtime state poisoned")?
            .gamesave
            .vtable
            .is_empty()
        {
            self.bind_gamesave_slots(registry)?;
        }
        if self
            .inner
            .lock()
            .map_err(|_| "private runtime state poisoned")?
            .store
            .vtable
            .is_empty()
        {
            self.bind_store_slots(registry)?;
        }
        if self
            .inner
            .lock()
            .map_err(|_| "private runtime state poisoned")?
            .game_title
            .vtable
            .is_empty()
        {
            self.bind_game_title_slots(registry)?;
        }
        if self
            .inner
            .lock()
            .map_err(|_| "private runtime state poisoned")?
            .game_features
            .vtable
            .is_empty()
        {
            self.bind_game_features_slots(registry)?;
        }
        if self
            .inner
            .lock()
            .map_err(|_| "private runtime state poisoned")?
            .game_invites
            .vtable
            .is_empty()
        {
            self.bind_game_invites_slots(registry)?;
        }
        if self
            .inner
            .lock()
            .map_err(|_| "private runtime state poisoned")?
            .game_events
            .vtable
            .is_empty()
        {
            self.bind_game_events_slots(registry)?;
        }
        if self
            .inner
            .lock()
            .map_err(|_| "private runtime state poisoned")?
            .display_shell
            .vtable
            .is_empty()
        {
            self.bind_display_shell_slots(registry)?;
        }
        if self
            .inner
            .lock()
            .map_err(|_| "private runtime state poisoned")?
            .display_capture
            .vtable
            .is_empty()
        {
            self.bind_display_capture_slots(registry)?;
        }
        if self
            .inner
            .lock()
            .map_err(|_| "private runtime state poisoned")?
            .user_gamertag
            .vtable
            .is_empty()
        {
            self.bind_user_gamertag_slots(registry)?;
        }
        if self
            .inner
            .lock()
            .map_err(|_| "private runtime state poisoned")?
            .user_device
            .vtable
            .is_empty()
        {
            self.bind_user_device_slots(registry)?;
        }
        Ok(())
    }

    fn bind_threading_slots(&self, registry: &mut ImportRegistry) -> Result<(), &'static str> {
        if registry.is_image_provider(SLOTS) {
            return Err("interface slot ownership conflict");
        }
        for name in ["QueryInterface", "AddRef", "Release"]
            .into_iter()
            .chain(THREADING_SLOTS)
        {
            if registry.has_binding(SLOTS, name) {
                return Err("interface slot ownership conflict");
            }
        }

        let mut vtable = Vec::with_capacity(THREADING_VTABLE_SLOTS);
        {
            let shared = Arc::clone(&self.inner);
            registry.register_with_status(
                SLOTS,
                "QueryInterface",
                ServiceStatus::Partial,
                move |args, _, memory| query_interface(&shared, args, memory),
            );
            vtable.push(expose(registry, SLOTS, "QueryInterface")?);
        }
        {
            let shared = Arc::clone(&self.inner);
            registry.register_with_status(
                SLOTS,
                "AddRef",
                ServiceStatus::Partial,
                move |args, _, memory| add_ref(&shared, args, memory),
            );
            vtable.push(expose(registry, SLOTS, "AddRef")?);
        }
        {
            let shared = Arc::clone(&self.inner);
            registry.register_with_status(
                SLOTS,
                "Release",
                ServiceStatus::Partial,
                move |args, _, memory| release(&shared, args, memory),
            );
            vtable.push(expose(registry, SLOTS, "Release")?);
        }

        let guard = object_guard(&self.inner);
        for name in THREADING_SLOTS {
            let index = if let Some(arity) = alias_arity(name) {
                registry
                    .register_method_alias(SLOTS, name, DLL, name, arity, Arc::clone(&guard))
                    .map_err(|_| "interface slot registration conflict")?
            } else {
                self.register_local_slot(registry, name)?;
                registry
                    .service_index(SLOTS, name)
                    .ok_or("interface slot registration missing")?
            };
            vtable.push(registry.dynamic_trampolines().expose(index));
        }

        let mut inner = self
            .inner
            .lock()
            .map_err(|_| "private runtime state poisoned")?;
        inner.threading.vtable = vtable;
        Ok(())
    }
}
