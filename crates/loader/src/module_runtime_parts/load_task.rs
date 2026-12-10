/// Callback task driving the initializer sequence of one runtime load. Each
/// step runs one TLS callback or `DllMain`; the first zero `DllMain` result
/// fails the load, detaches the fresh initialized modules and releases
/// their references before returning null.
pub(crate) struct RuntimeLoadTask {
    pub calls: VecDeque<InitializerCall>,
    pub handle: u64,
    pub pending_dll_main: bool,
    /// Host service state, for the `ERROR_DLL_INIT_FAILED` last-error of a
    /// zero `DllMain` result.
    pub state: std::sync::Arc<crate::services::ServicesState>,
    /// Module catalog the batch registered in, so a refused attach unwinds
    /// every registration.
    pub catalog: crate::services::modules::ModuleCatalog,
    /// Bases of every module in the batch, unwound together when one
    /// `DllMain` refuses the attach: each leaves the catalog and its image
    /// memory releases, exactly as the `FreeLibrary` unload path.
    pub bases: Vec<u64>,
    /// References acquired on resident providers while preparing this load.
    pub resident_refs: Vec<u64>,
    /// A resident provider can reach zero during refusal if its earlier
    /// owner was released by a nested initializer call.
    pub failure_unload: Option<RuntimeUnloadTask>,
    /// Bases whose attach sequence already completed successfully, in
    /// initialization order. A refused attach detaches the refusing module
    /// and then these prior modules in reverse order.
    pub initialized: Vec<u64>,
    /// Base of the `DllMain` currently in flight, recorded when it is
    /// entered so a nonzero result completes its module's initialization.
    pub in_flight: u64,
    /// Set once a refusal starts the unwind: detach results are ignored and
    /// the sequence end tears the batch down instead of answering a handle.
    pub unwinding: bool,
    /// Shared static TLS replication list, so a failed attach withdraws the
    /// batch's templates: workers created afterwards must not replicate
    /// storage for a module whose initialization was refused.
    pub tls_templates: std::sync::Arc<std::sync::Mutex<Vec<crate::module_tls::StaticTlsTemplate>>>,
}

impl crate::imports::CallbackTask for RuntimeLoadTask {
    fn resume(
        &mut self,
        result: u64,
        _teb: u64,
        memory: &mut GuestMemory,
    ) -> Result<CallbackStep, ExitReason> {
        if std::env::var_os("XENORA_MODULE_TRACE").is_some() {
            eprintln!(
                "[module-init] handle={:#x} in_flight={:#x} result={:#x} dll_main={} unwinding={}",
                self.handle, self.in_flight, result,
                self.pending_dll_main, self.unwinding
            );
        }
        if let Some(task) = &mut self.failure_unload {
            match task.resume(result, _teb, memory)? {
                CallbackStep::Call { entry, args } => {
                    return Ok(CallbackStep::Call { entry, args });
                }
                CallbackStep::Return(_) => self.failure_unload = None,
            }
            return self.release_resident_references(_teb, memory);
        }
        if !self.pending_dll_main
            && !self.unwinding
            && self
                .calls
                .front()
                .is_none_or(|call| call.args[0] != self.in_flight)
        {
            self.mark_initialized();
        }
        if self.pending_dll_main {
            self.pending_dll_main = false;
            // DllMain returns a 32-bit BOOL; upper RAX bits are unspecified.
            if result as u32 == 0 {
                self.calls.clear();
                self.state.set_last_error(_teb, ERROR_DLL_INIT_FAILED);
                self.unwinding = true;
                // DllMain returning FALSE still receives PROCESS_DETACH
                // before unload (Microsoft's DllMain contract). The failing
                // module's attach callbacks have already finished. Detach it
                // first, then all previously attached fresh modules in
                // reverse initialization order.
                if let Some(modules) = self.catalog.get() {
                    modules.set_dynamic_phase(
                        self.in_flight,
                        crate::services::modules::ModulePhase::Unloading,
                    );
                }
                let mut detaches = detach_calls(&self.catalog, self.in_flight);
                for &base in self.initialized.iter().rev() {
                    detaches.extend(detach_calls(&self.catalog, base));
                }
                self.calls = detaches;
            } else {
                self.mark_initialized();
            }
        }
        match self.calls.pop_front() {
            Some(call) => {
                if self.unwinding
                    && let Some(modules) = self.catalog.get()
                {
                    modules.set_dynamic_phase(
                        call.args[0],
                        crate::services::modules::ModulePhase::Unloading,
                    );
                }
                if call.dll_main {
                    // Detach results are ignored, so a `DllMain` inside the
                    // unwind never re-enters the refusal path.
                    self.pending_dll_main = !self.unwinding;
                }
                self.in_flight = call.args[0];
                Ok(CallbackStep::Call {
                    entry: call.entry,
                    args: call.args,
                })
            }
            None => {
                if self.unwinding {
                    // Teardown after the last detach: withdraw the batch's
                    // static TLS templates, remove every batch module from the
                    // catalog, and release its image memory.
                    self.tls_templates
                        .lock()
                        .expect("static TLS templates")
                        .retain(|template| !self.bases.contains(&template.owner_base));
                    if let Some(modules) = self.catalog.get() {
                        for &base in &self.bases {
                            modules.clean_references(base);
                            let _name = modules.remove_dynamic(base);
                            memory.release_module_image(base);
                        }
                    }
                    return self.release_resident_references(_teb, memory);
                }
                if let Some(modules) = self.catalog.get() {
                    for &base in &self.initialized {
                        modules
                            .set_dynamic_phase(base, crate::services::modules::ModulePhase::Ready);
                    }
                    for &base in self
                        .bases
                        .iter()
                        .filter(|base| !self.initialized.contains(base))
                    {
                        modules
                            .set_dynamic_phase(base, crate::services::modules::ModulePhase::Ready);
                    }
                }
                Ok(CallbackStep::Return(self.handle))
            }
        }
    }
}

impl RuntimeLoadTask {
    fn mark_initialized(&mut self) {
        self.initialized.push(self.in_flight);
        if let Some(modules) = self.catalog.get() {
            modules.record_initialization(self.in_flight);
        }
    }

    fn release_resident_references(
        &mut self,
        teb: u64,
        memory: &mut GuestMemory,
    ) -> Result<CallbackStep, ExitReason> {
        while let Some(base) = self.resident_refs.pop() {
            if !self
                .catalog
                .get()
                .is_some_and(|modules| modules.release_dependency_reference(base))
            {
                continue;
            }
            let mut task = RuntimeUnloadTask::new(base, self.catalog.clone(), self.state.clone());
            match task.resume(0, teb, memory)? {
                CallbackStep::Return(_) => continue,
                CallbackStep::Call { entry, args } => {
                    self.failure_unload = Some(task);
                    return Ok(CallbackStep::Call { entry, args });
                }
            }
        }
        self.state.set_last_error(teb, ERROR_DLL_INIT_FAILED);
        Ok(CallbackStep::Return(0))
    }
}
