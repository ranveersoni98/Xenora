impl ImportRegistry {
    /// Bind one import slot to the service registered for `module` and `name`.
    ///
    /// This is the single-slot form used by the multi-module startup path,
    /// where in-package exports and host services share one image's import
    /// table. Resolution and the guest memory write happen together: an
    /// unresolved key or an unmapped slot changes nothing. Data imports write
    /// the provider's variable-cell address instead of a dispatch trampoline.
    pub fn bind_slot(
        &mut self,
        module: &str,
        name: &ImportName,
        slot_address: u64,
        memory: &mut GuestMemory,
    ) -> Result<SlotBinding, ImportError> {
        let Some(index) = self.index(module, name) else {
            self.record_diagnostic(ImportDiagnostic {
                module: module.to_owned(),
                symbol: name.to_string(),
                kind: name.kind(),
                image: None,
                iat_rva: None,
                status: ImportDiagnosticStatus::Missing,
            });
            return Err(ImportError::UnresolvedImport {
                module: module.to_owned(),
                symbol: name.to_string(),
            });
        };
        // The loader writes slots regardless of page permissions, so only
        // mapping is checked here.
        memory.read_u64_bypass(slot_address)?;
        if let Some(provider) = self.data_providers.get(&index) {
            let cell = provider(memory)?;
            memory.write_u64_bypass(slot_address, cell)?;
            return Ok(SlotBinding::Data {
                address: cell,
                service_index: index,
            });
        }
        let trampoline = IMPORT_TRAMPOLINE_BASE_VA + (index as u64) * IMPORT_TRAMPOLINE_STRIDE;
        memory.write_u64_bypass(slot_address, trampoline)?;
        self.trampoline_to_service.insert(trampoline, index);
        Ok(SlotBinding::Function {
            trampoline,
            service_index: index,
        })
    }

    /// Bind the PE's Import Address Table (IAT) in guest memory to synthetic trampoline VAs.
    pub fn bind_imports(
        &mut self,
        pe: &ParsedPe,
        bytes: &[u8],
        loaded_base: u64,
        memory: &mut GuestMemory,
    ) -> Result<usize, ImportError> {
        let Some((rva, size)) = find_import_directory(bytes) else {
            return Ok(0);
        };
        let (entries, error) = parse_imports(bytes, rva, size, |rva| pe.rva_to_file_offset(rva));
        if let Some(error) = error {
            return Err(ImportError::Table(error));
        }

        // Report every unresolved slot before touching guest memory. Retain the
        // first error for callers depending on the original error contract.
        let mut first_missing = None;
        for entry in &entries {
            if self.index(&entry.module, &entry.name).is_none() {
                self.record_diagnostic(ImportDiagnostic {
                    module: entry.module.clone(),
                    symbol: entry.name.to_string(),
                    kind: entry.name.kind(),
                    image: None,
                    iat_rva: Some(entry.iat_rva),
                    status: ImportDiagnosticStatus::Missing,
                });
                if first_missing.is_none() {
                    first_missing = Some(ImportError::UnresolvedImport {
                        module: entry.module.clone(),
                        symbol: entry.name.to_string(),
                    });
                }
            }
        }
        if let Some(error) = first_missing {
            return Err(error);
        }
        // Preflight all mapped slots before performing any binding.
        let mut slots = Vec::with_capacity(entries.len());
        for entry in entries {
            let address = loaded_base
                .checked_add(u64::from(entry.iat_rva))
                .ok_or(MemoryError::Overflow)?;
            // The loader writes slots regardless of page permissions, so only
            // mapping is checked here.
            memory.read_u64_bypass(address)?;
            slots.push((address, entry.module, entry.name));
        }
        for (address, module, name) in &slots {
            self.bind_slot(module, name, *address, memory)?;
        }
        Ok(slots.len())
    }

    /// Register a service that may call guest code before returning. `start`
    /// receives the arguments, the caller's TEB, guest memory and the address
    /// of the service's 16-byte stack scratch area.
    pub(crate) fn register_callback_task(
        &mut self,
        module: &str,
        symbol: &str,
        status: ServiceStatus,
        start: impl Fn(&Win64Args, u64, &mut GuestMemory, u64) -> Result<CallbackStart, ExitReason>
        + Send
        + Sync
        + 'static,
    ) {
        self.register_callback_task_with_handler(
            module,
            symbol,
            status,
            |_, _, _| Err(ExitReason::IllegalInstruction(0xff)),
            start,
        );
    }


    /// Nonmutating preflight for optional callback registration groups.
    pub(crate) fn can_attach_phoenix_callback(&self, module: &str, symbol: &str) -> bool {
        self.service_index(module, symbol).is_some_and(|index| !self.callback_tasks.contains_key(&index))
    }

    /// Add a callback task to an already registered, ordinary service.
    /// Its direct handler remains available for non-dispatch unit probes.
    pub(crate) fn attach_phoenix_callback(
        &mut self, module: &str, symbol: &str,
        start: impl Fn(&Win64Args, u64, &mut GuestMemory, u64) -> Result<CallbackStart, ExitReason>
            + Send + Sync + 'static,
    ) {
        let index = self.service_index(module, symbol).expect("existing service");
        assert!(!self.callback_tasks.contains_key(&index), "callback already installed");
        self.callback_tasks.insert(index, Arc::new(start));
    }

    /// A callback task with a direct host handler for invocations that need
    /// no guest callback. Engine execution always uses the task start.
    pub(crate) fn register_callback_task_with_handler(
        &mut self,
        module: &str,
        symbol: &str,
        status: ServiceStatus,
        handler: impl Fn(&Win64Args, &mut CpuState, &mut GuestMemory) -> Result<u64, ExitReason>
        + Send
        + Sync
        + 'static,
        start: impl Fn(&Win64Args, u64, &mut GuestMemory, u64) -> Result<CallbackStart, ExitReason>
        + Send
        + Sync
        + 'static,
    ) {
        self.register_with_status(module, symbol, status, handler);
        let index = self
            .service_index(module, symbol)
            .expect("registered callback task");
        self.callback_tasks.insert(index, Arc::new(start));
    }

    /// Register a service that leaves the CPU in the state it chooses: the
    /// dispatcher neither returns to the caller nor checks preserved registers.
    pub(crate) fn register_context_service(
        &mut self,
        module: &str,
        symbol: &str,
        status: ServiceStatus,
        handler: fn(&Win64Args, &mut CpuState, &mut GuestMemory) -> Result<(), ExitReason>,
    ) {
        self.register_context_service_with(module, symbol, status, handler);
    }

    /// Register a context service whose handler captures per-registry state,
    /// such as the trampoline addresses of helper services.
    pub(crate) fn register_context_service_with<F>(
        &mut self,
        module: &str,
        symbol: &str,
        status: ServiceStatus,
        handler: F,
    ) where
        F: Fn(&Win64Args, &mut CpuState, &mut GuestMemory) -> Result<(), ExitReason>
            + Send
            + Sync
            + 'static,
    {
        self.register_with_status(module, symbol, status, move |args, cpu, memory| {
            handler(args, cpu, memory).map(|()| 0)
        });
        let index = self
            .service_index(module, symbol)
            .expect("registered context service");
        self.context_services.insert(index);
        self.handlers[index].context_service = true;
    }
}
