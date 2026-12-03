# Performance Opportunities: Xbox Requirements vs Apple Silicon Native Optimizations

**Target Branch:** `fix/wave101-109-recovery` (`0b3db00`)  
**Audited Baselines:** [CORE_OPTIMIZATIONS.md](../../../tools/performance/CORE_OPTIMIZATIONS.md), [REPORT.md](../../../tools/performance/REPORT.md), [crates/loader/src/scheduler.rs](../../../crates/loader/src/scheduler.rs), [crates/loader/src/dbt.rs](../../../crates/loader/src/dbt.rs), [crates/loader/src/dbt_cache.rs](../../../crates/loader/src/dbt_cache.rs), [crates/loader/src/imports.rs](../../../crates/loader/src/imports.rs), [crates/loader/src/memory.rs](../../../crates/loader/src/memory.rs), `crates/metal/src/{uma,resources,archive,timeline,presentation}.rs`, `crates/streaming/src/{metal_io,gpu_decode}.rs`

> [!IMPORTANT]
> **Evidence Separation Rule:** Section 1 states architectural and latency contracts explicitly required by Microsoft's public Xbox documentation. Section 2 proposes Xenora-specific optimizations grounded in observed Apple M4/M5 profiling and codebase inspections on `fix/wave101-109-recovery`.

---

## 1. Documented Xbox Performance Requirements (`docs.xbox.com`)

| Xbox Requirement | Source Document (`docs.xbox.com`) | Architectural Implication for Xenora |
| --- | --- | --- |
| **Wait-/Lock-Free Queue Submission** | `xtaskqueuesubmitcallback.mdx` | `XTaskQueueSubmitCallback`, `SubmitDelayedCallback`, and `XTaskQueueDispatch(..., 0)` must be non-blocking/lock-free so audio/render threads do not hit priority inversions. |
| **Time-Sensitive Thread Guarantees** | `xthreadsettimesensitive.mdx`, `async-whitepaper.mdx` | Threads marked time-sensitive expect zero filesystem/blocking calls and strict scheduler priority over background jobs (maps directly to macOS `PTHREAD_QOS_CLASS_USER_INTERACTIVE`). |
| **Cross-Core Cache Coherency Cost** | `Cross-Core-Memory-Costs.mdx` | Writing shared cache lines across Xbox Jaguar/Hercules clusters causes steep MOESI L1/L2 snoop stalls. On Apple Silicon (shared SLC / fast M-series clusters), preserving per-thread isolation avoids unnecessary `Arc<Mutex<...>>` contention on host state! |
| **Heterogeneous P-Core / E-Core Awareness** | `hybrid-cpu-performance.mdx` | Recommends keeping main game loop, audio, and render submission off Efficiency cores when competing with background decompression/shader threads. Maps directly to Apple M4/M5 (e.g. `4P + 6E`) via `pthread_qos_class_self_np` rather than CPU-set affinity masks. |
| **DirectStorage 10x Weighted Scheduling & Async Compression** | `directstorage-overview.mdx` | Enforces 10x bandwidth ratios across Low/Normal/High/Realtime tiers and pipelines I/O + DEFLATE + BCPack without CPU roundtrips. |
| **Pre-Compiled Pipeline Delivery** | `advanced-shader-delivery.mdx` | Eliminates frame-time PSO compilation hitches via offline SODB precompilation + cache hits before draws. |

---

## 2. Proposed Xenora-Specific Apple Silicon Optimizations

### A. ARM64 Dynamic Binary Translation (DBT) & Memory Fast Paths

1. **Inline Fast-Hash / 2-Way `(rip -> block_ptr)` Block Cache (`dbt.rs`):**
   - *Baseline evidence (`CORE_OPTIMIZATIONS.md` / `REPORT.md` on `63e5e26d`):* `DbtEngine::select_block` was the `#1` hotspot (`83` `/usr/bin/sample` samples on `service_dispatch`), dominated by `RandomState` + `Sip13Rounds` (`40` samples) inside `HashMap<u64, _>`. Linked warm DBT hits **1,256.69 MIPS** (`branch-loop`), while unlinked DBT drops to **96.10–98.79 MIPS** (**12.7x–13.1x penalty**).
   - *Proposed optimization:* Use a small inline 2-way direct-mapped L1 block lookup table indexed by `(rip >> 2) & MASK` before falling back to `BTreeMap`/`HashMap`.
2. **Selective `advance_epoch()` Exemption for Read-Only Win32/GDK Services (`dbt.rs` + `imports.rs`):**
   - *Code evidence:* `ImportRegistry::dispatch` calls `self.advance_epoch()` unconditionally on every service invocation, flushing direct native branch links in the JIT code cache (`12.7x` throughput loss across calls!).
   - *Proposed optimization:* Tag side-effect-free/code-immutable services (`GetLastError`, `TlsGetValue`, `GetCurrentThreadId`, `QueryPerformanceCounter`, `XSystemGetDeviceType`, `XNetworkingGetConnectivityHint`, `XThreadIsTimeSensitive`, `XGameStreamingIsStreaming`) as `epoch_safe = true` so calling them never invalidates JIT block links.
3. **`GuestMemory` Scalar Fast Path & Stack-Allocated `resolve` (`memory.rs` + `dbt.rs`):**
   - *Baseline evidence:* In `loop_1200m.exe`, `GuestMemory::write_bytes` (`318` samples), `dbt::write_u64_helper` (`125` samples), and `_platform_memmove` (`76` samples) consumed **>50%** of non-idle main-thread samples because `GuestMemory::resolve()` allocates a fresh `Vec<(usize, usize, usize)>` per call and routes 4/8-byte scalar writes through `memcpy`.
   - *Proposed optimization:* Provide stack `[Piece; 2]` resolution and direct unaligned/aligned little-endian pointer loads/stores inside verified `contiguous_region` bounds for `u32`/`u64` JIT helpers.
