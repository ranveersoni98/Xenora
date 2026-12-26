impl Modules {


    /// Resolve a direct export from an initialized, explicitly selected guest
    /// DLL and keep the module resident until process teardown. No forwarders,
    /// service trampolines, implicit loading, or registry discovery.
    pub(super) fn pin_com_server_export(&self, memory: &GuestMemory, name: &str) -> Option<u64> {
        let dynamic = self.dynamic.lock().expect("dynamic module catalog");
        if dynamic.notifying != 0 { return None; }
        let index = *dynamic.by_name.get(name)?;
        let module = &dynamic.modules[index];
        if module.phase != ModulePhase::Ready || dynamic.cycle_batch_members.contains(&module.base) {
            return None;
        }
        let target = export_target(module.exports.as_ref()?, &ExportKey::Name("DllGetClassObject".into()))?;
        let ExportTarget::ExportRva(rva) = target else { return None; };
        if rva >= module.size { return None; }
        let entry = module.base.checked_add(u64::from(rva))?;
        memory.fetch_instruction_byte(entry).ok()?;
        let mut references = self.references.lock().expect("module references");
        if !references.is_loaded(memory, module.base) { return None; }
        references.pinned.insert(module.base);
        Some(entry)
    }

    /// Resolve a procedure export. Guest-module direct exports are guest image
    /// addresses. A forwarder may cross to another guest module or terminate in
    /// a captured built-in service export, in which case the existing dynamic
    /// service trampoline is exposed. At most eight forwarder edges are used.
    fn procedure_address(
        &self,
        memory: &GuestMemory,
        start_handle: u64,
        export: &ImportName,
        trampolines: &DynamicTrampolines,
    ) -> Option<u64> {
        let mut handle = start_handle;
        let mut key = match export {
            ImportName::Name(name) => ExportKey::Name(name.clone()),
            ImportName::Ordinal(ordinal) => ExportKey::Ordinal(u32::from(*ordinal)),
        };
        let mut forwarder_hops = 0usize;
        loop {
            let dynamic_lookup = {
                let dynamic = self.dynamic.lock().expect("dynamic module catalog");
                dynamic.by_base.get(&handle).map(|&index| {
                    let module = &dynamic.modules[index];
                    let target = module
                        .exports
                        .as_ref()
                        .and_then(|table| export_target(table, &key));
                    (module.base, module.exports.is_some(), target)
                })
            };
            // A dynamic module with a parsed export table is authoritative:
            // an absent name resolves to nothing, never to a same-named
            // built-in service. A module registered without any export
            // table carries no such inventory, so lookup falls through to
            // the built-in export map for the handle below.
            if let Some((base, has_exports, target)) = dynamic_lookup
                && (has_exports || target.is_some())
            {
                match target? {
                    ExportTarget::Empty => return None,
                    ExportTarget::ExportRva(rva) => {
                        return base.checked_add(u64::from(rva));
                    }
                    ExportTarget::Forwarder { target, .. } => {
                        if forwarder_hops >= MAX_DYNAMIC_FORWARDER_HOPS {
                            return None;
                        }
                        forwarder_hops += 1;
                        let (target_module, target_export) = parse_forwarder(&target).ok()?;
                        let target_handle = self.handle_for_normalized(&target_module)?;
                        let target_loaded = {
                            let references = self.references.lock().expect("module references");
                            references.is_loaded(memory, target_handle)
                        };
                        if !target_loaded {
                            return None;
                        }
                        handle = target_handle;
                        key = target_export;
                        continue;
                    }
                }
            }

            let exports = self.exports.get(&handle)?;
            let import = match key {
                ExportKey::Name(name) => ImportName::Name(name),
                ExportKey::Ordinal(ordinal) => ImportName::Ordinal(u16::try_from(ordinal).ok()?),
            };
            return exports.get(&import).map(|&index| trampolines.expose(index));
        }
    }
}
