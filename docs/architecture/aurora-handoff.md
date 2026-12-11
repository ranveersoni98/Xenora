# AURORA draft handoff

AURORA is the campaign name used here for native Apple Silicon efficiency
research (profiling and bounded, measured changes only). Evidence classes
follow `docs/claims.toml` (A: executed on named Apple hardware; B: isolated
test or independently checked specification fact; D: public documentation
or inspection; E: third-party documentation; U: unknown); see the
[benchmark note](../benchmarks/aurora/README.md) for the full legend.

This is an initial checkpoint, not a completed optimization campaign. The
isolated branch started from `db2e368f20c1e4404aac36be3f2a5edcfbb2faf6`.
A provisional LZ4 match-copy optimization is under review; independent acceptance has not been completed.
Commercial game execution remains unsupported and no Xbox hardware was used.

The [Apple Metal research](../research/aurora-apple-performance.md) records current native paths and unmeasured experiments. The [repository audit](../research/aurora-repository-audit.md) lists coverage
and gaps; the [evidence matrix](../research/aurora-evidence.csv) identifies
unmeasured hypotheses. The [plan](aurora-performance-plan.md) and
[work ledger](aurora-work-items.csv) identify ownership and required gates.
The [exploratory baseline](../benchmarks/aurora/README.md) records an original
LZ4 workload and its battery-powered samples. Paired battery-powered experiments are recorded there; it covers three synthetic inputs and is not protocol-compliant acceptance evidence.

Next: complete substantive research screening, coordinate streaming ownership, and expand testing of the measured hypothesis against original linked,
independent, overlapping and malformed frames. CPU and memory results require
paired runs; GPU work additionally requires the maintainer's shared lock and
native output verification. The current user has declined AC power, so current
measurements do not meet the documented AC-and-idle protocol. The draft has not
run workspace, GPU, mutation or sustained-render gates. No other worktree was modified. Rollback consists of reverting the match-copy commit and retaining the earlier decoder implementation.

## Provisional validation

- Final rerun including the linked-block chunking change (2026-12-11):
  `CARGO_BUILD_JOBS=2 rustup run 1.100.0-aarch64-apple-darwin cargo test --locked -p xenora-streaming`
  exited 0: 79 passed, 0 failed, 0 ignored across all streaming suites
  (6 + 12 + 6 + 6 + 23 + 11 + 10 + 5). Earlier checkpoints recorded 74 passed
  before the final boundary assertions and 77 before the last storage test;
  use the 79 figure for the current tree.
- `CARGO_BUILD_JOBS=1 CARGO_TARGET_DIR=artifacts/aurora/candidate-target cargo clippy --locked -p xenora-streaming --all-targets -- -D warnings` exited 0 after the boundary assertions. The changed source was formatted with `rustfmt --edition 2024`.
- An independent reviewer ran `cargo test --locked -p xenora-streaming lz4frame` (three unit tests passed, zero ignored) and `cargo test --locked -p xenora-streaming --test lz4frame` (ten passed, zero ignored), using one Cargo job and a separate target directory. Two reviewers independently derived match semantics from the public LZ4 specification and inspected the copy path; their reviews are limited, not acceptance.
- `cargo fmt --all -- --check` exited 1, reporting existing formatting differences in unrelated workspace files; raw output is `artifacts/aurora/fmt-workspace.log`. Workspace tests, full lint, native GPU and sustained rendering remain unrun. The probe executable and candidate executable were checked with `file`, `lipo -archs`, and `otool -L`: both are arm64 and list libz and libSystem.

The initial integration base was `db2e368f20c1e4404aac36be3f2a5edcfbb2faf6`; integration commit `d36b9a180d0cd924c495623f9276710b3580814f` was subsequently merged. It changed loader graphics files outside this experiment. Recheck integration and affected tests before marking the draft ready.

Further original mixed and noise fixture timings, one-process peak RSS, fixture hashes, and reproduction steps are recorded in the [benchmark note](../benchmarks/aurora/README.md). The noise comparison is inconclusive; no AC-and-idle acceptance or sustained result is claimed.

Integration through `f8d84524c` was merged after the initial experiment. The
new changes include Metal archive serialization and presentation staging work;
their correctness has not been independently checked in AURORA. Their files do
not overlap the LZ4 change. The merge retained both sets of changelog entries.

At the next checkpoint, integration commit `3a80dbadb` was merged without
overlap with streaming. Two checksum loop experiments were rejected after
battery-powered paired measurements showed no useful separation; independent
XXH32 reference vectors passed locally. Original DBT fixtures were profiled on
battery, but no second production change was selected. The maintainer's shared
GPU lock remained occupied. The [benchmark note](../benchmarks/aurora/README.md)
records the sample ranges, raw paths and limitations.

A second provisional optimization expands raw LZ4 block matches using bounded
bulk copies in synthetic archives and DirectStorage-style requests. The
original streaming suite passed 77 tests before one additional DirectStorage
negative test; that focused test passed separately. Two independent reviewers
inspected the raw copy path, and one independently ran four archive and two
DirectStorage focused tests. Paired battery-powered periodic and literal-only
measurements, memory observations, commands and raw paths are in the
[benchmark record](../benchmarks/aurora/README.md). AC-and-idle timing, broader
workspace checks and GPU validation remain pending; the PR remains draft.

Cross-campaign context: see the [overdrive notes](../performance/overdrive.md)
and [Apple guidance matrix](../performance/apple-guidance-matrix.md), the
[V78 Apple report](../research/phoenix-v78-apple-performance.md) and the
[V79 first-light handoff](phoenix-v79-first-light-handoff.md). DBT
(dynamic binary translation) figures in the benchmark note are for the
recorded Apple M5 host only and must not be compared across hosts, toolchains
or power conditions without matching them.
