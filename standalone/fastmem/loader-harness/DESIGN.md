# Opt-in loader radix experiment for #3114

The patch targets only `crates/loader/src/memory_parts/access.rs`, based on
Git blob `655a42895697e6a2fa61032d89ad16a74cb81564`. Check it against the
owner's branch with `git apply --check standalone/fastmem/loader-harness/fastmem-access.patch`.
It adds no unsafe code. The process reads `XENORA_FASTMEM` once. Only
`1` selects the radix path after the existing four-entry front scan.

## What the one-file patch can do

This is a loader-local adaptation of the standalone radix layout. The loader
has no Cargo dependency on xenora-fastmem. Its private mapping table cannot
be moved into FastMem or given a per-instance epoch in this patch.

The low 40-bit address range uses 4 KiB guest pages, 65,536 directory slots
and up to 512 leaves of 4,096 indices per thread (8.5 MiB total per populated
thread at the cap). Entries store no backing addresses, offsets or rights.
A candidate must span the requested byte and win the live equal-base and
overlay priority checks. All permission and guard checks remain in the
loader. Debug builds compare every accepted candidate with uncached search.
Misses and addresses above the span use that same search. The hit path can
scan equal-base peers, so it has no strict constant-time guarantee.

Guard consumption and splitting explicitly clear the local table. Other
mutations invalidate hints lazily through live validation, including thread
switches between address spaces. Eager invalidation for every mutation needs
owner changes in regions.rs (map and unload), heap.rs (protect and release),
virtual.rs (commit, decommit and views), and budgets.rs (resize and heap
destruction), plus per-address-space storage in memory.rs. Until then,
removing live validation would allow a stale index to select the wrong bytes.

## Reproduction in an isolated checkout with the patch applied

Run these commands from the checkout root on native Apple Silicon.

```sh
export CARGO_BUILD_TARGET=aarch64-apple-darwin
XENORA_FASTMEM=1 cargo test --locked -j4 -p xenora-loader --lib radix_mutating_loader_oracle
cd standalone/fastmem/loader-harness
cargo build --locked --release -j4
python3 compare.py target/aarch64-apple-darwin/release/fastmem-loader-harness
```

The comparison uses the same binary with the flag off and on in alternating
order. Pass only a patched executable. The harness cannot observe the
loader's private flag. Each process verifies 512 synthetic mapping edits
before timing public read_u64 and write_u64 calls without the external probe.
These calls exercise shared resolution. DBT execution and its private
guest access helpers are outside this measurement.

## Local Apple M5 evidence

Nanoseconds per public operation, median of four process medians per mode,
11 timed samples per process after warmup. The historical values came from
a different build. Compare off and on within this experiment.

| Regions | Operation | Historical | Patched off | Patched on |
| --- | --- | ---: | ---: | ---: |
| 64 | Read | 17.6 | 9.73 | 10.40 |
| 64 | Write | 20.5 | 12.27 | 12.49 |
| 4096 | Read | 86.6 | 32.50 | 14.10 |
| 4096 | Write | 110.6 | 39.25 | 12.57 |

The earlier 0.617 ns figure measures standalone warmed window translation
only. The smaller table regressed here. Keep the option off by default.

The 1,024-round randomized loader oracle passed. Both flag modes under the
memory:: filter produced 95 passed, 1 failed and 3 ignored. The extended
physical allocation test expected Err(50) and received Ok(4). It also
failed in two existing unpatched binaries. With XENORA_CLXXXIV_PHYSICAL_FLAGS=1
both modes produced 96 passed and 3 ignored. No game or GPU run.
