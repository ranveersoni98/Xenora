# AURORA exploratory LZ4 baseline

This is an initial synthetic observation, not an accepted performance comparison.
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
  cargo run --locked --offline --release --manifest-path benchmarks/aurora/Cargo.toml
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
were run on battery on the same host with concurrent work. The baseline used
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
