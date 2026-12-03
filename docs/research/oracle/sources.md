# Operation Oracle — Verified Sources, Corpus Coverage & NDA Boundary

**Target Branch:** `fix/wave101-109-recovery` (`0b3db000a23c99d1b3ccef40f93576149683327e`)  
**Primary Intelligence Endpoint:** Microsoft Official Xbox Game Development Documentation MCP (`https://docs.xbox.com/mcp`)  
**Audit Date:** 2026-12-03

---

## 1. Evidence Policy & Strict Boundaries

1. **Public Evidence Only:** Every signature, struct layout, enumeration value, calling convention, and error code recorded in Operation Oracle comes from publicly readable `docs.xbox.com` MCP pages, public Microsoft DirectX Specs / GDK GitHub repositories, or direct inspection of Xenora source files on `fix/wave101-109-recovery`.
2. **NDA Exclusion Enforcement:** Pages listed in `/nda/nda-topic-directory.mdx` require an active Xbox NDA on Microsoft Learn and return no public content via anonymous MCP/HTTP access. Operation Oracle **indexes their existence (`363` NDA links) strictly to establish what remains undocumented/NDA-gated** and never speculates on or fabricates proprietary console ABIs.
3. **Host Platform Alignment:** All optimization proposals preserve Xenora's clean-room native Apple Silicon ARM64 + Apple Metal architecture (no Rosetta, Wine, CrossOver, or Vulkan dependencies).

---

## 2. Xbox GDK MCP Corpus Coverage Summary

Full recursive tree enumeration of `https://docs.xbox.com/mcp` yielded **5,646** total documentation `.mdx` paths, of which **2,754** subsystem-relevant `.mdx` files were locally cached, parsed, and cross-referenced:

| Category Path Prefix (`docs.xbox.com`) | Cached `.mdx` Docs | Key Headers / Subsystems Covered | Platform Scope Documented |
| --- | ---: | --- | --- |
| `/reference/system/xgameruntime*`, `xsystem`, `xthread`, `xerror`, `xasync*`, `xtaskqueue`, `xmem`, `dstorage`, `microsoftgameconfig` | **242** | `XGameRuntimeInit.h`, `XGameRuntimeFeature.h`, `XGameRuntimeTypes.h`, `XSystem.h`, `XThread.h`, `XError.h`, `XTaskQueue.h`, `XAsync.h`, `XAsyncProvider.h`, `xmem.h`, `dstorage_xs.h`, `MicrosoftGame.config` | Windows + Xbox One + Xbox Series (`dstorage_xs.h` & physical `xmem` Series/Xbox) |
| `/reference/system/xuser`, `xgamesave*`, `xgameui`, `xpackage`, `xdisplay`, `xaccessibility`, `xpersistentlocalstorage`, `xstore`, `xgame*`, `xappcapture`, `xgamestreaming`, `xlauncher`, `xspeechsynthesizer` | **495** | `XUser.h`, `XGameSave.h`, `XGameSaveFiles.h`, `XGameUI.h`, `XPackage.h`, `XDisplay.h`, `XAccessibility.h`, `XPersistentLocalStorage.h`, `XStore.h`, `XGame.h`, `XAppCapture.h`, `XGameStreaming.h`, `XLaunch.h`, `XSpeechSynthesizer.h` | Windows + Xbox One + Xbox Series (`XDisplay` HDR/deferral console + Windows variants) |
| `/reference/graphics/d3d12` + `/reference/graphics/d3d12_xs` | **529** | `d3d12.h`, `d3d12_xs.h` (`520` standard D3D12 pages + `8` public `d3d12_xs` items + TOC) | Cross-platform GDK + Xbox Series public flags |
| `/reference/input/gameinput` + `xinputongameinput` | **272** | `GameInput.h` (both active v1/v2 & `deprecated/` v0 pages), `XInputOnGameInput.h` (`XINPUT_VIBRATION_EX`, `GetStateWithToken`) | Windows + Xbox One + Xbox Series |
| `/reference/audio/{xaudio2xbox,apu,acphal,xapu,xdspaudio,xdsp,xma2defs,audiostatemonitor,shapecontexts,shapeflowgraph}` | **127** | `xaudio2Xbox.h`, `apu.h`, `acphal.h`, `xapu.h`, `xdspaudio.h`, `xdsp.h`, `xma2defs.h`, `AudioStateMonitor.h`, `ShapeContext.h` | Xbox One / Series consoles (`xapu.h` Series X|S only) |
| `/reference/networking/{xnetworking,xcurl}` + `/reference/live/httpclient` | **196** | `XNetworking.h`, `XCurl.h`, `httpClient.h`, `Xbl-HRESULT` & `/reference/errorcodes.mdx` | Windows + Xbox One + Xbox Series |
| `/build/{core-features,console-features,gdk-and-engines,steam-porting-guide,game-principles}` + `/reference/tools/pix3`, `packagingservices` | **~893** | DirectStorage Overview, ACP/SHAPE Overviews, Cross-Core Memory Costs, Hybrid CPU Performance, Mesh Shaders, Sampler Feedback, Advanced Shader Delivery, Game Saves Sync, Config Overview | Architecture & Performance Guides |

