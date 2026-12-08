# Operation Overdrive performance report

The first Overdrive change removes a heap allocation for flag liveness on each new ARM64 translation. It also releases decoded instruction arrays after publishing blocks that contain no pointers into those arrays. Shared-semantics calls still retain their decoded operands through the just-in-time (JIT) cache epoch. The change reduces retained data for native-only blocks, including blocks with direct-link metadata or checked memory helper calls. It adds current guest-source and decoded-instruction payload to the existing opt-in DBT profile.

## Host and methodology

The local host was an Apple M1 Max with 32 GiB of unified memory and 10 logical CPUs, macOS 27.2.1 (26B131), Xcode 27.2 and macOS SDK 27.2. Rust 1.100.0 built for `aarch64-apple-darwin` with fat link-time optimization and one code generation unit. `file`, `lipo` and `otool` were used to inspect the benchmark binaries. The GPU exposed Apple7, unified memory, native BC texture compression and a 26,800,603,136-byte recommended working set in a local public-API probe. Apple’s [performance guidance and capability sources](apple-guidance-matrix.md) describe device eligibility independently of this observation.

The baseline was clean at `0f6184398d75d1f0e9abfa6d9a9c111825f2cc2b`. The candidate was built from the uncommitted runtime diff in this PR at the same base. The exact benchmark binaries had SHA-256 `4f0cf266cd9de66590f135c6166939fdc6dcdceef6617975352bef772ed9f021` (baseline) and `dba59a4fc1910d56d9431538f4f5fd2c776850781843e061baa4c7e45b732cf8` (candidate). The tests and documentation were finalized separately. All measurements preceded integration of the V66 graphics PR. See the [ownership and dependency register](memory-ownership.md).

For each original CPU fixture, run order alternated between baseline-first and candidate-first across three pairs. Each invocation ran 10 warmups and 101 measured samples with the same guest bytes, execution budget and linking mode. Cold DBT uses a fresh engine. Warm DBT reuses that engine’s translation cache. The existing harness checks guest state and executed instruction counts. Timing and the optional instrumented pass use separate executions. A separate Time Profiler recording exercised the baseline CPU-only frame routine with 1,001 benchmark samples. The trace ran for 3.84 seconds and exported 2,515 profiling rows.

The Mac was on AC. The one-minute load average ranged from 20.74 to 21.88 during CPU collection, with no thermal warnings recorded by `pmset`. System-wide swap used was 1,937.25 MiB in every CPU snapshot. These are exploratory timings from a busy system. A release comparison under controlled load remains open. The raw per-process summaries include medians, p95, p99, interquartile range (IQR), guest throughput, counters and host snapshots.

## CPU timing

Values are microseconds. The median columns show the median of three per-run medians. Tail columns show the median of three per-run percentiles. The percentage is the median paired ratio minus one.

| Authored workload | Guest instructions | Cold median before → after | Cold change | Warm median before → after | Warm p95 before → after | Warm p99 before → after | Warm change |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| Add chain | 10,002 | 1,128.6 → 1,107.4 | −2.1% | 282.1 → 291.8 | 589.2 → 1,046.3 | 1,093.5 → 3,047.5 | +3.8% |
| Checked memory | 8,003 | 1,127.0 → 1,109.9 | −1.8% | 237.0 → 239.2 | 928.0 → 602.1 | 1,603.5 → 1,630.8 | +1.1% |
| Call/return loop | 15,003 | 253.8 → 256.0 | +0.3% | 241.9 → 241.8 | 691.5 → 716.1 | 1,885.1 → 1,224.6 | 0.0% |
| Branch loop | 10,002 | 23.9 → 21.3 | −10.6% | 13.9 → 13.9 | 14.6 → 14.5 | 33.1 → 19.0 | 0.0% |
| CPU frame loop | 17,469 | 734.8 → 738.8 | +0.6% | 710.4 → 713.4 | 1,642.2 → 1,633.1 | 4,455.7 → 2,080.6 | +0.2% |
| Indirect call loop | 15,004 | 437.4 → 441.1 | +0.5% | 424.0 → 428.0 | 1,116.8 → 977.3 | 1,348.0 → 1,213.9 | +0.8% |
| Floating-point loop | 4,007 | 280.9 → 284.8 | +0.4% | 268.3 → 270.6 | 657.0 → 483.1 | 893.2 → 779.9 | +0.8% |
| Crypto loop | 7,009 | 417.9 → 424.9 | +1.1% | 401.9 → 408.6 | 953.0 → 1,245.0 | 1,332.7 → 1,507.6 | +1.7% |

