# Measurement quality: CPU block-selection split, shader-cache duplicate work and reported gains

This directory re-measures a few published CPU claims with independently
authored fixtures and records how much of each number is signal. It is
synthetic CPU work only: no guest title runs, no PE execution beyond
`dbt_bench`'s gated synthetic workload, and no GPU work.

Everything here is a **new file**. No crate, test or benchmark source was
modified, and nothing was committed.

## Environment

Captured in [`../../artifacts/measurement-quality/environment.txt`](../../artifacts/measurement-quality/environment.txt):

| Item | Value |
| --- | --- |
| Host | Apple M5, 10 CPUs, 16 GiB unified memory |
| OS | macOS 27.4 (build 26D5036g) |
| Revision | `39991b442`, working tree with many uncommitted changes from other agents |
| Load | 1-minute load average 9-13 on 10 CPUs during collection |
| Other work | 100+ agent processes and 4 concurrent `cargo`/`rustc` processes |
| Thermal | Foundation reports no thermal or performance warning recorded |
| Memory | 60% system-wide free at capture; large historical page-in count |

This is a **loaded** host, not an idle one. That is exactly why every result
below is either paired within one process or reported with a confidence
interval and a minimum detectable effect instead of a single number.

## 1. CPU block-selection versus execution split

Claim: `docs/performance/overdrive.md` ("Remaining bottlenecks", item 1):
the baseline CPU frame loop spent **444 µs selecting** blocks of a 758 µs
instrumented execution versus **314 µs executing** native blocks.

Method: the checked-in `dbt_bench` profile pass
(`XENORA_DBT_BENCH_PROFILE=1`) already records `block_selection_ns`
(selection includes translation), `translation_ns`, `decode_ns`,
`codegen_ns`, `jit_publish_ns`, `dispatch_ns` and `verified_cache_bytes`.
The profile pass is one separate instrumented execution per process, so a
process is one sample. `dbt-profile/run.sh` runs 15 fresh processes per
configuration with `XENORA_DBT_BENCH_SAMPLES=1` and `WARMUP=0`, and
`dbt-profile/analyze.py` reports medians with percentile-bootstrap 95%
intervals and a 80%-power mean MDE. All medians below are from that pass.

| Configuration | Pass | Selection | Dispatch | Ratio |
| --- | --- | ---: | ---: | ---: |
| frame-loop, linking on (default) | warm | 204.1 µs | 1,062.8 µs | 0.19x |
| frame-loop, linking on (default) | cold | 247.1 µs | 1,068.7 µs | 0.23x |
| frame-loop, linking off | warm | 319.0 µs | 1,350.1 µs | 0.24x |
| frame-loop, linking off | cold | 482.1 µs | 1,443.6 µs | 0.33x |
| add-chain, linking on | warm | 17.3 µs | 33.2 µs | 0.52x |
| add-chain, linking on | cold | 1,136.6 µs | 37.6 µs | 30.2x |

The cold add-chain row is the one shape where selection dominates, because
almost all of it is first-time translation; it is not the frame-loop shape
the document describes.

**Result: the documented pair does not reproduce at this revision on this
host.** Selection is now *smaller* than native dispatch on every workload and
linking mode tried, while the document reports selection larger by 1.41x.
The closest value is cold selection with linking off (482 µs versus the
documented 444 µs), but its dispatch is 1,444 µs, not 314 µs. The document
does not state the host, revision, linking mode or workload settings next to
that sentence, so the pair cannot be attributed; it should not be quoted as a
current property. This is *not* evidence that the historical measurement was
wrong on its own host - this M5 differs from the M1 Max used elsewhere in the
same document.

Variance is large because of the host: selection CV is 0.20-0.27 and
dispatch CV 0.08-0.31 across configurations. At n=15 the mean MDE is about
42 µs for cold selection and 268 µs for cold dispatch, i.e. only changes above
roughly a fifth to a third of the value are detectable here.

### Instrumentation overhead

The profile pass runs after the timed samples, so it cannot change them by
construction. Measured: process wall time with the profile pass on versus off
is +10 ms at 1 timed sample (median 0.080 s versus 0.070 s, n=15 each) and
+0 ms at 101 samples (n=5 each). Timed medians with profile on and off overlap
in their 95% intervals for interpreter, cold and warm DBT. The instrumentation
cost is therefore confined to the diagnostic pass and is not part of the
reported medians.