---

## 3. Primary Canonical URLs Referenced

### Runtime, Memory, Async & Errors
- Error Codes: `https://learn.microsoft.com/en-us/gaming/gdk/docs/reference/errorcodes`
- XGameRuntimeInit: `https://learn.microsoft.com/en-us/gaming/gdk/docs/reference/system/xgameruntimeinit/functions/xgameruntimeinitialize`, `.../xgameruntimeinitializewithoptions`, `.../xgameruntimeuninitialize`
- XGameRuntimeFeature: `https://learn.microsoft.com/en-us/gaming/gdk/docs/reference/system/xgameruntimefeature/functions/xgameruntimeisfeatureavailable`
- XSystem: `https://learn.microsoft.com/en-us/gaming/gdk/docs/reference/system/xsystem/functions/xsystemgetruntimeinfo`, `.../xsystemgetanalyticsinfo`, `.../xsystemgetdevicetype`, `.../xsystemishandlevalid`
- XTaskQueue & XAsync: `https://learn.microsoft.com/en-us/gaming/gdk/docs/reference/system/xtaskqueue/functions/xtaskqueuecreate`, `.../xtaskqueueregistermonitor`, `.../xtaskqueuesubmitcallback`, `.../xasync/structs/xasyncblock`, `.../xasyncprovider/functions/xasyncbegin`, `.../build/core-features/common/async/async-whitepaper`
- XThread & XError: `https://learn.microsoft.com/en-us/gaming/gdk/docs/reference/system/xthread/functions/xthreadsettimesensitive`, `.../xerror/functions/xerrorsetcallback`, `.../xerror/functions/xerrorsetoptions`
- XMem: `https://learn.microsoft.com/en-us/gaming/gdk/docs/reference/system/xmem/functions/xmemgetworkingsetstatistics`, `.../xmemmapphysicalpages`, `.../xmemfreephysicalpages`, `.../xmemmapphysicalpagesscatter`, `.../xmemfreedefault`, `.../macros/xmem_set_allocation_hooks`

### Graphics, Shaders & Performance
- D3D12 Public Reference: `https://learn.microsoft.com/en-us/gaming/gdk/docs/reference/graphics/d3d12/d3d12_members` (`ID3D12Device`, `ID3D12CommandQueue`, `ID3D12GraphicsCommandList`, `ID3D12GraphicsCommandList5`, `ID3D12GraphicsCommandList7`, `ID3D12DescriptorHeap`, `ID3D12Resource`, `ID3D12Heap`, `ID3D12PipelineState`, `ID3D12PipelineLibrary`, `ID3D12Fence`, `D3D12SerializeVersionedRootSignature`)
- `d3d12_xs` Public Reference: `https://learn.microsoft.com/en-us/gaming/gdk/docs/reference/graphics/d3d12_xs/d3d12_xs_members`, `.../functions/d3d10createblob`, `.../structs/dxgi_adapter_desc2`, `.../enums/d3d12_mesh_shader_tier_xs`, `.../enums/d3d12_wave_mma_tier_xs`
- Graphics & Performance Guides: `.../build/core-features/graphics/newfeatures/ms/ms-overview`, `.../sfs/why-sf`, `.../build/gdk-and-engines/guides/advanced-shader-delivery`, `.../build/gdk-and-engines/guides/hybrid-cpu-performance`, `.../build/console-features/memory/cross-core-memory-costs`
- Public GitHub GDK Samples: `https://github.com/microsoft/Xbox-GDK-Samples`, `https://github.com/microsoft/GDK`, `https://github.com/microsoft/DirectX-Specs`

### Storage, Audio, Input & Platform Services
- DirectStorage (`dstorage_xs.h`): `https://learn.microsoft.com/en-us/gaming/gdk/docs/reference/system/dstorage/dstorage_members`, `.../functions/dstoragegetfactory`, `.../structs/dstorage_request`, `.../structs/dstorage_request_options`, `.../build/console-features/storage/directstorage/directstorage-overview`
- Platform Services: `.../reference/system/xuser/xuser_members`, `.../xgamesave/xgamesave_members`, `.../xpackage/xpackage_members`, `.../xdisplay/xdisplay_members`, `.../xgameui/xgameui_members`, `.../xaccessibility/xaccessibility_members`, `.../xpersistentlocalstorage/xpersistentlocalstorage_members`, `.../xstore/xstore_members`, `.../microsoftgameconfig/microsoftgameconfig-schema`, `.../reference/networking/xnetworking/xnetworking_members`, `.../xcurl/xcurl_members`, `.../reference/live/httpclient/httpclient/httpclient_members`
- Input & Audio: `.../reference/input/gameinput/interfaces/igameinput/igameinput`, `.../xinputongameinput/xinputongameinput_members`, `.../reference/audio/xaudio2xbox/functions/xaudio2createwithsharedcontexts`, `.../acphal/acphal_members`, `.../apu/apu_members`, `.../xapu/xapu_members`, `.../xdspaudio/xdspaudio_members`, `.../xdsp/xdsp_members`

