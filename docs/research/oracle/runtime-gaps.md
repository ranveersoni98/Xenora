# Runtime & Operating System Compatibility Gaps

**Target Branch:** `fix/wave101-109-recovery` (`0b3db00`)  
**Audited Xenora Modules:** [services.rs](../../../crates/loader/src/services.rs), [gaming_runtime.rs](../../../crates/loader/src/services/gaming_runtime.rs), [xsystem_runtime.rs](../../../crates/loader/src/services/xsystem_runtime.rs), [gdk_queue.rs](../../../crates/loader/src/services/gdk_queue.rs), [xasync.rs](../../../crates/loader/src/services/xasync.rs), [modules.rs](../../../crates/loader/src/services/modules.rs), [msvc_eh4.rs](../../../crates/loader/src/exceptions/msvc_eh4.rs)  
**Microsoft GDK Headers Reviewed:** `XGameRuntimeInit.h`, `XGameRuntimeFeature.h`, `XGameRuntimeTypes.h`, `XSystem.h`, `XTaskQueue.h`, `XAsync.h`, `XAsyncProvider.h`, `XThread.h`, `XError.h`, `xmem.h`

---

## 1. XGameRuntime Initialization & Feature Discovery

| API (`xgameruntime.dll`) | Documented Contract (`docs.xbox.com`) | Current Xenora State | Classification | Priority |
| --- | --- | --- | --- | --- |
| `XGameRuntimeInitialize` | Reference-counted per calling binary (EXE/DLL); loads `xgameruntime.dll`, returns `0x89240101` (`E_GAMERUNTIME_DLL_NOT_FOUND`) if absent. | Opt-in in `gaming_runtime.rs` (omitted from `register_standard_services`); single boolean `initialized`, no DLL handle in `modules.rs`. | Implemented but incomplete | P0 |
| `XGameRuntimeInitializeWithOptions` | `HRESULT XGameRuntimeInitializeWithOptions(const XGameRuntimeOptions*)`; validates config source (`Default=0`, `Inline=1`, `File=2`), fails with `0x89240109` (`E_GAMERUNTIME_OPTIONS_MISMATCH`) on conflicting concurrent options. | Opt-in in `gaming_runtime.rs` (PR `#2702`): parses 16B `XGameRuntimeOptions`, accepts ONLY `Default=0` with null pointer, returns `0x8924010A` (`E_GAMERUNTIME_OPTIONS_NOT_SUPPORTED`) for `Inline`/`File`; omitted from `register_standard_services`. | Implemented but incomplete | P1 |
| `XGameRuntimeUninitialize` | Decrements per-module refcount; if last reference drops with open handles (`XTaskQueue`, `XUser`, `XGameSave`, etc.), emits `XErrorReport` (`0x89240105` `E_GAMERUNTIME_UNINITIALIZE_ACTIVEOBJECTS`) and invalidates stale handles (`0x8924010C`). | Checks only `gdk_queues` + `xasync_ops`; latches a permanent `terminal_error` blocking re-initialization. | Implemented but incomplete | P0 |
| `XGameRuntimeIsFeatureAvailable` | `bool XGameRuntimeIsFeatureAvailable(XGameRuntimeFeature feature)` across enum values `0..=21`. | Missing completely. | Missing | P1 |

### Architectural Findings

