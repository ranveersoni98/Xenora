/// Callback task driving the detach sequence of one dynamic module unload.
/// TLS callbacks run first, then `DllMain`, each with the detach reason; the
/// return values are ignored, matching Windows. When the sequence completes
/// the teardown runs — catalog removal, then image memory and reservation
/// release — and `FreeLibrary` answers success.
pub(crate) struct RuntimeUnloadTask {
    pub calls: VecDeque<InitializerCall>,
    /// Image base of the module currently running its detach sequence.
    pub base: u64,
    /// Module catalog the teardown removes the entry from.
    pub catalog: crate::services::modules::ModuleCatalog,
    /// Shared static TLS replication list: the teardown withdraws each
    /// unloaded module's templates so workers created afterwards never write
    /// into released image memory.
    pub state: std::sync::Arc<crate::services::ServicesState>,
    /// Pending direct references released by unloaded consumers. Every edge
    /// is dropped once, and a provider releases its own edges only after its
    /// final reference has gone and its detach sequence is complete.
    pub cascade: Vec<u64>,
}

impl RuntimeUnloadTask {
    pub(crate) fn new(
        base: u64,
        catalog: crate::services::modules::ModuleCatalog,
        state: std::sync::Arc<crate::services::ServicesState>,
    ) -> Self {
        if let Some(modules) = catalog.get() {
            modules.set_dynamic_phase(base, crate::services::modules::ModulePhase::Unloading);
        }
        let calls = detach_calls(&catalog, base);
        let cascade = catalog
            .get()
            .map(|modules| modules.batch_members(base))
            .unwrap_or_default();
        Self {
            calls,
            base,
            catalog,
            state,
            cascade,
        }
    }
}

fn detach_calls(
    catalog: &crate::services::modules::ModuleCatalog,
    base: u64,
) -> VecDeque<InitializerCall> {
    detach_calls_with_reserved(catalog, base, 0)
}

fn detach_calls_with_reserved(
    catalog: &crate::services::modules::ModuleCatalog,
    base: u64,
    dll_main_reserved: u64,
) -> VecDeque<InitializerCall> {
    catalog
        .get()
        .and_then(|modules| modules.detach_init(base))
        .map(|init| notification_calls_with_reserved(base, 0, &init, dll_main_reserved))
        .unwrap_or_default()
}

pub(crate) fn notification_calls(
    base: u64,
    reason: u64,
    init: &crate::services::modules::DetachInit,
) -> VecDeque<InitializerCall> {
    notification_calls_with_reserved(base, reason, init, 0)
}

fn notification_calls_with_reserved(
    base: u64,
    reason: u64,
    init: &crate::services::modules::DetachInit,
    dll_main_reserved: u64,
) -> VecDeque<InitializerCall> {
    let mut calls = VecDeque::new();
    for &entry in &init.tls_callbacks {
        calls.push_back(InitializerCall {
            entry,
            args: [base, reason, 0, 0],
            dll_main: false,
        });
    }
    if init.dll_main != 0 {
        calls.push_back(InitializerCall {
            entry: init.dll_main,
            args: [base, reason, dll_main_reserved, 0],
            dll_main: true,
        });
    }
    calls
}

impl crate::imports::CallbackTask for RuntimeUnloadTask {
    fn resume(
        &mut self,
        _result: u64,
        _teb: u64,
        memory: &mut GuestMemory,
    ) -> Result<CallbackStep, ExitReason> {
        // Detach return values are ignored on Windows; only the sequence
        // matters. The first detach call was entered by the service start;
        // each resume either enters the next one, runs the active module's
        // teardown, or cascades to the next batch member whose batch
        // reference was its last.
        loop {
            if let Some(call) = self.calls.pop_front() {
                return Ok(CallbackStep::Call {
                    entry: call.entry,
                    args: call.args,
                });
            }
            // The active module's detach sequence is finished: tear it down
            // exactly once, then advance the cascade in an inner loop that
            // cannot re-enter this teardown. Without the separation, a
            // surviving member would loop back here and repeat the teardown
            // of the module just released — masked today only because both
            // removals are idempotent.
            self.state.remove_static_tls_templates_for(self.base);
            if let Some(modules) = self.catalog.get() {
                let _name = modules.remove_dynamic(self.base);
            }
            memory.release_module_image(self.base);
            // Advance the cascade: drop the batch reference of the next
            // member in reverse topological order. A surviving count means
            // the guest separately loaded the member, so it stays resident
            // and the cascade moves on without touching it. A member
            // reaching zero takes over as the active module; one without
            // detach initializers queues nothing, so the outer loop tears
            // it down on the next pass.
            loop {
                let Some(member) = self.cascade.pop() else {
                    return Ok(CallbackStep::Return(1));
                };
                let Some(modules) = self.catalog.get() else {
                    continue;
                };
                if !modules.release_dependency_reference(member) {
                    continue;
                }
                self.base = member;
                modules.set_dynamic_phase(member, crate::services::modules::ModulePhase::Unloading);
                self.calls = detach_calls(&self.catalog, member);
                // The member now owns the active detach. Only after it
                // finishes will its own outgoing references be released.
                self.cascade.extend(modules.batch_members(member));
                break;
            }
        }
    }
}
