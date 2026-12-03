# Storage, DirectStorage & Asset Pipeline Gaps

**Target Branch:** `fix/wave101-109-recovery` (`0b3db00`)  
**Audited Xenora Modules:** [dstorage_identity.rs](../../../crates/loader/src/services/dstorage_identity.rs), [dstorage.rs](../../../crates/streaming/src/dstorage.rs), [gdeflate.rs](../../../crates/streaming/src/gdeflate.rs), [metal_io.rs](../../../crates/streaming/src/metal_io.rs), [gpu_decode.rs](../../../crates/streaming/src/gpu_decode.rs), [lz4frame.rs](../../../crates/streaming/src/lz4frame.rs), [crates/package-vfs/src/lib.rs](../../../crates/package-vfs/src/lib.rs), [crates/save/src/lib.rs](../../../crates/save/src/lib.rs)  
**Microsoft GDK Headers Reviewed:** `dstorage_xs.h` (`50` reference pages + `directstorage-overview.mdx`), `XGameSave.h`, `XGameSaveFiles.h`, `XPackage.h`, `XPersistentLocalStorage.h`

---

## 1. DirectStorage (`xcrdapi.dll` / `dstorage_xs.h`) Audit

### Guest ABI Boundary ([dstorage_identity.rs](../../../crates/loader/src/services/dstorage_identity.rs))

`xcrdapi.dll!DStorageGetFactory(REFIID riid, void **ppv)` currently constructs a singleton COM object that **answers `QueryInterface` ONLY for `IID_IUnknown`** and rejects `IDStorageFactoryX`, `IDStorageFactoryX1`, and `IDStorageFactoryX2` with `E_NOINTERFACE` (`0x80004002`). Zero methods are exposed for `OpenFile`, `CreateQueue`, `CreateQueue1`, `CreateStatusArray`, `SetCpuAffinity`, `SetDebugFlags`, `SetStagingBufferSize`, or `GetStats`.

### Host Storage Queue Model ([dstorage.rs](../../../crates/streaming/src/dstorage.rs)) vs `dstorage_xs.h`

| DirectStorage Feature | Xbox Series `dstorage_xs.h` Contract (`docs.xbox.com`) | Current Xenora (`crates/streaming/src/dstorage.rs` & `dstorage_identity.rs`) | Gap & Priority |
| --- | --- | --- | --- |
| **Factory Versions** | `IDStorageFactoryX` -> `X1` (`GetStats`) -> `X2` (`CreateQueue1` + `AutoSubmitDisabled`) | Only `DStorageGetFactory(IID_IUnknown)` exists on guest ABI. | **P1 Missing** |
| **`DSTORAGE_REQUEST_OPTIONS` Bitfield** | Exact 64-bit layout: `ZlibDecompress:1`, `BcpackMode:4`, `SwizzleMode:16`, `DestinationIsPhysicalPages:1`, `SourceType:1`, `SourceIsPhysicalPages:1`, `Reserved:40` | Host enum `Compression` (`None`, `Zlib`, `Deflate`, `Lz4Block`, `Lz4Frame`); no bitfield parser, **no `BcpackMode` (`BC1..BC7`)**, **no `SwizzleMode` (`4K_4K_8K`..`4K_12K_4K_12K`)**. | **P1 Missing** |
| **Decompression Order & In-Place Rules** | Documented pipeline order: `DEFLATE` -> `BCPACK` -> `Swizzle`; optional `IntermediateSize` enables in-place scratch staging inside destination buffer. | Host supports independent single-stage zlib/deflate/lz4 CPU decode (`decode.rs`, `lz4frame.rs`) + separate `gdeflate.rs` (`metal_io.rs` / `gpu_decode.rs` NOT wired into `dstorage.rs`!). | **P1 Incomplete** |
| **Queue Priority Scheduling** | **Weighted round-robin across priority tiers with ~10x byte ratio** per tier (`Low=-1`, `Normal=0`, `High=1`, `Realtime=2`: for every 1 KB Low, ~10 KB Normal / ~100 KB High / ~1000 KB Realtime). | Strict priority + deterministic FIFO order (`dstorage.rs:10-12`) which can starve lower-priority streaming queues under load. | **P2 Incomplete** |
| **`DSTORAGE_PRIORITY_REALTIME` Restriction** | `directstorage-overview.mdx`: Real-time priority queues are allowed **for `DSTORAGE_REQUEST_SOURCE_MEMORY` ONLY** (`CreateQueue` with File+Realtime is invalid). | Not enforced as source-type validation error in guest ABI. | **P2 Incomplete** |
| **64 KiB Physical Page Arrays** | `DestinationIsPhysicalPages` / `SourceIsPhysicalPages` take `PULONG_PTR PageArray` (64 KiB PFNs from `XMemAllocatePhysicalPages`) + `UINT16 PageOffset`. | Host supports contiguous `StorageRequest` memory destinations only. | **P1 Missing** |
| **GPU Synchronization** | `IDStorageQueueX::EnqueueSignal(ID3D12Fence*, UINT64 value)` signals D3D12 GPU fence directly upon I/O + decompression completion. | Host has `StreamFence` internal signal (`signal.rs`), unconnected to `ID3D12Fence` / Metal `MTLSharedEvent`. | **P1 Missing** |
| **Staging Buffer Tuning** | `DSTORAGE_STAGING_BUFFER_SIZE`: `0`, `16 MiB`, `20 MiB`, `24 MiB`, `28 MiB`, `32 MiB`; telemetry exposes `StagingBufferStallCount` in `DSTORAGE_STATS`. | `DEFAULT_STAGING_BUFFER_SIZE = 32 MiB` constant only; no staging ring throttling or `DSTORAGE_STATS` telemetry struct. | **P2 Incomplete** |
| **Request Alignment & Cancellation** | Compressed file offset must be **16-byte aligned**; `CancelRequestsWithTag(mask, value)` cancels where `(tag & mask) == value` without failing status array. | Properly modeled in `crates/streaming/src/dstorage.rs:15-18`; missing guest COM bridge. | **P2 Verified (Host)** |