1. **`xgameruntime.dll` Library Shimming Trap:** In GDK titles linked against `xgameruntime.lib`, `XGameRuntimeInitialize()` inside the title calls `LoadLibraryExW("xgameruntime.dll", NULL, LOAD_LIBRARY_SEARCH_SYSTEM32)` (observed directly at the `186,281,459`-step trace in [gdk-startup-blockers.md](../../research/gdk-startup-blockers.md)). Because [modules.rs](../../../crates/loader/src/services/modules.rs#L1714-L1748) only populates `ModuleCatalog::built_in` with `kernel32.dll`, `ucrtbase.dll`, `kernelbase.dll`, and `shell32.dll` and the provisioned runtime-image store is empty, any dynamic load of `xgameruntime.dll` fails immediately with Win32 `ERROR_MOD_NOT_FOUND` (126).

---

## 2. XSystem & MSVC x64 Struct-Return ABI Trap

`XSystemGetRuntimeInfo` was added on `0b3db00` (PR `#2704`) in [xsystem_runtime.rs](../../../crates/loader/src/services/xsystem_runtime.rs) (opt-in under `gaming_runtime::register_synthetic_lifecycle`, correctly implementing the MSVC x64 16B `RCX` hidden output pointer returning zero `XVersion`s). All other `XSystem*` functions (`XSystemGetDeviceType`, `XSystemGetAnalyticsInfo`, `XSystemGetConsoleId`, `XSystemGetXboxLiveSandboxId`, `XSystemGetAppSpecificDeviceId`, `XSystemIsHandleValid`, `XSystemHandleTrack`) remain **Missing** from `fix/wave101-109-recovery`:

```cpp
// XGameRuntimeTypes.h
typedef struct XVersion {
    union {
        struct { uint16_t major, minor, build, revision; };
        uint64_t Value;
    };
} XVersion; // 8 bytes

// XSystem.h
struct XSystemRuntimeInfo {
    XVersion runtimeVersion;    // offset +0x00 (8B)
    XVersion availableVersion;  // offset +0x08 (8B)
}; // 16 bytes -> EXCEEDS 8 BYTES!

typedef struct XSystemAnalyticsInfo {
    XVersion osVersion;         // offset +0x00 (8B)
    XVersion hostingOsVersion;  // offset +0x08 (8B)
    char family[64];            // offset +0x10 (64B)
    char form[64];              // offset +0x50 (64B)
} XSystemAnalyticsInfo; // 144 bytes -> EXCEEDS 8 BYTES!
```

> [!WARNING]
> **Microsoft x64 `sret` ABI Rule:** Unlike System V AMD64 (which returns 16-byte structs in `RAX:RDX`), MSVC x64 passes a **hidden caller-allocated buffer pointer in `RCX`** for *any* return struct not sized `1, 2, 4, or 8` bytes, and returns that same pointer in `RAX`. Treating `XSystemGetRuntimeInfo()` (16 B) as returning in `RAX:RDX` will leave stack memory uninitialized and corrupt `RAX`.

### Documented Enum / Buffer Details

- `XSystemGetDeviceType() -> XSystemDeviceType` (`uint32_t` in `EAX`): `Unknown=0`, `Pc=1`, `XboxOne=2`, `XboxOneS=3`, `XboxOneX=4`, `XboxOneXDevkit=5`, `XboxScarlettLockhart=6`, `XboxScarlettAnaconda=7`, `XboxScarlettDevkit=8`. Returning `Unknown` or failing breaks title hardware-tier branching; returning `XboxScarlettAnaconda` or `Pc` must align consistently with the active machine profile.
- `XSystemGetConsoleId`, `XSystemGetXboxLiveSandboxId`, `XSystemGetAppSpecificDeviceId`: standard `size / buffer / used` UTF-8 queries returning `E_NOT_SUFFICIENT_BUFFER` (`0x8007007A`) when undersized.
- `XSystemIsHandleValid(XSystemHandle)` & `XSystemHandleTrack`: validate across all `XSystemHandleType` values (`0x00`..`0x0F`, covering `AppCaptureScreenshotStream` through `GameUiTextEntry`).

---

## 3. XTaskQueue & XAsync Provider Protocol

### Verified Bug: Default Process Queue Breaks `XAsyncBegin` / `XAsyncSchedule` / `XAsyncRun`

In [gdk_queue.rs](../../../crates/loader/src/services/gdk_queue.rs#L196-L226), `QueueHandles::ensure_process_queue()` creates the process fallback queue with:

```rust
modes: [THREAD_POOL, THREAD_POOL]
```

Meanwhile, [xasync.rs](../../../crates/loader/src/services/xasync.rs#L126-L141) routes any `XAsyncBlock` with `queue == NULL` to `ensure_process_queue()`, and then calls `gdk_queue::schedule_async_callback()` -> `schedule_provider()` ([gdk_queue.rs](../../../crates/loader/src/services/gdk_queue.rs#L282-L297)):

```rust
if queue.modes[0] != MANUAL {
    return Err(ERROR_NOT_SUPPORTED);
}
```

And `schedule_completion()` ([gdk_queue.rs](../../../crates/loader/src/services/gdk_queue.rs#L324-L326)) similarly checks `if queue.modes[1] != MANUAL { return Err(ERROR_NOT_SUPPORTED); }`.

**Impact:** Every Microsoft GDK documentation example that sets `asyncBlock.queue = nullptr` (relying on the documented default ThreadPool process task queue!) immediately fails `XAsyncSchedule` / `XAsyncComplete` / `XAsyncRun` with `E_NOT_SUPPORTED` (`0x80070032`). Only explicitly created `[Manual, Manual]` queues currently succeed for `XAsyncProvider` work.

### Additional `XTaskQueue` & `XAsync` Gaps

1. **Updated Dispatch Coverage on `0b3db00` (PR `#2707` & `#2709`):** `SerializedThreadPool (2)` task-queue pumping (`pump_serialized_callback`) and terminal `OP_CLEANUP` invocation on failed/payload-free `XAsync` operations are now implemented. However, **`XTaskQueueDispatchMode::Immediate (3)` and delayed ordinary `ThreadPool` callbacks still return `E_NOT_SUPPORTED`** (`gdk-startup-blockers.md`), and `schedule_provider` / `schedule_completion` (`gdk_queue.rs:295, 324`) continue rejecting every non-`Manual` queue!
2. **Missing Queue Notification Bridges:** `XTaskQueueRegisterMonitor` and `XTaskQueueRegisterWaiter` are missing. Game engines (including Unreal & custom job schedulers) use `XTaskQueueRegisterMonitor` to wake engine worker threads on work/completion arrival rather than polling `XTaskQueueDispatch`.
3. **Lock-Free Performance Contract:** Microsoft's `XTaskQueueSubmitCallback`, `XTaskQueueSubmitDelayedCallback`, and `XTaskQueueDispatch(..., 0)` docs explicitly guarantee wait- and lock-free submission so time-sensitive threads (`XThreadSetTimeSensitive(true)`) never stall; Xenora guards `QueueHandles` under a single global `Mutex` capped at `MAX_CALLBACKS_PER_PORT = 32`.
4. **Documentation Note on `XAsyncBlock`:** `/reference/system/xasync/structs/xasyncblock` prints `unsigned internal[sizeof(void*) * 4]` in its C++ snippet while stating in Remarks `"An internal 32 byte buffer"`; binary ABI matches `unsigned char internal[32]` (`sizeof(XAsyncBlock) == 56` on x64), which [xasync.rs](../../../crates/loader/src/services/xasync.rs#L10-L15) correctly models.

---

## 4. XThread & XError (Completely Unimplemented)

- **`XThreadSetTimeSensitive` / `XThreadIsTimeSensitive` / `XThreadAssertNotTimeSensitive`** (`XThread.h`): Completely missing. Documented to prevent time-sensitive threads from invoking file I/O or lock-heavy APIs and (on Apple Silicon) directly informs OS thread QoS elevation (`QOS_CLASS_USER_INTERACTIVE`).
- **`XErrorSetCallback` / `XErrorSetOptions`** (`XError.h`): Completely missing. Needed by GDK titles for telemetry hooks (`OutputDebugStringOnError=1`, `DebugBreakOnError=2`, `FailFastOnError=4`) and clean `XGameRuntimeUninitialize` leak reporting.

---

## 5. XMem (`xmem.dll`) & `VirtualFree` Compatibility Bugs

| API | Documented Contract (`xmem.h`) | Current Xenora Implementation ([services.rs](../../../crates/loader/src/services.rs#L1628-L1810)) | Severity |
| --- | --- | --- | --- |
| `XMemGetWorkingSetStatistics` | `BOOL WINAPI XMemGetWorkingSetStatistics(_In_ DWORD WorkingSetFlags, _Out_ PXMEM_WORKING_SET_STATISTICS Statistics)` | Reads `RCX` as pointer and `RDX` as byte size (`services.rs:1739-1755`) and writes `size` zero bytes to `RCX`! | **P0 Incorrect** |
| `XMemFree` / `XMemFreeDefault` | `VOID XMemFree(PVOID Address, ULONGLONG Attributes)` (`NULL` is safe no-op; honors allocation hooks) | Traps with `IllegalInstruction(0xFE)` on `NULL` or non-Xenora allocations; ignores `Attributes`. | **P0 Incorrect** |
| `XMemVirtualAlloc` | `LPVOID XMemVirtualAlloc(LPVOID, SIZE_T, DWORD, ULONGLONG, DWORD)` supporting `MEM_64K_PAGES`, `MEM_2MB_PAGES`, `MEM_4MB_PAGES`, `XMEM_CPU \| XMEM_MAPPABLE`, separate `MEM_RESERVE` + non-null `MEM_COMMIT` | Traps with `IllegalInstruction(0xFE)` unless `lpAddress == 0` AND flags equal one of **5 hardcoded magic tuples**. | **P0 Fixture-only** |
| `VirtualFree` (`kernel32.dll`) | Documented in `XMemMapPhysicalPages` example: `VirtualFree(RWAddress, 0, MEM_RELEASE)` releases `XMemVirtualAlloc` reservations! | Only searches `release_virtual_allocation(address)`; refuses `MEM_DECOMMIT` and **cannot free `XMemVirtualAlloc` allocations** (`Wave49Committed` / `wave48_sparse`). | **P0 Incomplete** |
| `XMemAllocatePhysicalPages` / `FreePhysicalPages` / `MapPhysicalPages` / `MapPhysicalPagesScatter` / `TransferMemory` | Core Xbox 64 KiB physical page frame allocator & scatter/alias mapper (shared with `DirectStorage` physical page requests!). | Unconditionally trap with `IllegalInstruction(0xFE)` (`services.rs:1759-1772`). | **P1 Missing** |
| `XMemSetAllocationHooks` / `XMEM_SET_ALLOCATION_HOOKS` | Title-global allocator override via exported `__XMemAllocationHooks__` or runtime hook API. | Missing. | **P2 Missing** |

> [!CAUTION]
> **Critical Safety Bug in `XMemGetWorkingSetStatistics`:** When a title calls `XMemGetWorkingSetStatistics(XMEM_WORKING_SET_TITLE /* 1 */, &stats)`, Xenora interprets `1` as the destination address and `&stats` (e.g. `0x7ff00000`) as the byte count, immediately triggering a `MemoryFault` (or zero-corrupting guest memory if flags happen to point to writable RAM). Notice also that the struct definition `XMEM_WORKING_SET_STATISTICS` itself is absent from public `docs.xbox.com` (reference link resolves only to NDA/private SDK), so once parameters are fixed (`RCX=flags`, `RDX=out_ptr`), an unverified layout must fail cleanly with `SetLastError(ERROR_NOT_SUPPORTED)` and return `FALSE` (`0`) rather than zeroing unknown struct sizes.

---

## 6. Dynamic DLL Loading & Exception Handling

1. **Dynamic Loading (`modules.rs`):** `ModuleCatalog::built_in` includes only `kernel32.dll`, `ucrtbase.dll`, `kernelbase.dll`, and `shell32.dll`. `GetModuleHandleW`, `LoadLibraryW`, and `LoadLibraryExW` return `ERROR_MOD_NOT_FOUND` (126) for all GDK DLLs (`xgameruntime.dll`, `xmem.dll`, `d3d12_xs.dll`, `d3d12.dll`, `dxgi.dll`, `xcrdapi.dll`, `gameinput.dll`, `xaudio2_9.dll`, `xinput1_4.dll`). Meanwhile `ResolveDelayLoadedAPI` only allows cold resolution for `shell32.dll!ShellExecuteW` and raises `IllegalInstruction(0xFE)` instead of honoring `FailureDllHook` ([modules.rs](../../../crates/loader/src/services/modules.rs#L3221-L3260)).
2. **Exceptions (`msvc_eh4.rs`, [frozen-gap-classification.md](../../diagnostics/import-audit/frozen-gap-classification.md)):** `__CxxFrameHandler4` in `VCRUNTIME140_1.dll` currently supports action-free parsing and continue-search only (active catch & unwind cleanup remain unsupported), and `api-ms-win-core-rtlsupport-l1-1-0.dll` (`RtlCaptureContext`, `RtlLookupFunctionEntry`, `RtlVirtualUnwind`) shows unresolved API-set spelling gaps in the frozen audit.
3. **Host Thread Synchronization & CRT Gaps:** [frozen-gap-classification.md](../../diagnostics/import-audit/frozen-gap-classification.md#L76-L145) records 40 missing `MSVCP140.dll` locale/facet/iostream methods and 9 missing `VCRUNTIME140.dll` RTTI/termination/exception-state symbols still blocking full MSVC C++ runtime binaries outside Xenora's clean-room C++ path (`-fno-exceptions -fno-rtti`).