## 2. Concurrent shader-cache duplicate work

`TranslationCache` (`crates/shader/src/lib.rs`) is a plain
`Mutex<HashMap>`. `cached_translation` locks, looks up, **drops the guard**,
runs `compile()` outside the lock, then locks again to insert. There is no
in-flight registry, so there is no single-flight: when K threads miss the same
key, all K translate it, and the last insert wins. (The `singleflight`
registries elsewhere in `crates/metal` are a different mechanism.)

[`shader-cache/src/main.rs`](shader-cache/src/main.rs) tests this directly with
the public `compile_with` API on `fixtures/rdna2/add.bin`:

- `same`: four threads released by a barrier compile one key; every returned
  MSL, IR and disassembly must be byte-identical.
- `distinct`: four threads compile four different keys (the four
  `CompileOptions` combinations) as a control.
- `single`: one compile, for scale.

Each mode ran in 15 fresh processes (the cache is process-global), measuring
process CPU time with `getrusage`.

| Mode | CPU median | Ratio |
| --- | ---: | ---: |
| same key x4 | 1,141 µs | same/distinct = **1.02** |
| distinct keys x4 | 1,114 µs | same/single = 1.50 |
| single | 761 µs | distinct/single = 1.46 |

**Result: measured-justified.** Four concurrent requests for one key cost the
same CPU as four requests for four keys (ratio 1.02), so no work is shared.
The marginal CPU per duplicate follower is about
`(1141 - 761) / 3 = 127 µs`. Equivalence holds: all 15 same-key runs agreed
byte for byte, which follows from the key covering all inputs and the
translation being pure. The `single` baseline includes fixed thread-spawn
overhead, so the 1.5x ratios are lower bounds on the duplicate factor; the
same/distinct comparison is the uncontaminated one.

Caveat: CPU time under a loaded host is more stable than wall time but still
varies. Wall medians were noisy (same 1,152 µs, distinct 1,214 µs, single
1,291 µs), which is why the conclusion rests on the paired CPU comparison.

## 3. Independent re-verification of reported gains

### ISA form bucketing (~10x) - measured-justified

Claim (`CHANGELOG.md`): lookup 1,034 -> 99 ns/call (~10.5x) and identify
1,573 -> 141 ns/call (~11.2x) after bucketing forms by bits 31:26.

[`isa-bucketing/src/main.rs`](isa-bucketing/src/main.rs) uses only the public
`xenora_isa::meta::{FORMS, lookup}`. It builds a deterministic corpus (each
form's identifying bits, a random variant that preserves them, and 4,096
random words), then times the bucketed public lookup against a linear
first-match scan reconstructed in the harness, in the same process, over the
same inputs.

| Metric | Median | 95% CI | CV |
| --- | ---: | --- | ---: |
| Bucketed lookup | 60.2 ns/call | [58.6, 62.3] | 0.02 |
| Linear scan | ~976 ns/call | - | - |
| Ratio | **16.2x** | [14.6, 17.0] | 0.06 |

Correctness: 0 mismatches over 7,026 inputs; the bucketed lookup returned
exactly the form the full scan returned every time. The ~10x claim is
independently reproduced (the ratio is even larger here; the absolute linear
cost differs from the original run, so only the order of magnitude is
comparable). Mean MDE at n=5 is 1.75 ns on the bucketed value and 1.25x on
the ratio.

### VOP1 form-gate (~10% decode) - needs-more-measurement

Claim (`CHANGELOG.md`): a union gate skips three Phoenix form scans for words
that cannot match them, ~10% faster median decode.

The gate is internal to `crates/decoder` and the change is uncommitted in the
shared working tree, so there is no clean baseline to A/B against without
building a second checkout with only that change. The decoder suites give a
correctness check (the gate never skips a form or an error), but no
independent throughput number was produced here. `crates/decoder/benches/decode.rs`
measures the current cost only. Classification: **needs-more-measurement**;
the runnable plan is in the next section.

### DBT dense decode span (~19%) - needs-more-measurement

Claim (`CHANGELOG.md`): decode 165 us -> 134 us per 10,002-instruction sample
(~19%), 6-10% off cold DBT.