4. **Relocatable Loop-Block Persistence & `stat`-Free Misses in `dbt_cache.rs`:**
   - *Baseline evidence:* `dbt_cache` caused a **2.01x** cold slowdown in V8 acceptance (`202.1 us` vs `100.5 us` cold DBT, `hits=0`) due to non-portable link-stub rejection (`#1779`), double `path.exists()` `stat` calls, and two `sync_all()` flushes per block.
   - *Proposed optimization:* Coalesce existence checks into a single `File::open` (`NotFound` -> miss), batch `sync_all()` per session shutdown, and emit PC-relative / dispatch-table-indirect exit stubs so hot looping blocks become cache-portable across runs.

### B. Runtime Dispatch & Cooperative Scheduler

5. **Split Immutable-CPU Service Handlers to Skip 232-Byte `Nonvolatile::of(cpu)` Snapshot (`imports.rs`):**
   - *Baseline evidence:* `empty loop` runs at **1.6–1.8 ns/iter**, whereas `GetCurrentThreadId` / `GetLastError` cost **118.0–129.4 ns/call** (`V8 service/added-per-service-call = 120.08 ns`). `ImportRegistry::dispatch` copies and `memcmp`-checks 232 bytes (`9 GPRs + 10 XMMs`) before and after every service call even when handlers take immutable `&Win64Args` + `&GuestMemory`.
   - *Proposed optimization:* Register stateless/read-only-CPU service handlers on a separate fast-path trait/closure skipping `Nonvolatile::of(cpu)` snapshot & `memcmp`, cutting service dispatch latency sharply for tight `QueryPerformanceCounter` / `XInputGetState` / D3D12 command recording loops.
6. **Adaptive Single-Thread Quantum Above `DEFAULT_QUANTUM = 1024` (`scheduler.rs`):**
   - *Evolution observed:* Note that `fix/wave101-109-recovery` (`crates/loader/src/scheduler.rs:23`) already raised `DEFAULT_QUANTUM` from **`64`** (measured in `CORE_OPTIMIZATIONS.md` at `63e5e26d`, where scheduler overhead capped `xenora run` at `474–497 MIPS`) to **`1024`**.
   - *Remaining optimization:* When `threads.runnable_count() == 1`, `audio_deadline == None`, and `gdk_queues` has no pending timers, allow adaptive `8192–65536` slices to recover full **~1,250 MIPS** linked-DBT throughput on CPU-heavy game frames.
7. **Reservation-First PE Mapping (`pe.rs`) & Static Probe Streaming (`probe.rs`):**
   - Avoid `let before = memory.clone()` deep-copying all `MappedRegion` byte buffers on every DLL load in `ParsedPe::map_transactional`.
   - Query static service metadata instead of constructing a live closure `ImportRegistry` + `ServicesState` on `xenora probe` (`72.51 ms / 45.06 MiB RSS` at 32 MiB PE size).

### C. Native Apple Silicon Metal & UMA Architecture

8. **Zero-Copy Apple Silicon UMA Expansion (`crates/metal/src/uma.rs`):**
   - `UmaSharedBuffer` (`newBufferWithBytesNoCopy` at `APPLE_VM_PAGE_SIZE = 16 KiB` alignment, `StorageModeShared`) is currently capped at `MAX_UMA_BUFFER_BYTES = 64 MiB`.
   - *Opportunity:* Back Xbox `XMem` physical/CPU-coherent pools and D3D12 Upload/Readback heaps directly on `UmaSharedBuffer` page arenas, allowing both translated x86-64 guest instructions and Apple GPU shaders to share textures, dynamic vertex/constant buffers, and DirectStorage targets with **zero host-to-device DMA copies**!
9. **Graphics + Mesh `MTLBinaryArchive` Caching (`crates/metal/src/archive.rs`):**
   - `PipelineBinaryArchive` currently warms only compute pipelines; extending it to render and mesh PSOs + keying by `DXIL/Shader` hash implements Apple Silicon native parity with Xbox Advanced Shader Delivery (`SODB`).
10. **Bindless Metal 3 Argument Buffers (`ID3D12DescriptorHeap`):**
    - Avoid rebuilding `MTLRenderCommandEncoder` resource bindings on every draw by mapping `CBV_SRV_UAV` descriptor heaps cleanly to resident `MTLBuffer`-backed Argument Buffers + queue-level `MTLResidencySet` (`resources.rs`), keeping `ExecuteCommandLists` CPU encoding overhead near zero.
11. **`MTLIOCommandQueue` Direct-to-GPU Asset Decompression (`crates/streaming/src/metal_io.rs`):**
    - Wire `IDStorageQueueX` file requests onto Metal `MTLIOCommandQueue` reading directly into `StorageModePrivate`/`Shared` buffers, followed by GPU compute decompression (`GDeflate` / `LZ4` / `BCPack`) and `MTLSharedEvent` timeline signaling (`timeline.rs`).
12. **Native Hardware BC1–BC7 + EDR HDR Presentation (`presentation.rs`):**
    - Bind native Apple Silicon hardware BCn compressed textures (`MTLPixelFormat::BC1..BC7`) without CPU expansion, and use `CAMetalLayer` (`RGBA16Float`, `wantsExtendedDynamicRangeContent = YES`) for `XDisplayTryEnableHdrMode` without tonemap/readback stalls.
