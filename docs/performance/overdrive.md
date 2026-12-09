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

## Cached source verification

A second comparison isolated the warm verification path. The earlier Overdrive runtime verified every byte through instruction fetch. The new path uses the same first mapping and takes a bounded read when that mapping covers the whole cached block and grants both read and execute access. The checked read still enforces the guard bit. Split and execute-only mappings, overflow and any unreadable range retain bytewise verification. The optimization preserves the source check at entry and native link invalidation.

The baseline binary was built before committing the identical stage-one runtime, which is on `d5ec5fd9288ef362b5bb42e70ffae45f8927f63c`. Its SHA-256 is `dba59a4fc1910d56d9431538f4f5fd2c776850781843e061baa4c7e45b732cf8`. The source-only candidate binary SHA-256 is `67d7ed570f93b097b391ad1939a51357135db1cea3a3958346421d8a76911e2e`. The pressure policy was developed and verified separately. Both binaries ran on the same M1 Max, with code linking enabled and native branch publication disabled, 10 warmups and 201 samples in each of 24 alternating pairs. One-minute load was 29.25–34.96 across the run on 10 logical CPUs. These short authored workloads establish local source-check cost, not frame rate or real game performance.

| Workload | Warm median before → after (µs) | Median paired warm change | Median paired cold change | Warm p95 (µs) | Warm p99 (µs) |
| --- | ---: | ---: | ---: | ---: | ---: |
| Add chain | 279.7 → 52.6 | −81.2% | +2.4% | 358.7 → 92.7 | 626.7 → 266.1 |
| Checked memory | 236.6 → 111.2 | −53.1% | +0.5% | 427.8 → 253.4 | 737.9 → 714.0 |
| CPU frame loop | 700.4 → 476.9 | −32.1% | −30.8% | 886.3 → 790.5 | 1,564.1 → 1,250.8 |
| Call/return loop | 237.9 → 203.0 | −14.7% | −13.5% | 262.2 → 244.5 | 483.9 → 560.5 |
| Branch loop | 13.7 → 13.6 | −0.3% | +0.2% | 14.5 → 14.4 | 20.2 → 15.0 |
| Indirect call loop | 430.5 → 321.9 | −25.2% | −24.4% | 706.0 → 521.6 | 1,522.4 → 721.2 |
| Floating-point loop | 268.4 → 215.1 | −19.9% | −19.2% | 304.8 → 262.6 | 656.4 → 665.2 |
| Crypto loop | 409.8 → 260.3 | −37.2% | −35.7% | 1,112.3 → 752.6 | 2,215.7 → 1,662.0 |

For add-chain, the separate instrumented warm sample verified 40,011 bytes across 626 cache hits on both revisions. Median time selecting and verifying warm blocks fell from 256.1 to 34.8 µs. Every workload preserved executed guest instructions and dispatch counters. Three floating-point or crypto pairs differed by four bytes of emitted code. Warm call/return p99 increased from 483.9 to 560.5 µs and warm floating-point p99 from 656.4 to 665.3 µs. The cold loop runs include repeat visits to already translated blocks. The data therefore includes verification as well as fresh translation in the cold medians.

The two new regressions preserve permission and guard faults even when instruction bytes are identical and exercise a same-base overlap whose tail lacks execute permission. Existing native block linking and differential tests also cover modified code, guard pages, split instructions and exact budgets.


### Integrated CPU repeat against the recovery baseline

The integrated runtime benchmark (`fb04037f2022db0ce261a876ec3f2170c258650e3511513fc290e8d6fc637639`) was compared directly with the clean `0f618439` binary from the original baseline. Twelve fresh-process pairs used the same 10 warmups and 201 measured samples. The host one-minute load ranged from 39.46 to 42.68. All guest checks passed. The direct repeat shows that the warm add-chain slowdown from the first Overdrive change does not persist in the combined implementation. The near-flat branch loop was 1.9% slower in this repeat. Its absolute paired shift was about a quarter of a microsecond.

| Workload | Warm median before → after (µs) | Median paired warm change | Median paired cold change |
| --- | ---: | ---: | ---: |
| Add chain | 266.2 → 49.9 | -81.4% | -1.5% |
| Checked memory | 223.4 → 105.2 | -53.1% | -0.6% |
| CPU frame loop | 680.9 → 470.1 | -32.0% | -30.2% |
| Branch loop | 13.4 → 13.7 | +1.9% | -0.8% |

Median peak process footprint was 3,801,568 → 3,277,280 bytes for add-chain and 3,916,256 → 3,424,736 for checked memory. Median peak RSS moved from 9,879,552 to 9,814,016 bytes and from 9,895,936 to 9,912,320 bytes respectively. The CPU frame loop warm p99 increased from 1,185.9 to 1,417.7 µs in this loaded-host repeat despite the lower median. These peaks come from the benchmark processes and include their reference and profiled passes.

## Native authored guest frames and modeled JIT profiles

An original 4×3 guest draws a triangle and publishes a frame through the existing Metal worker. The frame harness checks exact RGBA, independently computed SHA-256 digests, one native draw per timed frame and clean process completion. Each profile ran one separate Metal-validation process and five timing processes with both validation layers off. Each process issued 30 scripted inputs, giving 180 checked frames per profile and 600 timed frames across all profiles. The guest SHA-256 was `1d5e18e4a1e339e81ce4597e4eb3a2bf079bf6a8d9f6cddce91f5b9ef1f27a81` and the release session binary SHA-256 was `faacc0571d58c204ba8e0e39c999e9a1cffe332bfb74bab19bced9c09bf8a31d`. All runs used the same 32 GiB M1 Max. Each validation log confirmed the JIT mapping capacity and observer initialization. An invalid profile produced a startup error before any frame was published. These tests model JIT capacity on a larger Mac. Physical Neo and M5 Air testing, and delivery of real pressure alerts during guest execution, remain open.

All durations are microseconds. The first frame is from a fresh worker, with the system and driver caches left as they were after validation. Each first-frame median has five samples. Later-frame distributions have 145 samples per profile and list p50 / p95 / p99. Inputs were queued with no user think time. Worker latency ends at its guest frame callback and includes render and readback. It excludes pixel transport and display scanout. Profiles ran in sequence at a one-minute load average of about 37, so their times are baselines per configuration and do not establish profile speed differences.

| Profile | Reported JIT capacity | First-frame worker latency p50 | Later worker latency | Later render/readback | Later GPU command |
| --- | ---: | ---: | ---: | ---: | ---: |
| `auto` | 128 MiB | 7,684.0 | 545.6 / 1,382.5 / 1,750.7 | 522.3 / 1,252.8 / 1,730.0 | 34.0 / 137.2 / 578.1 |
| `8gib` | 32 MiB | 5,579.0 | 473.2 / 1,135.2 / 1,983.8 | 450.2 / 1,077.8 / 1,949.9 | 34.4 / 96.9 / 610.3 |
| `16gib` | 64 MiB | 6,227.2 | 506.9 / 1,517.2 / 1,958.8 | 480.3 / 1,407.1 / 1,931.7 | 34.0 / 72.9 / 609.9 |
| `24gib` | 96 MiB | 6,216.7 | 437.0 / 732.7 / 1,301.5 | 416.6 / 687.2 / 1,192.1 | 33.9 / 37.6 / 49.0 |

The hosted pressure regression injects a warning while a native chain has returned a pending link slot. Reclaim retires that slot and code before a new translation can execute. A separate test advises pages used before an ordinary recycle. The system-wide pressure source registered on native macOS, and the warning, critical and recovery transitions in these tests were modeled.


A separate Instruments Metal System Trace attached to the worker before submitting the 30 original inputs. All 30 frames still matched. Instruments exported 19 intervals for that worker’s `MTLDevice.currentAllocatedSize`, each at 393,216 bytes (384 KiB). The per-resource allocation and application command-submission tables were empty, so this sample cannot attribute bytes to individual resources or enumerate submissions. The sampled device bytes overlap process memory and are reported separately from the benchmark process peaks.

## Cold guest-source capture

The cold decoder holds up to sixteen 15-byte instructions in a bounded stack buffer. On successful decode it allocates an exact boxed source slice for verification. The previous path could grow the temporary vector and resize it when retaining the bytes. A targeted regression compares captured source and instruction order at several block budgets and checks the fault address on truncated input. Independent source review traced the same bytes through validation of persisted translations.

