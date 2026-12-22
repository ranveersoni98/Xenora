# P0 profiling harness

`profile.sh` is a reproducible, correctness-gated harness for the P0
performance measurements: compiler techniques, CPU/GPU interaction, energy and
memory behaviour, and frame pacing. It prints one table whose columns are
**metric, method, command and units**, together with the measured value and a
status. A row is reported as `measured` only after its workload passed
correctness in the same run; otherwise it is `refused`, `skipped`, `failed` or
`not-run`.

Nothing here launches the title, and no GPU job is started by this harness.
Rows that need a GPU job, root or a running title are listed and skipped with
the reason.

**Evidence status:** `profile.sh` was validated with `bash -n`, `--list`, a
`--dry-run` of every group, a real `--group platform` run, and `--self-test`
(a stubbed failing workload is refused and no row is reported as measured).
The DBT, PGO, xctrace and thermal groups were not executed while this page was
written, so this page contains no workload numbers. On the authoring host the
platform group reported Apple M5, four P-cores, six E-cores, a 128-byte cache
line, 8 GPU cores and 16 GiB of memory; those are host-specific observations,
not a compatibility claim.

## Usage

```sh
# The full catalog with availability.
benchmarks/profiling/profile.sh --list

# What each row would do, without running anything.
benchmarks/profiling/profile.sh --dry-run

# Host facts only (safe, fast, no workload).
benchmarks/profiling/profile.sh --group platform

# Correctness-gated DBT throughput, footprint, PGO and xctrace traces.
benchmarks/profiling/profile.sh --group technique

# The CPU/GPU interaction rows. These are skipped because they need a GPU job.
benchmarks/profiling/profile.sh --group research

# Thermal stability for 45 minutes (also lists the blocked power rows).
benchmarks/profiling/profile.sh --group power --minutes 45

# Prove the gate: a workload that fails correctness is refused.
benchmarks/profiling/profile.sh --self-test
```

Useful options: `--workload`, `--linking`, `--samples`, `--warmup` (passed to
`dbt_bench`), `--seconds` (xctrace time limit), `--minutes` (thermal run),
`--label` and `--out DIR`. `--help` lists all of them.

Each run writes to `artifacts/profiling/<label>-<timestamp>/` (ignored by Git):
`host.txt` (host, revision and configuration), `rows.tsv` (the raw records),
`result.md` (the printed table) and the workload logs. A run is reproducible
from `host.txt` plus `rows.tsv`; compare two runs with the same workload,
linking mode, sample counts and machine.

## The correctness gate

`dbt_bench` is the gate for every CPU row. Before any measurement it runs once,
and a row is produced only if

1. the process exits zero, and
2. its output reports a nonzero guest-instruction count.

`dbt_bench` itself asserts in-process that the interpreter, cold DBT and warm
DBT agree on exit reason, final registers, memory contents and instruction
count, so a passing exit means the three engines agreed on this workload. A
failed gate is cached and every dependent row is refused in the same run. The
gate is not weakened for a dry run: `--dry-run` prints a plan with no value, and
`--self-test` puts a failing `cargo` stub on `PATH` and checks that the harness
refuses the rows and reports none as measured.

GPU rows would be gated by `frame_multipass`, which compares the Metal frame
against the software reference (at most 200 divergent pixels) before timing.
Those rows cannot run without a GPU job and are skipped here.

## Metric catalog

The table below is a summary; `profile.sh --list` is the authoritative,
always-current catalog. Commands are abbreviated; the script prints them in
full.

### Techniques

