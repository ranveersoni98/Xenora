# PHOENIX Startup Blockers & Dependency Analysis Beyond 186,281,459 Instructions

**Target Branch:** `fix/wave101-109-recovery` (`0b3db00` — PRs `#2700`, `#2702`, `#2704`, `#2707`, `#2709`)  
**Verified Checkpoint Baseline:**  
- `runtime_import_inventory` test passes (`2 passed; 0 failed`, `inventory total=225 resolved=225 unresolved=0`).  
- `runtime26100_inventory` (`cargo test --locked -p xenora-loader --test runtime26100_inventory -- --nocapture`) passes (`total=490 implemented=77 partial=391 missing=22 unresolved=22`).  
- `docs/runtime/inventory.json` exposes `2,081` canonical services (`431` implemented, `1,572` partial, `78` stub; `1,266` aliases across `68` libraries).  
- [docs/research/gdk-startup-blockers.md](../../research/gdk-startup-blockers.md) confirms the `186,281,459` guest entry step trace stops at `LoadLibraryExW("xgameruntime.dll", LOAD_LIBRARY_SEARCH_SYSTEM32 /* 0x800 */)` -> `ERROR_MOD_NOT_FOUND` (`126`).  
- Frozen static candidate audit ([frozen-gap-classification.md](../../diagnostics/import-audit/frozen-gap-classification.md)) documents `176` distinct static import keys (`9` subsequently bound partial, `57` MSVCP/VCRUNTIME/UCRT, `5` Win32/RTL, `105` console/middleware).

---

## 1. Why Execution Stops Around/Beyond the 186,281,459-Instruction Checkpoint

The PHOENIX I and PHOENIX II waves resolved static IAT binding for CRT, Win32 threads/sync/files, RTTI/EH3, `AcpHal`, `xapu`, `chad`, `d3d12_xs` creation tags, and `bink` fixture symbols (`225/225` static imports resolved, `468/490` `runtime26100` resolved), and PRs `#2702/#2704/#2707/#2709` fixed opt-in `XGameRuntimeInitializeWithOptions` (`Default` only), opt-in zero-version `XSystemGetRuntimeInfo`, terminal `XAsync` cleanup, and `SerializedThreadPool` scheduler pumps. However, real GDK runtime bootstrap moves immediately from **static CRT/TLS setup** into **dynamic `xgameruntime.dll` activation** and **early GDK platform initialization**, hitting seven concrete structural walls:

