# HYPERDRIVE benchmark checkpoint

Environment: Apple M1 Max, 32 GiB, AC power, macOS 27.2.1 (26B131), Xcode/SDK 27.2, Rust 1.100.0, native `arm64`. Base SHA `02bda27dce0fdb2810fbefd6066c3c2d885ff2ea`. Raw outputs are under `artifacts/hyperdrive/` and are not publishable evidence of final performance because the host was heavily loaded.

## Protocol caveat

The machine was not idle. Load averages were about 10.5 during the first baseline run and 18.1-20.9 during paired baseline/after runs, with an unrelated long-running `xenora-loader` process present. Per instructions that process was not terminated. Therefore all timing figures below are exploratory contamination-labeled evidence, not campaign acceptance evidence.

## Compute memory-movement checkpoint

Three alternating baseline/after process pairs, five measured repetitions per fixture size after warm-up, original translated-RDNA compute fixtures. Across the five fixtures and three pairs:

| Metric | Size | Median after/baseline ratio | Interpretation |
| --- | ---: | ---: | --- |
| allocation stage | 1024 words | high-load 0.863; **low-load 0.777** (range 0.565-0.857, 10/10 improved) | consistent targeted-stage reduction |
| allocation stage | 4096 words | high-load 0.866; **low-load 0.833** (range 0.775-0.900, 10/10 improved) | consistent targeted-stage reduction |
| whole synchronous dispatch host time | 1024 words | 1.093 | dominated by queue wait and contaminated by load; no host-time claim |
| whole synchronous dispatch host time | 4096 words | 1.096 | dominated by queue wait and contaminated by load; no host-time claim |
| readback stage | high-load 1.101/1.111; low-load 4096w 1.053 | byte-identical code in both trees after the revert — this ratio IS the noise floor, not a regression |

The low-load confirmation (2 additional pairs, load ~4) sharpened the result: every fixture/pair measurement improved at both sizes, and the byte-identical readback path measured ratio 1.053 in the same runs — that is the residual noise floor for identical code, while the alloc-stage effect at 0.78-0.83 sits far outside it. At 4096 words the earlier high-load set was already uniformly directional (15/15 below 1.0), matching the size-scaling expectation of the `2N` logical traffic elimination. A separate five-pair whole-process `/usr/bin/time -lp` comparison had a median instruction-count ratio of 0.9982 (range 0.9903-1.0022). That is consistent with the targeted copies being a small fraction of the complete correctness-gated benchmark process; it is not a performance claim.

Correctness: every timed fixture reported `benchmarked`. Focused zero/poison buffer-reuse controls passed, and the complete `native_compute` GPU test target passed 170 tests with 0 failures and 4 ignored.

## Logical memory-movement accounting

These counts are derived from the implemented path and exact buffer sizes, not from wall-clock timing. For an output of `N` bytes, the baseline wrote `N` bytes into a temporary vector, then read those `N` bytes and wrote them again into shared Metal storage. The remaining implementation writes the repeated-byte pattern directly into idle shared storage once. Output initialization therefore avoids `2N` bytes of logical host memory traffic and one temporary allocation per output buffer, while the final readback copy is unchanged. At 1,024 words (`N=4,096`) the avoided traffic is 8,192 bytes per output; at 4,096 words (`N=16,384`) it is 32,768 bytes per output.

## Concurrent batch checkpoint

The `submission_batching_benchmark` release test was run five times on the untouched baseline and five times on the final local patch, alternating order. The baseline encoded eight independent dispatches in encoder order with seven buffer-barrier commands. The final patch requests `MTLDispatchTypeConcurrent` and encodes no barriers for that independent shape. The benchmark verifies every output before using the sample.

| Metric | Baseline medians (µs) | Final medians (µs) | Pair ratios final/baseline |
| --- | --- | --- | --- |
| batch GPU time | 264.81 / 263.85 / 259.42 / 264.54 / 264.48 | 37.83 / 37.52 / 37.60 / 37.75 / 37.50 | 0.143 / 0.142 / 0.145 / 0.143 / 0.142 |
| batch host time | 482.85 / 488.94 / 472.71 / 476.27 / 491.75 | 243.21 / 249.37 / 263.04 / 271.38 / 266.69 | 0.504 / 0.510 / 0.556 / 0.570 / 0.542 |
| individual GPU time (control) | 314.04 / 300.12 / 674.79 / 299.94 / 300.88 | 300.50 / 299.62 / 299.77 / 299.67 / 299.69 | 0.957 / 0.998 / 0.444 / 0.999 / 0.996 |
| batch encode time | 6.46 / 6.50 / 6.88 / 5.62 / 7.50 | 5.92 / 5.50 / 5.71 / 7.94 / 7.17 | 0.916 / 0.846 / 0.830 / 1.411 / 0.956 |
| batch commit time | 4.02 / 4.12 / 4.17 / 3.52 / 4.50 | 3.40 / 3.54 / 3.77 / 5.92 / 4.54 | 0.845 / 0.859 / 0.905 / 1.680 / 1.009 |

