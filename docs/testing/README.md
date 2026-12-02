# Testing and acceptance

- [Vertical acceptance](acceptance.md) — Original guest workloads for milestones V1 to V8, how to run them and what is still blocked.
- [AMD RDNA2 desktop GPU (gfx1030) form acceptance](shader-form-acceptance.md) — Rule and evidence required to promote a form from local results to `fixture verified`.
- [Test inventory comparison](test-inventory.md) — Detect missing or newly ignored Cargo tests across commits.
- [Persistent resource and translated rendering acceptance](x9-acceptance.md) — Native ARM64 results and unsupported cases.
- [X1 prototype retirement](x1-retirement.md) — Coverage map and preserved fixtures from the retired standalone experiment workspace.
- [Baseline acceptance](phase-02-baseline.md) and [Phase 01 assurance](phase01-assurance.md) — Candidate-specific evidence.
- [Historical checkpoints](historical-checkpoints.md) — Superseded Phase 01, Phase III, infrastructure and Phase 02 research evidence, with its original limitations.
- [Independent reviews](review-log.md) — Review findings and acceptance records.
- [Mutation testing](mutation.md) and [benchmark protocol](benchmarks.md) — Sensitivity and timing requirements.
- [Infrastructure QA tooling](infrastructure/README.md) — Advisory orchestration, PR validation, benchmark analysis and release checks.

## Optional AMD64 arithmetic cross-check

On Apple Silicon, run the Tiny Code Generator (TCG) in a native
`qemu-system-x86_64` with Clang, `llvm-objcopy`, Python 3.9 or newer and the
ARM64 Rust toolchain on the host. If LLVM is outside `PATH`, set `LLVM_CLANG`
and `LLVM_OBJCOPY` to the executables. Set `QEMU_SYSTEM_X86_64` to select a
different QEMU executable and `XENORA_QEMU_DATA_DIR` when it needs an explicit
firmware data directory.

```sh
sh scripts/check-cpu-qemu-tcg.sh
```

