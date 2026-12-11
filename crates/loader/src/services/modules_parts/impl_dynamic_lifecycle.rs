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
    ///
    /// TLS callbacks and the `DllMain` thread notice are separate loader
    /// notifications that happen to share reason codes 2 (attach) and 3
    /// (detach): `DisableThreadLibraryCalls` suppresses only the `DllMain`
    /// call (Microsoft Learn, `DisableThreadLibraryCalls`), while the
    /// loader still runs every TLS-directory callback for every module
    /// with a TLS directory. A worker's `thread_local` guard storage is
    /// initialized by its TLS callback, so skipping the callbacks for a
    /// quieted module faults such a guard on the new thread.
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
            if let Some(init) = &module.detach {
                // TLS callbacks first, whether or not the module quieted
                // its `DllMain` thread notices; only the `DllMain` call
                // honors `thread_notifications_disabled`. This mirrors
                // `notification_calls` for the unguarded case (same entry
                // order, arguments, and `dll_main` flags).
                for &entry in &init.tls_callbacks {
                    calls.push_back(crate::module_runtime::InitializerCall {
                        entry,
                        args: [module.base, reason, 0, 0],
                        dll_main: false,
                    });
                }
                if !module.thread_notifications_disabled && init.dll_main != 0 {
                    calls.push_back(crate::module_runtime::InitializerCall {
                        entry: init.dll_main,
                        args: [module.base, reason, 0, 0],
                        dll_main: true,
                    });
                }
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
                    .is_some_and(|&index| {
                        let module = &dynamic.modules[index];
                        !module.package_owned && module.phase != ModulePhase::Unloading
                    })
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
        dynamic
            .modules
            .iter()
            .filter(|module| !module.package_owned)
            .map(|module| module.base)
            .collect()
    }

    /// Retire catalog metadata for an image whose package has finished.
    /// Only package-owned entries may be removed by the package runner.
    pub(crate) fn retire_package_image(&self, base: u64) {
        let mut dynamic = self.dynamic.lock().expect("dynamic module catalog");
        let Some(&index) = dynamic.by_base.get(&base) else { return };
        if !dynamic.modules[index].package_owned { return; }
        let mut references = self.references.lock().expect("module references");
        references.counts.remove(&base);
        references.pinned.remove(&base);
        dynamic.modules.remove(index);
        dynamic.initialization_order.retain(|&item| item != base);
        dynamic.cycle_batch_members.remove(&base);
        let entries: Vec<_> = dynamic.modules.iter().map(|item| (item.base, item.name.to_ascii_lowercase())).collect();
        dynamic.by_base.clear();
        dynamic.by_name.clear();
        for (index, (item_base, name)) in entries.into_iter().enumerate() {
            dynamic.by_base.insert(item_base, index);
            dynamic.by_name.insert(name, index);
        }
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

#[cfg(test)]
mod thread_notification_tests {
    use super::{DetachInit, DynamicModuleRegistration, Modules};

    fn shape(
        calls: &std::collections::VecDeque<crate::module_runtime::InitializerCall>,
    ) -> Vec<(u64, bool, u64)> {
        calls
            .iter()
            .map(|call| (call.entry, call.dll_main, call.args[1]))
            .collect()
    }

    #[test]
    fn package_images_keep_thread_notifications_but_not_runtime_exit_ownership() {
        const PACKAGE: u64 = 0x1_8000_0000;
        const RUNTIME: u64 = 0x1_8001_0000;
        let modules = Modules::default();
        let registration = |name: &str, base| DynamicModuleRegistration {
            name: name.into(),
            base,
            size: 0x1000,
            exports: None,
            detach: Some(DetachInit {
                tls_callbacks: vec![base + 0x10],
                dll_main: base + 0x100,
            }),
            batch_members: Vec::new(),
        };
        modules
            .register_with_owner(registration("package.dll", PACKAGE), true)
            .unwrap();
        modules
            .register_dynamic(registration("runtime.dll", RUNTIME))
            .unwrap();

        assert_eq!(modules.runtime_bases(), vec![RUNTIME]);
        assert_eq!(modules.process_detach_order(), vec![RUNTIME]);
        let calls = modules.begin_thread_notification(Some(u64::MAX)).unwrap();
        assert_eq!(
            shape(&calls),
            vec![
                (PACKAGE + 0x10, false, 2),
                (PACKAGE + 0x100, true, 2),
                (RUNTIME + 0x10, false, 2),
                (RUNTIME + 0x100, true, 2),
            ]
        );
        modules.end_thread_notification();
        let references = modules.references.lock().unwrap();
        assert!(references.pinned.contains(&PACKAGE));
        assert!(!references.pinned.contains(&RUNTIME));
    }

    /// `DisableThreadLibraryCalls` quiets only the `DllMain` thread notice:
    /// the TLS callbacks still run on attach (reason 2) and on detach
    /// (reason 3), in declaration order ahead of any `DllMain` call.
    #[test]
    fn thread_notification_keeps_tls_callbacks_when_dllmain_notifications_disabled() {
        const BASE: u64 = 0x1_8000_0000;
        let modules = Modules::default();
        modules
            .register_dynamic(DynamicModuleRegistration {
                name: "quiet.dll".into(),
                base: BASE,
                size: 0x1000,
                exports: None,
                detach: Some(DetachInit {
                    tls_callbacks: vec![BASE + 0x10, BASE + 0x20],
                    dll_main: BASE + 0x100,
                }),
                batch_members: Vec::new(),
            })
            .unwrap();

        // Enabled control: TLS callbacks, then `DllMain`, reason 2.
        let calls = modules.begin_thread_notification(Some(u64::MAX)).unwrap();
        assert_eq!(
            shape(&calls),
            vec![
                (BASE + 0x10, false, 2),
                (BASE + 0x20, false, 2),
                (BASE + 0x100, true, 2),
            ]
        );
        modules.end_thread_notification();

        {
            let mut dynamic = modules.dynamic.lock().expect("dynamic module catalog");
            let index = dynamic.by_base[&BASE];
            dynamic.modules[index].thread_notifications_disabled = true;
        }

        // Quieted: callbacks remain on attach; only `DllMain` is gone.
        let calls = modules.begin_thread_notification(Some(u64::MAX)).unwrap();
        assert_eq!(
            shape(&calls),
            vec![(BASE + 0x10, false, 2), (BASE + 0x20, false, 2)]
        );
        modules.end_thread_notification();

        // Quieted detach (reason 3) keeps the same split.
        let calls = modules.begin_thread_notification(None).unwrap();
        assert_eq!(
            shape(&calls),
            vec![(BASE + 0x10, false, 3), (BASE + 0x20, false, 3)]
        );
        modules.end_thread_notification();
    }
}
