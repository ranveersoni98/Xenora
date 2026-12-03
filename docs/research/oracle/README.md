# Operation Oracle — Xbox GDK Intelligence & Compatibility Audit

**Target Branch:** `fix/wave101-109-recovery` @ `0b3db000a23c99d1b3ccef40f93576149683327e`  
**Research Branch:** `research/operation-oracle-audit`  
**Primary Intelligence Source:** Official Microsoft Xbox Game Development Documentation MCP (`https://docs.xbox.com/mcp`)  
**Scope:** Research-only audit (zero modifications to runtime registrations, loader code, generated inventories, or neighbor recovery branches/PRs)

---

## Executive Summary

Operation Oracle indexed all **5,646** documentation paths exposed by Microsoft's official Xbox GDK MCP server, locally mirrored and audited **2,754** public `.mdx` reference and architecture documents, cataloged all **363** NDA-protected Xbox topics listed in Microsoft's public `/nda/nda-topic-directory`, and cross-referenced the findings line by line against Xenora's `fix/wave101-109-recovery` tip (`0b3db00`, incorporating PRs `#2700`, `#2702`, `#2704`, `#2707`, and `#2709`: `2,081` canonical services across `68` libraries in [docs/runtime/inventory.json](../../runtime/inventory.json), `225` PHOENIX II tracked imports in [crates/loader/tests/runtime_import_inventory.rs](../../../crates/loader/tests/runtime_import_inventory.rs), `468/490` `runtime26100` imports bound with `22` Win32/crypto/trust gaps remaining, and Xenora's native ARM64 DBT and Metal crates).

### Key Intelligence Verdict

1. **PHOENIX II Static Imports Are Bound (plus `468/490` `runtime26100`), Yet GDK Titles Still Hit Immediate Runtime Walls:**  
   All `225` PHOENIX II diagnostic imports are registered (`runtime_import_inventory` passes `2/2`), and recent GDK PRs (`#2702` default-only `XGameRuntimeInitializeWithOptions`, `#2704` zero-version opt-in `XSystemGetRuntimeInfo`, `#2707` terminal `XAsync` cleanup, `#2709` `SerializedThreadPool` scheduler pump) closed key opt-in semantics — **yet live execution at/beyond the `186,281,459`-instruction checkpoint (`LoadLibraryExW("xgameruntime.dll", LOAD_LIBRARY_SEARCH_SYSTEM32)` returning Win32 `126`) and real GDK title initialization still stall** because:
   - `xgameruntime.dll`, `xmem.dll`, `d3d12_xs.dll`, `xcrdapi.dll`, `gameinput.dll`, `xaudio2_9.dll`, and `xinput*.dll` have **no built-in `ModuleCatalog` handle** ([modules.rs](../../../crates/loader/src/services/modules.rs)) (and provisioning an authorized `26100` `xgameruntime.dll` image still encounters `22` missing Win32/BCrypt/Wintrust/Crypt32/Threadpool/Security/RPC imports).
   - `gaming_runtime::register_synthetic_lifecycle` + `xsystem_runtime::register_unavailable_runtime_info` are opt-in only and omitted from `register_standard_services`, while `XGameRuntimeInitializeWithOptions` refuses `Inline`/`File` config modes (`0x8924010A`).
   - Core GDK bootstrap APIs (`XSystemGetDeviceType`, `XUserAddAsync`, `XGameSaveInitializeProviderAsync`, `XGameUI*`, `XPackage*`) are completely unregistered, while several host models (`crates/profile`, `crates/save`, `crates/package-vfs`, `crates/streaming`, `crates/gameinput`, `crates/metal`) sit unconnected to guest COM/flat-C ABIs.