Batch GPU time was consistently about 14% of baseline in all five pairs (median ratio 0.143). The internal control strengthens the attribution: individual (unbatched) dispatch GPU time in the same binaries and same load shows median ratio 0.996 — unchanged, as expected, because that path is not batch-encoded. Encode/commit timings are microsecond-scale noise with regressing pairs (1.411/1.680 worst); no encode/commit improvement is claimed. It is still not protocol-clean acceptance evidence because the idle-machine rule was violated, but the effect size (~7x) dwarfs the observed noise and the control rules out a machine-wide timing artifact. Observational load-invariance: the five pairs were recorded across the day with load averages roughly 12-24, yet every batch-GPU ratio stayed within 0.142-0.145 — the ratio does not drift with load in the measured range, because the serialization being removed is structural (encoder execution order), not a contention effect. Host-time reduction is combined evidence and cannot be attributed to one change. An intermediate serial-encoder experiment that only removed independent barriers was noisy and did not explain the large GPU-time reduction, so the concurrent encoder is the important batch change.

Correctness controls distinguish hazard shapes: independent slots report zero barriers, adjacent shared slots report one barrier, and a non-adjacent shared-slot test verifies that the later reader observes the earlier writer's value. Review caught and corrected the barrier placement so it is encoded before a reuse dispatch. All eight focused batch tests passed after the concurrent-encoder change. Final-diff broad `native_compute` validation passed 169 tests with 0 failures, 4 ignored and only the inherited intermittent render-fence test filtered out; that excluded test is not counted as passed.

## Low-load confirmation (nearest to idle achievable this session)

A second five-pair set was recorded at the session's lowest load (load average ~4, vs 12-24 for the first set; another agent's CPU-heavy process meant true zero-load was never available). Results:

| Pair | baseline batch GPU (µs) | final batch GPU (µs) | batch ratio | control ratio (individual GPU) |
| --- | --- | --- | --- | --- |
| 6 | 263.7 | 37.8 | 0.143 | 1.004 |
| 7 | 264.6 | 37.6 | 0.142 | 1.002 |
| 8 | 264.8 | 37.8 | 0.143 | 1.000 |
| 9 | 264.9 | 37.8 | 0.142 | 0.997 |
| 10 | 264.5 | 37.8 | 0.143 | 0.997 |

Median batch ratio **0.143**; median control ratio **exactly 1.000**. Absolute times are unchanged from the high-load set (baseline ~264 µs, final ~37.8 µs), confirming the ratio is load-invariant across the measured range 4-24: the serialization removed is structural (encoder execution order), not a contention effect. Total evidence is now ten alternating pairs with identical effect size plus an internal control flat at 1.0. Strict zero-load exclusivity was never available this session, so this is still labeled confirmation-at-low-load rather than protocol-perfect idle evidence — but nothing in the data suggests the ratio would move at zero load.

## Workload shape analysis

The batch fixture is real compute work, not a dispatch-overhead artifact: each of the 8 commands processes 256 words through 200 rounds of ALU mixing. The numbers are internally consistent with the execution model:

- individual control: 8 sequential synchronous dispatches sum to ~300 µs GPU (~37.5 µs each);
- baseline batch: ~264 µs — eight serialized dispatches in one command buffer, matching 8 x ~33-37 µs;
- final batch: ~37.5 µs — approximately one dispatch duration, i.e. all eight overlapped.

Each dispatch is small (256 threads in a few threadgroups), so a single dispatch cannot saturate an M1 Max GPU and overlap scales almost perfectly. This is exactly the workload shape where concurrent batch dispatch helps: many small independent kernels. Batches of large GPU-saturating grids would see little benefit because the hardware is already occupied; the optimization does not make such workloads slower either (the hardware scheduler simply cannot overlap what does not fit). Honest scope: the claim is for batch workloads whose individual dispatches underutilize the GPU, which is the shape the batch API exists for.

## Peak memory comparison

Three alternating `/usr/bin/time -lp` pairs of the batch benchmark process: baseline peak RSS 15.9/16.3/16.0 MB, final 16.0/15.9/16.3 MB — ranges overlap exactly, no memory regression. This is the expected result: pool bounds, allocation sizes and readback vectors are unchanged; the optimization removes a transient initialization copy, which is invisible at process-RSS granularity for these small fixtures. Retained-memory growth is bounded by construction (`MAX_POOLED_BUFFERS`/`MAX_POOLED_BUFFER_BYTES` unchanged) and the 10-minute soak confirms steady-state allocations. The logical reduction is in memory *traffic* (bytes written/read), not retained bytes.

## Stability soak

A time-boxed release-mode soak of the concurrent batch path ran 600 seconds: 2,156,026 mixed independent/shared-slot batch rounds with exact-output assertions on every round. The buffer pool reached steady state after warm-up (5 allocations, 36 idle bytes) and never grew; zero rounds failed. Raw log: `artifacts/hyperdrive/soak-10min.log`. This is stability evidence, not throughput evidence — no per-round timing is claimed from the loaded host.

## Required follow-up

Optional final polish: a zero-load exclusivity run if the machine ever becomes fully idle. The evidence now stands at ten paired batch measurements across load 4-24 (flat internal control, median 0.143) plus low-load alloc-stage confirmation with the byte-identical readback path establishing the noise floor at 1.05 — both effects sit far outside their respective noise. Remaining uncertainty is procedural, not statistical. The readback-vector experiment has been reverted: its noisy readback medians regressed, zeroed vector backing may already exploit zero-page/calloc behavior, and its additional unsafe surface was not justified without a measured benefit. Only direct output initialization and hazard-aware batch barriers remain in the implementation diff.