The current cold `decode_ns` is visible in the profile output (12.0 us for the
frame-loop sample, 13.9 us with linking off), but the claimed improvement is a
difference against the pre-change binary-search path. The change is
uncommitted, so the same baseline problem applies. The DBT suite covers
correctness (including a two-region regression test); no independent
before/after was measured here. Classification: **needs-more-measurement**.

## 4. Benchmark contamination sources

Observed on this host and how each is handled:

| Source | Observed | Effect | Handling |
| --- | --- | --- | --- |
| Background agents | 100+ agent processes | CPU contention, scheduler migrations, noisy wall time | Paired in-process A/B (ISA), CPU time (shader), bootstrap CIs and MDEs |
| Concurrent builds | 4 `cargo`/`rustc` processes | Bursts of CPU and memory traffic | One build at a time with `-j4`; no timing during a build |
| Load average | 9-13 on 10 CPUs | Inflates and skews tails | Report CV and intervals; never a single run |
| Thermal pressure | No warning recorded; M5 fanless | Frequency drift over long runs | Short runs; no long sustained claims |
| Memory compression | 60% free at capture, high historical page-ins | Unpredictable stalls | Small working sets; per-process samples |
| Scheduler migration | P/E core placement | Tail variance | Medians plus CIs, not means alone |

Wall-clock numbers on this host are only trustworthy as paired or
distributional comparisons. Absolute numbers are upper bounds.

## 5. Confidence intervals, minimum detectable effect and classification

Intervals are percentile bootstraps (10,000 resamples, fixed seed) over
per-process samples. MDE is the two-sided 95% / 80%-power mean MDE,
`(1.96 + 0.84) * sd / sqrt(n)`; for n=15 and CV 0.2 that is about 6% of the
mean, and for n=5 and CV 0.06 about 8% of the ratio.

| Investigation | n | Variance (CV) | 95% CI | MDE | Correctness check | Classification |
| --- | ---: | ---: | --- | ---: | --- | --- |
| Selection vs dispatch split (frame-loop) | 15 | 0.20-0.31 | selection [243.6, 339.2] us cold | 42 us selection | fixture final state checked in `dbt_bench` | **needs-more-measurement** (does not reproduce; host/revision not attributed) |
| Profile instrumentation overhead | 15 / 5 | - | timed medians overlap | - | - | **measured-justified** (no effect on timed samples) |
| Shader cache concurrent duplicate work | 15 per mode | CPU spread reported raw | same/distinct = 1.02 | - | 15/15 same-key results identical | **measured-justified** (no single-flight; equivalence holds) |
| ISA form bucketing | 5 | 0.02 (ns), 0.06 (ratio) | 60.2 [58.6, 62.3] ns; 16.2x [14.6, 17.0] | 1.75 ns; 1.25x | 0 mismatches / 7,026 inputs | **measured-justified** |
| VOP1 form gate (~10%) | - | - | - | - | decoder suite passes | **needs-more-measurement** |
| DBT decode span (~19%) | - | - | - | - | DBT suite passes | **needs-more-measurement** |

No claim here was classified `already-implemented` (that would say nothing
about measurement) or `rejected-with-evidence` outright: the two unreproduced
or unmeasured performance claims are unverifiable without the baseline they
were measured against, not disproven.

## Reproduction

```sh
# dbt_bench profile split (build first with --no-run; use the printed executable)
DBT_BIN=/path/to/dbt_bench ROUNDS=15 WORKLOAD=frame-loop \
  benchmarks/measurement-quality/dbt-profile/run.sh
python3 benchmarks/measurement-quality/dbt-profile/analyze.py \
  --out artifacts/measurement-quality/dbt-profile

# ISA bucketing A/B
cd benchmarks/measurement-quality/isa-bucketing && cargo run --release

# Shader cache concurrency (one fresh process per line)
cd benchmarks/measurement-quality/shader-cache && cargo build --release
for m in same distinct single; do for i in $(seq 15); do ./target/release/mq-shader-cache $m; done; done
```

To close the VOP1-gate and DBT-decode gaps, build two binaries from the same
frozen revision - one with the change and one at its parent - and run the same
inputs through `crates/decoder/benches/decode.rs` and `dbt_bench` with
`XENORA_DBT_BENCH_PROFILE=1`, alternating A/B/A/B on an otherwise idle host,
then feed both JSON sets to `scripts/perf-lab.py`. The existing single-revision
numbers here cannot stand in for that pairing.