2. **Nine Critical ABI Bugs / Incorrect Implementations Identified:**  
   Direct comparison against official `docs.xbox.com` headers caught active ABI violations that will corrupt guest memory or trigger fatal traps (`IllegalInstruction(0xFE)` / `E_NOT_SUPPORTED`) on unmodified guests:
   - `xmem.dll!XMemGetWorkingSetStatistics` swaps its parameters (`RCX=ptr, RDX=size` instead of `RCX=WorkingSetFlags, RDX=Statistics*`), causing a write-to-address-1 fault if a caller passes `XMEM_WORKING_SET_TITLE` (`1`).
   - `xmem.dll!XMemFree` and `XMemFreeDefault` abort the guest with `IllegalInstruction(0xFE)` on `NULL`.
   - `xgameruntime.dll!XAsyncBegin`, `XAsyncSchedule`, and `XAsyncRun` fail with `E_NOT_SUPPORTED` (`0x80070032`) whenever `XAsyncBlock.queue == NULL`, because `ensure_process_queue()` creates a `[ThreadPool, ThreadPool]` queue while `QueueHandles::schedule_provider()` rejects every non-`Manual` port.
   - `AcpHal.dll!AcpHalCreate`, `AcpHalAllocateShapeContexts`, and `AcpHalReleaseShapeContexts` register synthetic multi-arg fixture signatures (`4 / 3 / 3` arguments) under official Xbox DLL export names whose documented contracts take `1 / 1 / 0` arguments.
3. **Host Subsystems Ahead of Guest ABIs:**  
   Xenora already possesses substantial native Apple Silicon infrastructure (`MTLHeap` + `MTLResidencySet` + 16 KiB `UmaSharedBuffer`, `MTLSharedEvent` timeline fences, `PipelineBinaryArchive`, `CAMetalLayer` presentation, `MTLIOCommandQueue` + GDeflate/LZ4 streaming, host profile/save/VFS models) waiting behind missing guest COM/GDK veneers — while **DXIL/DXBC-to-MSL shader translation** remains the single largest missing graphics bridge.

---

## Audit Summary Statistics

| Audit Dimension | Verified Count | Notes |
| --- | ---: | --- |
| Public `docs.xbox.com` catalog paths indexed | **5,646** | Complete tree enumerated via MCP `find` without 30 KB truncation |
| Public `.mdx` docs locally mirrored & audited | **2,754** | System, Graphics (`d3d12`+`d3d12_xs`), Input, Audio, Networking, Live HTTP, Guides |
| NDA-protected Xbox topics cataloged | **363** | Indexed in `/nda/nda-topic-directory.mdx` (boundary strictly preserved) |
| Canonical services in Xenora (`inventory.json`) | **2,081** | `431` implemented, `1,572` partial, `78` stub across `68` libraries (`1,266` aliases) |
| Documented APIs classified in `gdk-api-inventory.json` | **682** | All 7 Phase-3 classification labels & P0–P3 priorities |

### API Classification Breakdown ([`gdk-api-inventory.json`](gdk-api-inventory.json))

| Classification | Count | Priority Summary |
| --- | ---: | --- |
| **Missing** | **557** | P0: `8`, P1: `49`, P2: `323`, P3: `177` (incl. `XUser`, `XGameSave`, `XPackage`, `XSystemGetDeviceType`, `XDisplay`, `ID3D12*`, `DirectStorage` COM) |
| **Implemented but incomplete** | **72** | P0: `10`, P1: `27`, P2: `33`, P3: `2` (`XTaskQueue`, `XGameRuntime*`, `XSystemGetRuntimeInfo`, `LoadLibraryExW`, `VirtualFree`, `GameInput`, `XAudio2`, `libHttpClient`, `ffxDispatch`) |
| **Verified** | **22** | P1: `3`, P3: `19` (`XNetworkingGetConnectivityHint`, `XInputGetState`, `ApuMap*`, `xdsp.h` inline helpers) |
| **Fixture-only** | **15** | P0: `2`, P1: `1`, P2: `7`, P3: `5` (`XMemVirtualAlloc`, `D3D12XboxCreateDevice`, `CreateDXGIFactory2`, `XGCreateTextureComputer`, `XboxBvhBuilder`, `XApu*`, `XDsp*`) |
| **Incorrectly implemented** | **9** | P0: `5`, P1: `4` (`XMemGetWorkingSetStatistics`, `XMemFree`, `XMemFreeDefault`, `XAsyncBegin`, `XAsyncSchedule`, `XAsyncRun`, `AcpHalCreate`, `AcpHalAllocateShapeContexts`, `AcpHalReleaseShapeContexts`) |
| **Requires further research** | **4** | P2: `2`, P3: `2` (`IGameInputDevice`/`ForceFeedback`, `D3D10CreateBlob`/ASD SODB, `Bink2Scarlett.dll`, `MFPlat.DLL`) |
| **Undocumented** | **3** | P1: `1`, P2: `1`, P3: `1` (`D3D12ConfigureVirtualMemoryX`, `PresentX / ID3D12GraphicsCommandListX`, `AppLifecycle / PLM`) |

