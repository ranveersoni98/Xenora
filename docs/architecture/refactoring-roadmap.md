# Refactoring roadmap (proposal for a future, explicitly authorized campaign)

Ordered by risk-adjusted value. Each phase ends with the listed gate; do
not start a phase whose gate failed. Nothing in this roadmap is authorized
by V74 itself — V74 is read-only for Phoenix-owned files.

## Phase 0 — Protect generated data (done in V73.2, keep forever)
- `crates/isa/data/rdna2.jsonl` restored; CI `--check` steps for all
  generators must stay green before any Rust step is trusted.
- Gate: `python3 scripts/audit/sentinel_inventory.py --check` plus the
  four generator `--check` commands from `ci.yml` pass.

## Phase 1 — SKYFALL-owned, low-risk splits (no Phoenix coordination needed)
1. `crates/ffi/src/lib.rs` → `audio.rs` / `vfs.rs` / `resources.rs` /
   `fixtures.rs` behind the existing exports (mechanical; the C witness in
   `crates/ffi/tests/skyfall_abi_witness.rs` guards the ABI).
   Gate: `cargo test -p xenora-ffi` incl. `abi_boundary` + witness.
2. Rename-only: none in SKYFALL-owned crates.
3. `crates/save/src/lib.rs`: **no split** (cohesive transaction design).

## Phase 2 — Phoenix-coordinated renames (zero behavior change)
Rename the six `phoenix_v*` modules per `module-migration-map.md` in one
commit per crate, with `CHANGELOG.md` attribution notes. Gate: full
targeted suite of the touched crate + `cargo metadata` unchanged.

## Phase 3 — Decoder family split (Phoenix-owned; execute only when delegated)
`decoder/src/lib.rs` → `sop.rs`, `vop.rs`, `buffer_ops.rs`, `image_ops.rs`.
Gate: `cargo test -p xenora-decoder -p xenora-shader` and the LLVM oracle
test target (ignored locally) named explicitly when run.

## Phase 4 — Loader service monoliths (highest risk, do last within loader)
`d3d12_device.rs` and `graphics.rs` splits per the migration map, one
subsystem per PR, each gated by the loader suite plus the authored
First Light / guest fixtures. Requires Phoenix to be between campaigns.

## Phase 5 — Shader lifter and Metal backend splits
`shader/lib.rs` by lifter family; `metal/render.rs`/`compute.rs` by
cache/pool/validation. Gate: shader tests + `scripts/test-gpu.sh` on
native hardware (never claim GPU pass from CPU-only runs).

## Phase 6 — CLI runner decomposition
After Phases 2–5 settle naming, split `runner.rs` (arguments, lifecycle,
fixtures). Gate: `cargo test -p xenora`.

## Cross-cutting gates for every phase
- `python3 scripts/audit/sentinel_inventory.py` re-run; oversized count
  should only fall by genuine splits, never by deleting generated data.
- No new crate-level cycles (`cargo metadata` DAG check).
- `xenora doctor --self-test` green (save/import/decoder smoke still pass).
- Sentinel log analyzer run over the before/after test logs
  (`scripts/sentinel/log_analyzer.py --compare`) shows no new failure
  categories.