On the loaded M1 Max, five alternating pairs per workload compared the capture change in isolation against `58fa9a008dde5b3cc39a1de1ac81188b7d37d126`. Each sample group used 201 samples and ten warmups with identical release fat LTO settings. The pairs matched guest steps, instruction counts, output, emitted native code size and dispatch counters. One-minute load was 41.37–51.53 across ten logical CPUs.

| Checked-memory phase and percentile | Previous µs | Exact source allocation µs | Median paired change |
| --- | ---: | ---: | ---: |
| Cold execution p50 | 1,094.75 | 1,078.21 | −2.24% |
| Cold execution p95 | 1,233.96 | 1,172.71 | −4.50% |
| Cold execution p99 | 1,410.79 | 1,280.42 | −10.25% |
| Instrumented decode | 356.32 | 317.84 | −8.56% |

Checked memory improved in all five pairs for these rows. Cold p50 moved by +0.25% on the add chain, +0.03% on the CPU frame loop and +0.62% on the branch loop. Branch cold p95 increased 8.74% and checked-memory warm p99 increased 11.45%. The host was heavily loaded and the candidate changes only cold translation. These results establish a checked-memory cold improvement in this run. They leave the tail and warm variation unexplained.

An Instruments Allocations recording stalled after launch and produced no usable allocation counts. The source change removes growth of the temporary source vector. The change in allocation calls and bytes was not measured.

## ARM64 immediate arithmetic and JIT publication