---

## Deliverables Directory

| Artifact | Purpose |
| --- | --- |
| [`gdk-api-inventory.json`](gdk-api-inventory.json) | Machine-readable database of `682` GDK APIs with all 14 required Phase-3 contract fields, 7 classifications, and P0–P3 priorities. |
| [`runtime-gaps.md`](runtime-gaps.md) | Deep audit of `XGameRuntime`, `XSystem` (including MSVC x64 sret), `XTaskQueue`, `XAsync`, `XThread`, `XError`, `XMem`, `VirtualFree`, `modules.rs`, threads & EH4. |
| [`graphics-gaps.md`](graphics-gaps.md) | Audit of `d3d12.dll`, `d3d12_xs.dll`, `dxgi.dll`, `xg_xs.dll`, `XboxBvhBuilder.dll`, `amd_fidelityfx_loader_xbox.dll`, NDA boundaries, and concrete D3D12-to-Metal mapping. |
| [`storage-gaps.md`](storage-gaps.md) | Audit of `xcrdapi.dll` / DirectStorage (`dstorage_xs.h`), BCPack/Swizzle options, 10x round-robin scheduling, physical page arrays, `package-vfs`, and `save`. |
| [`platform-gaps.md`](platform-gaps.md) | Audit of Platform Services (`XUser`, `XGameSave`, `XPackage`, `XDisplay`, `XAccessibility`, `XGameUI`, `XStore`, `XNetworking`, `XCurl`, `libHttpClient`), Audio (`XAudio2`, `AcpHal`, `XApu`, `CHAD`), and Input (`GameInput`, `XInput`). |
| [`performance-opportunities.md`](performance-opportunities.md) | Separation of Xbox-documented latency/concurrency requirements vs Apple Silicon M-series DBT, memory, service dispatch, and Metal UMA/GPU optimizations. |
| [`phoenix-blockers.md`](phoenix-blockers.md) | Root-cause analysis & dependency DAG explaining startup blockers around and beyond the `186,281,459`-instruction PHOENIX checkpoint. |
| [`implementation-roadmap.md`](implementation-roadmap.md) | Prioritized P0–P3 execution campaigns explicitly de-conflicted from PRs `#2702`, `#2704`, and active recovery work. |
| [`sources.md`](sources.md) | Complete index of public `docs.xbox.com` URLs, GitHub GDK samples, NDA exclusions, and audited Xenora source files. |

---

## Neighbor & Policy Boundaries Respected

- **Research-only scope:** No runtime registrations, loader code or generated inventories (`docs/runtime/inventory.json`) were changed. The only additions outside `docs/research/oracle/` are the corresponding `docs/README.md` index link and `CHANGELOG.md` entry.
- **No duplication with active PHOENIX & Main PRs:** Findings intersecting merged PRs `#2702`, `#2704`, `#2707`, `#2709` (`fix/wave101-109-recovery`) and open `catminou4` PRs `#2690–#2699` (`main`) are documented with explicit handoff notes rather than competing patches.
- **Clean-room & Native Architecture:** Zero proprietary SDK dumps, zero NDA text extraction, and strict adherence to Xenora's native ARM64 DBT + Apple Metal architecture (no Rosetta, Wine, CrossOver, or Vulkan).
