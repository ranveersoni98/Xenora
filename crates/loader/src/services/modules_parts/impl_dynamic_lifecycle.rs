impl Modules {

    /// Whether a base belongs to the dynamic catalog.
    pub(crate) fn is_dynamic_module(&self, base: u64) -> bool {
        self.dynamic
            .lock()
            .expect("dynamic module catalog")
            .by_base
            .contains_key(&base)
    }

    fn is_runtime_image(&self, base: u64) -> bool {
        let dynamic = self.dynamic.lock().expect("dynamic module catalog");
        dynamic.by_base.get(&base).is_some_and(|&index| {
            dynamic.modules[index].name.eq_ignore_ascii_case("xgameruntime.dll")
        })
    }

    /// Transitioning modules remain visible to their own callbacks, but may
    /// not acquire a new owning reference from a nested load or pin.
    pub(crate) fn can_acquire_dynamic_reference(&self, base: u64) -> bool {
        let dynamic = self.dynamic.lock().expect("dynamic module catalog");
        !dynamic.cycle_batch_members.contains(&base)
            && dynamic
                .by_base
                .get(&base)
                .is_none_or(|&index| dynamic.modules[index].phase == ModulePhase::Ready)
    }

    pub(crate) fn set_dynamic_phase(&self, base: u64, phase: ModulePhase) {
        let mut dynamic = self.dynamic.lock().expect("dynamic module catalog");
        if let Some(&index) = dynamic.by_base.get(&base) {
            if phase == ModulePhase::Ready && dynamic.modules[index].phase != ModulePhase::Ready {
                dynamic.ready_epoch += 1;
                dynamic.modules[index].ready_epoch = dynamic.ready_epoch;
            }
            dynamic.modules[index].phase = phase;
            if phase == ModulePhase::Initializing {
                dynamic
                    .initialization_order
                    .retain(|&initialized| initialized != base);
            }
        }
    }

    pub(crate) fn ready_epoch(&self) -> u64 {
        self.dynamic
            .lock()
            .expect("dynamic module catalog")
            .ready_epoch
    }

    pub(crate) fn notifying(&self) -> bool {
        self.dynamic
            .lock()
            .expect("dynamic module catalog")
            .notifying
    }

    /// Snapshot callbacks in completed initialization order. For attach,
    /// consider only modules ready when the worker was created; a clean
    /// detach considers every module still ready when the thread exits.
    pub(crate) fn begin_thread_notification(
        &self,
        attach_cutoff: Option<u64>,
    ) -> Result<VecDeque<crate::module_runtime::InitializerCall>, ExitReason> {
        let mut dynamic = self.dynamic.lock().expect("dynamic module catalog");
        if dynamic.notifying
            || dynamic
                .modules
                .iter()
                .any(|m| m.phase != ModulePhase::Ready)
        {
            return Err(ExitReason::ServiceAbiViolation);
        }
        let mut modules: Vec<_> = dynamic
            .modules
            .iter()
            .filter(|module| attach_cutoff.is_none_or(|cutoff| module.ready_epoch <= cutoff))
            .collect();
        modules.sort_by_key(|module| module.ready_epoch);
        if attach_cutoff.is_none() {
            modules.reverse();
        }
        let reason = if attach_cutoff.is_some() { 2 } else { 3 };
        let mut calls = VecDeque::new();
        for module in modules {
            if module.thread_notifications_disabled {
                continue;
            }
            if let Some(init) = &module.detach {
                calls.extend(crate::module_runtime::notification_calls(
                    module.base,
                    reason,
                    init,
                ));
            }
        }
        dynamic.notifying = !calls.is_empty();
        if std::env::var_os("XENORA_TLS_ATTACH_TRACE").is_some() {
            eprintln!(
                "[tls-attach] begin_thread_notification cutoff={attach_cutoff:?} calls={} epoch={}",
                calls.len(),
                dynamic.ready_epoch
            );
        }
        Ok(calls)
    }

    pub(crate) fn end_thread_notification(&self) {
        self.dynamic
            .lock()
            .expect("dynamic module catalog")
            .notifying = false;
    }

    /// Record completed initialization when the final attach callback of a module returns.
    pub(crate) fn record_initialization(&self, base: u64) {
        let mut dynamic = self.dynamic.lock().expect("dynamic module catalog");
        if dynamic.by_base.contains_key(&base) && !dynamic.initialization_order.contains(&base) {
            dynamic.initialization_order.push(base);
        }
    }

    /// Every runtime image whose own attach completed, in reverse completion
    /// order. An unfinished attach has no record; a completed dependency may
    /// still belong to an initializing batch. Images already unloading are
    /// excluded to avoid a duplicate detach.
    pub(crate) fn process_detach_order(&self) -> Vec<u64> {
        let dynamic = self.dynamic.lock().expect("dynamic module catalog");
        dynamic
            .initialization_order
            .iter()
            .rev()
            .copied()
            .filter(|base| {
                dynamic
                    .by_base
                    .get(base)
                    .is_some_and(|&index| dynamic.modules[index].phase != ModulePhase::Unloading)
            })
            .collect()
    }

    /// Reclaim nonexecuting module views as part of the same process lifetime.
    pub(crate) fn release_process_data_mappings(&self, memory: &mut GuestMemory) {
        let mut data = self.data.lock().expect("data module mappings");
        for (_, base) in std::mem::take(&mut data.mappings) {
            assert!(
                memory.release_module_data(base),
                "retained data mapping must be owned"
            );
        }
    }

    /// All runtime-owned images, including those partway through initialization
    /// or unloading when the process exits.
    pub(crate) fn runtime_bases(&self) -> Vec<u64> {
        let dynamic = self.dynamic.lock().expect("dynamic module catalog");
        dynamic.modules.iter().map(|module| module.base).collect()
    }

    fn restrict_cycle_batch_members(&self, bases: &[u64], root: u64) {
        self.dynamic
            .lock()
            .expect("dynamic module catalog")
            .cycle_batch_members
            .extend(bases.iter().copied().filter(|base| *base != root));
    }

    pub(crate) fn is_cycle_batch_member(&self, base: u64) -> bool {
        self.dynamic
            .lock()
            .expect("dynamic module catalog")
            .cycle_batch_members
            .contains(&base)
    }

    /// Direct dependency references owned by a module, or the root-owned
    /// member references of a fresh circular batch.
    pub(crate) fn batch_members(&self, base: u64) -> Vec<u64> {
        let dynamic = self.dynamic.lock().expect("dynamic module catalog");
        dynamic
            .by_base
            .get(&base)
            .and_then(|index| dynamic.modules.get(*index))
            .map(|module| module.batch_members.clone())
            .unwrap_or_default()
    }

    /// Detach initializers of one dynamic module, when it registered any.
    pub(crate) fn detach_init(&self, base: u64) -> Option<DetachInit> {
        let dynamic = self.dynamic.lock().expect("dynamic module catalog");
        let index = *dynamic.by_base.get(&base)?;
        dynamic.modules.get(index)?.detach.clone()
    }

    /// Drop every reference-counting trace of one module: its load count and
    /// any process-resident pin. Used by teardown paths that remove the
    /// catalog entry — leaving either behind would leak invisible entries
    /// keyed by a base a later unrelated load can reuse.
    pub(crate) fn clean_references(&self, base: u64) {
        let mut references = self.references.lock().expect("module references");
        references.counts.remove(&base);
        references.pinned.remove(&base);
    }

    /// Add one reference of a live module, mirroring what an already loaded
    /// `LoadLibrary` does. Crate-internal: the cascade test uses it to model
    /// a dependency the guest separately loaded.
    #[allow(dead_code)] // Test-only modeling seam until resident sharing loads count.
    pub(crate) fn increment_count(&self, base: u64) -> bool {
        let mut references = self.references.lock().expect("module references");
        references.add(base)
    }

    /// Preflight all reference increases before mapping or publishing a
    /// fresh batch. A shared provider may have more than one incoming edge.
    pub(crate) fn can_add_resident_references(&self, bases: &[u64]) -> bool {
        let references = self.references.lock().expect("module references");
        let mut counts = BTreeMap::<u64, u32>::new();
        for &base in bases {
            let current = counts
                .entry(base)
                .or_insert_with(|| references.counts.get(&base).copied().unwrap_or(0));
            let Some(next) = current.checked_add(1) else {
                return false;
            };
            *current = next;
        }
        true
    }

    /// Drop the reference owned by one dependency edge. Return true when
    /// the module reaches zero and is not pinned.
    pub(crate) fn release_dependency_reference(&self, base: u64) -> bool {
        let mut references = self.references.lock().expect("module references");
        let Some(count) = references.counts.get_mut(&base) else {
            return false;
        };
        *count -= 1;
        if *count != 0 {
            return false;
        }
        references.counts.remove(&base);
        !references.pinned.contains(&base)
    }

    /// Remove one dynamic module from the catalog, returning its logical
    /// name. The name becomes available for a fresh load again. The caller
    /// releases the image memory in the same service invocation, so no guest
    /// observation can separate the two.
    pub(crate) fn remove_dynamic(&self, base: u64) -> Option<String> {
        let mut dynamic = self.dynamic.lock().expect("dynamic module catalog");
        let index = dynamic.by_base.get(&base).copied()?;
        let removed = dynamic.modules.remove(index);
        dynamic
            .initialization_order
            .retain(|&initialized| initialized != base);
        dynamic.cycle_batch_members.remove(&base);
        let entries: Vec<(u64, String)> = dynamic
            .modules
            .iter()
            .map(|module| (module.base, module.name.to_ascii_lowercase()))
            .collect();
        dynamic.by_base.clear();
        dynamic.by_name.clear();
        for (index, (base, name)) in entries.into_iter().enumerate() {
            dynamic.by_base.insert(base, index);
            dynamic.by_name.insert(name, index);
        }
        Some(removed.name)
    }
}
