# Phoenix V78: Apple platform performance research

Checked 2026-12-10. This is a research input, not a performance result or proof of guest compatibility. Xenora's existing Metal and ARM64 code must be measured on original fixtures before an optimization is adopted. Apple documentation is the primary source for host behavior; public Microsoft/AMD/LLVM contracts remain necessary for guest semantics. No proprietary executable or asset was inspected.

## Evidence and host inventory

Evidence classes used here: **H** = direct query of this host or installed SDK; **D** = Apple public documentation; **C** = code inspection at baseline `8d2d24147ca627fe46639c65f61e6019239b0bc6`; **P** = proposed experiment, unmeasured. An H capability is not a passed Xenora graphics test. This report does not certify any implementation written by its author.

| Property | Observed value | Evidence |
| --- | --- | --- |
| Host | MacBook Air `Mac17,3`, Apple M5, 10 CPU cores (4 performance, 6 efficiency), 8 GPU cores | H: `system_profiler SPHardwareDataType SPDisplaysDataType` |
| Installed RAM | **16 GiB** (`sysctl hw.memsize` = 17,179,869,184 bytes) | H; this contradicts the prompt's 24 GB assumption |
| OS/SDK | macOS 27.3 build 26C60; Xcode 27.2 build 27B52; macOS SDK 27.2; process architecture `arm64` | H: `sw_vers`, `xcodebuild -version`, `xcrun --show-sdk-version`, `uname -m` |
| Metal device | `Apple M5`; unified memory `true`; recommended maximum working set 12,713,115,648 bytes; max buffer length 9,534,832,640 bytes | H: native Swift `MTLCreateSystemDefaultDevice()` query |
| GPU families | `supportsFamily` true for Apple1–Apple10, false for Apple11; deprecated Mac2 alias true | H: runtime query. Query the needed family/feature on each host; do not infer it from product name |
| Argument buffers, texture read/write | `argumentBuffersSupport.rawValue` = 1; `readWriteTextureSupport.rawValue` = 2 | H: raw values. Decode against installed SDK enum before relying on a tier; no tier claim is made here |
| SDK interpretation of those raw values | `MTLArgumentBuffersTier2 = 1`; `MTLReadWriteTextureTier2 = 2` | H: installed `Metal.framework/Headers/MTLDevice.h` lines 292 and 302. These are reported capabilities, not tested Xenora paths |
| VM page size | 16,384 bytes | H: both `getconf PAGESIZE` and `sysctl hw.pagesize`; use runtime page size for JIT/mapping alignment on other hosts |
| Ray tracing | `supportsRaytracing` = true | H: detection only; no Xenora ray tracing execution claim |
| Counter sets, sample positions, sparse resource support, format/sample combinations | Not queried | Unknown; gate each feature through runtime API and a native probe |

The Swift query issued SDK deprecation warnings for `isLowPower` and the `mac2` alias; those values are excluded from capability decisions. The current source contains guarded device queries in `crates/cli/src/doctor_devices.rs`; the report's direct query is separate. The host's reported Metal 4 support is a system report, not evidence that Xenora uses Metal 4 APIs.

## Source index

All links were checked on 2026-12-10. Apple pages are living documentation, so the installed SDK headers and runtime selector availability govern any implementation. The feature table may advance after this date.

