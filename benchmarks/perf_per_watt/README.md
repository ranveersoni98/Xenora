# Performance-per-watt measurement

This directory holds a host-side measurement tool for the energy cost of
Xenora's CPU workloads. It measures CPU package energy with Apple's
`powermetrics`, gates every counted run on correctness, and reports joules per
completed work unit. It complements the throughput-only numbers in
[`docs/testing/benchmarks.md`](../../docs/testing/benchmarks.md) and the
thermal sampling in [`scripts/perf-sustained.py`](../../scripts/perf-sustained.py).

**Evidence status:** the script has only been syntax-checked (`bash -n`). No
energy measurement has been recorded yet, so this page contains no measured
numbers, only the procedure and templates. Recorded runs are local, host-specific
observations, not a guarantee for other machines.

## Requirements

- Apple Silicon Mac on macOS, on AC power, otherwise idle.
- Root for `powermetrics`. The tool reads SoC power counters and refuses to run
  as a normal user. Run `sudo -v` once so the script can use `sudo -n`, or run
  the whole script with `sudo`. The workload itself stays unprivileged, so Cargo
  artifacts remain owned by you.
- `cargo` and a built workspace. `python3` or `perl` provides a sub-second
  timestamp (macOS ships bash 3.2, whose `date` has no nanoseconds).

## Usage

```sh
sudo -v

# DBT workload, 60 s window, 0.5 s power samples, 10 s idle baseline.
benchmarks/perf_per_watt/run.sh --label before --target dbt --workload frame-loop

# Same thing after a change, compared to the saved record.
benchmarks/perf_per_watt/run.sh --label after --target dbt --workload frame-loop \
    --baseline artifacts/perf-per-watt/before-.../result.txt

# Loader guest tests instead of the DBT benchmark.
benchmarks/perf_per_watt/run.sh --label before --target tests --test bootstrap
```

Useful options: `--seconds` (measurement window), `--interval` (sample interval
in ms), `--idle` (idle baseline seconds, `0` disables), `--samples`/`--warmup`/
`--linking` (passed to the DBT benchmark), `--out` (copy the result record), and
`--baseline` (compare with a previous record). `--help` lists all of them.

Logs and the result record go to `artifacts/perf-per-watt/<label>-<timestamp>/`,
which is ignored by Git.

## Method

1. **Preflight.** The workload command runs once. If it fails, nothing is
   measured. This also warms the build so compilation does not dominate the
   samples.
2. **Idle baseline.** With no workload, `powermetrics -s cpu_power` samples for
   `--idle` seconds (default 10). The average idle CPU power `P_idle` is
   `Σ P_i · Δt / T_idle`.
3. **Measured window.** The sampler starts, the workload repeats until the
   window ends, then the sampler is interrupted. Each completed, passing run
   contributes its work units.
4. **Energy.**
   - Gross energy: `E_gross = Σ P_i · Δt`, where `P_i` is the `CPU Power` value
     of each complete `powermetrics` sample and `Δt` is `--interval`.
   - Idle energy: `E_idle = P_idle · T_window`, where `T_window` is the sampler
     coverage (`samples · Δt`).
   - Net energy: `E_net = max(0, E_gross − E_idle)`.
   - `J/unit = E_net / work_units`.

`powermetrics` reports estimated power, not a calibrated meter reading. Apple's
manual page states that average power values "are estimated and may be inaccurate
- hence they should not be used for any comparison between devices, but can be
used to help optimize apps for energy efficiency." Use this tool to compare two
runs on the same host, never to rank different Macs.

## Correctness gate and work units

A run is counted only if the command exits zero **and** a unit count can be
parsed. A failed run aborts the measurement; the table is never printed for an
ungated workload.

- **DBT benchmark** (`--target dbt`): `dbt_bench` asserts in-process that the
  interpreter, cold DBT and warm DBT produce the expected exit reason, final
  registers, memory contents and instruction count. One run executes the
  workload on three engines per round (interpreter, cold DBT, warm DBT), or six
  in `--linking paired` mode. Work units are
  `guest instructions per sample × (samples + warmup) × engines`, where the
  instruction count is read from the benchmark's own
  `"<name> workload: N guest instructions per sample"` line. Warmup rounds are
  included because they consume energy too.
- **Loader tests** (`--target tests`): work units are the number of tests
  reported as passed by `cargo test -p xenora-loader --test <name>`.

The unit is deliberately coarse: one guest instruction for the DBT benchmark or
one passing test. It is consistent between the before and after runs of the same
command, which is what a ratio comparison needs.

## Output

The script prints one Markdown row and writes the same values as `key=value`
lines in `result.txt`. Table template (placeholders, not measurements):

| Label | Target | Energy (J, gross) | Idle energy (J) | Energy (J, net) | Wall time (s) | Runs | Work units | J/unit (net) | Units/s | Avg CPU (W) |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| `<label>` | `<dbt\|tests>` | `<E_gross>` | `<E_idle>` | `<E_net>` | `<wall>` | `<runs>` | `<units>` | `<J/unit>` | `<units/s>` | `<W>` |

## Before/after comparison template

Fill one column per run from `result.txt`; keep the host, window, interval,
workload and linking mode identical.

| Field | Before (`<label>`) | After (`<label>`) | Change |
| --- | ---: | ---: | ---: |
| Energy, net (J) | `<E_net>` | `<E_net>` | `<±%>` |
| Wall time (s) | `<wall>` | `<wall>` | `<±%>` |
| Work units | `<units>` | `<units>` | `<±%>` |
| J/unit (net) | `<J/unit>` | `<J/unit>` | `<±%>` (lower is better) |
| Avg CPU (W) | `<W>` | `<W>` | `<±%>` |

`--baseline <record>` prints this comparison automatically for the J/unit row.

## Limits

- Power samples are estimates at `--interval` resolution. The sampler starts
  about a second before the workload and stops after it, so edge samples can
  straddle the boundary. Use windows of 60 s or more; the relative error is
  roughly one interval per window.
- `powermetrics` itself consumes CPU, and its energy is inside both the idle and
  the workload windows, so it partly cancels in the net value but not exactly.
- Thermal throttling changes both time and power. The fanless MacBook Air
  throttles under sustained load; compare runs with the same thermal history and
  note the thermal state.
- Only CPU package power is integrated. GPU and ANE power are ignored, which is
  appropriate for these CPU-side workloads and wrong for GPU work.
- The DBT benchmark's own correctness assertions are the gate. A bug that the
  benchmark does not test is not caught here.
- No manifest entry is needed: `benchmarks/manifest.toml` lists GPU shader
  fixtures for the Phase 01 corpus, and this directory is host measurement
  tooling, not a timed shader.

## References

- Apple, [Measuring your app's power use with Power Profiler](https://developer.apple.com/documentation/xcode/measuring-your-app-s-power-use-with-power-profiler)
- Apple, [Energy Efficiency Guide for Mac Apps: Monitor Usage Regularly](https://developer.apple.com/library/archive/documentation/Performance/Conceptual/power_efficiency_guidelines_osx/MonitoringEnergyUsage.html)
- Local manual page: `man powermetrics` (CPU/GPU/ANE power estimates, `-i`, `-n`, `-o`, `-b`, `-s`).
