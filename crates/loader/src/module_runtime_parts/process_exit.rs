/// Release the complete runtime ownership set without consulting individual
/// reference counts. A process cannot retain a DLL through a pin after exit.
pub(crate) fn release_process_modules(
    catalog: &crate::services::modules::ModuleCatalog,
    state: &crate::services::ServicesState,
    memory: &mut GuestMemory,
) {
    // No callback from the terminated process can ever resume. Drop saved
    // tasks as well as their image ownership, including a nested load task.
    memory.callback_frames.clear();
    if let Some(modules) = catalog.get() {
        modules.release_process_data_mappings(memory);
        for base in modules.runtime_bases() {
            state.remove_static_tls_templates_for(base);
            modules.clean_references(base);
            modules.remove_dynamic(base);
            memory.release_module_image(base);
        }
    }
}

/// A normal process exit performs every completed runtime module's detach
/// sequence before closing service state. All images remain mapped for the
/// duration because detach code may still call another initialized module.
pub(crate) struct RuntimeProcessExitTask {
    calls: VecDeque<InitializerCall>,
    catalog: crate::services::modules::ModuleCatalog,
    state: std::sync::Arc<crate::services::ServicesState>,
    status: u32,
}

impl RuntimeProcessExitTask {
    pub(crate) fn new(
        catalog: crate::services::modules::ModuleCatalog,
        state: std::sync::Arc<crate::services::ServicesState>,
        status: u32,
    ) -> Self {
        let mut calls = VecDeque::new();
        if let Some(modules) = catalog.get() {
            for base in modules.process_detach_order() {
                // DllMain's reserved pointer is nonnull for process
                // termination. It is an opaque token, never dereferenced.
                calls.extend(detach_calls_with_reserved(&catalog, base, 1));
            }
        }
        Self {
            calls,
            catalog,
            state,
            status,
        }
    }
}

impl CallbackTask for RuntimeProcessExitTask {
    fn resume(
        &mut self,
        _result: u64,
        teb: u64,
        memory: &mut GuestMemory,
    ) -> Result<CallbackStep, ExitReason> {
        if let Some(call) = self.calls.pop_front() {
            return Ok(CallbackStep::Call {
                entry: call.entry,
                args: call.args,
            });
        }
        release_process_modules(&self.catalog, &self.state, memory);
        self.state.signal_process_shutdown_caller(teb, self.status);
        Err(ExitReason::ProcessExit(
            self.state.exit_process(self.status),
        ))
    }
}
