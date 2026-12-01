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
for mode in off on; do
  MTL_DEBUG_LAYER=0 MTL_SHADER_VALIDATION=0 \
  XENORA_DBT_BENCH_WORKLOAD=call-return-loop \
  XENORA_DBT_BENCH_LINKING="$mode" \
  XENORA_DBT_BENCH_SAMPLES=101 XENORA_DBT_BENCH_WARMUP=10 \
  XENORA_DBT_BENCH_BUILD_LABEL=bench \
  XENORA_DBT_BENCH_JSON="artifacts/call-$mode.json" \
  cargo bench --locked -j 4 -p xenora-loader --bench dbt_bench
done
XENORA_DBT_BENCH_COMPARE=artifacts/call-off.json,artifacts/call-on.json \
  cargo bench --locked -j 4 -p xenora-loader --bench dbt_bench
```

Set `XENORA_DBT_BENCH_PROFILE=1` to include a separately instrumented cold and
warm execution. Translation timing is part of block selection, and native
dispatch timing includes checked memory helpers. Dispatcher hit rate measures
lookups that reach Rust. Links followed in native code are counted separately.

An exploratory run against translator revision `f3dbcd58e` used an Apple M1
Max with macOS 27.2.1, Rust 1.100.0, the bench profile, AC power and validation
layers off. The machine had substantial concurrent load, so repeat interleaved
runs on an idle host before drawing elapsed-time conclusions. Both modes
passed the guest checks for 11 measured samples after two warm-up samples.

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