---

## 4. NDA Topics Identified (`/nda/nda-topic-directory.mdx`, `363` Links)

The following Microsoft Learn categories are explicitly NDA-protected and excluded from fabrication in Operation Oracle:

| NDA Category Prefix | Linked Topic Count | Key Unverified Contracts |
| --- | ---: | --- |
| `reference/graphics/d3d12_x` | **98** | `D3D12XboxCreateDevice` (`D3D12XBOX_CREATE_DEVICE_PARAMETERS`), `PresentX`, `ScheduleFrameEventX`, Xbox hardware resource barrier flushes, frame pipeline tokens, console command-list extensions |
| `docs/tools/tools-console/pix` | **81** | PIX console GPU capture/timing counters |
| `docs/features/graphics/*` | **78** | `d3d12x-differences-from-pc`, `d3d12x-xmemalloc-objecttypes`, `xg-memory-overview`, `scarlett-tex-layouts`, `graphics-memory-overview`, `graphics-pso-overview`, `suspend-and-resume`, `frame-scheduling-and-presentation` |
| `reference/graphics/d3d12` (Xbox NDA) | **22** | `ID3D12VirtualizationGuestDevice`, Xbox-specific interface extensions |
| `docs/gdk-dev/console-dev/*` | **42** | `xbox-game-life-cycle` (PLM suspend/constrain details), dev-kit modes, crash dumps, upgrade guides |
| `docs/features/console/{memory,storage,audio}` | **12** | `virtual-memory-allocator` (`XMemVirtualAlloc` full specification), `system-memory-details`, `xaudio2-overview` |
| `docs/tools/tools-console/shadercompiler` & misc | **30** | Offline ACO DXC PSO serialization internals, Game OS certification/security internals |

---

## 5. Audited Xenora Repository Files (`fix/wave101-109-recovery` @ `0b3db00`)

- **Loader & Services:** [services.rs](../../../crates/loader/src/services.rs), `crates/loader/src/services/{gaming_runtime,xsystem_runtime,gdk_queue,xasync,modules,dstorage_identity,xnetworking,http_request,platform_fixture,gameinput_v0,xinput,xaudio2,xaudio2_engine,xaudio2_voice,xaudio2_source,apu_memory,audio_hal_fixture,xapu_queue,chad_dsp,d3d12_xs_fixture,d3d_root_blob,graphics,graphics_frame,xg_linear,xg_linear_computer,bvh_fixture_bridge,ffx_loader_public,phoenix_provider_services}.rs`
- **Loader Core, DBT & Exceptions:** `crates/loader/src/{graphics,memory,dbt,dbt_cache,jit,scheduler,imports,pe,probe,startup,package,module_runtime,root_signature_codec,bvh_reference}.rs`, `crates/loader/src/parallel/{dispatch,shared_memory,translation_cache}.rs`, `crates/loader/src/exceptions/msvc_eh4.rs`
- **Host Native & Middleware Crates:** `crates/metal/src/{lib,archive,compute,frame,graphics_pass,presentation,render,resources,sampler,texture_detile,texture_pipeline,timeline,uma}.rs`, `crates/shader/src/{lib,graphics}.rs`, `crates/streaming/src/{lib,dstorage,gdeflate,gpu_decode,lz4frame,metal_io,queue,signal}.rs`, `crates/{profile,save,package-vfs,gameinput,xaudio2,xtre}/src/lib.rs`
- **Diagnostics, Inventory, GDK Research & Performance Reports:** [inventory.json](../../runtime/inventory.json), [recovery-manifest.md](../../runtime/recovery-manifest.md), [startup-reports.md](../../testing/startup-reports.md), [gdk-startup-blockers.md](../../research/gdk-startup-blockers.md), [gdk-contract-matrix.md](../../research/gdk-contract-matrix.md), [gdk-api-coverage.json](../../research/gdk-api-coverage.json), [runtime_import_inventory.rs](../../../crates/loader/tests/runtime_import_inventory.rs), [runtime26100_inventory.rs](../../../crates/loader/tests/runtime26100_inventory.rs), `docs/diagnostics/import-audit/*`, `tools/performance/{CORE_OPTIMIZATIONS,REPORT}.md`