---

## 2. Package Virtualization & Save Storage (`package-vfs` & `save` vs GDK)

1. **Package Mounts (`crates/package-vfs/src/lib.rs` vs `XPackage*`):**
   - `xenora-package-vfs` safely maps up to 16 immutable Windows-style drive letters (e.g., `D:\`, `T:\`) to canonicalized host directories (`MAX_FILE_BYTES = 64 MiB`, `MAX_FILE_HANDLES = 256`, `MAX_PENDING_READ_BYTES = 128 MiB`).
   - **Critical Size Bound Gap:** `MAX_FILE_BYTES = 64 MiB` rejects large Xbox asset `.pak` / archive files (`> 64 MiB`), which modern Xbox titles routinely exceed (multi-GB content archives!).
   - **Missing Guest Layer:** None of `XPackage*` (31+ functions: `XPackageEnumeratePackages`, `XPackageMountWithUiAsync`, `XPackageGetMountPath`, `XPackageFindChunkAvailability`, `XPackageCreateInstallationMonitor`) or `MicrosoftGame.config` drive/chunk metadata is bound to `xgameruntime.dll`.
2. **Game Saves (`crates/save/src/lib.rs` vs `XGameSave*` / `XGameSaveFiles*`):**
   - `xenora-save` already faithfully mirrors Xbox's documented container/blob bounds (`MAX_CONTAINER_NAME_BYTES = 256`, `MAX_BLOB_NAME_BYTES = 256`, `MAX_BLOB_BYTES = 16 MiB`, `MAX_UPDATE_BYTES = 16 MiB`, `DEFAULT_QUOTA_BYTES = 256 MiB`) using atomic `.xnsv` snapshot replacement!
   - **Gap:** Zero guest ABI (`XGameSave*` 27+ functions) exposes `xenora-save` via `xgameruntime.dll` + `XAsyncBlock`; additionally `XGameSaveFilesGetFolderWithUiAsync` (`XGameSaveFiles.h` PC path model) and `XPersistentLocalStorage*` (per-title non-user local cache path & quota query) are missing.

---

## 3. Native Apple Silicon DirectStorage Mapping Opportunity

On Apple Silicon (`aarch64-apple-darwin` + Apple M-series GPU/SSD):
- **Fast I/O (`crates/streaming/src/metal_io.rs` -> `MTLIOCommandQueue`):** Metal 3's `MTLIOCommandQueue` + `MTLIOFileHandle` provides asynchronous DMA-style file-to-`MTLBuffer`/`MTLTexture` loading that directly parallels DirectStorage's hardware queue model.
- **Unified Memory & Compute Decompression:** Instead of bouncing compressed chunks through CPU staging buffers -> upload heap -> GPU, DirectStorage memory/file requests targeting GPU heaps can read into `UmaSharedBuffer` (`StorageModeShared`, 16 KiB aligned) or `MTLIOCommandQueue` scratch, run Metal compute kernels (`gpu_decode.rs` for GDeflate/LZ4/Zlib/BCPack), and signal `MTLSharedEvent` directly for `IDStorageQueueX::EnqueueSignal` with **zero duplicate copies**.
- Note that `dstorage_xs.h`'s proprietary **Xbox BCPack / console Swizzle (`DSTORAGE_SWIZZLE_MODE_4K_*`)** exact bit encodings require public hardware-layout documentation or sample fixtures before hardware-accurate swizzle decoding; standard BC1–BC7 + linear Metal texture upload works immediately without NDA dependencies.
