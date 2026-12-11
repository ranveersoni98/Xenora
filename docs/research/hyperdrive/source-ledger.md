# HYPERDRIVE source ledger

Campaign base: `02bda27dce0fdb2810fbefd6066c3c2d885ff2ea` on `fix/wave101-109-recovery`.
Host evidence in this campaign is Apple M1 Max, macOS 27.2.1, Xcode/SDK 27.2, Rust 1.100.0. It must not be mixed with the older Apple M5/M5 Pro records elsewhere in the repository.

## Primary platform sources consulted

| Source | SDK/runtime check on this host | Engineering consequence |
| --- | --- | --- |
| Apple Xcode documentation: analyzing Metal app/workload performance, GPU performance, counter statistics and memory bandwidth (downloaded raw copies under `artifacts/hyperdrive/research/apple-docs/`) | Metal command buffers expose `GPUStartTime`/`GPUEndTime` on macOS 10.15+; Xcode GPU tooling is available but was not required for this narrow CPU-side allocation experiment | Separate CPU encode/allocation, GPU execution, waits and readback; do not subtract unrelated timeline phases |
| Apple Metal resource synchronization and unified-memory guidance | `MTLStorageModeShared`, `Private` and `Memoryless` are declared in SDK 27.2; managed storage is deprecated without effect on Apple Silicon | Shared memory is not implicitly synchronization-free; CPU writes must occur before encoding and readback after terminal completion |
| Apple binary archive documentation and `MTLBinaryArchive.h` | Available macOS 11+; runtime updates can invalidate artifacts; Apple recommends development-time/shipped archives over frequent runtime rewrites | Xenora's existing bounded archive layer was not duplicated |
| `MTLResidencySet.h` | Available macOS 15+ | Candidate for future resource-residency work only after measured binding/submission cost |
| `MTL4Compiler.h` / `MTL4Archive.h` | Available macOS 26+ and this host runs macOS 27.2.1 with Metal 4 support | Optional future experiment, not a reason for a large migration |
| `CAMetalDisplayLink.h` | Available macOS 14+ | Presentation experiment deferred because presentation files are actively overlapped by PR #2827 |
| `MTLCommandBuffer.h` / `MTLComputeCommandEncoder.h` | `computeCommandEncoderWithDispatchType` and `MTLDispatchTypeConcurrent` are available macOS 10.14+; `memoryBarrierWithScope` is available macOS 10.14+ and is ignored on serial encoders | Batch concurrency must be requested explicitly; barrier removal alone is not a concurrency optimization. Shared output slots still require a barrier before reuse; unsupported devices use the documented serial fallback |

## External/public-issue research status

The current LARP pass reused the earlier V78 ledger, then verified the live tracker on 2026-12-11. Twenty GitHub search queries were run: five term groups (`performance/perf/bottleneck/throughput`, `slow/stutter/latency/regression`, `CPU/GPU`, `memory/cache/allocation`, `sync/stall`) across open/closed issues and open/closed pull requests. Search-result totals ranged from 83 to 1,371 per query; the first ten best-match results per query were recorded, so this is prioritized coverage rather than exhaustive tracker coverage. Fifteen high-value issues/PRs were opened with their comments/discussions where available. Raw query output and selected public discussion snapshots are under `artifacts/hyperdrive/research/larp/`. No external implementation code was copied or adapted.

The distilled decision matrix is [larp-matrix.csv](larp-matrix.csv). High-value accepted principles are copy elimination, honest cache ownership/invalidation, careful barrier narrowing with overlap proofs, and measurement of CPU submission/GPU idle time. Direct platform-specific transfers are rejected: Wine/ReBAR heap placement, x86 `rep movsb` specialization, frame-generation settings, and D3D12 command-list details do not apply unchanged to native Metal/ARM64. GPU BC detiling is already present in Xenora (`crates/metal/src/texture_detile.rs`), so that external idea is a duplicate rather than new work.

## Applicability table

| Principle | Xenora seam | Expected measurable effect | Correctness hazard | Validation |
| --- | --- | --- | --- | --- |
| Avoid writing repeated output-initialization bytes first to a initialization source vector and then copying them into shared Metal storage | compute output acquisition in `crates/metal/src/compute.rs` | Lower allocation-stage time and memory traffic | Output memory must still be fully initialized before encoding; idle buffers must never be in flight | exact poison/zero initialization tests, batch output comparison |
| Avoid zero-filling the final readback vector before overwriting every byte from completed shared output | `copy_slot_output` | Rejected hypothesis: zeroed vector backing may already exploit zero-page/calloc behavior and noisy measurements regressed | Extra unsafe length mutation without measured benefit | experiment reverted after partial-write poison control; do not restore without idle measured benefit |
| Keep command lifetime and queue ownership unchanged | submission table and `InFlightResources` | No semantic change | Reusing in-flight storage would race | gated in-flight reuse test |
| Allow independent compute dispatches in one batch to overlap while ordering only repeated output slots | `submit_words_batch` in `crates/metal/src/compute_parts/submit_batch.rs` | Lower batch GPU execution time for independent work | A reused output slot is a read/write hazard and must be preceded by a barrier; input/output objects must be distinct and retained | adjacent/non-adjacent shared-slot controls, exact batch output comparisons, GPU timing benchmark |