| Metric | Method | Command | Units | Availability |
| --- | --- | --- | --- | --- |
| DBT throughput (interpreter, cold, warm) | `dbt_bench` median MIPS | `cargo bench --locked -p xenora-loader --bench dbt_bench` | MIPS | now |
| PGO effect on DBT throughput | `-Cprofile-generate` run, `llvm-profdata merge`, `-Cprofile-use` rebuild, compare warm MIPS | `RUSTFLAGS=-Cprofile-generate=DIR cargo bench ... dbt_bench` | percent MIPS | now (two rebuilds) |
| Instruction-cache misses | CPU Counters trace of gated `dbt_bench` | `xcrun xctrace record --template 'CPU Counters' ...` | L1I misses, MPKI | xctrace |
| Branch mispredictions | CPU Counters trace of gated `dbt_bench` | `xcrun xctrace record --template 'CPU Counters' ...` | mispredicts, MPKI | xctrace |
| CPU stall breakdown (computation, memory, synchronization) | CPU Counters stall counters | `xcrun xctrace record --template 'CPU Counters' ...` | percent cycles | xctrace |

The platform facts also expose the cache geometry used to interpret these
traces: `hw.cachelinesize` and `hw.perflevel<N>.l1icachesize`,
`l1dcachesize` and `l2cachesize`.

### Research metrics (CPU/GPU)

| Metric | Method | Command | Units | Availability |
| --- | --- | --- | --- | --- |
| CPU time blocked on GPU completion | `RunProfile.wait_seconds` against `gpu_seconds` | `MTL_DEBUG_LAYER=0 cargo bench -p xenora-benchmarks --bench frame_multipass` | ms CPU per ms GPU | GPU job |
| GPU idle share of the timeline | one minus summed `gpu_seconds` over wall time | same | percent | GPU job |
| Command-buffer submission overhead | `RunProfile.commit_seconds` per submission | same | us per submission | GPU job |
| Redundant memory transfers | uploaded plus read-back bytes over unique bytes per frame | same | bytes per frame, ratio | GPU job |

`RunProfile` (`crates/metal/src/compute.rs`) already separates `gpu_seconds`,
`host_seconds`, `alloc_seconds`, `encode_seconds`, `commit_seconds`,
`wait_seconds` and `readback_seconds` for one submission. The four rows above
are derived from those fields; they are single-submission timings, not a
distribution, so repeat the run before quoting them. The current
`frame_multipass` report prints per-frame wall times only, so capturing these
rows also needs it to print the `RunProfile` fields. That is a change to an
existing benchmark file and is out of scope for this harness; no manifest
entry is needed for it.

### Power, memory and other measures

| Metric | Method | Command | Units | Availability |
| --- | --- | --- | --- | --- |
| Completed synthetic workloads per joule | existing `perf_per_watt` harness | `benchmarks/perf_per_watt/run.sh --target dbt --workload frame-loop` | J per work unit | sudo |
| CPU wakeups per second, idle and active | `powermetrics` interrupt/wakeup counters | `sudo powermetrics --samplers cpu_power -i 500 -n 20` | wakeups/s | sudo |
| Thermal stability over 30-60 minutes | repeated gated `dbt_bench`, sampling `pmset -g therm` or `scripts/perf-host-thermal.m` | `profile.sh --group power --minutes 30` | MIPS drift, thermal state | now (long) |
| Memory read and write traffic per workload | System Trace VM activity | `xcrun xctrace record --template 'System Trace' ...` | bytes | xctrace |
| Peak footprint and compression | `/usr/bin/time -l`, then `footprint --swapped` on a live gated run | `/usr/bin/time -l cargo bench ... dbt_bench` | MB peak RSS, MB compressed | now |
| Allocations per completed workload | Allocations trace | `xcrun xctrace record --template 'Allocations' ...` | allocations per workload | xctrace |
| Battery throughput and energy | `powermetrics` battery sampler with `pmset` state | `sudo powermetrics --samplers battery -i 1000 -n 60` | mW, J | sudo |
| Frame pacing median, p95, p99 and worst | `frame_multipass` per-frame report | `MTL_DEBUG_LAYER=0 cargo bench -p xenora-benchmarks --bench frame_multipass` | ms | GPU job |
| Background CPU and GPU when minimized | `powermetrics` while the title is minimized | `sudo powermetrics --samplers cpu_power,gpu_power -i 1000` | percent CPU, percent GPU | running title |
| P-core and E-core activity | `powermetrics` residency or System Trace | `sudo powermetrics --samplers cpu_power -i 500 -n 20` | percent residency | sudo |