The script starts QEMU with TCG, the `qemu64` CPU, the `pc-q35-8.2` machine
and networking disabled. It boots an original Multiboot image with five
32- and 64-bit register `ADC` cases. Xenora's interpreter and dynamic binary
translator (DBT) run the bytes extracted from that same linked image. Each
engine is compared independently with public manual expectations for the full
destination and source registers, the six defined arithmetic flags, the
stored result and its surrounding guard words. The report counts mismatches
against the manual and disagreements against QEMU independently. [AMD64
Application Programming, §3.1](https://docs.amd.com/v/u/en-US/24592_3.24) ·
[AMD64 General-Purpose Instructions,
ADC](https://docs.amd.com/v/u/en-US/24594_3.37) · [QEMU system
invocation](https://www.qemu.org/docs/master/system/invocation.html)

Each run records the revision, host, emulator version, command, linked
libraries, artifact hashes and comparisons in an ignored
`artifacts/qemu-tcg/run.*` directory. The local pilot on Apple M1 Max with
macOS 27.2.1 and QEMU 11.1.3 passed all five cases in all three engines. QEMU
supplies supplemental software evidence. The pilot leaves other instruction
forms and hardware behavior unverified. It runs only when requested.

## Native guest performance baseline

The `dbt_bench` CALL/RET workload executes 3,000 guest calls and checks
15,003 retired instructions, the result register, loop counter and restored
stack. The commands below run the same original bytes with direct links enabled
and disabled.

```sh
MTL_DEBUG_LAYER=0 MTL_SHADER_VALIDATION=0 \
  XENORA_DBT_BENCH_WORKLOAD=call-return-loop \
  XENORA_DBT_BENCH_LINKING=paired \
  XENORA_DBT_BENCH_SAMPLES=100 XENORA_DBT_BENCH_WARMUP=10 \
  XENORA_DBT_BENCH_BUILD_LABEL=bench \
  XENORA_DBT_BENCH_JSON=artifacts/call \
  cargo bench --locked -j 4 -p xenora-loader --bench dbt_bench
XENORA_DBT_BENCH_COMPARE=artifacts/call.off.json,artifacts/call.on.json \
  cargo bench --locked -j 4 -p xenora-loader --bench dbt_bench
```

Each paired round executes both modes and alternates their order in the next
round. Exports append `.off.json` and `.on.json` to the supplied path. The
separate `on` and `off` modes remain available.

Set `XENORA_DBT_BENCH_PROFILE=1` to include a separately instrumented cold and
warm execution. Translation timing is part of block selection, and native
dispatch timing includes checked memory helpers. Dispatcher hit rate measures
lookups that reach Rust. Links followed in native code are counted separately.

An exploratory run against translator revision `f3dbcd58e` used an Apple M1
Max with macOS 27.2.1, Rust 1.100.0, the bench profile, AC power and validation
layers off. The machine had substantial concurrent load, so repeat interleaved
runs on an idle host before drawing elapsed-time conclusions. Both modes
passed the guest checks in separate runs of 11 measured samples after two
warm-up samples, before the paired mode was added.

| Warm DBT metric | Links off | Links on |
| --- | ---: | ---: |
| Median µs | 402.834 | 158.750 |
| Interquartile range µs | 13.021 | 7.666 |
| Median million guest instructions/s | 37.24 | 94.51 |
| Native dispatches in last sample | 9,001 | 3,004 |
| Native links followed in last sample | 0 | 5,997 |
| Dispatcher hits / lookups in last sample | 9,001/9,001 | 3,004/3,004 |

These modes measure the static linking already present in that translator. The
benchmark candidate changes measurement and coverage only.

A subsequent alternating run on translator base `5fa288ebf` recorded 100
samples per mode after 10 warm-up rounds, on the same M1 Max with validation
off and AC power. The one-minute host load average was 6.82. The interpreter
control medians differed by 0.13%. Warm DBT medians were 380.625 µs (IQR
7.197 µs, 39.42 million instructions/s) with links off and 154.292 µs (IQR
3.041 µs, 97.24 million instructions/s) with links on. The checked dispatch
and link counts matched the table above. The native execution is local class
A evidence for these synthetic runs. Host load limits elapsed-time conclusions.

The merged native-branch publication path is experimental. The same benchmark
can compare it with the default indirect-link path by alternating their order
each round:

```sh
MTL_DEBUG_LAYER=0 MTL_SHADER_VALIDATION=0 \
  XENORA_DBT_BENCH_WORKLOAD=call-return-loop \
  XENORA_DBT_BENCH_LINKING=native-paired \
  XENORA_DBT_BENCH_SAMPLES=100 XENORA_DBT_BENCH_WARMUP=10 \
  XENORA_DBT_BENCH_BUILD_LABEL=bench \
  XENORA_DBT_BENCH_JSON=artifacts/call-native \
  cargo bench --locked -j 4 -p xenora-loader --bench dbt_bench
XENORA_DBT_BENCH_COMPARE=artifacts/call-native.on.json,artifacts/call-native.native.json \
  cargo bench --locked -j 4 -p xenora-loader --bench dbt_bench
```

Use `native` to run the experimental mode alone. The export includes the
publication-mode flag and counts successful branch-site publications separately
for the last cold and warm samples. The publication count includes successful
retargets, and native links followed count all links taken without a dispatcher
return. The warm sample reuses the cache and may follow published branches
without publishing any new sites. Older version-1 JSON exports remain
readable, with missing publication metadata reported as unknown.

An exploratory alternating run on translator base `098efeb4d` used the M1 Max,
macOS 27.2.1, Rust 1.100.0, the bench profile, AC power and validation off.
It ran 100 checked samples per mode after 10 warm-up rounds for each workload.
The one-minute host load approached 100 during the run. The table reports
warm DBT wall time and the counters from the last checked sample.

| Workload and metric | Indirect links | Native publication |
| --- | ---: | ---: |
| CALL/RET median µs (IQR) | 193.229 (2.125) | 194.480 (3.666) |
| CALL/RET median million instructions/s | 77.64 | 77.14 |
| CALL/RET dispatches / links followed | 3,004 / 5,997 | 3,004 / 5,997 |
| CALL/RET cold / warm publications | 0 / 0 | 4 / 0 |
| Branch loop median µs (IQR) | 13.500 (0.166) | 14.333 (0.166) |
| Branch loop median million instructions/s | 740.89 | 697.83 |
| Branch loop dispatches / links followed | 3 / 4,998 | 3 / 4,998 |
| Branch loop cold / warm publications | 0 / 0 | 3 / 0 |

The interpreter control medians differed by 0.14% and 0.01%, respectively.
The native path's CALL/RET cold and warm medians were 1.23% and 0.65% longer,
both within the larger IQR of their respective series. The branch-loop cold
and warm medians were 7.98% and 6.17% longer, both outside the larger IQR.
Both modes retained the same dispatch and link counts. These are local
class A synthetic execution observations under substantial concurrent load.
An idle-host run is needed for a stable elapsed-time conclusion.

Three compute and control-flow workloads use the same correctness gate and JSON
format. `fp-loop` runs 1,000 packed binary32 additions and multiplications by
one, checking all four lanes, final RAX and MXCSR. `crypto-loop` performs 1,000
AES round pairs and carry-less polynomial products and checks the intermediate
AES state and each final result. `indirect-call-loop` performs 3,000 register-
indirect calls and returns, checking exact retirement, the stack pointer and
final accumulator. Select one with `XENORA_DBT_BENCH_WORKLOAD`, for example:

```sh
XENORA_DBT_BENCH_WORKLOAD=fp-loop XENORA_DBT_BENCH_SAMPLES=101 \
  XENORA_DBT_BENCH_BUILD_LABEL=bench XENORA_DBT_BENCH_JSON=artifacts/fp-loop.json \
  cargo bench --locked -j 4 -p xenora-loader --bench dbt_bench
```

The experimental return and indirect prediction can be selected with
`XENORA_DBT_BENCH_LINKING=predicted`. `predicted-paired` alternates ordinary
linking with prediction, exporting `.on.json` and `.predicted.json`. Each
sample still checks the same guest results and instruction count.

The `polymorphic-loop` workload alternates two register-indirect jump
targets from one site, with 8,005 retired instructions and a final RAX of
1,500. Select `XENORA_DBT_BENCH_LINKING=hash` to add the bounded RIP hash
lookup to return prediction, or `hash-paired` to alternate predicted and hash
modes. The exports report the four RIP hash counters for cold and warm runs.

The `frame-loop` workload runs 60 synthetic CPU frames with 32 indirect
update calls per frame. Each update performs paired integer arithmetic and
an exact packed binary32 addition. The gate checks 17,469 retired guest
instructions, the two accumulators (7,680 and 11,520), both loop counters,
all vector lanes, MXCSR and the restored stack. The report and JSON include
average CPU time per synthetic frame (the corresponding median complete
sample divided by 60, including setup) and dispatcher returns per frame.
This measures the authored CPU loop without rendering or presentation.

The `compare-loop` workload alternates two static CMP/Jcc successors whose
first instructions overwrite all six arithmetic flags. The 3,000 iterations
retire exactly 19,504 instructions and leave RAX at 4,500, RCX and RDX at
zero, a balanced stack and the final zero/even-parity flags. It isolates
conditional-edge workloads with the same correctness gate. The report and
JSON include `flag_spills_elided` for complete CMP flag writebacks avoided
on verified linked edges.

The `gpr-cache-loop` and `xmm-cache-loop` workloads each perform 2,000
updates of four dependent accumulators within 1,000 iterations. The scalar
loop retires 11,006 instructions and checks RAX 2,000, RBX 2,001,000, RDX
1,335,334,000 and R8 668,668,500,500, with a terminal CMP/Jcc and a balanced
stack. The packed integer loop retires 10,010 instructions and checks all
four lanes of XMM0–3 against the same closed-form sums modulo 2^32, the
read-only all-one vector, RAX, RCX, flags and MXCSR. Each measured sample
checks the original guest results.

Run the same workload and build configuration on an idle host for a baseline
and candidate comparison. The fallback count is per fully checked guest run.
Each workload is an original synthetic PE32+ program.

Native eligibility can be reproduced from the checked-in LLVM instruction
corpora with:

```sh
cargo test --locked -j 4 -p xenora-loader --test dbt_native_inventory -- --nocapture
```

On Apple M1 Max, the eight corpora contain 8,463 decoded fixture rows. At
`b73c02d12`, 1,494 rows were native-eligible and 142 of the 400 operation
identifiers had at least one eligible fixture. The expanded translator reports
3,174 eligible rows and 251 eligible operation identifiers, comprising 123
identifiers with only eligible observed rows and 128 with mixed eligible and
shared rows. Of 919 declared form IDs, 441 have an eligible observed row.
292 rows are eligible for a guarded native route and can use shared semantics
at runtime. Twenty-two operation identifiers and 37 form IDs lack a row in
these corpora. These counts describe the observed decoded fixtures, with
runtime hardware feature detection. They do not establish exhaustive x86
encoding coverage or zero runtime fallbacks.

Initial local release counter validation used an Apple M1 Max running macOS
27.2.1 with Rust 1.100.0 (`aarch64-apple-darwin`), three checked samples after
one warmup per mode, and profiling and validation disabled. The host was
under concurrent load.

| Checked execution counter | `b73c02d12` benchmark baseline | Expanded translator |
| --- | ---: | ---: |
| FP loop fallbacks / 4,007 retired instructions | 2,001 | 0 |
| Crypto loop fallbacks / 7,009 retired instructions | 3,000 | 0 |
| Indirect CALL warm dispatches / 15,004 retired instructions | 6,003 | 5 (prediction enabled) |
| Add-chain cold emitted native bytes / 10,002 retired instructions | 305,168 | 267,672 |

The paired polymorphic jump workload retired 8,005 instructions per run.
Ordinary return/site prediction needed 1,004 warm dispatches. With the RIP
hash enabled, it needed six, with 501 hash probes, 499 followed targets, six
insertions and zero evictions. Both modes produced the exact guest result.
These local class A synthetic execution counters establish fallback and
dispatch behavior. An idle-host comparison is required for throughput claims.

Local verification of the expanded translator on this host passed the full
`cargo test --locked -j 4 -p xenora-loader --no-fail-fast` suite with 2,854
passes, zero failures and 29 ignored tests. The separate native inventory
case and all 24 benchmark harness tests passed. Formatting, strict loader
Clippy and dependency and claims audits passed. The loopback service tests
ran with local networking available. The 354 test executables in the full
suite were verified as Mach-O arm64 with `file`, `lipo` and `otool`.
Independent project acceptance remains pending.

A subsequent release comparison used the benchmark-only revision
`fe1e759c8` over the frozen loader base `b73c02d12` and the integrated
translator `7109e0b1b`. Both clean checkouts used 101 measured samples and
10 warmups per mode, with the same Apple M1 Max, macOS 27.2.1,
Rust 1.100.0, bench profile, AC power and validation disabled. The one-minute
host load averages immediately before and after the comparison were 76.20
and 79.87. The execution gate checked every sample. Seven pairs of JSON
exports passed the benchmark's metadata comparison.

| Synthetic workload | Baseline warm median µs (IQR) | Candidate warm median µs (IQR) | Baseline / candidate MIPS | Warm fallbacks | Warm dispatches |
| --- | ---: | ---: | ---: | ---: | ---: |
| FP loop | 257.916 (35.167) | 51.333 (0.375) | 15.54 / 78.06 | 2,001 / 0 | 1,001 / 3 |
| Crypto loop | 369.458 (5.500) | 10.375 (0.375) | 18.97 / 675.57 | 3,000 / 0 | 1,001 / 3 |
| Indirect CALL loop | 357.041 (12.458) | 71.208 (0.875) | 42.02 / 210.71 | 0 / 0 | 6,003 / 5 |
| CPU frame loop | 614.541 (7.333) | 98.750 (1.083) | 28.43 / 176.90 | 1,921 / 0 | 5,821 / 7 |
| Add chain | 227.416 (6.250) | 226.584 (12.000) | 43.98 / 44.14 | 0 / 0 | 626 / 626 |
| Branch loop | 13.542 (0.291) | 12.667 (0.209) | 738.59 / 789.61 | 0 / 0 | 3 / 3 |

The indirect CALL and CPU frame candidates use opt-in prediction; the other
candidate rows use ordinary linking. The CPU frame loop's warm time averaged
10.242 µs and 1.646 µs per synthetic frame, including setup. The last checked
warm run returned to the dispatcher 97.02 and 0.12 times per frame. The
candidate with ordinary linking returned 3,845 times in the complete run and
had a warm median of 424.875 µs (IQR 6.917 µs). Cold emitted bytes for the
add chain were 305,168 and 267,672; for the branch loop they were 728 and
696. The predicted frame workload emitted 2,492 bytes versus 1,704 in the
baseline. On the candidate alone, the alternating polymorphic workload's
warm medians were 60.167 µs (IQR 3.375) for ordinary return/site prediction
and 7.958 µs (IQR 0.250) with RIP hash prediction; the checked dispatch counts
remained 1,004 and six respectively.

These are local class A observations from the checked synthetic runs. Heavy
concurrent load limits elapsed-time conclusions; repeat the timing comparison
on an idle host. The integrated translator's native loader suite passed
2,865 tests with zero failures and 29 ignored, including the native inventory
case. All 26 benchmark harness tests passed. Formatting, strict all-target
loader Clippy, dependencies, claims and 18 PR-template tests passed. All 355
loader test executables were inspected with `file`, `lipo` and `otool` and
were Mach-O arm64. Independent project acceptance remains pending.

The conditional-edge flag optimization was measured separately with the
same 34 guest bytes at benchmark-only reference `410eca46f` and translator
`075331fdc`. Three alternating before/after runs each used 101 samples per
linking mode after 10 warmups, bench profile, AC power and validation off
on Apple M1 Max with macOS 27.2.1 and Rust 1.100.0. One-minute host load
averages were 13.48 before and 14.40 after the series. Every sample passed
its guest-output gate, and all six pairs of JSON exports passed metadata
comparison.

| Round | Reference warm linked median µs (IQR) | Candidate warm linked median µs (IQR) | Reference / candidate MIPS |
| --- | ---: | ---: | ---: |
| 1 | 19.584 (0.375) | 18.292 (0.583) | 995.92 / 1,066.26 |
| 2 | 19.416 (0.292) | 18.167 (0.292) | 1,004.53 / 1,073.59 |
| 3 | 19.459 (0.292) | 18.041 (0.292) | 1,002.31 / 1,081.09 |

All three linked runs returned to the dispatcher six times in the warm
sample, with zero shared-semantics instructions. The candidate omitted
2,997 complete CMP writebacks in the cold run and 2,998 in the warm run,
which avoids 17,988 guest arithmetic-flag byte stores per warm run. Linked
cold emitted code increased from 1,660 to 1,828 bytes; the unlinked control
emitted 1,660 bytes in both revisions and the candidate recorded zero elided
writebacks. Experimental native branch publication also passed the gate and
reported the same elision counts. The reference and candidate warm linked
median differences were 6.60%, 6.43% and 7.29% lower for the candidate. Cold
medians varied in both directions. These are local class A synthetic results
under concurrent host load; idle-host throughput measurements remain pending.

The integrated conditional-edge revision passed 2,873 loader tests with no
failures and 29 ignored, including eight new flag-liveness regressions. The
focused DBT suite passed 156 tests with one ignored, and the benchmark
harness passed all 27 tests. All nine pre-existing release benchmark workloads
and the new compare loop passed their correctness gates. Native-eligible
inventory remained at 251 of 400 observed operation identifiers. Formatting,
strict loader Clippy, dependency and claims audits, and the 18 PR-template
tests passed. All 355 loader test executables and both benchmark builds
were verified as Mach-O arm64 with `file`, `lipo` and `otool`.
Independent project acceptance remains pending.

For import dispatch, run `cargo bench --locked -j 4 -p xenora-loader --bench
service_dispatch`. On the same host, the synthetic registered import verified
100,000 measured host calls and zero warm cache misses. The exploratory
median, minimum and maximum below are wall-clock nanoseconds per guest-loop
iteration, from ten measured batches of 10,000 iterations after one warm-up.
The critical-section row includes both acquire and release.

| Workload | Median ns | Min ns | Max ns |
| --- | ---: | ---: | ---: |
| Empty loop | 2.6 | 2.6 | 2.6 |
| Synthetic host trampoline | 152.2 | 146.3 | 243.8 |
| `GetLastError` | 197.0 | 181.0 | 331.5 |
| `TlsGetValue` | 244.8 | 237.5 | 371.8 |
| `GetCurrentThreadId` | 195.2 | 185.8 | 310.0 |
| `QueryPerformanceCounter` | 255.7 | 240.0 | 361.4 |
| `EnterCriticalSection` and `LeaveCriticalSection` | 479.7 | 433.9 | 622.4 |

Original synthetic workloads supply these local observations. The mixed
CPU/Metal benchmark records CPU, submission, GPU and readback phases
separately. A combined per-frame timing breakdown and performance of actual
applications remain unverified.

### Live frame timing

The experimental PE session CLI supports `--frame-profile`. Build the original
session fixture and send two inputs through the normal session entry point.

```sh
fixtures/pe/authored-session/build-authored-session.sh artifacts/authored-session
printf '10\n21\n' | cargo run --locked -j 4 -p xenora --bin xenora-pe-session -- \
  --pe artifacts/authored-session/authored-session.exe --experimental \
  --graphics-backend metal --frame-profile
```

The normal stdout frame transcript is preserved. The worker writes one
`frame-profile` line to stderr for each validated frame whose worker reply
was written. Timing
uses the host's monotonic clock. Each line reports `input_to_present_ns`
from receipt of the input to its validated presentation, and
`present_to_present_ns` since the previous presentation. The latter includes
any host input idle time and is unavailable for the first frame.

`metal_render_readback_ns` reports host elapsed time within successful native
Metal draw callbacks, including submission, texture setup when applicable,
completion and readback. `metal_draws` counts those callbacks. Reference
rendering and frames without a completed native draw have unavailable Metal
timing. This elapsed callback time includes host work.
`metal_gpu_command_ns` separately reports the sum of GPU command timestamps
when all successful native draws in the frame provide them.
`metal_gpu_timed_draws` records the number of draws with usable timestamps.
The existing flat-draw backend exposes command timing, while the sampled
paths and devices without usable timestamps produce an unavailable total.

After clean guest execution, a `session-profile` line reports entry scheduler
steps and accumulated DBT instructions, with their respective rates per
elapsed worker-wall second. DBT instructions include shared Rust semantics
and may include initialization and shutdown phases. Other counters report
dispatcher cache hits and misses, native dispatches, and service-call attempts.
The elapsed time includes startup and any input idle time. The underlying loader does
not yet publish DBT and host-service timing snapshots at frame boundaries,
so these counters cannot be used to divide a frame interval between the two.

A local Apple M1 Max debug run with both Metal validation layers enabled (class A native readback)
completed two original 4×3 frames with unchanged frame digests. It reported
input-to-presentation intervals of 7.384 ms and 2.121 ms, a second presentation
interval of 2.307 ms, and Metal callback durations of 6.509 ms and 1.942 ms
with one draw per frame. It recorded 714 entry steps, 674 accumulated DBT
instructions, 50 dispatcher hits, 89 misses and 41 service-call attempts.
This is a functional observation on a loaded host, and the values do not
establish a performance baseline for a real application.

After enabling the optional GPU-command field, a separate validation-enabled
run of the same two frames reported 97,625 ns and 145,625 ns of GPU command
time, each with one timed draw out of one completed native draw. The host
callback durations in that run were 132,841,833 ns and 2,174,667 ns. The
frame digests remained identical. This is local class A native readback
and timestamp evidence for those particular draws, with debug build and
validation overhead. It is a functional check of the diagnostic fields.
