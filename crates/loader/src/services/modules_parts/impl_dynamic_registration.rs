impl Modules {

    /// Admit one prepared module. Dynamic modules are pinned and carry one
    /// loader-owned reference: Xenora does not yet implement unloading, so a
    /// guest `FreeLibrary` can release references but never unmaps the image.
    /// This is a deliberate process-resident deviation rather than emulation
    /// of Windows loader reference-count teardown.
    #[allow(dead_code)] // Reached through the crate-internal registration hook for #923.
    /// Every registration check that does not require mutating the catalog.
    /// The LoadLibrary integration runs this for a whole batch before the
    /// memory transaction, so a registration failure can never leave prepared
    /// memory behind; execution is single-threaded and cooperative, so the
    /// validation stays exact through the registration itself.
    fn validate_dynamic_registration(
        &self,
        registration: &DynamicModuleRegistration,
    ) -> Result<(), DynamicModuleRegistrationError> {
        let name = &registration.name;
        if let Err(reason) = validate_file_name(name) {
            return Err(DynamicModuleRegistrationError::InvalidName {
                name: name.clone(),
                reason,
            });
        }
        let canonical_name = name.to_ascii_lowercase();
        let base = registration.base;
        let size = registration.size;
        if base == 0 || size == 0 {
            return Err(DynamicModuleRegistrationError::InvalidRange { base, size });
        }
        let Some(end) = base.checked_add(u64::from(size)) else {
            return Err(DynamicModuleRegistrationError::InvalidRange { base, size });
        };
        if (DATA_HANDLE_BASE..=DATA_HANDLE_END).contains(&base)
            || self.names.values().any(|&handle| handle == base)
        {
            return Err(DynamicModuleRegistrationError::BaseCollision { base });
        }
        if self.names.contains_key(&canonical_name) {
            return Err(DynamicModuleRegistrationError::NameCollision { name: name.clone() });
        }
        if let Some(table) = &registration.exports {
            for entry in &table.entries {
                if let ExportTarget::ExportRva(rva) = entry.target
                    && rva >= size
                {
                    return Err(DynamicModuleRegistrationError::ExportOutsideImage {
                        name: name.clone(),
                        rva,
                    });
                }
            }
        }

        let dynamic = self.dynamic.lock().expect("dynamic module catalog");
        if dynamic.by_name.contains_key(&canonical_name) {
            return Err(DynamicModuleRegistrationError::NameCollision { name: name.clone() });
        }
        let overlaps = dynamic.modules.iter().any(|module| {
            let existing_end = module.base + u64::from(module.size);
            base < existing_end && module.base < end
        });
        if overlaps || dynamic.by_base.contains_key(&base) {
            return Err(DynamicModuleRegistrationError::BaseCollision { base });
        }
        Ok(())
    }

    /// Validate a whole batch of registrations, including collisions between
    /// the batch's own members, before any memory mutation.
    pub(crate) fn validate_dynamic_batch(
        &self,
        registrations: &[DynamicModuleRegistration],
    ) -> Result<(), DynamicModuleRegistrationError> {
        for registration in registrations {
            self.validate_dynamic_registration(registration)?;
        }
        for (index, registration) in registrations.iter().enumerate() {
            let canonical = registration.name.to_ascii_lowercase();
            for other in &registrations[index + 1..] {
                if other.name.to_ascii_lowercase() == canonical {
                    return Err(DynamicModuleRegistrationError::NameCollision {
                        name: registration.name.clone(),
                    });
                }
                let end = registration.base + u64::from(registration.size);
                let other_end = other.base + u64::from(other.size);
                if registration.base < other_end && other.base < end {
                    return Err(DynamicModuleRegistrationError::BaseCollision {
                        base: registration.base,
                    });
                }
            }
        }
        Ok(())
    }

    fn register_dynamic(
        &self,
        registration: DynamicModuleRegistration,
    ) -> Result<u64, DynamicModuleRegistrationError> {
        self.register_with_owner(registration, false)
    }

    fn register_with_owner(
        &self,
        registration: DynamicModuleRegistration,
        package_owned: bool,
    ) -> Result<u64, DynamicModuleRegistrationError> {
        self.validate_dynamic_registration(&registration)?;
        let canonical_name = registration.name.to_ascii_lowercase();
        let base = registration.base;
        let size = registration.size;

        let mut dynamic = self.dynamic.lock().expect("dynamic module catalog");
        let mut references = self.references.lock().expect("module references");
        let index = dynamic.modules.len();
        dynamic.by_name.insert(canonical_name.clone(), index);
        dynamic.by_base.insert(base, index);
        dynamic.ready_epoch += 1;
        let ready_epoch = dynamic.ready_epoch;
        dynamic.modules.push(DynamicModule {
            package_owned,
            thread_notifications_disabled: false,
            phase: ModulePhase::Ready,
            ready_epoch,
            name: registration.name,
            base,
            size,
            exports: registration.exports,
            detach: registration.detach,
            batch_members: registration.batch_members,
        });
        // One count is the batch's own reference, matching Windows per-load
        // counting; batch modules are no longer pinned process-resident.
        references.counts.insert(base, 1);
        if package_owned {
            // The package retains its initial images until its own detach
            // sequence completes, even if guest references are released.
            references.pinned.insert(base);
        }
        dynamic.initialization_order.push(base);
        Ok(base)
    }
}
