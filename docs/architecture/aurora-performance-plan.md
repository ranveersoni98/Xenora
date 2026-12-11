# AURORA performance plan

AURORA is the campaign name used here for native Apple Silicon efficiency
research (profiling and bounded, measured changes only).

Status: preliminary research gate, not an implementation or performance claim.
Evidence classes follow `docs/claims.toml` (A: executed on named Apple
hardware; B: isolated test or independently checked specification fact;
D: public documentation or inspection; E: third-party documentation;
U: unknown); a lower class never certifies a higher one. See the
[benchmark note](../benchmarks/aurora/README.md) for the full legend, the
[overdrive notes](../performance/overdrive.md) and
[Apple guidance matrix](../performance/apple-guidance-matrix.md) for
cross-campaign guidance, the [V78 Apple report](../research/phoenix-v78-apple-performance.md),
and the [V79 handoff](phoenix-v79-first-light-handoff.md).
The starting integration revision is `db2e368f20c1e4404aac36be3f2a5edcfbb2faf6`.
Research coverage and the evidence matrix are being assembled separately. Do
not start speculative production changes until those records identify an
independent witness and the ownership check is complete.

## Conditions and baseline protocol

A host observation on 2026-12-11 found an Apple M5 with 16 GiB memory and
10 logical CPUs, macOS 27.3, Xcode 27.2, and Rust 1.100.0 targeting
`aarch64-apple-darwin`. The machine was on battery, with low power mode off,
no recorded thermal or performance warnings, and active Xenora processes.
This is not an idle, AC-powered timing environment. Repeat and record these
conditions at measurement time; do not treat this observation as a benchmark.

Build baseline and candidate with the same locked toolchain, native target,
release profile and isolated build directories. Verify executable architecture
with `file` and `lipo -archs`. Record fixture hashes, commands, revision,
power, load and thermal state before and after each run. Warm up and alternate
baseline and candidate order for at least five paired repetitions; retain raw
samples under `artifacts/aurora/` and report median and spread. Collect
correctness output alongside timing. Instrumented profiling is separate from
final timing. A result within noise remains inconclusive.

The original `dbt_bench` provides interpreter, cold DBT (dynamic binary
translation) and warm DBT workloads
and optional profiling. `service_dispatch` exercises checked original service
loops. GPU workloads require the maintainer's shared lock across worktrees;
no GPU run is authorized by a private lock. The current battery state and
concurrent activity prevent protocol-compliant timing until conditions change.

## Ordered hypotheses

1. **LZ4 streaming:** An instrumented sample of the original periodic-frame probe identified the block decoder as a hotspot; see the [exploratory baseline](../benchmarks/aurora/README.md). Investigate safe match expansion separately from destination initialization. V78 decodes compressed blocks directly into the final
   bounded buffer, but its throughput and peak RSS were not measured. Compare
   the same original compressed fixtures against `26e75910f^` and `26e75910f`
   to assess that historical change, separately from any current-base
   candidate. Include linked blocks, mixed stored/compressed blocks, short
   final blocks and differing advertised block limits. Compare exact output
   hashes, throughput, peak RSS and retained capacity where measurable.
   The current destination is initialized to the permitted block size even
   for short blocks; whether that cost is material is unknown. Changes to it
   carry allocation, bounds and error-semantics risk and need profiling first.
2. **CPU dispatch and memory:** profile the existing original DBT workloads,
   separating cold translation and warm execution. Select a candidate only
   after identifying a repeatable hot path and verifying existing caching.
   Any memory change needs differential boundary, protection, aliasing and
   invalidation tests. Risk is high until the exact path is identified.
3. **GPU submission and presentation:** defer selection until an authored
   workload can run under the shared GPU lock with native correctness checks.
   V79 is actively changing presentation and Metal paths, so coordinate file
   ownership before touching them. Record completed work and actual presentation
   events separately; draws are not frames. Risk is high due to synchronization
   and concurrent ownership.

## Ownership and acceptance

V78 assigned DBT to its CPU workstream and streaming to its memory workstream;
V79 owns ongoing presentation and Metal changes. Inspect current changes and
coordinate any overlap before editing. Preserve existing integration work.
Accept a production change only after its fixed-workload benefit exceeds noise,
its positive and negative correctness checks pass, and material tradeoffs are
recorded. Independent review and the applicable repository gates remain required.