Warm add-chain was slower in all three pairs by 2.1%, 5.1% and 3.8%. Each median shift was within the larger per-pair IQR. Interpreter medians also shifted by 2–6% with no interpreter source changes. The data leaves a warm-path regression unresolved and does not establish a general CPU throughput gain. Cold and warm dispatch-detail counters matched across all 24 pairs. One cold floating-point pair emitted 1,124 versus 1,128 bytes of ARM64 code. Guest correctness and instruction counts matched.


A separate run repeated add-chain, checked-memory and the CPU frame loop for five pairs each with 201 samples per invocation. One-minute load was 7.96–8.53. Warm add-chain was slower in all five pairs (3.1–5.1%, with a median paired increase of 3.2%). The checked-memory and frame-loop median paired increases were 1.8% and 0.6%. For add-chain the cold median paired change was −2.4%. Peak process footprint was 3,916,280 → 3,211,744 bytes for add-chain and 3,916,280 → 3,457,528 for checked-memory. The repeat reinforces the footprint result and the warm add-chain timing concern.

An additional candidate-only CPU frame-loop smoke test ran 18 checked benchmark processes over 46.36 seconds. `pmset` reported no thermal warnings at either endpoint, and the system swap snapshots both showed 1,929.25 MiB used. This brief M1 Max sample leaves sustained fanless performance and energy per guest step open.

## Memory observations

The memory figures below use medians of the three per-process peaks reported by macOS `/usr/bin/time -lp`. Each process includes its interpreter, cold and warm DBT samples and the instrumented run. Process footprint and maximum resident set describe different memory quantities.

| Workload | Peak physical footprint before → after | Maximum resident set before → after | Candidate retained decoded-instruction payload |
| --- | ---: | ---: | ---: |
| Add chain | 3,899,896 → 3,293,688 bytes (−15.5%) | 9,863,168 → 9,912,320 bytes | 0 bytes |
| Checked memory | 3,932,664 → 3,457,528 bytes (−12.1%) | 9,863,168 → 9,912,320 bytes | 0 bytes |
| CPU frame loop | 2.17 → 2.16 MiB | 9.41 → 9.44 MiB | 896 bytes |

The baseline held all decoded payload and lacked a separate gauge. The candidate add chain retained 40,011 bytes of guest source and occupied 305,168 bytes of its 4 MiB code mapping. The [memory accounting register](memory-ownership.md) defines these counters and identifies missing backing and alias telemetry. Process peaks above cannot establish app-wide or host-wide savings. The modeled memory stress checks exercise small JIT and guest-memory caps. Physical 8 GiB, 16 GiB and 24 GiB device tests remain open. No quality overrides were used.

## Native Metal baseline

The existing compute harness ran three times with API and shader validation disabled for timing. Each run checked five original translated compute fixtures at five sizes against the reference and expected outputs and recorded 30 samples per size after two warmups. The table shows medians of the three per-run medians at 4,096 words. All times are microseconds.

| Fixture | Rust translation | GPU interval | Host dispatch | Host completion wait | Readback |
| --- | ---: | ---: | ---: | ---: | ---: |
| Add | 8.75 | 9.75 | 260.19 | 238.58 | 0.88 |
| Bitwise branch | 14.90 | 9.62 | 250.77 | 226.50 | 0.90 |
| Exact floating point | 14.92 | 9.75 | 246.40 | 226.52 | 0.88 |
| Or | 9.44 | 9.63 | 229.23 | 207.06 | 0.88 |
| Shifts | 14.35 | 9.75 | 250.88 | 228.31 | 1.02 |

The add fixture supplies 16 KiB of input words and collects 16 KiB of result words per checked dispatch. Its completion wait dominated host latency in all three runs. This path uses result readback for correctness. Real draw and presentation paths need their own copy and wait accounting. Whole-process peak footprint ranged from 14.30 to 14.58 MiB across the three compute runs. These are baseline observations. There is no before/after GPU optimization in this change.

A separate startup run used three fresh processes for the 4,096-word add fixture. Median wall time from spawn to exit was 76.02 ms, including 59.02 ms to set up the device, 0.80 ms of Metal library compilation and 3.46 ms of pipeline creation. After the first run in a single process, the 30 repeated submissions had a median of 0.426 ms and a p99 of 2.317 ms. Fresh processes can still benefit from OS caches. The compute fixture has no render target, presentation resolution or FPS measurement.


## Validation

