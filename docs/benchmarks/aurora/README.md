# AURORA exploratory LZ4 baseline

AURORA is the campaign name used here for native Apple Silicon efficiency
research (profiling and bounded, measured changes only). This is an initial
synthetic observation, not an accepted performance comparison.

### How to read evidence claims in this note

The repository records claims in `docs/claims.toml` with an evidence class
letter. As used there: **A** = executed on the named Apple hardware (for
example Apple M5) by a native test of this project; **B** = executed
in isolation, or an independently checked public-specification fact paired
with such a test; **D** = public documentation or source inspection, not
executed on Xenora hardware; **E** = third-party documentation; **U** =
unknown or unverified. Classes C and F are accepted by
`scripts/audit/claims.sh` but carry no current entries in `claims.toml`.
A lower class never certifies a higher one: in particular, the
battery-powered timings below are author-run local observations, not class A
hardware verification of a general speedup, and agreement with a
specification-derived reference is not agreement with Xbox hardware (Xenora
has no Xbox hardware access). The `confidence` column in
`docs/research/aurora-evidence.csv` is a separate, coarser judgement: **Low**
means a hypothesis or a single non-protocol local observation; higher
confidence requires repeated protocol-compliant measurement.

Raw samples cited below live under `artifacts/aurora/`, which is gitignored.
They are author-attested local artifacts, not committed evidence: a reader
of a fresh clone cannot re-check the numbers without re-running the
experiments, and the paths are reproduction instructions, not proof.
On 2026-12-11, base `db2e368f20c1e4404aac36be3f2a5edcfbb2faf6` was
measured on an Apple M5, 16 GiB, macOS 27.3, Xcode 27.2, Rust 1.100.0,
release profile, with 74–75% battery and active concurrent work. The repository
benchmark protocol requires AC power and an idle host, so these values cannot
establish a performance gain. Low Power Mode was off. No GPU work was run.

The original deterministic fixture expands 64 independent 64 KiB compressed
blocks to 4 MiB of periodic bytes. It compares the entire output to an
independently generated expected byte sequence before timing and after each
sample. Two warmups precede ten samples. The raw baseline is local to
`artifacts/aurora/lz4-baseline-battery.csv`; sample nanoseconds were 5269208,
2817209, 3977292, 3180708, 4022750, 2893917, 2741375, 2714041, 2675708,
2679000. This is one workload and one run; there is no candidate measurement,
profiling attribution, peak-memory result, or cold-cache result.

Reproduce with:

```sh
CARGO_BUILD_JOBS=2 CARGO_TARGET_DIR=artifacts/aurora/target \
  cargo run --locked --offline --release --manifest-path benchmarks/aurora/Cargo.toml --bin aurora-lz4-probe
```

The original executable was built from identical probe source in ignored
`artifacts/aurora/bench` (SHA-256
`5939febf58e18044f0c486a8f1ba7d29efa497598ec25bbda7d884f2ed64b2c3`).
`file` and `lipo -archs` identified arm64; `otool -L` listed system libz and
libSystem. The output is not Xbox hardware or game execution evidence.

A separate instrumented sample used a debug-symbol release build of the same
probe extended to 1,000 iterations: `sample <pid> 3 1 -mayDie -file
artifacts/aurora/lz4-sample.txt`. The sampled call tree recorded 1,499 samples
containing `lz4_block_bounded`. This identifies a candidate hotspot for this
fixture only; instrumentation was not used for timing and does not isolate a
specific statement or prove a speedup.

## Provisional match-copy experiment

Five alternating process pairs, each with two warmups and ten measured decodes,
were run on battery on the same host with concurrent work. Date and exact
battery percentage were not recorded separately for this section; treat it as
part of the same 2026-12-11 battery-powered campaign recorded above, under
the same non-protocol conditions, not as an AC-or-idle result. The baseline used
the pre-change release executable; the provisional candidate changes only the
LZ4 match-copy implementation. The median of each run's ten sample times, in
milliseconds, was:

| Pair | Baseline | Candidate |
| --- | ---: | ---: |
| 1 | 1.926 | 0.545 |
| 2 | 2.221 | 0.239 |
| 3 | 1.952 | 0.249 |
| 4 | 2.322 | 0.251 |
| 5 | 2.268 | 0.244 |

