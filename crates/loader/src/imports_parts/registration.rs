impl ImportRegistry {
    /// Describe the canonical binding behind an import without calling it.
    pub fn binding(&self, module: &str, symbol: &str) -> Option<&ServiceDescriptor> {
        self.service_index(module, symbol)
            .map(|index| &self.handlers[index])
    }

    /// Resolve an exact typed import key to its service descriptor.
    pub fn binding_key(&self, module: &str, name: &ImportName) -> Option<&ServiceDescriptor> {
        self.index(module, name).map(|index| &self.handlers[index])
    }

    /// Service index of one resolution key, for runtime callers that bind
    /// through the shared dynamic-trampoline table instead of the registry.
    pub(crate) fn resolution_index(&self, module: &str, name: &ImportName) -> Option<usize> {
        self.index(module, name)
    }

    /// Test support: invoke the start closure of a callback-task service
    /// directly. Production dispatch goes through the frame machinery in
    /// [`ImportRegistry::dispatch`], which needs a guest stack; unit tests of
    /// service semantics only need the closure itself.
    #[cfg(test)]
    pub(crate) fn start_callback_task(
        &self,
        module: &str,
        name: &ImportName,
        args: &Win64Args,
        teb: u64,
        memory: &mut GuestMemory,
        scratch: u64,
    ) -> Result<CallbackStart, ExitReason> {
        let index = self.index(module, name).expect("callback task service");
        let start = self
            .callback_task(index)
            .expect("registered callback task");
        start(args, teb, memory, scratch)
    }

    /// Iterate all canonical registered (module, symbol, status) tuples.
    ///
    /// Each entry is returned exactly once regardless of how many API-set alias
    /// keys point at the same underlying handler.
    pub fn iter_registered(&self) -> impl Iterator<Item = (&str, &str, ServiceStatus)> {
        self.handlers
            .iter()
            .map(|d| (d.module.as_str(), d.symbol.as_str(), d.status))
    }

    /// Iterate every canonical service descriptor exactly once. Unlike
    /// [`Self::iter_registered`], this exposes the descriptor's metadata, including
    /// whether its status was explicit.
    pub fn iter_service_descriptors(&self) -> impl Iterator<Item = &ServiceDescriptor> {
        self.handlers.iter()
    }

    /// Iterate every key that can resolve an import: canonical keys, named
    /// cross-module aliases, same-module aliases and ordinal aliases. The
    /// descriptor is the canonical service the key resolves to.
    pub fn iter_resolution_keys(
        &self,
    ) -> impl Iterator<Item = (&str, &ImportName, &ServiceDescriptor)> {
        self.services
            .iter()
            .map(|((module, name), &index)| (module.as_str(), name, &self.handlers[index]))
    }

    /// Return (alias_module_lowercase, symbol) pairs that resolve to a canonical handler
    /// in a different module.
    pub fn iter_aliases(&self) -> impl Iterator<Item = (&str, &str, &str)> {
        // `services` maps (module_lc, symbol) -> handler_index.
        // An alias exists when module_lc != handlers[index].module.to_lowercase().
        self.services.iter().filter_map(|((mod_lc, name), &idx)| {
            let ImportName::Name(sym) = name else {
                return None;
            };
            let canonical_mod = self.handlers[idx].module.to_ascii_lowercase();
            if *mod_lc != canonical_mod {
                Some((
                    mod_lc.as_str(),
                    sym.as_str(),
                    self.handlers[idx].module.as_str(),
                ))
            } else {
                None
            }
        })
    }

    pub fn set_status(&mut self, module: &str, symbol: &str, status: ServiceStatus) {
        let index = self
            .service_index(module, symbol)
            .expect("registered service");
        self.handlers[index].status = status;
        self.handlers[index].status_explicit = true;
    }

    /// Register a named service with an explicit implementation status.
    ///
    /// # Panics
    ///
    /// As [`Self::register`].
    pub fn register_with_status<F>(
        &mut self,
        module: &str,
        symbol: &str,
        status: ServiceStatus,
        handler: F,
    ) where
        F: Fn(&Win64Args, &mut CpuState, &mut GuestMemory) -> Result<u64, ExitReason>
            + Send
            + Sync
            + 'static,
    {
        let name = ImportName::Name(symbol.to_owned());
        if let Err(error) = self.try_register(module, name, status, Arc::new(handler)) {
            panic!("{error}");
        }
    }

    /// Give an already registered service a region-locked implementation
    /// that dispatch may run without an exclusive window.
    ///
    /// # Panics
    ///
    /// If the service is not registered. Only a plain service (no method
    /// guard, callback task or context-service behavior) is accepted: those
    /// dispatcher paths need the exclusive view, so setting a shared handler
    /// on one would silently skip their behavior.
    pub(crate) fn set_shared_handler<F>(&mut self, module: &str, symbol: &str, handler: F)
    where
        F: for<'a> Fn(
                &Win64Args,
                &mut CpuState,
                &SharedMemory<'a>,
            ) -> Result<u64, ExitReason>
            + Send
            + Sync
            + 'static,
    {
        let index = self
            .service_index(module, symbol)
            .expect("registered service");
        assert!(
            self.callback_task(index).is_none()
                && self.method_entry(index).is_none()
                && !self.is_context_service(index),
            "{module}!{symbol} has a dispatcher-only path and cannot run shared"
        );
        self.handlers[index].shared_handler = Some(Arc::new(handler));
    }

    /// Register a guest interface-slot entry that reuses the handler and
    /// callback task of an existing named export.
    ///
    /// The guest passes the interface object as the first argument. Dispatch
    /// validates that object with `guard`, removes the argument, then runs the
    /// shared handler, so the named export and the interface slot execute
    /// exactly the same implementation. `arity` is how many arguments the
    /// shared handler consumes after `this`. Returns the new service index.
    pub(crate) fn register_method_alias(
        &mut self,
        module: &str,
        symbol: &str,
        target_module: &str,
        target_symbol: &str,
        arity: u8,
        guard: MethodGuard,
    ) -> Result<usize, RegistryError> {
        let target = self
            .service_index(target_module, target_symbol)
            .ok_or_else(|| RegistryError::UnknownTarget {
                module: target_module.to_owned(),
                symbol: target_symbol.to_owned(),
            })?;
        let name = ImportName::Name(symbol.to_owned());
        Self::check_key(module, &name)?;
        self.check_provider(module, &name)?;
        let key = (module.to_ascii_lowercase(), name);
        if self.services.contains_key(&key) {
            return Err(RegistryError::Duplicate {
                module: key.0,
                symbol: key.1.to_string(),
            });
        }
        let descriptor = &self.handlers[target];
        let handler = Arc::clone(&descriptor.handler);
        let status = descriptor.status;
        let status_explicit = descriptor.status_explicit;
        let context_service = descriptor.context_service;
        let index = self.handlers.len();
        self.handlers.push(ServiceDescriptor {
            module: key.0.clone(),
            symbol: key.1.to_string(),
            kind: ImportKind::Name,
            handler,
            shared_handler: None,
            status,
            status_explicit,
            data_import: false,
            context_service,
        });
        self.services.insert(key, index);
        if let Some(start) = self.callback_task(target) {
            let start = Arc::clone(start);
            self.set_callback_task(index, start);
        }
        if context_service {
            self.mark_context_service(index);
        }
        self.set_method_entry(index, MethodEntry { arity, guard });
        Ok(index)
    }

    /// Make `module` resolve `symbol` to the service registered as
    /// `target!symbol`, sharing its trampoline.
    pub(crate) fn alias(&mut self, module: &str, target: &str, symbol: &str) {
        self.try_alias(module, target, symbol)
            .expect("valid built-in service alias");
    }

    pub fn try_alias(
        &mut self,
        module: &str,
        target: &str,
        symbol: &str,
    ) -> Result<(), RegistryError> {
        self.alias_key(module, target, symbol, ImportName::Name(symbol.to_owned()))
    }

    /// Publish a documented ordinal for a named export in its canonical module.
    pub fn try_ordinal_alias(
        &mut self,
        module: &str,
        symbol: &str,
        ordinal: u16,
    ) -> Result<(), RegistryError> {
        self.alias_key(module, module, symbol, ImportName::Ordinal(ordinal))
    }

    fn alias_key(
        &mut self,
        module: &str,
        target: &str,
        symbol: &str,
        key: ImportName,
    ) -> Result<(), RegistryError> {
        Self::check_key(module, &key)?;
        self.check_provider(module, &key)?;
        let index =
            self.service_index(target, symbol)
                .ok_or_else(|| RegistryError::UnknownTarget {
                    module: target.to_owned(),
                    symbol: symbol.to_owned(),
                })?;
        let previous = *self
            .services
            .entry((module.to_ascii_lowercase(), key.clone()))
            .or_insert(index);
        if previous == index {
            Ok(())
        } else {
            Err(RegistryError::Duplicate {
                module: module.to_owned(),
                symbol: key.to_string(),
            })
        }
    }

    /// Register a data import: a symbol the exporting module documents as a
    /// variable, not a function. The IAT slot of a bound image then holds the
    /// variable cell's guest address, as it does on Windows. The registered
    /// handler exists only so inspection and reports resolve the symbol like
    /// any other; nothing ever calls it, because the slot is not a trampoline,
    /// and it stops the guest as a runtime-limit fault if somehow reached.
    pub(crate) fn register_data(
        &mut self,
        module: &str,
        symbol: &str,
        status: ServiceStatus,
        provider: impl Fn(&mut GuestMemory) -> Result<u64, MemoryError> + Send + Sync + 'static,
    ) {
        self.register_with_status(module, symbol, status, |_, _, _| {
            Err(ExitReason::IllegalInstruction(0xff))
        });
        let index = self
            .service_index(module, symbol)
            .expect("registered data service");
        self.handlers[index].data_import = true;
        self.data_providers.insert(index, Box::new(provider));
    }

    pub(crate) fn register_runtime_data(
        &mut self,
        module: &str,
        symbol: &str,
        status: ServiceStatus,
        provider: RuntimeDataProvider,
    ) {
        self.register_data(module, symbol, status, provider);
        let index = self.service_index(module, symbol).expect("registered runtime data");
        self.runtime_data_providers.insert(index, provider);
    }

    pub(crate) fn runtime_data_providers(&self) -> HashMap<usize, RuntimeDataProvider> {
        self.runtime_data_providers.clone()
    }
}
