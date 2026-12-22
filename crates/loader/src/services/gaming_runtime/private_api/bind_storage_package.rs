impl PrivateRuntimeApi {
    /// Bind the storage class's 9 slots: folder size/path, space info, and
    /// the prompt-for-space async pair (granted at once, no prompt shown).
    /// `MountForPackage` has no local model and stays an error stub.
    fn bind_storage_slots(&self, registry: &mut ImportRegistry) -> Result<(), &'static str> {
        const NAMES: [&str; 6] = [
            "XPersistentLocalStorageGetPathSize",
            "XPersistentLocalStorageGetPath",
            "XPersistentLocalStorageGetSpaceInfo",
            "XPersistentLocalStoragePromptUserForSpaceAsync",
            "XPersistentLocalStoragePromptUserForSpaceResult",
            "XPersistentLocalStorageMountForPackage",
        ];
        if registry.is_image_provider(STORAGE_SLOTS) {
            return Err("interface slot ownership conflict");
        }
        for name in ["QueryInterface", "AddRef", "Release"]
            .into_iter()
            .chain(NAMES)
        {
            if registry.has_binding(STORAGE_SLOTS, name) {
                return Err("interface slot ownership conflict");
            }
        }
        let mut vtable = Vec::with_capacity(STORAGE_VTABLE_SLOTS);
        self.register_iunknown_slots(registry, STORAGE_SLOTS, &mut vtable)?;
        let state_ref = || {
            self.inner
                .lock()
                .map_err(|_| "private runtime state poisoned")
                .map(|inner| inner.state.clone())
        };
        for name in NAMES {
            let shared = Arc::clone(&self.inner);
            match name {
                "XPersistentLocalStorageGetPathSize" => registry.register_with_status(
                    STORAGE_SLOTS,
                    name,
                    ServiceStatus::Partial,
                    move |args, _, memory| pls_path_size(&shared, args, memory),
                ),
                "XPersistentLocalStorageGetPath" => registry.register_with_status(
                    STORAGE_SLOTS,
                    name,
                    ServiceStatus::Partial,
                    move |args, _, memory| pls_path(&shared, args, memory),
                ),
                "XPersistentLocalStorageGetSpaceInfo" => registry.register_with_status(
                    STORAGE_SLOTS,
                    name,
                    ServiceStatus::Partial,
                    move |args, _, memory| pls_space_info(&shared, args, memory),
                ),
                "XPersistentLocalStoragePromptUserForSpaceAsync" => {
                    let state_ref = state_ref()?;
                    registry.register_with_status(
                        STORAGE_SLOTS,
                        name,
                        ServiceStatus::Partial,
                        move |args, _, memory| {
                            async_complete(&shared, &state_ref, args, memory, args.r8)
                        },
                    );
                }
                "XPersistentLocalStoragePromptUserForSpaceResult" => {
                    let state_ref = state_ref()?;
                    registry.register_with_status(
                        STORAGE_SLOTS,
                        name,
                        ServiceStatus::Partial,
                        move |args, _, _| Ok(async_status(&shared, &state_ref, args, args.rdx)),
                    );
                }
                _ => registry.register_with_status(
                    STORAGE_SLOTS,
                    name,
                    ServiceStatus::Stub,
                    move |args, _, _| Ok(not_implemented(&shared, args)),
                ),
            }
            vtable.push(expose(registry, STORAGE_SLOTS, name)?);
        }
        let mut inner = self
            .inner
            .lock()
            .map_err(|_| "private runtime state poisoned")?;
        inner.storage.vtable = vtable;
        Ok(())
    }

    /// Bind the package class's 42 slots. The running package is installed:
    /// progress reports launchable+completed, chunk availability reads
    /// Ready, and chunk installation completes immediately with the session
    /// monitor. Slots without a local model are error stubs.
    fn bind_package_slots(&self, registry: &mut ImportRegistry) -> Result<(), &'static str> {
        const NAMES: [&str; 39] = [
            "XPackageGetCurrentProcessPackageIdentifier",    // 3
            "XPackageIsPackagedProcess",                     // 4
            "XPackageCreateInstallationMonitor",             // 5
            "XPackageCloseInstallationMonitorHandle",        // 6
            "XPackageGetInstallationProgress",               // 7
            "XPackageUpdateInstallationMonitor",             // 8
            "XPackageRegisterInstallationProgressChanged",   // 9
            "XPackageUnregisterInstallationProgressChanged", // 10
            "XPackageGetUserLocale",                         // 11
            "XPackageFindChunkAvailability",                 // 12
            "XPackageEnumerateChunkAvailability",            // 13
            "XPackageChangeChunkInstallOrder",               // 14
            "XPackageInstallChunks",                         // 15
            "XPackageInstallChunksAsync",                    // 16
            "XPackageInstallChunksResult",                   // 17
            "XPackageEstimateDownloadSize",                  // 18
            "XPackageUninstallChunks",                       // 19
            "XPackageSlot20",                                // 20 (gap)
            "XPackageSlot21",                                // 21 (gap)
            "XPackageUnregisterPackageInstalled",            // 22
            "XPackageSlot23",                                // 23 (gap)
            "XPackageGetMountPathSize",                      // 24
            "XPackageGetMountPath",                          // 25
            "XPackageCloseMountHandle",                      // 26
            "XPackageGetIdentifier",                         // 27
            "XPackageSlot28",                                // 28 (gap)
            "XPackageSlot29",                                // 29 (gap)
            "XPackageGetWriteStats",                         // 30
            "XPackageSlot31",                                // 31 (gap)
            "XPackageUninstallUWPInstance",                  // 32
            "XPackageEnumerateFeatures",                     // 33
            "XPackageUninstallPackage",                      // 34
            "XPackageSlot35",                                // 35 (gap)
            "XPackageSlot36",                                // 36 (gap)
            "XPackageMountWithUiAsync",                      // 37
            "XPackageMountWithUiResult",                     // 38
            "XPackageEnumeratePackages",                     // 39
            "XPackageRegisterPackageInstalled",              // 40
            "XPackageGetPackageKind",                        // 41
        ];
        if registry.is_image_provider(PACKAGE_SLOTS) {
            return Err("interface slot ownership conflict");
        }
        for name in ["QueryInterface", "AddRef", "Release"]
            .into_iter()
            .chain(NAMES)
        {
            if registry.has_binding(PACKAGE_SLOTS, name) {
                return Err("interface slot ownership conflict");
            }
        }
        let mut vtable = Vec::with_capacity(PACKAGE_VTABLE_SLOTS);
        self.register_iunknown_slots(registry, PACKAGE_SLOTS, &mut vtable)?;
        for name in NAMES {
            let shared = Arc::clone(&self.inner);
            let stub = |registry: &mut ImportRegistry, shared: Arc<Mutex<Inner>>| {
                registry.register_with_status(
                    PACKAGE_SLOTS,
                    name,
                    ServiceStatus::Stub,
                    move |args, _, _| Ok(not_implemented(&shared, args)),
                );
            };
            match name {
                "XPackageGetCurrentProcessPackageIdentifier" => {
                    registry.register_with_status(
                        PACKAGE_SLOTS,
                        name,
                        ServiceStatus::Partial,
                        move |args, _, memory| pkg_current_identifier(&shared, args, memory),
                    );
                }
                "XPackageIsPackagedProcess" => registry.register_with_status(
                    PACKAGE_SLOTS,
                    name,
                    ServiceStatus::Partial,
                    move |args, _, _| Ok(pkg_true(&shared, args)),
                ),
                "XPackageCreateInstallationMonitor" | "XPackageInstallChunks" => {
                    registry.register_with_status(
                        PACKAGE_SLOTS,
                        name,
                        ServiceStatus::Partial,
                        move |args, _, memory| pkg_monitor_out(&shared, args, memory),
                    );
                }
                "XPackageGetInstallationProgress" => registry.register_with_status(
                    PACKAGE_SLOTS,
                    name,
                    ServiceStatus::Partial,
                    move |args, _, memory| pkg_progress(&shared, args, memory),
                ),
                "XPackageFindChunkAvailability" => registry.register_with_status(
                    PACKAGE_SLOTS,
                    name,
                    ServiceStatus::Partial,
                    move |args, _, memory| pkg_find_chunk_availability(&shared, args, memory),
                ),
                "XPackageInstallChunksAsync" => {
                    let state_ref = self
                        .inner
                        .lock()
                        .map_err(|_| "private runtime state poisoned")?
                        .state
                        .clone();
                    registry.register_with_status(
                        PACKAGE_SLOTS,
                        name,
                        ServiceStatus::Partial,
                        move |args, _, memory| {
                            pkg_install_chunks_async(&shared, &state_ref, args, memory)
                        },
                    );
                }
                "XPackageInstallChunksResult" => {
                    let state_ref = self
                        .inner
                        .lock()
                        .map_err(|_| "private runtime state poisoned")?
                        .state
                        .clone();
                    registry.register_with_status(
                        PACKAGE_SLOTS,
                        name,
                        ServiceStatus::Partial,
                        move |args, _, memory| {
                            pkg_install_chunks_result(&shared, &state_ref, args, memory)
                        },
                    );
                }
                "XPackageGetMountPathSize" => registry.register_with_status(
                    PACKAGE_SLOTS,
                    name,
                    ServiceStatus::Partial,
                    move |args, _, memory| pkg_mount_path_size(&shared, args, memory),
                ),
                "XPackageGetMountPath" => registry.register_with_status(
                    PACKAGE_SLOTS,
                    name,
                    ServiceStatus::Partial,
                    move |args, _, memory| pkg_mount_path(&shared, args, memory),
                ),
                "XPackageRegisterInstallationProgressChanged" => {
                    registry.register_with_status(
                        PACKAGE_SLOTS,
                        name,
                        ServiceStatus::Partial,
                        move |args, _, memory| pkg_register_progress(&shared, args, memory),
                    );
                }
                "XPackageGetWriteStats" => registry.register_with_status(
                    PACKAGE_SLOTS,
                    name,
                    ServiceStatus::Partial,
                    move |args, _, memory| pkg_write_stats(&shared, args, memory),
                ),
                "XPackageEstimateDownloadSize" => registry.register_with_status(
                    PACKAGE_SLOTS,
                    name,
                    ServiceStatus::Partial,
                    move |args, _, memory| pkg_estimate_download_size(&shared, args, memory),
                ),
                "XPackageUpdateInstallationMonitor" | "XPackageUninstallPackage" => {
                    registry.register_with_status(
                        PACKAGE_SLOTS,
                        name,
                        ServiceStatus::Partial,
                        move |args, _, _| Ok(pkg_false(&shared, args)),
                    );
                }
                "XPackageUnregisterInstallationProgressChanged"
                | "XPackageUnregisterPackageInstalled" => {
                    registry.register_with_status(
                        PACKAGE_SLOTS,
                        name,
                        ServiceStatus::Partial,
                        move |args, _, _| Ok(pkg_true(&shared, args)),
                    );
                }
                // Mount-with-UI begin is `(this, package id, block)`: the
                // block is r8. Error-complete with E_NOTIMPL instead of
                // the synchronous stub, which would strand pollers
                // pending forever (the reference model completes the
                // block with its not-installed error).
                "XPackageMountWithUiAsync" => {
                    let state_ref = self
                        .inner
                        .lock()
                        .map_err(|_| "private runtime state poisoned")?
                        .state
                        .clone();
                    registry.register_with_status(
                        PACKAGE_SLOTS,
                        name,
                        ServiceStatus::Partial,
                        move |args, _, memory| {
                            async_complete_with(
                                &shared, &state_ref, args, memory, args.r8, E_NOTIMPL,
                            )
                        },
                    );
                }
                "XPackageMountWithUiResult" => {
                    let state_ref = self
                        .inner
                        .lock()
                        .map_err(|_| "private runtime state poisoned")?
                        .state
                        .clone();
                    registry.register_with_status(
                        PACKAGE_SLOTS,
                        name,
                        ServiceStatus::Partial,
                        move |args, _, _| Ok(async_status(&shared, &state_ref, args, args.rdx)),
                    );
                }
                "XPackageCloseInstallationMonitorHandle"
                | "XPackageEnumerateChunkAvailability"
                | "XPackageChangeChunkInstallOrder"
                | "XPackageUninstallChunks"
                | "XPackageCloseMountHandle"
                | "XPackageEnumeratePackages"
                | "XPackageEnumerateFeatures" => {
                    registry.register_with_status(
                        PACKAGE_SLOTS,
                        name,
                        ServiceStatus::Partial,
                        move |args, _, _| Ok(pkg_ok(&shared, args)),
                    );
                }
                _ => stub(registry, shared),
            }
            vtable.push(expose(registry, PACKAGE_SLOTS, name)?);
        }
        let mut inner = self
            .inner
            .lock()
            .map_err(|_| "private runtime state poisoned")?;
        inner.package.vtable = vtable;
        Ok(())
    }
}