| ID | Official source and relevant scope |
| --- | --- |
| A01 | [Apple GPU and Metal feature set tables](https://developer.apple.com/metal/Metal-Feature-Set-Tables.pdf): per-family features, formats, limits and availability |
| A02 | [Detecting GPU features](https://developer.apple.com/documentation/metal/detecting-gpu-features-and-metal-software-versions): runtime feature selection |
| A03 | [Porting JIT compilers to Apple silicon](https://developer.apple.com/documentation/apple-silicon/porting-just-in-time-compilers-to-apple-silicon): executable-memory and write-protection rules |
| A04 | [Analyzing Metal performance](https://developer.apple.com/documentation/xcode/analyzing-the-performance-of-your-metal-app): Game Performance, Metal System Trace and frame analysis |
| A05 | [Xcode command-line tools](https://developer.apple.com/documentation/xcode/xcode-command-line-tool-reference): `xctrace` record/export; [Xcode 27 notes](https://developer.apple.com/documentation/xcode-release-notes/xcode-27-release-notes) add recording options |
| A06 | [Metal binary archives](https://developer.apple.com/documentation/metal/metal-binary-archives): pipeline archive workflow and serialization |
| A07 | [Resource synchronization](https://developer.apple.com/documentation/metal/resource-synchronization): hazards, queue and pass scopes; distinguishes Metal 3 from Metal 4 |
| A08 | [Resource storage modes](https://developer.apple.com/documentation/metal/choosing-a-resource-storage-mode-for-apple-gpus): shared/private/memoryless usage |
| A09 | [Render pass setup](https://developer.apple.com/documentation/metal/customizing-render-pass-setup) and [tile-based rendering](https://developer.apple.com/documentation/metal/tailor-your-apps-for-apple-gpus-and-tile-based-deferred-rendering): load/store and bandwidth |
| A10 | [Argument buffers](https://developer.apple.com/documentation/metal/managing-groups-of-resources-with-argument-buffers) and [residency](https://developer.apple.com/documentation/metal/tracking-the-resource-residency-of-argument-buffers): binding and lifetime |
| A11 | [GPU counter sampling](https://developer.apple.com/documentation/metal/sampling-gpu-data-into-counter-sample-buffers) and [bandwidth measurement](https://developer.apple.com/documentation/xcode/measuring-the-gpus-use-of-memory-bandwidth): query supported counter boundaries before capture |
| A12 | [CPU/GPU synchronization](https://developer.apple.com/documentation/metal/synchronizing-cpu-and-gpu-work): ownership of shared data across frames |
| A13 | [Command buffer guidance](https://developer.apple.com/library/archive/documentation/3DDrawing/Conceptual/MTLBestPracticesGuide/CommandBuffers.html): submission frequency versus stalls; archived guidance, benchmark on current host |
| A14 | [Metal Shading Language specification](https://developer.apple.com/metal/Metal-Shading-Language-Specification.pdf): SIMD-group, argument and memory semantics |
| A15 | [Reducing Metal memory footprint](https://developer.apple.com/documentation/metal/reducing-the-memory-footprint-of-metal-apps): temporary resources and memory pressure |
| A16 | [Improving CPU performance with argument buffers](https://developer.apple.com/documentation/metal/improving-cpu-performance-by-using-argument-buffers): binding overhead and tier limits |
| A17 | [Writing ARM64 code for Apple platforms](https://developer.apple.com/documentation/xcode/writing-arm64-code-for-apple-platforms): Apple ABI differences from generic AArch64; installed `pthread/pthread.h` and `sys/mman.h` define JIT interfaces |
| A18 | [Armv8-A memory model](https://developer.arm.com/-/media/Arm%20Developer%20Community/PDF/Learn%20the%20Architecture/Armv8-A%20memory%20model%20guide.pdf?revision=58b1dd0a-3800-4218-b21a-f95a0332034c) and [LLVM atomic ordering](https://releases.llvm.org/23.1.0/docs/Atomics.html): cross-platform memory-order semantics for DBT, to be checked against guest rules |
| A19 | [Apple simd library](https://developer.apple.com/documentation/accelerate/simd-library) and [Accelerate](https://developer.apple.com/documentation/accelerate): host vector primitives; use only where guest lane and floating-point semantics match |
| A20 | [Scheduling CPU work efficiently](https://developer.apple.com/documentation/xcode/scheduling-cpu-work-efficiently) and [dispatch global queues](https://developer.apple.com/documentation/dispatch/dispatch_get_global_queue): quality-of-service choices, not core pinning |
| A21 | [File-system performance and stability](https://developer.apple.com/documentation/foundation/improving-performance-and-stability-when-accessing-the-file-system) and [Metal resource loading](https://developer.apple.com/documentation/metal/resource-loading): asynchronous I/O and Metal I/O applicability |
| A22 | [Real-time audio render handler guidance](https://developer.apple.com/documentation/realitykit/audio/generatorrenderhandler) and [AudioDriverKit callback guidance](https://developer.apple.com/documentation/audiodriverkit/creating-an-audio-device-driver): avoid locks, allocations and indeterminate callback work; relevant principle for CoreAudio integration, not proof about Xenora's callback |

## Architecture observations and ranked experiments

The following rows are proposals. An observed code path is cited with **C**; a performance hypothesis is **P** until a baseline demonstrates it. Each experiment must preserve pixel/output hashes and negative-case rejection. Use original guest fixtures and native Metal tests, never the maintainer's executable.

| ID / priority | Source; applicability and current module | Expected bottleneck and testable change | Correctness prerequisite; metric; experiment; risk and fallback |
| --- | --- | --- | --- |
| AP01 P0 | A03, A17–A19; `crates/loader/src/dbt.rs`, `dbt_cache.rs` | Audit JIT page transitions, 16 KiB host-page alignment, instruction cache coherence, ABI-preserved registers, NEON lowering and translated-block invalidation before dispatch optimization. | Match interpreter on self-modifying code, faults, flags, SIMD and guest memory ordering; measure translated blocks/s and dispatch ns/block with warm and cold cache. A faster path that changes fault timing is rejected. Keep current guarded path. |
| AP02 P1 | A04–A05; CLI/benchmark tooling | Record CPU Time Profiler, System Trace, Allocations and Metal System Trace on repeatable original fixtures. `xcrun xctrace list templates` and `xcrun xctrace record ...` are available mechanisms; template names/options must be discovered locally. | Retain trace files under ignored `artifacts/`; correlate signposts with guest frame/PSO/resource identities without sensitive data. Compare median and p95/p99 of repeated samples. Instruments changes timing and may not expose every GPU counter; use uninstrumented timing for final claims. |
| AP03 P1 | A06; `crates/metal/src/archive.rs`, `graphics_pass.rs`, `frame.rs` | Existing archive and synchronous pipeline calls suggest cold compile latency may dominate first use; profile cache hit/miss and creation time, then assess bounded archive reuse or asynchronous precompile. | Key by full shader, function constants, attachments, sample count, blend/depth, GPU/OS/compiler identity; reject stale entries. Metric: cold/warm PSO latency distribution and byte budget. Never publish a pipeline before successful native compilation; current synchronous path is fallback. |
| AP04 P1 | A07, A12–A13; `crates/metal/src/graphics_pass.rs`, `presentation.rs`, `resources.rs` | Profile command buffer count, waits and encoder transitions; batch only independent work across known resource hazards. | Verify read-after-write/write-after-write, heap alias and in-flight lifetime with actual readbacks; metric: CPU encode time, GPU frame time, wait time, buffers/frame. A03/Metal 3 hazard rules differ from Metal 4; preserve current barriers and synchronous path until equivalent output passes. |
| AP05 P1 | A08–A09, A15; `crates/metal/src/resources.rs`, `graphics_pass.rs`, `presentation.rs` | Shared/private choice and render pass load/store may cause avoidable copies or external-memory traffic; measure before changing. | Attachment contents, depth/stencil planes, resolve and later reads determine whether discard or memoryless is valid. Metric: GPU bandwidth counters if supported, frame time and working set. Retain stored attachments where guest-visible; never discard to gain speed. |
| AP06 P1 | A10, A16; `crates/metal/src/graphics_pass.rs`, `sampler.rs`, loader descriptor services | Batch immutable bindings via argument buffers only if descriptor model and residency are complete. | Verify dynamic indexing, typed views, sampler state, bounds and resource lifetime; metric: CPU binding calls and draw encode time. Runtime tier and binding limits must be checked; individual binds remain fallback. |
| AP07 P0 | A01–A02, A14; `crates/metal/src/resources.rs`, `texture_pipeline.rs`, shader generator | Audit every DXGI-to-Metal typed view and compressed format as an operation, not just creation success. | Matrix of format, usage, sample count, mip/array/plane, upload, copy, SRV/UAV and readback with independent expected bytes/pixels. Metric: valid/invalid case coverage and native data equality. Unsupported combinations must reject explicitly. |
| AP08 P1 | A01, A14; shader wave lowering | Guest wave width must be represented explicitly; do not equate Wave64 to a Metal SIMD group. | Verify active masks, cross-group reductions, divergence and barriers against independent CPU expectations and native Metal output. Metric: semantic pass rate, compiler time and GPU duration. Retain conservative lowering/rejection when hardware mapping lacks proof. |
| AP09 P1 | A01, A04, A11; native GPU profiling | Query counter sets and sampling points on the device, then collect GPU stage timing, occupancy or bandwidth only where supported. | Counter collection must preserve fixture output; record capture overhead and unavailable counters. Metric: hardware counter distributions and frame duration. Fallback: Instruments timeline and command buffer timestamps, labelled by evidence source. |
| AP10 P1 | A04, A12; `crates/metal/src/presentation.rs` | Measure drawable acquisition, present wait, frames in flight and resolution scaling. | Keep drawable lifetime and frame ordering, verify pixels and pacing on original multi-frame fixture. Metric: CPU/GPU frame time, p95/p99 present interval and memory. Fallback: current bounded presenter; no FPS goal is assumed. |
| AP11 P2 | A04, A15, A20–A22; streaming, compression, audio and FFI modules | Profile file/decompression copies, allocator churn, callback work and worker contention on original fixtures; compare bounded worker QoS and Metal I/O only where available. | Use bounded queues and memory; ensure CoreAudio callback path does not block or allocate. Metric: bytes/s, allocation count, callback deadline misses and peak RSS. Any change must preserve decompressed bytes, stream ordering and audio output; otherwise retain current path. |

## Research coverage and limitations

The CPU topics include native ARM64 code generation, JIT allocation and write protection (A03), cache invalidation (AP01), SIMD and memory ordering (A17–A19 plus required independent guest oracles). The installed SDK defines `MAP_JIT` in `sys/mman.h` and `pthread_jit_write_protect_np` in `pthread/pthread.h`; Apple documents entitlement-dependent restrictions, so any change must check the build's signing mode. The host page size is 16 KiB (H), but code must query it at runtime. Apple-specific ABI details must be reviewed before changing generated calls; generic AArch64 assumptions alone are insufficient. Branch locality and NEON lowering remain unmeasured. GCD/QoS and bounded pools (A20) should follow measured latency and contention, not promised core pinning. Thermal behavior of this fanless host was not measured and must be logged with each before/after run.

Metal topics cover pipeline compilation and archives, command buffers and hazard scopes, tile attachments, storage/heap residency, argument buffers, sampler reuse, SIMD-group mapping, texture format/view/sample capability, drawable lifecycle and GPU counters. Current SDK exposes newer Metal 4 features in A01; no migration is proposed without per-feature runtime queries, code-path tests and a retained Metal 3 path for earlier M1–M4 hosts. The raw `argumentBuffersSupport` result should be resolved against the exact installed enum before an argument-buffer design is selected.

File I/O, mapping, asynchronous streaming, compression acceleration, cache locality and audio callback safety remain profiling candidates. No streaming throughput or frame rate was measured in this research stream. The direct host query is the only local measurement here. Work package owners should use this report with the GitHub audit and baseline benchmarks, then record candidate acceptance or rejection in the V78 work ledger.

### Installed profiling tools and capability gaps

`xcrun xctrace list templates` succeeded with installed templates including **Time Profiler, CPU Profiler, System Trace, Allocations, Metal System Trace, Game Performance, File Activity, Audio System Trace, Power Profiler** and **CPU Counters** (H). This confirms tool installation, not a successful capture or counter availability. Trace recording/export still needs a bounded original-fixture trial; `xcrun xctrace record --help` and template-specific options should be checked on this Xcode version. Metal GPU counter sets and sample boundaries must be queried from the device before recording (A11).

| Capability | Host query / SDK | Xenora execution evidence | Remaining decision |
| --- | --- | --- | --- |
| Native ARM64 process, 16 KiB VM page | H: `uname -m`, `getconf` | Not a DBT semantic test | Verify JIT W^X, cache flush and page-rounded invalidation on original self-modifying fixture |
| Unified memory, 12.7 GB recommended Metal working set | H: Metal query | Existing resource code C; no new memory benchmark | Measure peak RSS, Metal allocations and pressure before choosing budgets |
| Apple GPU families 1–10, no 11 | H: `supportsFamily` | No per-format execution proof here | Query feature/format combinations on each host and run operation matrix |
| Argument-buffer tier 2, read/write texture tier 2 | H: query plus SDK enum | No tier-specific binding or write validation here | Test dynamic binding, residency and typed writes before use |
| Ray tracing | H: detection true | No native Xenora ray tracing test here | Deferred until complete public semantics and original fixture |
| Binary archives | SDK API A06; code C | Archive module exists; hit rate and cold latency unknown | Measure before changing cache policy |
| Metal I/O | SDK API A21; code in `crates/streaming/src/metal_io.rs` C | Throughput and direct path availability unknown | Runtime query and independent streaming fixture |
| GPU counters, sparse placement, compressed-format/sample limits | A01/A11 describe query paths | Unknown | Query exact device, then test supported operations |
| Metal 4 optional queue/barrier features | System report says Metal 4; A01/A07 | Xenora use unverified | Keep existing Metal path until feature-level gating and equivalence tests |