| Check | Local result |
| --- | --- |
| Native release build | `cargo build --locked -p xenora --release --bin xenora --target aarch64-apple-darwin` succeeded. The binary reported `aarch64`, and `file`, `lipo` and `otool -L` confirmed the ARM64 executable and system framework linkage. The baseline compiler warnings remain. |
| DBT, invalidation and modeled memory | 119 DBT unit tests passed with two manual tests ignored. All seven modeled memory checks passed, including the new decoded lifetime witness, which is also in the DBT suite. |
| Runtime witnesses | 29 tests passed across `cpu_differential`, `dbt_guest_page_stress`, `guest_stream_archive`, `guest_xaudio2`, `memory_page_boundaries` and `xinput_services`. |
| Native Metal | The standalone benchmark passed all five fixtures with API and shader validation enabled. `xenora demo` independently matched Metal, the reference and known answers for its three authored fixtures. |
| Dependency audit and formatting | The dependency-direction audit passed. Both revisions produced the same 2,467 existing formatting hunks. `git diff --check` passed. |

Two separate source reviews checked instruction ownership, bounded liveness and JIT epoch behavior. This is local fixture evidence and source review. Campaign acceptance and physical M5 and Neo coverage remain open.

## Remaining bottlenecks

1. **Guest-source verification.** The baseline CPU frame loop spent 444 µs selecting blocks of a 758 µs instrumented execution, versus 314 µs executing native blocks. It verified 54,311 source bytes. This favors a checked executable-range comparison experiment after guest-mapping ownership is resolved. Preserve execute-only mappings, guard faults, split mappings and self-modifying code.
2. **Native GPU synchronization.** Existing compute timings make completion wait a priority. Establish equivalent V66.5 draw and presentation fixtures before changing queue or readback policy. Count submissions, copies and retained resources alongside frame times.
3. **Guest memory and staging.** Add unique backing identities, dirty-generation and in-flight ownership accounting during the residency effort. Validate eviction and rehydration before adapting budgets to live pressure.
4. **Cold pipeline setup, scheduling and service latency.** Separate device bring-up, pipeline cache warmness, queue interference, storage, audio deadlines and actual presents. This change contains functional input, storage and audio witnesses. Service throughput, energy per instruction, sustained fanless performance and practical Neo memory limits remain unmeasured.

The [external comparison](external-comparison.md) records the relevant third-party reports and their limitations. All Xenora measurements above use original fixtures. They establish local Apple Silicon behavior, with no commercial-title execution or Xbox hardware evidence.

## Reproduction

Build `dbt_bench` in each checkout, applying the same Rust build settings. Cargo’s `Executable` line identifies the binary to pass to the runner. Keep each binary separate so a later build cannot replace the earlier one.

```sh
CARGO_BUILD_JOBS=2 cargo bench --locked --target aarch64-apple-darwin \
  -p xenora-loader --bench dbt_bench --no-run

python3 scripts/perf-lab.py \
  --baseline /path/to/baseline/dbt_bench --baseline-checkout /path/to/baseline \
  --candidate /path/to/candidate/dbt_bench --candidate-checkout . \
  --output artifacts/phoenix-v68/cpu-pairs --build-label release-fat-lto --profile \
  --workload add-chain --workload checked-memory --workload call-return-loop \
  --workload branch-loop --workload frame-loop --workload indirect-call-loop \
  --workload fp-loop --workload crypto-loop

CARGO_BUILD_JOBS=2 cargo build --locked --release --target aarch64-apple-darwin \
  -p xenora-benchmarks --bin xenora-bench
for round in 1 2 3; do
  MTL_DEBUG_LAYER=0 MTL_SHADER_VALIDATION=0 /usr/bin/time -lp \
    target/aarch64-apple-darwin/release/xenora-bench --reps 30 \
    --output "artifacts/phoenix-v68/gpu-$round"
done
MTL_DEBUG_LAYER=0 MTL_SHADER_VALIDATION=0 target/aarch64-apple-darwin/release/xenora-bench \
  startup --fixture add --words 4096 --processes 3 --reps 30 \
  --output artifacts/phoenix-v68/gpu-startup

xcrun xctrace list templates
xcrun xctrace record --template 'Time Profiler' --time-limit 12s \
  --output "$PWD/artifacts/phoenix-v68/dbt-time-profiler.trace" \
  --env XENORA_DBT_BENCH_WORKLOAD=frame-loop --env XENORA_DBT_BENCH_SAMPLES=1001 \
  --launch -- /path/to/baseline/dbt_bench
```

Keep raw logs and Instruments captures under ignored `artifacts/`. These may contain local paths and host process details. The benchmark process runs only repository-authored workloads and uses temporary authored data. Exported comparisons can share the workload parameters, binary hashes and timing summaries above without shipping guest images or traces.
