# GDK startup blockers and ranked backlog

The last recorded local trace stops at 186,281,459 guest entry steps. It requests `xgameruntime.dll` through `LoadLibraryExW` with `LOAD_LIBRARY_SEARCH_SYSTEM32` (`0x800`). The provisioned runtime-image store is empty, so lookup returns `ERROR_MOD_NOT_FOUND` (126). This observation precedes any demonstrated Gaming Runtime initialization. See [loader diagnostics](../interfaces.md#dynamic-module-lookup-diagnostics).

## Ranked work

1. **Provision an authorized, identity-checked runtime image and resolve its imports.** The actual request at the checkpoint makes this the first blocker. The loader's explicit runtime-image path exists, but a usable image and its dependency set have not been validated. Do not fabricate a DLL or bypass package, signature, authentication, license, or entitlement checks.
2. **Establish the runtime initialization boundary.** Verify public `XGameRuntimeInitialize` and `XGameRuntimeInitializeWithOptions` exports against an authorized image or an independently authored fixture. The opt-in synthetic service is a limited fixture model, not evidence of a real GDK DLL.
3. **Verify dependency load order, TLS, failure rollback and HRESULT propagation.** Existing synthetic PE tests cover some loader behavior; the supplied runtime's full dependency graph remains unknown.
4. **Establish a real runtime version source for an authorized runtime image.** The opt-in synthetic `XSystemGetRuntimeInfo` path now returns two zero versions with a guest-verified 16-byte return layout. It is callable before initialization. A real service version remains unknown, and inventing one would mislead the guest.
5. **Extend remaining asynchronous queue modes and cleanup.** Canceled, failed and payload-free operations invoke provider cleanup; a failed result retrieval does too. Scheduler-backed ThreadPool and SerializedThreadPool callbacks now run on guest workers, but Immediate dispatch and delayed ordinary ThreadPool callbacks remain unsupported. A successful payload-bearing operation still retains its provider context until result retrieval.
6. **Continue D3D12 and platform-service ABI research after a startup trace reaches those imports.** The current checkpoint does not rank these above the load failure.

## Measurements

| Run | Guest entry steps | Observed outcome |
| --- | ---: | --- |
| Prior local trace | 186,281,459 | Missing `xgameruntime.dll` runtime image, Win32 126 |
| After this default-options synthetic patch | Not measured | No authorized runtime-image run or comparable trace; progress past checkpoint is unverified |

No boot percentage, Xbox hardware equivalence, or game execution is claimed. The synthetic options test verifies only authored guest memory and the opt-in service handler.
Separately, the authored GDK session fixture initialized the opt-in synthetic
lifecycle, read two zero runtime versions, presented one exact 4×3 RGBA8 frame
through local native Metal, and uninitialized. This is not a comparable step
measurement or evidence of progress past the runtime-image checkpoint.