### Blocker 1 — `xgameruntime.dll` Dynamic Load & `22` Missing `runtime26100` Image Imports (`P0`)
- **Code Evidence:** [modules.rs](../../../crates/loader/src/services/modules.rs#L1714-L1748) inserts ONLY `kernel32.dll`, `ucrtbase.dll`, `kernelbase.dll`, and `shell32.dll` into `ModuleCatalog::built_in`, and the provisioned runtime-image store in local runs is empty ([gdk-startup-blockers.md](../../research/gdk-startup-blockers.md)).
- **Two Paths to Unblock `LoadLibraryExW("xgameruntime.dll", 0x800)`:**
  1. **Provisioned Authorized Runtime Image Path:** Running a real Microsoft `26100` `xgameruntime.dll` image fails on the **exact `22` missing imports** diagnosed by `runtime26100_inventory` (`bcrypt.dll` x6 `BCryptGenerateKeyPair`/`ImportKeyPair`/`ExportKeyPair`/`FinalizeKeyPair`/`SignHash`/`DestroyKey`; `wintrust.dll!WinVerifyTrust`; `crypt32.dll!CertFindChainInStore`; `ntdll.dll!NtQueryLicenseValue`; `rpcrt4.dll!NdrClientCall3`; `api-ms-win-security-base-l1-1-0.dll` x3 `DuplicateTokenEx`/`ImpersonateLoggedOnUser`/`RevertToSelf`; `api-ms-win-core-com-l1-1-0.dll` x3 `CoImpersonateClient`/`CoSetProxyBlanket`/`CoRevertToSelf`; `api-ms-win-core-threadpool-legacy-l1-1-0.dll` x3 `QueueUserWorkItem`/`CreateTimerQueueTimer`/`DeleteTimerQueueTimer`; `api-ms-win-core-threadpool-l1-2-0.dll` x2 `CallbackMayRunLong`/`DisassociateCurrentThreadFromCallback`; `api-ms-win-core-rtlsupport-l1-1-0.dll!RtlUnwind`).
  2. **Clean-Room Built-In Service Path:** Registering `xgameruntime.dll` (and `xmem.dll`, `d3d12_xs.dll`, `xcrdapi.dll`, `gameinput.dll`, `xaudio2_9.dll`, `xinput*.dll`) in `ModuleCatalog::built_in` lets titles execute against Xenora's clean-room handlers without needing proprietary Microsoft runtime redistribution.
- **Secondary Symptom:** `ResolveDelayLoadedAPI` ([modules.rs](../../../crates/loader/src/services/modules.rs#L3221-L3260)) only permits cold resolution for `shell32.dll!ShellExecuteW` and raises `ExitReason::IllegalInstruction(0xFE)` on any delay-loaded GDK DLL (`xgameruntime.dll`, `d3d12_xs.dll`, `xcrdapi.dll`) instead of resolving built-in tables or calling guest `FailureDllHook`.

### Blocker 2 — Opt-In Gaming Runtime Lifecycle (`gaming_runtime.rs`) Omitted from Standard Services (`P0`)
- **Code Evidence:** `gaming_runtime::register_synthetic_lifecycle` (which registers `XGameRuntimeInitialize`, `XGameRuntimeInitializeWithOptions`, `XGameRuntimeUninitialize`, and PR `#2704`'s `XSystemGetRuntimeInfo`) is NOT called inside `register_standard_services` in `services.rs`; it activates only in explicit `xenora-xtre` or unit-test harnesses, and `XGameRuntimeInitializeWithOptions` refuses `Inline` (`1`) / `File` (`2`) options (`0x8924010A`).
- **Guest Failure Mode:** Standalone PE runners hit unresolved `XGameRuntimeInitialize` / `XGameRuntimeUninitialize` / `XSystemGetRuntimeInfo`; multi-DLL packages lack per-library refcounting; `XErrorReport` active-object checks miss `XUser`/`XGameSave`/`XStore` handles.

### Blocker 3 — Immediate Post-Init Bootstrap Trio Missing (`XSystemGetDeviceType`, `XUser`, `XGameSave`) (`P0`)
Once `XGameRuntimeInitialize` returns `S_OK`, GDK titles execute a deterministic initialization sequence (`custom-engine.mdx` & `Xbox-GDK-Samples`):
1. `XSystemGetRuntimeInfo()` *(PR `#2704` opt-in returns `0` versions; real provisioned version source & `register_standard_services` wiring remain pending)* & `XSystemGetDeviceType()` (`XboxScarlettAnaconda=7` vs `Pc=1` — **Missing**).
2. `XGameGetXboxTitleId()` & `XPackageGetCurrentProcessPackageIdentifier()` (metadata from `MicrosoftGame.config` — **Missing**).
3. `XTaskQueueCreate(...)` / `XTaskQueueGetCurrentProcessTaskQueue(...)`.
4. `XUserAddAsync(XUserAddOptions::AddDefaultUserSilently, &asyncBlock)` -> `XUserAddResult` -> `XUserGetLocalId` / `XUserGetGamertag` — **Missing**.
5. `XGameSaveInitializeProviderAsync` -> `XGameSaveInitializeProviderResult` — **Missing**.

Every single `XUser*` (58+ functions), `XGameSave*` (27+ functions), `XPackage*` (31+ functions), `XDisplay*` (3 functions), `XGame*` (3 functions), and `XGameUI*` (42+ functions) entry is **completely missing (`0` handlers)** from `xgameruntime.dll`.

### Blocker 4 — Default Process Queue (`ThreadPool`) Rejects `XAsyncProvider` (`P0`)
- **Code Evidence:** `QueueHandles::ensure_process_queue()` creates `[THREAD_POOL, THREAD_POOL]` ([gdk_queue.rs](../../../crates/loader/src/services/gdk_queue.rs#L218)), yet `schedule_provider()` (`gdk_queue.rs:295`) and `schedule_completion()` (`gdk_queue.rs:324`) reject any non-`MANUAL` queue with `ERROR_NOT_SUPPORTED`.
- **Guest Failure Mode:** Any async call (`XUserAddAsync`, `XGameSaveInitializeProviderAsync`, `HCHttpCallPerformAsync`, `XAsyncRun`) passing `asyncBlock.queue = nullptr` (the standard `docs.xbox.com` pattern!) immediately fails with **`E_NOT_SUPPORTED` (`0x80070032`)** unless ThreadPool/SerializedThreadPool dispatch preserves 4-arg provider invocations!

### Blocker 5 — `XMem` & `VirtualFree` Fatal Traps / Argument Swap (`P0`)
- `XMemGetWorkingSetStatistics` swaps `RCX`/`RDX` (`WorkingSetFlags` treated as pointer -> fault at `0x1`!).
- `XMemFree(NULL, ...)` / `XMemFreeDefault(NULL, ...)` abort execution with `IllegalInstruction(0xFE)`.
- `XMemVirtualAlloc` traps any flags outside 5 hardcoded tuples (`0xFE`) and cannot be freed by `VirtualFree(..., MEM_RELEASE)` as official Xbox samples do.

### Blocker 6 — COM Vtable Cliffs (`D3D12`, `DStorage`, `GameInput`, `AcpHal`, `EH4/MSVCP`) (`P0/P1`)
- `D3D12XboxCreateDevice` (`XVD1` fixture tag, `IUnknown` only) refuses `IID_ID3D12Device`; `CreateDXGIFactory2` fails with `DXGI_ERROR_UNSUPPORTED` unless pre-injected; **zero DXIL shader compiler** exists in `crates/shader`.
- `DStorageGetFactory` refuses `IID_IDStorageFactoryX*` (`E_NOINTERFACE`).
- `AcpHalCreate`, `AcpHalAllocateShapeContexts`, and `AcpHalReleaseShapeContexts` have wrong argument counts (`4/3/3` vs `1/1/0`).
- `GameInput` exports v0 empty device stubs disconnected from `crates/gameinput`.
- Active C++ catch/cleanup in `__CxxFrameHandler4` (`msvc_eh4.rs`) + remaining `40` `MSVCP140` / `9` `VCRUNTIME140` / `3` `api-ms-win-core-rtlsupport-l1-1-0` imports remain unresolved or partial.

---

## 2. Blocker Dependency DAG

```mermaid
flowchart TD
    M["Built-in ModuleCatalog handles<br/>(xgameruntime, xmem, d3d12_xs, xcrdapi, gameinput)"] --> INIT["XGameRuntimeInitialize / WithOptions<br/>(Refcounting + PR #2702 coordination)"]
    DL["Delay-Load Resolver Fix<br/>(Cold GDK DLLs + FailureDllHook)"] --> INIT
    TQ["XTaskQueue ThreadPool/Serialized<br/>4-Arg Provider Dispatch + Monitor"] --> XASYNC["XAsync with block.queue == NULL"]
    INIT --> XSYS["XSystem (sret >8B fix) / XThread / XError<br/>(PR #2704 coordination)"]
    INIT --> XMEM["XMem Fixes<br/>(WorkingSetStats args, NULL Free, VirtualFree interop)"]
    XMEM --> PHYS["XMem Physical Pages (64 KiB)<br/>& DirectStorage Page Arrays"]
    XASYNC --> USER["XUser Bridge (crates/profile)"]
    USER --> SAVE["XGameSave Bridge (crates/save)"]
    XSYS --> PKG["XPackage + TitleId (MicrosoftGame.config + package-vfs)"]
    XSYS --> DISP["XDisplay HDR + GameInput Device Bridge (crates/gameinput)"]
    PHYS --> DS["DirectStorage COM (IDStorageFactoryX2 / QueueX2 -> streaming/MetalIO)"]
    XMEM --> D3D["ID3D12Device / CommandQueue / CommandList / Fence COM<br/>(crates/metal + DXIL->MSL compiler)"]
    DS --> D3D
```

---

## 3. Recommended Ordering to Clear Checkpoint cleanly

1. **First (Unblock Dynamic Runtime Entry):** Built-in `ModuleCatalog` registration for `xgameruntime.dll` & sibling GDK DLLs + `XGameRuntime` refcounting (coordinating with `#2702`) + `XSystemGetRuntimeInfo`/`GetDeviceType` (respecting 16B `RCX` `sret`, coordinating with `#2704`) + `XAsync` default ThreadPool dispatch fix.
2. **Second (Prevent Immediate Memory/Audio Crashes):** Fix `XMemGetWorkingSetStatistics` args, `XMemFree(NULL)`, `VirtualFree` on `XMemVirtualAlloc`, and `AcpHal*` argument-count mismatches (`AcpHal.dll` vs `xenora_shape_fixture.dll`).
3. **Third (Unlock Platform Init Chain):** Expose `XUser*`, `XGameSave*`, `XPackage*`, `XGameGetXboxTitleId`, `XDisplayTryEnableHdrMode`, and `XGameUI` headless/dialog bridges over existing `crates/{profile,save,package-vfs}` + live `GameInput` device bridge over `crates/gameinput`.
4. **Fourth (Unlock Asset Streaming & Rendering):** Expose `IDStorage*X` COM interfaces over `crates/streaming` (`MTLIOCommandQueue` + decompression), expose `ID3D12*` COM interfaces over `crates/graphics`/`crates/metal`, and build clean-room **DXIL -> IR -> MSL** shader translation.