The medians of these five run medians were 2.221 ms and 0.249 ms respectively.
All timed decodes were compared with the independently generated expected
bytes after timing. Raw samples are `artifacts/aurora/baseline-{1..5}.csv`
and `artifacts/aurora/candidate-{1..5}.csv`. This single repeated-pattern
fixture suggests a substantial improvement, but it is exploratory: the
AC-and-idle protocol, other match patterns, peak RSS, independent acceptance
and sustained behavior remain unverified. It is not a general throughput or
game-performance claim.

## Additional fixture shapes

On the same battery-powered host (date and exact battery percentage not
recorded separately for this section; same non-protocol labelling as the
match-copy section above), two original 4 MiB payloads were generated
with Python 3.15.2 and seed `0xA0A0`: pseudorandom noise and alternating
pseudorandom / 251-byte-period blocks. The latter was encoded with linked
blocks; the linked flag alone does not prove a cross-block backreference. Both
have 64 KiB block limits, content size and block checksums. `lz4 -t` passed for
both; the probe also compared every decoded byte with the original payload.

| Fixture | Baseline median of five run medians | Candidate median of five run medians | Run-median range baseline / candidate |
| --- | ---: | ---: | --- |
| Noise | 1.378 ms | 1.352 ms | 1.337–2.538 / 1.337–1.478 ms |
| Mixed, linked flag | 2.037 ms | 1.073 ms | 2.019–2.121 / 1.043–1.600 ms |

Each run had two warmups and ten measured samples, with five alternating
process pairs per fixture. Noise is inconclusive within the observed spread.
The mixed result is promising but remains a single synthetic input under
noncompliant battery and load conditions. Single `/usr/bin/time -l` process
measurements reported peak RSS of 14,352,384 bytes for both noise binaries and
12,271,616 bytes for both mixed binaries. Those totals include input, expected
output, allocator and runtime; they are not scratch usage or a memory profile.
Raw timing and memory files are under `artifacts/aurora/compare/`.

Recreate the fixtures with native ARM64 `lz4` 1.11.1 and Python 3.15.2:

```sh
python3 benchmarks/aurora/generate.py artifacts/aurora/compare
lz4 -q -z -B4 -BI -BX --content-size --single-thread artifacts/aurora/compare/noise.raw artifacts/aurora/compare/noise.lz4
lz4 -q -z -B4 -BD -BX --content-size --single-thread artifacts/aurora/compare/mixed.raw artifacts/aurora/compare/mixed.lz4
lz4 -t artifacts/aurora/compare/noise.lz4
lz4 -t artifacts/aurora/compare/mixed.lz4
```

SHA-256: noise raw `98baf45a17f3f618dbe11578b63d7d342b19e8758fabba17126d0d47fe71a794`,
noise frame `767ee7879db54528f4a0253b22eccadb0af6257ba2dbe76275529fcd70cd46d8`,
mixed raw `b7ab703a481c94c022101ac453f612843a990ad3681f386d074543ae250a4779`,
mixed frame `79cd909c5c563c33535840427d04478e3f3de2345f405d1f904b73c9c10b912e`.

`benchmarks/aurora/prepare-baseline.sh db2e368f20c1e4404aac36be3f2a5edcfbb2faf6 artifacts/aurora/fresh-baseline`
reconstructs the baseline streaming source and identical file probe in a new
directory. Its minimal standalone manifest disables optional Metal features;
the source is from the given commit, but its packaging differs from the
workspace. The initial timing build generated its lockfile offline; the same
lockfile was subsequently reproduced and a locked offline build succeeded. Build that probe with `CARGO_BUILD_JOBS=1 CARGO_TARGET_DIR=artifacts/aurora/fresh-baseline-target cargo build --locked --offline --release --manifest-path artifacts/aurora/fresh-baseline/probe/Cargo.toml`.
Build the candidate with `CARGO_BUILD_JOBS=1 CARGO_TARGET_DIR=artifacts/aurora/fresh-candidate-target cargo build --locked --offline --release --manifest-path benchmarks/aurora/Cargo.toml --bin files`.
Run each resulting `release/files` with the same frame and raw payload paths,
alternating order and retaining every printed sample. Baseline and candidate
executables were both reported as arm64 by `file` and `lipo`; `otool -L` for
the candidate listed libz and libSystem. Recheck architecture and host
conditions for any new measurement.

