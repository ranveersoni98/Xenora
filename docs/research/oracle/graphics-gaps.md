# Graphics, GPU & Metal Architecture Gaps

**Target Branch:** `fix/wave101-109-recovery` (`0b3db00`)  
**Audited Xenora Modules:** [d3d12_xs_fixture.rs](../../../crates/loader/src/services/d3d12_xs_fixture.rs), [d3d_root_blob.rs](../../../crates/loader/src/services/d3d_root_blob.rs), [graphics.rs](../../../crates/loader/src/graphics.rs), [services/graphics.rs](../../../crates/loader/src/services/graphics.rs), [xg_linear_computer.rs](../../../crates/loader/src/services/xg_linear_computer.rs), [bvh_fixture_bridge.rs](../../../crates/loader/src/services/bvh_fixture_bridge.rs), [ffx_loader_public.rs](../../../crates/loader/src/services/ffx_loader_public.rs), `crates/metal/src/*`, `crates/shader/src/*`

---

## 1. Public `docs.xbox.com` Coverage vs Xbox NDA Boundary

Microsoft's `docs.xbox.com` cleanly separates **public Direct3D 12 standards** from **NDA-protected console hardware extensions**:

- **Publicly Documented on `docs.xbox.com` (Cached & Audited):**
  - **520** standard Direct3D 12 reference pages (`/reference/graphics/d3d12`): **43** COM interfaces (`ID3D12Device` through `ID3D12Device10`, `ID3D12GraphicsCommandList` through `ID3D12GraphicsCommandList7`, `ID3D12CommandQueue`, `ID3D12DescriptorHeap`, `ID3D12Resource`, `ID3D12Heap`, `ID3D12PipelineState`, `ID3D12PipelineLibrary`, `ID3D12Fence1`, `ID3D12StateObjectProperties`, etc.), **6** free functions (`D3D12CreateDevice`, `D3D12Serialize*RootSignature`, `D3D12Create*RootSignatureDeserializer`, `D3D12GetDebugInterface`, `D3D12EnableExperimentalFeatures`), **196** structs, **101** enums.
  - **8** public `d3d12_xs` items: `D3D12_MESH_SHADER_TIER_XS`, `D3D12_WAVE_MMA_TIER_XS`, `D3D12_STANDARD_MULTISAMPLE_QUALITY_LEVELS`, `D3D_FEATURE_LEVEL`, `D3D_NAME`, `D3D_SHADER_INPUT_TYPE`, `D3D10CreateBlob`, and `DXGI_ADAPTER_DESC2`.
  - Feature overviews: Mesh Shaders (`ms-overview.mdx`, meshlet culling), Sampler Feedback (`why-sf.mdx`), Advanced Shader Delivery (`advanced-shader-delivery.mdx`, SODB format), DirectX Specs links, and FidelityFX FSR public queries.
- **Explicitly NDA-Protected (`/nda/nda-topic-directory.mdx` — NOT fabricated):**
  - **98** `reference/graphics/d3d12_x` pages (`D3D12XboxCreateDevice` parameter layouts, `PresentX`, `ScheduleFrameEventX`, hardware barrier flush helpers, Xbox vtable extensions) + **22** `reference/graphics/d3d12` Xbox overrides (`ID3D12VirtualizationGuestDevice`, etc.).
  - `d3d12x-differences-from-pc`, `d3d12x-xmemalloc-objecttypes`, `xg-memory-overview`, `scarlett-tex-layouts`, `graphics-memory-overview`, `graphics-pso-overview`, `suspend-and-resume`, **6** `shadercompiler` (Xbox `dxc` ACO precompilation) docs, and **81** Xbox `PIX` pages.

---

## 2. Current Xenora Guest Graphics Gap Analysis

