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

## Additional fixture shapes

On the same battery-powered host, two original 4 MiB payloads were generated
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