## Rejected checksum-loop experiment

A separate three-second `sample` run of the current mixed-frame probe, built
with release optimizations and debug symbols, recorded 1,551 stack samples
containing `xxh32`. The sample includes verification work and identifies a
fixture-specific hotspot, not a universal bottleneck. Raw profiling output is
`artifacts/aurora/mixed-sample.txt`.

A candidate that explicitly expanded the four checksum accumulator updates
was compared with the existing implementation in five alternating process
pairs per fixture (ten samples per run). Median run medians were 1.101 ms
before and 1.085 ms after for the mixed input (run-median ranges
1.060–1.373 ms before and 1.057–2.102 ms after, recomputed from the raw
CSVs), and 1.392 ms before and
1.383 ms after for the noise input (ranges 1.367–1.395 ms before and
1.369–1.387 ms after). The ranges overlapped substantially;
these battery-powered results are inconclusive. The production rewrite was
removed. Raw samples are `artifacts/aurora/compare/{mixed,noise}-xxh-{before,after}-{1..5}.csv`.
Independent XXH32 reference vectors were retained as regression tests.

## Exploratory DBT profile

DBT here is dynamic binary translation: Xenora's translated guest-code
execution path, measured separately for cold translation and warm execution.
These figures are for this host (Apple M5) only; do not compare them with
DBT numbers from other hosts or campaigns without matching hardware,
toolchain, fixture and power conditions.

At source head `09da4a70032edc2a432b6e56c5ea063898be5b5d`, the original
`xenora-loader` DBT benchmark ran on battery (62%, load about 4.65), with two
warmups and seven samples. The release build included debug symbols, used one
Cargo job and targeted `aarch64-apple-darwin`; `file` and `lipo` reported
arm64. The build exited 0 with 15 loader warnings. Both workload runs exited
0 and verified their expected final registers. Results are exploratory, not a
paired performance comparison or an AC-and-idle acceptance result.

| Fixture | Work per sample | Cold DBT median (min–max) | Warm DBT median (min–max) | Native code bytes |
| --- | --- | --- | --- | ---: |
| checked memory | 8,003 guest instructions | 1,275.750 µs (929.167–1,469.708) | 109.333 µs (67.625–134.291) | 744,108 |
| indirect calls | 15,004 guest instructions | 209.958 µs (208.583–214.458) | 203.583 µs (202.458–203.958) | 980 |

In the separate instrumented warm passes, checked memory recorded 501 native
dispatches, 500 link fallbacks and 2,500 guest-memory helper calls; indirect
calls recorded 6,003 dispatches, 2,998 native links followed and 6,000 memory
helper calls. Instrumentation timings are not additive to uninstrumented
samples. A subsequent OS sampling pass was contended by a short Cargo job and
is qualitative only; no CPU-share claim is made. Raw logs and JSON are
`artifacts/aurora/dbt-checked-memory.{log,json}` and
`artifacts/aurora/dbt-indirect-call.{log,json}`.

For reproduction, build the existing benchmark with the same toolchain and
release debug symbols, then run it with `XENORA_DBT_BENCH_SAMPLES=7`,
`XENORA_DBT_BENCH_WARMUP=2`, `XENORA_DBT_BENCH_PROFILE=1`, and
`XENORA_DBT_BENCH_WORKLOAD` set to `checked-memory` or `indirect-call-loop`.
See `crates/loader/benches/dbt_bench.rs` for supported controls. Measure cold
and warm paths separately. Existing historical front-cache trials were
inconclusive; no DBT change is justified without a new paired experiment and
coordination with active memory and CPU owners.

A second candidate used exact 16-byte chunk iteration for the checksum stripe
loop. Five alternating battery-powered process pairs again showed no useful
separation: median run medians were 1.187 ms before and 1.186 ms after for
mixed data (run-median ranges 1.182–1.233 ms before and 1.182–1.188 ms after,
recomputed from the raw CSVs), and 1.590 ms before and 1.591 ms after for
noise (ranges 1.532–1.591 ms before and 1.527–1.595 ms after). The rewrite was
removed. Raw samples are `artifacts/aurora/compare/{mixed,noise}-chunks-{before,after}-{1..5}.csv`.