| DLL / Component | Guest Exports in Xenora | Documented Contract & Missing Surface | Classification | Priority |
| --- | --- | --- | --- | --- |
| `d3d12_xs.dll` | `D3D12XboxCreateDevice` (`XVD1` fixture tag, `IUnknown` only), `D3D12ConfigureVirtualMemoryX` (`XVM1` tag / wave48 tuple), `D3D12SerializeVersionedRootSignature` alias | Refuses real `D3D12XBOX_CREATE_DEVICE_PARAMETERS`, refuses `IID_ID3D12Device`..`Device10`, exposes **0** device/queue/list methods. Xbox extensions (`PresentX`, `ScheduleFrameEventX`) are NDA. | Fixture-only / Undocumented | P0 |
| `d3d12.dll` | `D3D12SerializeRootSignature`, `D3D12SerializeVersionedRootSignature` ([d3d_root_blob.rs](../../../crates/loader/src/services/d3d_root_blob.rs)) | Missing `D3D12CreateDevice`, `D3D12CreateVersionedRootSignatureDeserializer`, `D3D12CreateRootSignatureDeserializer`, and all **43** `ID3D12*` COM vtables (`crate::graphics` is exposed only on private `xenora_graphics.dll`). | Implemented but incomplete | P1 |
| `dxgi.dll` | `CreateDXGIFactory2` ([phoenix_provider_services.rs](../../../crates/loader/src/services/phoenix_provider_services.rs#L128)) | Returns `DXGI_ERROR_UNSUPPORTED` (`0x887A0004`) unless test host pre-injects a guest factory object. Missing `IDXGIFactory4/6`, `IDXGIAdapter1..4` (`DXGI_ADAPTER_DESC2`), and `IDXGISwapChain3`. | Fixture-only | P1 |
| `crates/shader` | Translates synthetic RDNA2 compute/graphics micro-kernels (`<= 1024 B`, `MAX_CODE_BYTES`) -> MSL | **Zero DXIL (LLVM bitcode DXContainer) or DXBC bytecode translator**, and zero Xbox precompiled ACO pipeline loader (`HlslCompile` / ASD SODB). | Missing (Critical Bottleneck) | P0 |
| `xg_xs.dll` | `XGCreateTextureComputer`, `XGSuggestSwizzleMode` ([xg_linear_computer.rs](../../../crates/loader/src/services/xg_linear_computer.rs)) | Supports single-mip, single-layer 1D linear pitch math only (`width <= 16384`, 256B row alignment); rejects 2D/3D/mips/arrays/tile modes. Actual Scarlett swizzle layouts are NDA. | Fixture-only | P2 |
| `XboxBvhBuilder.dll` | 7 mangled C++ exports ([bvh_fixture_bridge.rs](../../../crates/loader/src/services/bvh_fixture_bridge.rs)) | Requires `device == 0`, runs CPU `bvh_reference::Builder`, ignores GPU command lists and `MTLAccelerationStructure`. | Fixture-only | P2 |
| `amd_fidelityfx_loader_xbox.dll` | `ffxQuery`, `ffxCreateContext`, `ffxDestroyContext`, `ffxDispatch` ([ffx_loader_public.rs](../../../crates/loader/src/services/ffx_loader_public.rs)) | Answers scalar FSR ratio/resolution/phase/jitter queries; refuses context creation/dispatch (`NO_PROVIDER`), leaving MetalFX/compute FSR unwired. | Implemented but incomplete | P2 |

---

## 3. Concrete D3D12 / Xbox Contract -> Apple Metal Mapping

Xenora's `crates/metal` already provides strong Apple Silicon primitives that cover most D3D12 architecture concepts natively once wired through guest COM vtables:

| D3D12 / Xbox Subsystem | Public Contract Semantics | Existing Xenora Metal Primitive (`crates/metal`) | Required Evolution for Compatibility & Native Performance |
| --- | --- | --- | --- |
| **GPU Virtual Memory & Heaps** | `ID3D12Heap`, `CreatePlacedResource`, `GetGPUVirtualAddress()`, 64 KiB physical pages / sparse `UpdateTileMappings` | `HeapArena` (`MTLHeapType::Placement`) + `GuestGpuAddress` tracking ([resources.rs](../../../crates/metal/src/resources.rs)); capped at `64 MiB` / `1024` allocations; refuses `Sparse` | Raise heap cap beyond 64 MiB; back `UpdateTileMappings` / `HeapKind::Sparse` with Metal Sparse/Placement heaps + `MTLBuffer.gpuAddress`; unify UMA 16 KiB host zero-copy (`UmaSharedBuffer`). |
| **Residency** | `MakeResident`, `Evict` | `MTLResidencySet` integrated into `HeapArena` ([resources.rs](../../../crates/metal/src/resources.rs#L3-L9)) | Bind per-command-queue `MTLResidencySet` automatically on `ExecuteCommandLists` and `DirectStorage` heap transfers rather than making each resource individually resident per encoder. |
| **Command Queues & Lists** | `Direct`, `Compute`, `Copy`, `Bundle` queues/lists (`ID3D12CommandQueue`, `ID3D12GraphicsCommandList*`) | `MetalTimelineQueue` (`Compute`, `Render`, `Copy`) + bounded single-pass `graphics_pass.rs` (`MAX_GRAPHICS_PASS_DRAWS = 16`, `<= 1920x1080`) | Remove 16-draw / 1080p caps on native path; record D3D12 command lists into deferred IR command buffers compiled into optimal `MTLRenderCommandEncoder` / `MTLComputeCommandEncoder` / `MTLBlitCommandEncoder` passes on `ExecuteCommandLists`; implement `Bundle` replay. |
| **Descriptor Heaps & Root Signatures** | `CBV_SRV_UAV` & `Sampler` shader-visible heaps, `RootSignature` 1.0/1.1/1.2 (`root_signature_codec.rs`) | `root_signature_codec.rs` + `d3d_root_blob.rs` encode/parse `RTS0`; `xenora_graphics.dll` tracks opaque descriptor handles | Map Root Constants/CBVs to Metal `setVertexBytes`/`setVertexBuffer`, and large Descriptor Tables / `CBV_SRV_UAV` heaps to **Metal Argument Buffers (`MTLArgumentEncoder`)** or Metal 3 **GPU Resource IDs** for bindless parity without per-draw slot rebands. |
| **Resource Barriers & Enhanced Barriers** | Legacy `D3D12_RESOURCE_BARRIER` + D3D12 `GraphicsCommandList7::Barrier` (sync/access/layout scopes) | Synchronized coarse per-pass tracking in `frame.rs` | Implement barrier coalescing across recorded command lists: intra-pass hazards map to `MTLRenderCommandEncoder::memoryBarrier` / `MTLFence`; cross-queue hazards map to `MTLSharedEvent`. |
| **Pipeline State Objects (PSOs) & Caching** | `ID3D12PipelineState`, `ID3D12PipelineLibrary`, Advanced Shader Delivery (`SODB`) | `PipelineBinaryArchive` (`MTLBinaryArchive`) in [archive.rs](../../../crates/metal/src/archive.rs) (compute-only currently) | Extend `PipelineBinaryArchive` to **Render & Mesh PSOs**; map `ID3D12PipelineLibrary` directly onto serialized `MTLBinaryArchive` backed by SHA-256 + `MTL_SHADER_VALIDATION` keyed caches. |
| **Shaders (`DXIL` vs `RDNA2`)** | PC/portable GDK titles ship **DXIL** (LLVM 3.7 bitcode inside `DXBC` container); Console-only GDK ACO binaries contain proprietary GCN/RDNA2 ISA (`HlslCompile`) | `crates/decoder` + `crates/shader` compile a synthetic `<= 1024 B` RDNA2 subset to MSL; **zero DXIL decoder exists** | **P0/P1 Strategic Pivot:** Add a clean-room **DXIL bitcode -> SSA IR -> MSL** backend in `crates/shader` (handling SM 6.x wave intrinsics `WaveActive*` -> Metal `simd_*` functions!) while keeping RDNA2 decoding for verifiable compute/shader fixtures. |
| **Texture Layouts & Compression** | `BC1..BC7`, `R16G16B16A16_FLOAT`, `D32_FLOAT`, swizzle layouts, 2D arrays/3D/mips | `Rgba8TextureDesc` (`RGBA8Unorm`) + `Depth32Float` in `texture_pipeline.rs` + `render.rs`; CPU detile in `texture_detile.rs` | Unlock native Metal hardware BC1–BC7 (`MTLPixelFormat::BC*`), `R11G11B10Float`, `RGB10A2Unorm`, cube/3D/array textures directly on Apple Silicon GPUs (zero CPU decompression needed for standard BCn!). |
| **Mesh Shaders & VRS** | `D3D12_MESH_SHADER_TIER_1` (`AS` + `MS` -> `PS`), `RSSetShadingRate` (`VRS` Tier 1/2) | Missing from guest & Metal layer | Map D3D12 Amplification/Mesh Shaders -> Metal 3 **Object & Mesh shaders** (`MTLMeshRenderPipelineDescriptor`); map VRS -> `MTLRasterizationRateMap`. |
| **Raytracing (DXR)** | `ID3D12Device5` + `ID3D12GraphicsCommandList4` (`BuildRaytracingAccelerationStructure`, `DispatchRays`) | CPU `bvh_reference::Builder` (detached from Metal) | Map `BuildRaytracingAccelerationStructure` -> `MTLAccelerationStructureCommandEncoder::buildAccelerationStructure` (`MTLPrimitiveAccelerationStructureDescriptor` / Instance TLAS) and `DispatchRays` / `RayQuery` -> Metal intersection functions. |
| **GPU Synchronization & Presentation** | `ID3D12Fence` (`GetCompletedValue`, `Signal`, `SetEventOnCompletion`) + `IDXGISwapChain3` / Xbox `PresentX` | `MetalTimelineScheduler` (`MTLSharedEvent` across queues, [timeline.rs](../../../crates/metal/src/timeline.rs)) + `MetalPresenter` (`CAMetalLayer`, 3 BGRA8 drawables, [presentation.rs](../../../crates/metal/src/presentation.rs)) | Wire `ID3D12Fence` directly to `MTLSharedEvent` + Win32 `HANDLE` wakeup (`WaitForSingleObject`); extend `CAMetalLayer` with `RGBA16Float` Extended Dynamic Range (EDR) / `PQ` HDR mode matching `XDisplayTryEnableHdrMode`. |

---

## 4. Critical Architectural Insight: DXIL vs RDNA2 Binary Translation

A crucial reality surfaced by Operation Oracle:
- Commercial PC-hybrid / GDK titles carry **portable DXIL (`SM 6.0–6.8`)** inside `DXBC` shader blobs, which can be legally, cleanly parsed via public LLVM 3.7 bitcode and Microsoft DirectX-Specs documentation without any NDA dependencies.
- Xbox Series X|S **precompiled ACO PSOs (`D3D12XboxCreateDevice` / `HlslCompile`)** are explicitly flagged by Microsoft's own public `HlslCompile` README as **GDK-version-dependent proprietary pipeline state** and detailed in **6 NDA `shadercompiler` docs**.
- Therefore, Xenora should invest first in a **full DXIL-to-MSL compiler pipeline** alongside COM `ID3D12Device` / `ID3D12GraphicsCommandList`, while extending `crates/shader`'s RDNA2-to-MSL work cleanly for standalone GPU compute verification and public RDNA2 ISA research.
