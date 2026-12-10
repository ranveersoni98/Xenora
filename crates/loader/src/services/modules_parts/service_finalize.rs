
/// Finalize the built-in catalog only after every standard service and alias
/// has been registered. The runtime binder must see the same completed table
/// as the static binder, including late-registered data providers and status.
pub(super) fn finalize_catalog214(registry: &ImportRegistry) {
    let modules = registry.module_catalog.clone();
    let mut built_in = Modules::default();
    // Preserve the startup UCRT binding.
    let references = built_in.references.get_mut().expect("module references");
    references.counts.insert(UCRT_HANDLE, 1);
    for (module, handle) in [(KERNEL32, MODULE_BASE), (UCRT, UCRT_HANDLE)] {
        built_in.names.insert(module.to_owned(), handle);
        built_in.exports.insert(
            handle,
            registry
                .canonical_exports(module)
                .map(|(key, index)| (key.clone(), index))
                .collect(),
        );
        for (alias, _, canonical) in registry.iter_aliases() {
            if canonical == module {
                built_in.names.insert(alias.to_owned(), handle);
            }
        }
    }
    // A module of its own, not another name for kernel32.
    built_in
        .names
        .insert(KERNELBASE.to_owned(), KERNELBASE_HANDLE);
    built_in.exports.insert(
        KERNELBASE_HANDLE,
        registry
            .aliased_exports(KERNELBASE)
            .map(|(key, index)| (key.clone(), index))
            .collect(),
    );
    // Use an actual registry export, not an image or executable address
    // invented for the handle. An explicit runtime image remains authoritative.
    let shell_exports: HashMap<ImportName, usize> = registry.canonical_exports("shell32.dll")
        .filter(|(name, _)| matches!(name, ImportName::Name(n) if n == "ShellExecuteW"))
        .map(|(name, index)| (name.clone(), index)).collect();
    if !shell_exports.is_empty() {
        built_in.names.insert("shell32.dll".to_owned(), PHOENIX_SHELL32_HANDLE);
        built_in.exports.insert(PHOENIX_SHELL32_HANDLE, shell_exports);
    }
    // The opt-in fixture lifecycle is a discoverable built-in only when its
    // initialization export was registered before catalog finalization.
    if registry.has_binding("xgameruntime.dll", "XGameRuntimeInitialize") {
        built_in.names.insert("xgameruntime.dll".to_owned(), SYNTHETIC_GDK_HANDLE);
        built_in.exports.insert(
            SYNTHETIC_GDK_HANDLE,
            registry.canonical_exports("xgameruntime.dll")
                .map(|(name, index)| (name.clone(), index))
                .collect(),
        );
        built_in.references.get_mut().expect("module references")
            .counts.insert(SYNTHETIC_GDK_HANDLE, 1);
    }
    // PHOENIX_PUBLIC_RTL_DISOWN: preserve the existing synthetic ntdll
    // identity (which may share a handle with another built-in provider).
    // Publish this specific real registry binding to dynamic lookup too.
    if let (Some(&handle), Some(index)) = (
        built_in.names.get("ntdll.dll"),
        registry.service_index("ntdll.dll", "RtlDisownModuleHeapAllocation"),
    ) {
        built_in.exports.entry(handle).or_default().insert(
            ImportName::Name("RtlDisownModuleHeapAllocation".to_owned()),
            index,
        );
    }
    built_in.runtime_keys = Some(crate::module_runtime::RuntimeServiceKeys::capture(registry));
    assert!(modules.inner.set(built_in).is_ok());
}