For register-only 64-bit x86 ADD and SUB with a decoded immediate from 0 to 4,095 and dead guest flags, the translator emits one ARM64 arithmetic word where it previously loaded the immediate into a temporary register and used register arithmetic. The guest register load and store are unchanged. The portable cache identity is versioned for the new native output. The regression checks exact ARM64 words and compares both DBT modes with the interpreter at every guest-instruction budget. It includes a flag-observable boundary, negative and out-of-range immediates, and 32-bit operands. [Arm immediate arithmetic](https://developer.arm.com/community/arm-community-blogs/b/tools-software-ides-posts/posts/getting-started-with-vixl)

Seven alternating fresh-process pairs compared the candidate with `332c63cdf8c9cdaeb81dae3cec91aea88f183b67`, using identical ARM64 fat LTO build settings, 201 timed samples and ten warmups per group. One-minute load fell from 52.96 to 47.04. Each table cell gives the median of the seven measured percentiles in microseconds.

| Workload and phase | Baseline p50 / p95 / p99 | Candidate p50 / p95 / p99 | Median paired p50 change |
| --- | ---: | ---: | ---: |
| Add chain, cold | 1,057.67 / 1,238.92 / 2,719.46 | 970.46 / 1,067.21 / 2,330.17 | −8.44% |
| Add chain, warm | 50.21 / 66.25 / 131.88 | 47.04 / 61.21 / 81.58 | −6.39% |
| Branch loop, cold | 20.83 / 31.96 / 40.96 | 21.08 / 30.38 / 39.00 | +0.97% |
| Branch loop, warm | 13.71 / 14.38 / 14.83 | 13.75 / 14.33 / 14.71 | +0.30% |
| Checked memory, cold | 1,055.21 / 2,164.29 / 4,348.00 | 1,040.79 / 2,471.17 / 4,962.38 | −1.39% |
| Checked memory, warm | 108.08 / 164.25 / 1,122.04 | 108.67 / 163.96 / 769.58 | −0.04% |
| CPU frame loop, cold | 494.67 / 1,046.33 / 2,918.88 | 494.96 / 912.04 / 2,326.33 | +0.16% |
| CPU frame loop, warm | 477.04 / 1,158.29 / 2,595.83 | 479.25 / 1,090.58 / 2,586.00 | +0.31% |

All candidate and baseline runs passed the original fixture checks. The add chain retained the same 10,002 retired guest instructions, 626 compiled blocks and zero interpreter fallbacks. Emitted code fell from 305,168 to 267,672 bytes, a saving of 37,496 bytes or 12.29%. The branch and checked-memory controls emitted the same code sizes. The CPU frame loop emitted 12 fewer bytes. In five more pairs at a one-minute load of 44.15 to 41.82, add-chain cold and warm paired medians fell 8.47% and 5.77%. The repeat's cold p99 was 2,921.29 to 4,011.25 µs and warm p99 was 83.04 to 215.96 µs. The branch control's repeat warm paired median was 0.30% lower. Median gains apply to the add-chain fixture, with variable latency tails and no general frame-throughput claim.

JIT emission also returns an unused link record to the arena when publication fails before executable code is written. A targeted regression forced 65 failures at each of three arena occupancies, in ordinary and native-branch modes. It checked the metadata and code cursors after each refusal, then resumed guest execution and reused the first cached translation. The broader filtered native loader run passed 143 tests with two manual tests skipped.

### Reused instruction decode storage

The ARM64 translator reuses one bounded instruction buffer across cold blocks. Only a block whose shared-semantics helper embeds an instruction address receives an exact-length owned operand array. That array stays alive through its JIT epoch. Already-published helper operands stay independent of scratch reuse, failed decodes and later translation. Portable emitted words and the cache identity are unchanged. The add-chain workload compiles 626 native-only blocks, which now share one decode allocation. The checked-memory fixture compiles 501 blocks without retained instruction arrays. These counts describe the code path and its allocations. System allocator calls and footprint changes were outside this experiment. The native regression verifies both decode and publication failure before retry, then executes the previously cached helper with exact results.

Seven alternating fresh-process pairs used baseline `b1d5dba3e`, native Fat LTO, ten warmups and 201 samples. One-minute load fell from 27.57 to 25.24. All four original guest checks passed in both variants. Each timing cell gives the median of seven per-process percentiles in microseconds.

| Workload, cold DBT | Baseline p50 / p95 / p99 | Reused buffer p50 / p95 / p99 | Median paired p50 change |
| --- | ---: | ---: | ---: |
| Add chain | 958.83 / 1,069.04 / 1,237.38 | 946.67 / 1,062.21 / 1,232.38 | −1.16% |
| Checked memory | 1,020.54 / 1,133.58 / 1,312.38 | 1,004.04 / 1,129.00 / 1,311.75 | −1.13% |
| CPU frame loop | 486.42 / 519.08 / 584.04 | 489.25 / 521.38 / 596.54 | +0.59% |
| Crypto loop | 97.25 / 110.71 / 121.71 | 96.88 / 112.00 / 122.42 | −0.04% |

Five fresh pairs at one-minute load 24.70–25.63 repeated the add-chain and checked-memory cases. Cold paired p50 fell 0.41% and 0.96%, respectively. Checked-memory cold p99 rose from 1,803.00 to 2,629.96 µs. Separate one-pass decode timing was noisy in the repeat. The result supports reduced allocation churn and small median improvements on these cold workloads. It leaves broad throughput and tail-latency gains unestablished.

### Link reuse across packed floating-point helpers

The ARM64 translator keeps the verified link epoch across successful legacy `ADDPS` and `MULPS` instructions with register sources. Both forms still use the precise shared x86 arithmetic and its floating-point status handling. A prior code-writing store or a helper fault stops the chain. Memory-source forms continue through the conservative helper. The exact linked loop regression checks packed lane results, guest flags, instruction counts and link activity. The self-modifying guest regression executes the register helper after a write into linked code and verifies that the rewritten instruction runs on the next visit. The native floating-point suite checks unmasked exceptions and faulting memory operands.

Seven alternating fresh-process pairs compared baseline `9c8e06416` with the candidate using the same ARM64 Fat LTO build, 201 timed samples and ten warmups per group. The M1 Max ran on battery with one-minute load from 20.53 to 19.51. All guest checks passed. Each timing cell gives the median of seven per-process percentiles in microseconds.

| Workload and phase | Baseline p50 / p95 / p99 | Candidate p50 / p95 / p99 | Median paired p50 change |
| --- | ---: | ---: | ---: |
| Packed floating-point loop, cold | 254.79 / 278.96 / 420.54 | 204.62 / 229.83 / 297.00 | −19.68% |
| Packed floating-point loop, warm | 243.04 / 258.38 / 627.21 | 195.25 / 207.79 / 247.08 | −19.93% |
| CPU frame loop, cold | 561.42 / 617.54 / 3,039.12 | 463.42 / 499.62 / 1,442.67 | −17.55% |
| CPU frame loop, warm | 541.67 / 601.17 / 2,853.29 | 444.08 / 475.04 / 1,195.38 | −17.76% |
| Branch control, warm | 15.50 / 16.29 / 17.00 | 15.46 / 16.33 / 16.92 | 0.00% |
| Crypto control, warm | 99.96 / 105.50 / 115.75 | 99.38 / 105.04 / 151.42 | −0.62% |

The packed loop still retired 4,007 guest instructions and called 2,001 shared helpers. Warm dispatcher entries fell from 1,001 to three while followed links rose from zero to 998. The CPU frame loop retired 17,469 guest instructions and called 1,921 helpers in both builds. Its warm dispatcher entries fell from 5,821 to 3,845 while followed links rose from zero to 1,976. Five more pairs with native branch publication lowered warm paired medians 20.24% and 18.14%. Three pairs with linking disabled showed 0.27% and 0.13% warm changes, respectively, and identical dispatcher counts. The linked gains are for the authored CPU workloads. The crypto control's warm p99 rose in the main series. The subsequent ARM64 release verified 120 exact frames in the original offscreen Metal guest, including 90 timed frames under the modeled 8 GiB profile and 1 MiB JIT ceiling.

## ARM64 AES round execution

A three-second native stack sample of the original crypto loop recorded 2,152 main-thread samples. The scalar AES substitution, mix and AES helper accounted for 906 top-of-stack samples. The runtime now uses ARM64 AES instructions for the four guest AES round variants when the feature is present. It applies the guest round key after the optional column mix, following the x86 order. The shared interpreter and DBT helper takes the same guest operands. The portable round handles targets without the feature. [Intel AES instruction definitions](https://www.intel.com/content/www/us/en/developer/articles/technical/advanced-encryption-standard-instructions-aes-ni.html) · [Arm AES intrinsics](https://arm-software.github.io/acle/neon_intrinsics/advsimd.html#aes) · [Rust feature detection](https://doc.rust-lang.org/std/arch/macro.is_aarch64_feature_detected.html)

Five alternating pairs compared the round change with `2c79a1c085d17dd7fe64c503a7602c2e7b263e2e`. Each sample group used 201 samples and ten warmups with fat LTO. Both variants executed 7,009 guest instructions and agreed on fixture output, emitted native code metrics and dispatcher counters. One-minute host load ranged from 29.82 to 30.50 on the ten-logical-CPU M1 Max. Each table cell shows the median of the five reported percentiles in microseconds.

| Authored crypto loop | Scalar p50 / p95 / p99 | ARM64 AES p50 / p95 / p99 | Median paired p50 change |
| --- | ---: | ---: | ---: |
| Interpreter | 570.71 / 1,501.63 / 2,393.54 | 427.71 / 1,158.46 / 1,731.75 | −24.93% |
| Cold DBT | 274.92 / 712.96 / 1,325.83 | 126.67 / 304.92 / 757.58 | −53.85% |
| Warm DBT | 260.54 / 521.58 / 971.79 | 114.25 / 230.50 / 641.13 | −56.15% |

Crypto p50 improved in all five pairs for each mode. The branch-loop control recorded a flat paired cold p50 and 0.59% lower paired warm p50. Branch p99 varied widely. The native intrinsic matched the portable helper across 260 input pairs in all four operations. Twenty-five legacy vector tests, 23 AVX tests and one compiled PE crypto fixture passed. The pre-existing known-answer test verifies literal expected bytes through both engines independently of their shared round implementation.

### ARM64 carry-less multiplication

After the AES change, carry-less multiplication accounted for 246 of 2,181 sampled main-thread stack leaves in the same authored crypto loop. The shared helper now uses ARM64 `PMULL` when the required Rust AES and Advanced SIMD features are available. The operation returns the full polynomial product and retains the existing guest immediate selection and portable implementation. ARM64 release disassembly contains `pmull`. The direct native test covered all 4,096 pairs of monomial inputs and all 256 immediate values. Independently authored legacy vector, AVX and compiled PE fixtures exercised literal results and fault behavior. [Intel instruction reference](https://cdrdv2-public.intel.com/782151/253667-sdm-vol-2b.pdf#page=245) · [Arm polynomial intrinsics](https://arm-software.github.io/acle/neon_intrinsics/advsimd.html#polynomial-multiply) · [Rust intrinsic contract](https://doc.rust-lang.org/core/arch/aarch64/fn.vmull_p64.html)

Two five-pair series compared this change with `b9f31ddcb304b3bf1e42570bcabc58e69f4c97b7` on the same fixtures, with 201 samples and ten warmups per group. Crypto p50 improved in all ten pairs for each mode. The busy host's one-minute load was 37.17–42.22 in the first series and 30.24–31.31 in the repeat. Both variants completed the same guest instructions and produced the same output. Some cold translations varied by four emitted bytes.

| Authored crypto loop | First series paired p50 change | Repeat scalar p50 / p95 / p99 µs | Repeat ARM64 p50 / p95 / p99 µs | Repeat paired p50 change |
| --- | ---: | ---: | ---: | ---: |
| Interpreter | −6.31% | 415.25 / 437.33 / 525.29 | 389.67 / 411.96 / 497.25 | −6.24% |
| Cold DBT | −19.79% | 120.71 / 133.54 / 143.04 | 96.25 / 111.13 / 130.58 | −20.15% |
| Warm DBT | −21.70% | 112.71 / 118.13 / 130.21 | 87.79 / 92.88 / 97.38 | −22.04% |

Cold p99 rose 159.70% on the median paired ratio in the first series and fell 13.18% in the repeat. The branch control also showed large tail movement in the earlier series, while its warm median was flat in both. The repeat confirmed the median improvement under the lower background load. The first run's latency-tail variation remains unexplained.

## Hosted worker memory samples

Two native M1 Max runs used identical original 4×3 guest input and verified 120 exact frames per configuration, including 90 timed frames. The memory report was collected in each separate Metal API and shader validation worker. The timed workers had validation and the ledger disabled. `8gib` used the explicit `--jit-cache-mib 1` setting. Both configurations executed the same guest and compiled the same quantity of native code.

| Worker metric in bytes | `auto` | `8gib`, 1 MiB JIT |
| --- | ---: | ---: |
| Guest occupied virtual union, sampled peak | 1,074,256 | 1,074,256 |
| JIT hard mapping capacity | 134,217,728 | 1,048,576 |
| JIT occupied code, sampled peak | 30,500 | 30,500 |
| JIT retained guest source and decoded arrays, respectively | 1,207 / 1,400 | 1,207 / 1,400 |
| Worker charged footprint, sampled peak | 136,610,776 | 136,463,320 |
| Worker resident size, sampled peak | 120,242,176 | 120,078,336 |
| Metal device allocation, first / sampled peak | 18,087,936 / 24,723,456 | 18,087,936 / 24,723,456 |
| System swap used, first / last | 1,677,524,992 / 1,677,524,992 | 1,677,524,992 / 1,677,524,992 |

Each validation worker recorded four host observations and two guest samples. The native device reported a recommended working set of 26,800,603,136 bytes, a maximum buffer length of 20,100,448,256 bytes, unified memory, Apple family 7 and Metal 4 family support through `supportsFamily`. System compressor storage decreased by about 4.7 MiB during the auto sample and 1.9 MiB during the smaller-cap sample. This counter includes activity from other processes. No OS pressure notification reached either worker during sampling. The sampled footprint difference across two runs cannot establish a capacity saving. Driver validation accounts for a different measurement configuration than the earlier worker-targeted Metal System Trace. Compare device counts only under matching validation settings. See [field definitions](memory-ownership.md#hosted-worker-report).

The final ARM64 worker cross-check reported argument-buffer Tier 2, BC texture compression, 1,024 threads per axis and 32 KiB of threadgroup memory. All four fields and the advisory working-set value matched an independent native Objective-C SDK probe. The same release run verified 120 exact Metal frames, including 90 timed frames. These are device capability readings. An individual compute pipeline determines its own total threadgroup limit. [Device dimensions](https://developer.apple.com/documentation/metal/mtldevice/maxthreadsperthreadgroup) · [Pipeline total limit](https://developer.apple.com/documentation/metal/mtlcomputepipelinestate/maxtotalthreadsperthreadgroup)

## Authored offscreen frame copies

The 4×3 guest issues one offscreen draw and requests guest readback. The renderer is synchronous for that path. The table gives logical byte counts from the executed path and verified dimensions. Physical memory transactions, driver copies and display scanout fall outside these counts.

| Step in one authored frame | Logical bytes | Accounting scope |
| --- | ---: | --- |
| Guest positions read by preflight and decode | 96 | The same 48-byte position range is read twice. |
| Native position and color buffer initialization | 96 | Two 48-byte CPU-to-Metal `newBufferWithBytes` copies. |
| Completed Metal texture readback | 48 | One native `getBytes` for the shared 4×3 target. |
| CPU compositor output and publication | 48 + 48 | Writes its RGBA result to the guest resource shadow and copies it into the published presentation. |
| Explicit guest readback | 48 | CPU shadow to guest memory. |
| Worker frame pipe | 48 + 9 | Raw RGBA and frame header. The supervisor receives the payload into an owned buffer. |

The worker writes the published RGBA slice directly from the validated frame, saving one worker allocation and 48 copied bytes at 4×3 or 16,384 bytes at 64×64. The wire bounds allow up to 262,144 payload bytes per accepted frame. The lab records separate logical readback and worker-pipe bytes. The timing window ends at the frame callback before the worker writes the pipe. [Metal render path](../../crates/metal/src/render.rs) · [Guest renderer](../../crates/loader/src/graphics.rs) · [Worker encoder](../../crates/cli/src/bin/xenora-pe-session/wire.rs)

The ARM64 release worker verified 240 exact frames across auto and the modeled 8 GiB configuration with a 1 MiB JIT ceiling, including 180 timed frames. The validation workers each measured a 144-byte peak of live CPU graphics resource payload and zero after release. That peak is the 96-byte resource shadow and 48-byte render-target shadow. Each profile reported 4,320 logical native texture readback bytes and 4,320 pipe payload bytes for its 90 timed frames, plus 810 header bytes. The exact-pixel 64×64 transport, output disconnect, full-pipe deadline, and native Metal guest-worker tests also passed. The transport change has quantified byte savings. Frame timings end before worker pipe serialization.

### Host-facing binary frame encoding

The supervisor sends a fixed frame header and the received RGBA buffer directly to the host. This removes a second staging vector and full-pixel copy downstream of the worker pipe. Wire fields, bounds, acknowledgements and pipe deadlines are unchanged. The worker-pipe copy saving above applies at a separate transport boundary. [Host encoder](../../crates/cli/src/bin/xenora-pe-session/present.rs)

An isolated ARM64 release witness compiled both encoders from the `332c63cdf` baseline and the candidate. It compared each encoder with independently assembled wire bytes at each resolution. A `System` allocator wrapper counted allocation requests while each encoder wrote 1,024 frames into a preallocated sink, with seven alternating pairs. The counts were identical in every batch. Each baseline frame requested one staging allocation of 16,440 bytes at 64×64 or 262,200 bytes at 256×256. The candidate made zero encoder allocations, removing 16,384 or 262,144 copied pixel bytes, respectively. The witness measures the encoder and excludes Metal, supervisor input, pipe copies and presentation latency.

Six encoder tests and four end-to-end live presentation tests passed. The latter include the 64×64 exact-pixel native Metal guest with API and shader validation enabled. The subsequent ARM64 release run verified 120 exact frames in the 4×3 guest, including 90 timed frames, under the modeled 8 GiB hosted profile with a 1 MiB JIT ceiling.

### macOS app receive-buffer decoding

The macOS app validates the XPF1 frame header directly in its receive buffer. It copies only the validated RGBA range into independent storage for the displayed frame. SHA-256 verification, sequence, dimensions and framing are unchanged. The eliminated Foundation copy contained the 56-byte header and pixels, saving 16,440 bytes at 64×64 and 262,200 bytes at 256×256 per decoded frame. A focused regression retains an early frame as coalesced packets cross the receive-buffer compaction threshold, then finishes a fragmented frame and verifies both sets of pixels. [Foundation subdata copy](https://developer.apple.com/documentation/foundation/data/subdata(in:))

Two ARM64 release decoder binaries used the original wire-format source and identical 64 KiB input chunks. An independent Python generator produced 96 frames per stream and four rotating pixel patterns. Every decoded frame's bytes, digest, sequence, dimensions and timestamp were checked. Each size used seven alternating fresh-process pairs, three warmups per process and 31 timed streams. The one-minute load ranged from 33.39 to 35.34 on the M1 Max. Each table cell gives the median of the seven per-process percentiles in milliseconds for one complete 96-frame stream.

| Resolution | Baseline p50 / p95 / p99 | Updated receiver p50 / p95 / p99 | Median paired p50 change |
| --- | ---: | ---: | ---: |
| 64×64 | 0.908 / 1.006 / 1.044 | 0.865 / 0.981 / 1.088 | −5.12% |
| 256×256 | 13.220 / 14.406 / 14.884 | 12.567 / 13.441 / 13.960 | −4.88% |

Timing includes buffer append, message decode and SHA-256. It excludes process start, input generation, pipe I/O, rendering and display. The first size's p99 increased in this run. Six Swift decoder tests and the explicit native Metal-versus-reference guest presentation test passed. The native test ran with Metal API and shader validation enabled.

### Visible drawable preflight

The authored guest decoder and native renderer were assembled into a local opt-in timing prototype. The Swift test compiled for native ARM64, but its window never passed the visibility guard before launch. Core Graphics reported the connected display asleep and inactive, including after a short wake assertion. No presentation timestamps or latency samples were recorded. Measuring scripted input through Metal's reported presentation requires an awake display and visible app window. Physical HID and panel scanout are separate measurements. [Metal presentation timestamp](https://developer.apple.com/documentation/metal/mtldrawable/presentedtime) · [Core Graphics display observations](https://developer.apple.com/documentation/coregraphics/quartz-display-services)

## Native render-pass boundary experiment

An authored Metal SDK probe renders two disjoint checkerboard draws into one private RGBA8Unorm color attachment. The split path clears and stores in the first encoder, then loads and stores in the second. The merged path clears once, issues both draws in the same encoder and stores once. Both use a single render command buffer and the same prebuilt pipeline and draw inputs. A separate blit after completion checks all pixels against a CPU reference, including the first draw and the clear border. The attachment seeds vary by pair so stale output cannot satisfy the reference. [Apple render-pass load and store actions](https://developer.apple.com/documentation/metal/setting-load-and-store-actions/) · [Metal GPU timestamps](https://developer.apple.com/documentation/metal/mtlcommandbuffer/gpustarttime)

Metal API and shader validation passed five exact pairs each at 64×64 and 17×31. The timing runs used validation off, three fresh processes per resolution, two checked warmup pairs per process and 101 timed pairs with alternating order. All 606 timed pairs passed and returned GPU timestamps. The M1 Max had 32 GiB RAM and used macOS 27.2.1 with the 27.2 SDK. It ran on AC with nominal thermal observations at both endpoints. One-minute load was 33.42–33.66. Each cell gives the median of the three per-process percentiles in microseconds.

| Target and phase | Split p50 / p95 / p99 | Merged p50 / p95 / p99 |
| --- | ---: | ---: |
| 1024² CPU encode | 50.96 / 83.83 / 133.38 | 39.96 / 81.92 / 106.21 |
| 1024² render GPU | 127.25 / 135.87 / 138.87 | 89.92 / 93.42 / 95.08 |
| 1024² host commit to completion | 471.79 / 5,784.75 / 11,676.04 | 507.96 / 5,332.75 / 14,300.42 |
| 1024² verification blit | 374.08 / 4,865.75 / 16,600.79 | 456.92 / 4,789.58 / 6,504.58 |
| 2048² CPU encode | 67.79 / 125.71 / 343.46 | 56.21 / 92.92 / 120.62 |
| 2048² render GPU | 274.17 / 276.75 / 278.50 | 227.42 / 229.21 / 230.25 |
| 2048² host commit to completion | 1,091.29 / 6,669.88 / 16,087.83 | 1,197.12 / 5,597.62 / 9,448.88 |
| 2048² verification blit | 689.50 / 8,284.38 / 17,339.50 | 831.42 / 6,160.50 / 11,848.46 |

The three process medians of the paired render GPU change ranged from −30.25% to −29.81% at 1024² and −17.35% to −16.99% at 2048². Host-observed completion varied in both directions. The command-buffer timestamps include both draws and the complete render command buffer. The comparison removes one explicit attachment store/load boundary and one encoder. Physical bandwidth, guest pass merging across observable attachment uses, and display latency remain unmeasured. The shipping render path is unchanged pending the graphics correctness handoff. [Standalone probe](../../scripts/perf-metal-render-pass.m)

## Native compute pipeline binary archives

The standalone Metal SDK probe compiles 16 original compute pipeline descriptors, serializes a device-built binary archive and loads it in a fresh process. The comparison uses the same source and descriptors and creates the same 16 pipelines without attaching an archive. Archive runs require `MTLPipelineOptionFailOnBinaryArchiveMiss` for all 16 descriptors. An intentionally omitted seventeenth function fails with strict lookup and compiles from source after strict mode is disabled. Every measured process reads back and verifies all 8,192 output words. [Apple device-built archives](https://developer.apple.com/documentation/metal/creating-binary-archives-from-device-built-pipeline-state-objects) · [Strict archive lookup](https://developer.apple.com/documentation/metal/mtlpipelineoption/failonbinaryarchivemiss)

The archive and its strict lookup passed Metal API validation. The no-archive baseline passed both API and shader validation. A trial enabling Shader Validation with the archive missed its first expected function. Apple documents that live shader instrumentation is incompatible with binary archives, and the probe now rejects that combination explicitly. The nine measured pairs used fresh processes in alternating order and both validation layers off. The archive was prepared once before either variant, so the system Metal cache could be warm for both. One-minute load was 41.19 on the M1 Max. The 175,232-byte archive took 6.24 ms to add the descriptors and 82.87 ms to serialize in this one preparation.

| Phase | No explicit archive | Strict archive |
| --- | ---: | ---: |
| Source-library creation, process median | 1.102 ms | 1.271 ms |
| Archive load, process median | — | 0.341 ms |
| Pipeline creation p50 / p95 / p99 across 144 descriptors | 24.83 / 3,222.96 / 6,103.75 µs | 20.67 / 176.25 / 223.04 µs |
| First pipeline creation, process median | 3.626 ms | 0.189 ms |
| All 16 pipeline creations, process median | 4.026 ms | 0.532 ms |
| Archive load plus 16 pipeline creations, process median | 4.026 ms | 0.882 ms |

The pipeline phase including archive load was shorter in all nine pairs. The probe measures source-library creation, archive load and pipeline creation separately. Descriptor construction and GPU verification stay outside the pipeline creation timer. The results characterize this device, compiler and fixture. Startup with a cleared driver cache, archives across devices and OS releases, and shipping Xenora pipeline caching remain open. [Shader Validation scope](https://developer.apple.com/documentation/xcode/validating-your-apps-metal-shader-usage) · [Standalone archive probe](../../scripts/perf-metal-pipeline-archive.m)

## Storage, audio and expanded Metal startup baselines

- **Metal I/O.** Three standalone native test invocations round-tripped 4,202,496 freshly authored bytes and checked every output byte, multiple commands, and completion event value 1. The Zlib/high-priority median was 120.9 ms (86.0–170.7 ms). The LZ4/low-priority median was 1,044.8 ms (952.1–4,333.7 ms) in those runs. Each interval includes temporary file creation, compression, Metal setup and transfer, decode and readback. The codecs used different priorities, and the intervals varied widely on the busy host. This baseline does not provide disk throughput or establish a ranking between codecs.
- **Audio.** The original 24-quantum guest passed its exact PCM witness with the mock clock. The native CoreAudio witness and targeted trace are described below.
- **Metal startup.** The expanded 4,096-word add run checked every output across 30 fresh processes and 100 repeated dispatches. Fresh process wall median was 94.37 ms and p99 was 256.21 ms. Fresh medians were 73.20 ms for device setup, 0.96 ms for Metal library creation and 6.18 ms for pipeline creation. Repeated submit median was 0.284 ms and p99 was 1.512 ms. The repeated same-process library and pipeline phases were zero in the existing lookup path. This is a startup baseline, with the OS caches left intact.

The native ARM64 release binaries were checked with `file`, `lipo` and `otool -L`. The final DBT suite passed 123 active tests, with two manual tests ignored. All 14 pressure and memory stress tests passed, including repeated polling and reclamation with a pending native link. The targeted CPU differential, guest page stress and memory boundary suites passed 16 tests. Both formatting checks retain the same 2,467 baseline hunks.

## Native CoreAudio baseline

The authored 24-quantum guest sends stereo samples through XAudio2 and WASAPI. The native witness checks the mixer output for allowed exact pulse-code modulation (PCM) values, source-frame counts and overlap, then verifies that CoreAudio consumed frames. Three separate native debug runs used an LLDB breakpoint after the test copied the final available diagnostics and before its final assertion. Each run continued and passed. Each snapshot recorded 11,520 stereo frames accepted into the shared ring, 10,240 copied into CoreAudio callback buffers, zero frames zero-filled because the ring ran short, and zero frames refused because it was full.

The snapshot is within the asynchronous shutdown window. The ring counters are independently sampled fields, and a post-drain observation is required for total delivery. Platform audio overloads and transducer latency are separate boundaries. [Apple Audio Unit render callback](https://developer.apple.com/documentation/audiotoolbox/aurendercallback?language=objc) · [Understanding audio workgroups](https://developer.apple.com/documentation/audiotoolbox/understanding-audio-workgroups)

Three fresh ARM64 release processes each passed the same native witness under the installed Audio System Trace template. The 72 hardware abstraction layer (HAL) client I/O procedure intervals and 69 adjacent start gaps were re-derived independently from the launched process and its matching audio thread. The longest interval was the final recorded interval in each trace and is included. The initial debug trace stalled during finalization. A retry with explicit target-output capture completed, followed by all three release traces.

| Pooled release measurement | Count | p50 | p95 | p99 |
| --- | ---: | ---: | ---: | ---: |
| HAL client I/O procedure duration | 72 | 11.792 µs | 33.708 µs | 630.750 µs |
| Adjacent starts within a trace and thread | 69 | 10.666291 ms | 10.684125 ms | 10.691500 ms |

The table uses median p50 and nearest-rank p95 and p99. The interval ends at the instrumented client boundary. Exact Rust callback-body cost, full drain behavior and physical audio latency require separate measurements. [Apple Audio Unit render callback](https://developer.apple.com/documentation/audiotoolbox/aurendercallback?language=objc)

## Prepared-file Metal I/O SDK baseline

The standalone ARM64 SDK probe uses the same authored 4,202,496 decoded bytes for Zlib and LZ4. Five fresh M1 Max processes each prepared one read-only pack per codec and reused one normal-priority serial queue, shared destination and event. Each request loads 64 full 65,536-byte chunks and an 8,192-byte tail. Each process alternated codec order over 24 pairs. The 240 timed requests passed the completion status, event value and exact decoded-byte checks. Eight additional requests passed with Metal validation enabled. The timed groups set `MTL_DEBUG_LAYER=0` and `MTL_SHADER_VALIDATION=0`.

| Phase, pooled p50 / p95 / p99 µs | Zlib | LZ4 |
| --- | ---: | ---: |
| Command encoding | 44.8 / 81.1 / 146.1 | 45.1 / 58.0 / 62.8 |
| Commit to host-observed completion | 3,847.4 / 22,368.6 / 44,903.0 | 1,494.6 / 20,610.1 / 41,990.0 |
| Host readback copy | 128.6 / 375.3 / 468.0 | 134.9 / 201.0 / 265.2 |

Pooled p50 is the median across 120 requests per codec. Tail percentiles use nearest rank. Per-process completion medians ranged from 3.12 to 5.39 ms for Zlib and 1.32 to 1.95 ms for LZ4. Device and queue setup medians were 59.91 and 0.97 ms. The packs occupied 355,104 and 877,330 bytes. The separately timed pack preparations include compression, writes and flush, and prepare Zlib first in each process. The host one-minute load ranged from 39.88 to 42.38 at process endpoints.

Commit-to-completion includes host submission, queue and I/O activity, decoding, callback delivery and the waiting thread resuming. Readback measures a host copy from the shared destination. The probe reuses just-prepared packs and leaves the OS cache intact. These are native SDK measurements for one original payload. Physical disk throughput and Xenora service overhead require separate measurements after the runtime handoff. [Apple Metal resource loading](https://developer.apple.com/documentation/metal/resource-loading) · [Metal I/O command buffers](https://developer.apple.com/documentation/metal/mtliocommandbuffer)

## Native release compiler settings

A clean-build screen used the same `2c79a1c085d17dd7fe64c503a7602c2e7b263e2e` source, Rust 1.100.0 and LLVM 23.1.5. Both variants used the `aarch64-apple-darwin` benchmark profile, one codegen unit, disabled incremental compilation, two Cargo jobs and independent empty target directories. ThinLTO was the sole configured difference. The host one-minute load ranged from 31.73 to 54.25 at build boundaries. Each build ran once, so the elapsed comparison is a screen on this host.

| Benchmark artifact | Fresh build wall seconds | ARM64 binary bytes |
| --- | ---: | ---: |
| Fat LTO | 174.26 | 1,245,632 |
| ThinLTO | 192.98 | 1,339,424 |

Fifteen alternating pairs, with 201 samples and ten warmups per group, passed guest output and work comparisons. The middle of the three paired warm median changes was −0.37% for add chain, +2.27% for checked memory, +0.13% for the CPU frame loop, −0.31% for branches and +10.23% for the crypto loop. The median of the checked-memory p99 measurements was 688 µs with Fat LTO and 3,679 µs with ThinLTO. Heavy background load limits conclusions about latency tails and fresh build cost. The workspace release profile uses Fat LTO.

To reproduce, build from the same clean checkout twice, keeping the release settings fixed apart from `CARGO_PROFILE_BENCH_LTO`:

```sh
for mode in fat thin; do
  CARGO_PROFILE_BENCH_LTO="$mode" CARGO_PROFILE_BENCH_CODEGEN_UNITS=1 CARGO_INCREMENTAL=0 \
    /usr/bin/time -p cargo bench --locked --offline --target aarch64-apple-darwin \
    -j 2 -p xenora-loader --bench dbt_bench --no-run \
    --target-dir "artifacts/phoenix-v68/lto-$mode"
done
```

Pass the two printed binaries to `perf-lab.py` from that checkout with `--rounds 3 --samples 201 --warmup 10 --workload add-chain --workload checked-memory --workload frame-loop --workload branch-loop --workload crypto-loop --build-label release-cgu1-fat-vs-thin`. Both checkout arguments point at the same frozen revision. Record the actual compiler settings alongside the common benchmark label.

### Profile-guided benchmark build

An instrumentation-based profile-guided optimization (PGO) experiment used the same frozen source revision and Fat LTO settings. Training ran the add chain, branch loop and checked-memory fixtures with 31 samples and five warmups each. The native LLVM 23.1.6 `llvm-profdata` merged three profiles with 13,464 functions. Instrumented build, training, merge and profile-use build took 247.76 s, 2.05 s, 0.43 s and 118.91 s respectively in this run. The profile-use binary was 1,335,984 bytes. The training binary was 22,208,928 bytes. [Rust instrumentation PGO](https://doc.rust-lang.org/rustc/profile-guided-optimization.html)

Twelve alternating held-out pairs used 201 samples and ten warmups per group. Guest outputs and instruction counts agreed. Some cold blocks varied by four emitted bytes. One-minute host load ranged from 40.29 to 41.11. The percentages below are medians of the paired changes, with negative values indicating shorter execution.

| Held-out authored workload | Interpreter p50 | Cold DBT p50 | Warm DBT p50 | Warm DBT p99 |
| --- | ---: | ---: | ---: | ---: |
| CPU frame loop | −35.26% | −13.30% | −13.25% | +38.01% |
| Floating-point loop | −22.11% | −1.66% | −1.10% | −34.88% |
| Crypto loop | −25.27% | −2.99% | −1.75% | −54.05% |
| Indirect-call loop | −39.39% | −24.34% | −24.60% | −56.07% |

PGO optimizes the compiled host Rust code. The guest translations produced the same fixture results. The result is a CPU benchmark experiment. The training set omits native rendering, presentation and runtime services, which would be needed before applying this profile to the shipping CLI.

For reproduction, use the same Fat LTO benchmark command and two new target directories. Set `CARGO_ENCODED_RUSTFLAGS="-Cprofile-generate=$profile_dir/raw"` for the first build, where `profile_dir` is absolute. Run the printed binary with `XENORA_DBT_BENCH_WORKLOAD` set in turn to `add-chain`, `branch-loop` and `checked-memory`, `XENORA_DBT_BENCH_SAMPLES=31`, `XENORA_DBT_BENCH_WARMUP=5` and `LLVM_PROFILE_FILE="$profile_dir/raw/%m-%p.profraw"`.

```sh
llvm-profdata merge --failure-mode=any -o "$profile_dir/merged.profdata" "$profile_dir"/raw/*.profraw
llvm-profdata show "$profile_dir/merged.profdata"
```

Build the benchmark again with `CARGO_ENCODED_RUSTFLAGS="-Cprofile-use=$profile_dir/merged.profdata"`. Compare the uninstrumented Fat LTO control and the profile-use binary with `perf-lab.py --rounds 3 --samples 201 --warmup 10 --workload frame-loop --workload fp-loop --workload crypto-loop --workload indirect-call-loop --build-label release-fat-lto-pgo-holdout`, supplying the same frozen checkout for each variant.

## Sustained CPU and system thermal observations

An exploratory run used the release-fat-LTO benchmark at `b9f31ddcb304b3bf1e42570bcabc58e69f4c97b7`. It completed 51 checked invocations over 120.33 wall seconds. Each invocation ran 1,001 samples per interpreter, cold DBT and warm DBT phase. The system had AC power. All 26 observations of Foundation's public system thermal category were nominal. Warm DBT p50/p95/p99 in the first 30 seconds were 477.0/513.2/1,101.3 µs and 476.8/535.6/1,251.8 µs in the last 30 seconds, taking the median reported percentile across the complete chunks in each window. One-minute load moved from 42.22 to 30.20 and used system swap from 7,614.75 to 7,582.75 MiB.

The checked-in runner reproduced the screen across 121.85 wall seconds and 57 exact-work benchmark invocations. All 26 thermal readings were nominal on AC. Early warm DBT p50/p95/p99 were 474.8/517.3/1,120.8 µs and late values were 474.1/505.0/766.6 µs. One-minute load fell from 21.27 to 13.40 and system swap was 7,542.75 MiB at both endpoints. These windows characterize repeat measurements on a changing host workload.

The elapsed window includes fresh launches, interpreter and DBT phases, fixture checks and orchestration. Foundation reports a sampled system category. Energy, physical fanless behavior and frequency limits require separate measurements. [Apple thermal-state contract](https://developer.apple.com/documentation/foundation/processinfo/thermalstate-swift.enum)

### Availability of native power metrics

The installed Instruments **Power Profiler** template refused a local macOS recording while launching the authored ARM64 CPU frame loop. The recording ended with an unsupported-platform error and yielded no power readings. A direct, unprivileged `powermetrics` task-energy sample was refused with a superuser requirement. The local laptop reported battery power during these checks. CPU residency, throughput, and thermal category remain separately measured, and energy per guest step or frame remains open. [Power Profiler platform availability](https://developer.apple.com/documentation/xcode/measuring-your-app-s-power-use-with-power-profiler) · [Apple macOS energy tools](https://developer.apple.com/library/archive/documentation/Performance/Conceptual/power_efficiency_guidelines_osx/MonitoringEnergyUsage.html)

## Remaining bottlenecks

1. **Guest-source verification.** The baseline CPU frame loop spent 444 µs selecting blocks of a 758 µs instrumented execution, versus 314 µs executing native blocks. It verified 54,311 source bytes. The cached-block comparison above addresses readable executable regions without changing guest-mapping interfaces. Further work should measure first-mapping lookup and the remaining bytewise path separately.
2. **Native GPU synchronization.** Existing compute timings make completion wait a priority. Establish equivalent V66.5 draw and presentation fixtures before changing queue or readback policy. Count submissions, copies and retained resources alongside frame times.
3. **Guest memory and staging.** Extend the worker memory report with backing identities beyond sparse XMem, dirty generations and in-flight ownership. Validate eviction and rehydration before adapting budgets to live pressure.
4. **Cold pipeline setup, scheduling and service latency.** Separate device bring-up, pipeline cache warmness, queue interference, storage, audio deadlines and actual presents. This change contains functional input, storage and audio witnesses. Service throughput, energy per instruction, sustained fanless performance and practical Neo memory limits remain unmeasured.

The [Metal scope request](https://github.com/ranveersoni98/Xenora/issues/2434#issuecomment-7534260125) records a measured candidate in the existing compute pool. Exact-size idle output reuse still initializes a temporary vector, then copies 16 KiB for 4,096 output words. The three allocation-phase medians were 6.58–6.90 µs. Correctness requires the original poison or zero contents and the same in-flight ownership rules. Implementation depends on agreement with the hazard and residency owners.

The [external comparison](external-comparison.md) records the relevant third-party reports and their limitations. All Xenora measurements above use original fixtures. They establish local Apple Silicon behavior, with no commercial-title execution or Xbox hardware evidence.

## Native CPU scheduler trace

The installed Instruments System Trace template recorded the original `frame-loop` benchmark on the M1 Max. The target's main-thread state intervals cover 8.006360 seconds from its first observed runnable event through the trace cutoff. An initial 1.021447-second blocked interval precedes that window. The same executable passed all three 6,001-sample phases on the authored workload in a separate correctness-gated run.

| Instruments scheduler state | Time in the recorded window |
| --- | ---: |
| Running | 7,817.598 ms |
| Preempted | 169.961 ms |
| Interrupted | 17.478 ms |
| Runnable | 0.070 ms |
| Blocked | 1.254 ms |

P-core intervals accounted for 7,781.045 ms and E-core intervals for 36.553 ms of running time, using the trace's core labels. Successive running intervals resumed on a different logical core 2,365 times, including 204 class crossings. Instruments annotated 438 preempted intervals as rebalanced from a CPU. Core changes compare adjacent observed execution intervals. Rebalance annotations count a distinct recorded event. The measurement describes one heavily loaded host session and gives a baseline for scheduler work.

## Acceptance evidence and open gates

| Gate | Local evidence | Open scope |
| --- | --- | --- |
| Baseline | Original CPU, Metal compute, offscreen frame, I/O, audio, thermal and scheduler workloads with recorded commands and environment | Idle-host baselines for a broader set of workloads |
| CPU | DBT source verification and invalidation regressions, fewer dispatcher entries with exact packed-float link reuse, shorter cold checked-memory time, and independent AES and carry-less multiply vectors | Scheduler and service attribution across representative guest workloads |
| GPU | Exact native draw/readback witnesses, device allocation trace, logical copy accounting and matched SDK render-pass and pipeline archive timing | Shared compute optimization, descriptor and residency policy, pipeline and render-pass changes after correctness coordination |
| Memory | Per-worker report, sparse physical alias and budget-refusal witnesses, hosted JIT budgets and modeled reclaim and recovery | General backing identity, in-flight rehydration, staging limits and physical memory pressure |
| Hardware | Live M1 Max capability queries cross-checked against the native SDK and modeled 8, 16 and 24 GiB JIT limits | Physical MacBook Neo, M5 Air and broader Apple Silicon measurements |
| User and runtime | Documented opt-in metrics, exact guest frame transport, storage and audio witnesses, and system thermal observations | Physical input-to-display latency, sustained realtime underruns and energy per completed unit of work |
| Delivery | One signed draft with ARM64 release evidence and local merge simulations | Maintainer review, correctness dependency integration and post-integration measurements |

The prior draft revision's ARM64 fixture job passed. Its CPU and build job stopped in the generated metadata step, before compiling or running CPU tests. `generate_rdna2_meta.py --check` reported a missing RDNA2 snapshot. The same command reproduces that error on the clean recovery baseline and on the current draft. The local targeted results above come from separate native runs. [CPU and build job](https://github.com/ranveersoni98/Xenora/actions/runs/48197434125/job/147940775003) · [RDNA fixture job](https://github.com/ranveersoni98/Xenora/actions/runs/48197434125/job/147940774604)

## Reproduction

For the immediate arithmetic comparison, use baseline `332c63cdf` and `--workload add-chain --workload branch-loop --workload checked-memory --workload frame-loop --rounds 7 --samples 201 --warmup 10 --profile`. Repeat the add chain and branch loop with `--rounds 5`.

For the reused decode-buffer comparison, use baseline `b1d5dba3e`, seven pairs on `add-chain`, `checked-memory`, `frame-loop` and `crypto-loop`, then five pairs on the first two. Use the same warmup and sample settings.

For link reuse across the packed helpers, use baseline `9c8e06416` and seven pairs on `fp-loop`, `frame-loop`, `branch-loop` and `crypto-loop`. Repeat `fp-loop` and `frame-loop` with `--linking native --rounds 5` and `--linking off --rounds 3`. Use the same warmup and sample settings.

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


Build and run the standalone native render-pass probe with Metal validation for correctness, then disable validation for timing. The executable emits JSON lines with both variants, exact-output results, render-command timestamps and separate readback timings. A missing GPU timestamp appears as a JSON null.

```sh
mkdir -p artifacts/phoenix-v68
xcrun --sdk macosx clang -O2 -arch arm64 -fobjc-arc -mmacosx-version-min=11.0 \
  -Wall -Wextra -Werror -framework Foundation -framework Metal \
  scripts/perf-metal-render-pass.m -o artifacts/phoenix-v68/metal-render-pass
MTL_DEBUG_LAYER=1 MTL_SHADER_VALIDATION=1 python3 -c \
  'import subprocess,sys; subprocess.run(sys.argv[1:], check=True, timeout=180)' \
  artifacts/phoenix-v68/metal-render-pass 64 64 5
for round in 1 2 3; do
  for extent in 1024 2048; do
    MTL_DEBUG_LAYER=0 MTL_SHADER_VALIDATION=0 python3 -c \
      'import subprocess,sys; subprocess.run(sys.argv[1:], check=True, timeout=180)' \
      artifacts/phoenix-v68/metal-render-pass "$extent" "$extent" 101 \
      > "artifacts/phoenix-v68/render-pass-$extent-$round.jsonl"
  done
done
```

Build the pipeline archive probe, validate the ordinary pipeline path and run explicit archive timing on the same host. Put the archive in a new directory so prior results are kept separate.

```sh
mkdir -p artifacts/phoenix-v68
archive_run=$(mktemp -d "$PWD/artifacts/phoenix-v68/pso.XXXXXX")
xcrun --sdk macosx clang -O2 -arch arm64 -fobjc-arc -mmacosx-version-min=11.0 \
  -Wall -Wextra -Werror -framework Foundation -framework Metal \
  scripts/perf-metal-pipeline-archive.m -o "$archive_run/probe"
MTL_DEBUG_LAYER=1 MTL_SHADER_VALIDATION=1 "$archive_run/probe" baseline
MTL_DEBUG_LAYER=1 MTL_SHADER_VALIDATION=0 "$archive_run/probe" prepare "$archive_run/api.metallib"
MTL_DEBUG_LAYER=1 MTL_SHADER_VALIDATION=0 "$archive_run/probe" archive "$archive_run/api.metallib"
(
  export MTL_DEBUG_LAYER=0 MTL_SHADER_VALIDATION=0
  "$archive_run/probe" prepare "$archive_run/timed.metallib" > "$archive_run/prepare.json"
  for round in 1 2 3 4 5 6 7 8 9; do
    if [ "$((round % 2))" -eq 1 ]; then
      modes='baseline archive'
    else
      modes='archive baseline'
    fi
    for mode in $modes; do
      if [ "$mode" = archive ]; then
        set -- archive "$archive_run/timed.metallib"
      else
        set -- baseline
      fi
      "$archive_run/probe" "$@" > "$archive_run/$round-$mode.json" || exit 1
    done
  done
)
```

To measure the exact-pixel M1 Max guest baselines and verify the host memory profiles:

```sh
CARGO_BUILD_JOBS=2 cargo build --locked --release --target aarch64-apple-darwin \
  -p xenora --bin xenora --bin xenora-pe-session
sh fixtures/pe/authored-session/build-authored-session.sh artifacts/phoenix-v68/authored-session
for profile in auto 8gib 16gib 24gib; do
  python3 scripts/perf-guest-frames.py \
    --session target/aarch64-apple-darwin/release/xenora-pe-session \
    --fixture artifacts/phoenix-v68/authored-session/authored-session.exe \
    --output "artifacts/phoenix-v68/native-frame-$profile" \
    --runs 5 --repeats 10 --memory-profile "$profile" --build-label release-fat-lto
done
sh scripts/perf-memory-stress.sh

python3 scripts/perf-guest-frames.py \
  --session target/aarch64-apple-darwin/release/xenora-pe-session \
  --fixture artifacts/phoenix-v68/authored-session/authored-session.exe \
  --output artifacts/phoenix-v68/ledger-native-8gib-1mib \
  --runs 3 --repeats 10 --memory-profile 8gib --jit-cache-mib 1 \
  --memory-ledger --build-label release-fat-lto
```


Use these targeted commands for the expanded compute startup, native I/O and audio witnesses:

```sh
MTL_DEBUG_LAYER=0 MTL_SHADER_VALIDATION=0 target/aarch64-apple-darwin/release/xenora-bench \
  startup --fixture add --words 4096 --processes 30 --reps 100 \
  --output artifacts/phoenix-v68/gpu-startup-expanded
CARGO_BUILD_JOBS=2 cargo test --locked --release --target aarch64-apple-darwin \
  -p xenora-streaming --features gpu-tests --test native_metal_io \
  metal_io_reads_original_multimegabyte_assets_for_both_codecs -- --exact --nocapture
XENORA_AUDIO_OUTPUT=coreaudio CARGO_BUILD_JOBS=2 cargo test --locked \
  --target aarch64-apple-darwin -p xenora-loader --test guest_audio_stream \
  guest_sustains_both_audio_apis_on_native_output -- --ignored --exact
```

Use the actual native witness for audio timing. The printed Cargo executable must be the ARM64 release test binary. Read the launched PID from each trace's table of contents and resolve table-local XML references before filtering the HAL client table to that PID, its audio thread and `IOProc` records. Compute start gaps within each process and thread.

```sh
CARGO_BUILD_JOBS=2 cargo test --locked --release --target aarch64-apple-darwin \
  -p xenora-loader --test guest_audio_stream --no-run
audio_test=/path/to/printed/guest_audio_stream
for round in 1 2 3; do
  trace_root="$PWD/artifacts/phoenix-v68/audio-native-$round"
  xcrun xctrace record --template 'Audio System Trace' --time-limit 12s --no-prompt \
    --env XENORA_AUDIO_OUTPUT=coreaudio --target-stdout "$trace_root.stdout" \
    --output "$trace_root.trace" --launch -- "$audio_test" \
    guest_sustains_both_audio_apis_on_native_output --ignored --exact --nocapture --test-threads=1
  xcrun xctrace export --input "$trace_root.trace" --toc --output "$trace_root.toc.xml"
  xcrun xctrace export --input "$trace_root.trace" \
    --xpath '/trace-toc/run[@number="1"]/data/table[@schema="audio-hal-client-io-cycle-ioproc"]' \
    --output "$trace_root.ioproc.xml"
done
```

To inspect the ring counters separately, build the test without `--release` so LLDB can read `native` at the final assertion. Continue past the breakpoint and verify the test's successful exit.

```sh
xcrun lldb --batch \
  -o 'settings set target.env-vars XENORA_AUDIO_OUTPUT=coreaudio' \
  -o 'breakpoint set --file guest_audio_stream.rs --line 114' \
  -o run -o 'frame variable native' -o continue \
  -- /path/to/debug/guest_audio_stream guest_sustains_both_audio_apis_on_native_output \
  --ignored --exact --nocapture --test-threads=1
```

Run the standalone SDK Metal I/O probe on macOS 14 or newer. Keep the validation run separate from the timing processes. Each process has a wall timeout as well as an internal completion timeout.

```sh
mkdir -p artifacts/phoenix-v68
xcrun --sdk macosx clang -O2 -arch arm64 -fobjc-arc -mmacosx-version-min=14.0 \
  -Wall -Wextra -Werror -framework Foundation -framework Metal \
  scripts/perf-metal-io.m -o artifacts/phoenix-v68/perf-metal-io
env MTL_DEBUG_LAYER=1 MTL_SHADER_VALIDATION=1 /usr/bin/arch -arm64 /usr/bin/python3 -c \
  'import subprocess, sys; subprocess.run(sys.argv[1:], check=True, timeout=180)' \
  artifacts/phoenix-v68/perf-metal-io 4 > artifacts/phoenix-v68/metal-io-validation.jsonl
for round in 1 2 3 4 5; do
  env MTL_DEBUG_LAYER=0 MTL_SHADER_VALIDATION=0 /usr/bin/arch -arm64 /usr/bin/python3 -c \
    'import subprocess, sys; subprocess.run(sys.argv[1:], check=True, timeout=180)' \
    artifacts/phoenix-v68/perf-metal-io 24 > "artifacts/phoenix-v68/metal-io-prepared-$round.jsonl"
done
```

Run the opt-in sustained CPU screen with a native release-fat-LTO benchmark built from the supplied clean checkout. New benchmark invocations may start for 120 seconds. The final invocation has a 30-second timeout, followed by sampler cleanup and an endpoint reading.

```sh
mkdir -p artifacts/phoenix-v68
xcrun --sdk macosx clang -arch arm64 -mmacosx-version-min=11.0 -fobjc-arc \
  -Wall -Wextra -Werror -framework Foundation scripts/perf-host-thermal.m \
  -o artifacts/phoenix-v68/perf-host-thermal
/usr/bin/arch -arm64 /usr/bin/python3 scripts/perf-sustained.py \
  --binary /path/to/release/dbt_bench --checkout /path/to/clean/checkout \
  --thermal-sampler artifacts/phoenix-v68/perf-host-thermal \
  --output artifacts/phoenix-v68/sustained-thermal
```

The runner captures executable hashes, the clean checkout revision and declared build mode. Preserve the actual build command with that evidence. The summary records the system power-source line and omits the battery identifier.

Capture the scheduler baseline with the installed System Trace template. Export each table separately. The table-local XML references resolve to the thread and process definitions in the corresponding export. Read the benchmark PID from the trace table of contents, filter to that PID and its main thread, and add contiguous interval durations by state from the first observed runnable event. The context-switch export checks the counts and supplies the CPU scheduling details.

```sh
xcrun xctrace record --template 'System Trace' --time-limit 8s \
  --output "$PWD/artifacts/phoenix-v68/authored-cpu-system.trace" \
  --env XENORA_DBT_BENCH_WORKLOAD=frame-loop --env XENORA_DBT_BENCH_SAMPLES=6001 \
  --env XENORA_DBT_BENCH_WARMUP=10 --launch -- /path/to/release/dbt_bench
xcrun xctrace export --input artifacts/phoenix-v68/authored-cpu-system.trace --toc \
  --output artifacts/phoenix-v68/authored-cpu-system-toc.xml
for schema in thread-state context-switch; do
  xcrun xctrace export --input artifacts/phoenix-v68/authored-cpu-system.trace \
    --xpath "/trace-toc/run[@number='1']/data/table[@schema='$schema']" \
    --output "artifacts/phoenix-v68/authored-cpu-$schema.xml"
done
```

Keep raw logs and Instruments captures under ignored `artifacts/`. These may contain local paths and host process details. The benchmark process runs only repository-authored workloads and uses temporary authored data. Exported comparisons can share the workload parameters, binary hashes and timing summaries above without shipping guest images or traces.