## What cannot run right now

- **GPU job:** the four research rows (synchronization overhead, GPU idle,
  submission overhead, redundant transfers) and frame pacing. They need
  `frame_multipass` on a Metal device.
- **sudo:** energy per work unit, wakeups, battery energy and P/E-core
  residency. `powermetrics` refuses to sample without root, so this harness
  documents the command and never runs it. `perf_per_watt/run.sh` performs the
  energy-per-work-unit measurement once `sudo -v` has been run.
- **Running title:** background CPU/GPU while minimized.
- **Long run:** thermal stability takes `--minutes` (default 30) of repeated,
  gated `dbt_bench` rounds. It is runnable, but it is opt-in because of its
  length.

xctrace rows are runnable without root in principle, but Instruments may ask
for permission on first use, and some hardware counters may be unavailable.
The harness records the trace and exports its table of contents; it does not
invent counter values that were not recorded.

## Method details

- **Platform facts** are queried with `sysctl`, `system_profiler` and
  `hw.nperflevels`. They are host facts, not workload measurements, so they
  carry no correctness gate.
- **DBT throughput** runs the gated benchmark once more and reads the median
  MIPS of the interpreter, cold DBT and warm DBT lines. The benchmark prints
  median, p95 and p99 durations; only the median MIPS is summarised in the
  table, the full lines stay in the log.
- **Footprint** runs `/usr/bin/time -l` around a gated `dbt_bench`, reading
  maximum resident set size, peak memory footprint, instructions retired,
  cycles elapsed and context switches, and derives IPC. A second gated run is
  sampled with `footprint --swapped` to read compressed memory. If the run
  ends before the sample, the row says so instead of guessing.
- **PGO** records a `-Cprofile-generate` run, merges the profiles with
  `llvm-profdata`, rebuilds with `-Cprofile-use`, runs the gated benchmark
  again, and reports the warm-MIPS change. Both runs must pass the gate.
- **xctrace** records the named template around the gated benchmark binary for
  `--seconds`, then exports the table of contents for analysis.
- **Thermal stability** repeats the gated benchmark until `--minutes` elapse,
  sampling thermal state each round, and reports the median warm MIPS of the
  first third against the last third plus the observed thermal states.

## Limits

- The workload is a synthetic guest benchmark, not a game. It says nothing
  about title performance or Xbox hardware.
- One machine, one thermal history. Compare only runs from the same host and
  configuration; `powermetrics` power values are estimates, not calibrated
  meter readings.
- `dbt_bench`'s own assertions are the gate. A bug those tests do not cover is
  not caught here.
- xctrace and Instruments perturb timing. Use uninstrumented runs for final
  throughput claims.
- No manifest entry is needed: `benchmarks/manifest.toml` lists GPU shader
  fixtures for the Phase 01 corpus, while this directory is host measurement
  tooling. `benchmarks/Cargo.toml` needs no new target either, because the
  harness drives the existing `dbt_bench` and `frame_multipass` binaries.

## References

- Apple, [`xctrace` command-line reference](https://developer.apple.com/documentation/xcode/xcode-command-line-tool-reference)
- Apple, [Measuring your app's power use with Power Profiler](https://developer.apple.com/documentation/xcode/measuring-your-app-s-power-use-with-power-profiler)
- Local manual pages: `man powermetrics`, `man xctrace`, `man footprint`,
  `man vmmap`, `man time`.
- Repository: `docs/performance/overdrive.md` and
  `docs/research/phoenix-v78-apple-performance.md` for the Instruments method
  and evidence classes.
