impl Modules {
    /// Handle of a module a normalized closed-world reference names. Built-in
    /// identities are checked first because provisioned stores refuse a module
    /// identity already owned by the service registry.
    pub(crate) fn handle_for_normalized(&self, normalized: &str) -> Option<u64> {
        if let Some(handle) = self.names.get(normalized) {
            return Some(*handle);
        }
        let dynamic = self.dynamic.lock().expect("dynamic module catalog");
        dynamic
            .by_name
            .get(normalized)
            .map(|&index| dynamic.modules[index].base)
    }

    /// Handle of the module a guest name refers to, loaded or not. Without a
    /// dot `.dll` is appended; a trailing dot stands for no extension.
    fn named(
        &self,
        memory: &GuestMemory,
        address: u64,
        wide: bool,
    ) -> Result<Option<u64>, MemoryError> {
        let Some(name) = read_name(memory, address, wide)? else {
            return Ok(None);
        };
        let normalized = normalize_module_reference(&name);
        Ok(self.handle_for_normalized(&normalized))
    }

    /// Handle of a loaded module by name; a null name is the program.
    fn loaded(
        &self,
        memory: &GuestMemory,
        address: u64,
        wide: bool,
    ) -> Result<Option<u64>, MemoryError> {
        if address == 0 {
            return Ok(memory.main_image.map(|image| image.base));
        }
        let handle = self.named(memory, address, wide)?;
        let references = self.references.lock().expect("module references");
        Ok(handle.filter(|&handle| references.is_loaded(memory, handle)))
    }

    /// Handle of the loaded module that contains an address. A built-in module
    /// has no image, so only its base address is inside it.
    fn containing(&self, memory: &GuestMemory, address: u64) -> Option<u64> {
        if let Some(image) = memory.main_image
            && address
                .checked_sub(image.base)
                .is_some_and(|offset| offset < u64::from(image.size))
        {
            return Some(image.base);
        }
        if let Some(base) = self.dynamic_containing(address) {
            return Some(base);
        }
        let references = self.references.lock().expect("module references");
        let built_in = self.exports.contains_key(&address);
        (built_in && references.is_loaded(memory, address)).then_some(address)
    }

    /// Base of the loaded image whose half-open range contains an address.
    /// Built-in service identities are not images and are deliberately
    /// excluded: this is the range lookup behind `RtlPcToFileHeader`, not the
    /// broader handle lookup behind `GetModuleHandleEx(FROM_ADDRESS)`.
    fn image_containing(&self, memory: &GuestMemory, address: u64) -> Option<u64> {
        if let Some(image) = memory.main_image
            && address
                .checked_sub(image.base)
                .is_some_and(|offset| offset < u64::from(image.size))
        {
            return Some(image.base);
        }
        self.dynamic_containing(address)
    }

    fn dynamic_containing(&self, address: u64) -> Option<u64> {
        let dynamic = self.dynamic.lock().expect("dynamic module catalog");
        dynamic.modules.iter().find_map(|module| {
            let inside = address
                .checked_sub(module.base)
                .is_some_and(|offset| offset < u64::from(module.size));
            inside.then_some(module.base)
        })
    }

    fn dynamic_name(&self, base: u64) -> Option<String> {
        let dynamic = self.dynamic.lock().expect("dynamic module catalog");
        dynamic
            .by_base
            .get(&base)
            .map(|&index| dynamic.modules[index].name.clone())
    }
}