## Raw LZ4 block experiment

An original synthetic archive with eight independent 1 MiB raw LZ4 blocks
exercises `decode_archive` and the same block decoder used by
DirectStorage-style requests. A release-with-debug-symbols sampling run of
1,000 iterations recorded 2,093 stacks containing the block decoder; raw
output is `artifacts/aurora/raw-before-sample.txt`. A candidate replaces the
bytewise match copy with bounded copies of already-produced periods. Two
reviewers independently checked the public block-format semantics and bounds;
this is not independent acceptance.

Five alternating process pairs per fixture, two warmups and ten samples per
run, on an Apple M5 at approximately 58–60% battery and load around 5, gave:

| 8 MiB decoded archive | Baseline median of run medians | Candidate median of run medians | Run-median range baseline / candidate |
| --- | ---: | ---: | --- |
| periodic match, offset 1 | 2.276 ms | 0.196 ms | 2.048–3.038 / 0.175–0.337 ms |
| literal-only data | 0.182 ms | 0.179 ms | 0.168–0.184 / 0.173–0.185 ms |

Every timed output was compared byte-for-byte with independently constructed
expected bytes. The literal-only result is inconclusive within spread. These
are exploratory battery-powered observations, not protocol-compliant
acceptance or game-performance claims. A single fresh-process peak RSS
measurement was 19,742,720 bytes for both periodic builds and 30,212,096 bytes
for both literal builds; this includes archive, expected output and runtime,
not just decoder scratch. Raw samples are
`artifacts/aurora/raw-{periodic,literal}-{before,after}-{1..5}.csv` and RSS
records are `artifacts/aurora/raw-{periodic,literal}-{baseline,candidate}-rss.txt`.

The independently reconstructed SHA-256 values are:

| Fixture | Archive | Expected output |
| --- | --- | --- |
| periodic | `da72579e43e20cc43c3b94d7a7f386aa3c83616f17c857078ab1aabfdb27f792` | `aafc9978bfb3b9ca2118b85097ee832ad38e2d78635539a42bbfce144987d594` |
| literal | `d653410fcdee5c745a7239309264754c8ea6a647bf8f4e428674deacafcd21d5` | `adca7ac48c3d8b67001dc9f76aeeecd39603a57194c6e06b5eb08dcec70a6bc5` |

The baseline source was reconstructed from `a9db4a53f7731ce243202fcbea8ec4a83df9170b`
using the standalone manifest described above; the candidate source differed in
`crates/streaming/src/decode.rs`. Both executables used the same probe, Rust
toolchain, optimized profile and debug-symbol setting. `file` and `lipo`
identified both as arm64; `otool -L` for the candidate listed libz and
libSystem. The baseline's standalone packaging differs from the workspace.

To reproduce, use `prepare-baseline.sh` with the above base in a new directory,
then build its probe with `--bin archive`, `CARGO_PROFILE_RELEASE_DEBUG=1`,
`--locked --offline --release`, and an isolated target directory. Build the
candidate `benchmarks/aurora/Cargo.toml --bin archive` with the same options
and another target directory. Run each binary with `AURORA_CASE=periodic` and
`AURORA_CASE=literal`, alternating order; default is ten samples after two
warmups. `AURORA_SAMPLES` changes the count for profiling. Recheck power,
thermal state and competing work; final acceptance requires the project timing
protocol and broader inputs.

## Related records

See also the [performance plan](../../architecture/aurora-performance-plan.md),
the [AURORA handoff](../../architecture/aurora-handoff.md), the
[overdrive notes](../../performance/overdrive.md) and the
[Apple guidance matrix](../../performance/apple-guidance-matrix.md) in
`docs/performance/`, the [V78 Apple performance report](../../research/phoenix-v78-apple-performance.md),
and the [V79 first-light handoff](../../architecture/phoenix-v79-first-light-handoff.md).
Where those records differ in host, power or protocol conditions, their
conditions govern their own numbers; do not mix timings across hosts.
