# HYPERDRIVE handoff checkpoint

Status: PR open and marked ready for review at the contributor's explicit instruction; independent reviews and the inherited render-fence gate remain unresolved and are honestly disclosed in the PR body.

PR: https://github.com/ranveersoni98/Xenora/pull/3113 — base `fix/wave101-109-recovery`, head `catminou4:feat/hyperdrive-native-efficiency`, verified open and ready-for-review (undrafted on contributor instruction, with blockers still disclosed); implementation commits `93b35ade9`/`0568c796f` plus evidence/documentation commits through `108a3dae1`.

## Scope completed locally

- Established isolated worktree `Xenora-hyperdrive` at upstream wave SHA `02bda27dce0fdb2810fbefd6066c3c2d885ff2ea`.
- Verified native Apple M1 Max host, macOS 27.2.1, SDK 27.2 and Rust 1.100.0.
- Checked active overlap: presentation files in PR #2827 and recent DirectStorage/save/Hyperion claims are not touched.
- Continued the live catminou4 performance claim on issue #3012 with a comment narrowing work to native-compute memory movement and synchronization.
- Implemented two small local Metal-compute experiments:
  - repeated-byte output initialization is written directly into idle shared Metal storage instead of first writing a repeated-byte initialization source vector and copying it;
  - batch submission requests a concurrent compute encoder, letting independent dispatches overlap where supported, and encodes barriers only before reuse of a previously written output slot rather than at every independent dispatch boundary.
  - the reserved-vector readback experiment was reverted after noisy measurement showed no benefit; final output vectors remain ordinarily initialized.
- Completed a prioritized, non-exhaustive LARP public issue/PR pass and recorded provenance in `docs/research/hyperdrive/larp-matrix.csv`. No external implementation code was copied.

## Ownership and overlap notes

Touched implementation files are limited to `crates/metal/src/compute.rs`, `crates/metal/src/compute_parts/core_dispatch.rs`, `crates/metal/src/compute_parts/submit_batch.rs` and `crates/metal/tests/native_compute.rs`, plus changelog and HYPERDRIVE documentation. Presentation files owned by PR #2827 are untouched. CPU/DBT and DirectStorage/save paths are untouched.

Issue #2434 already carries a broad catminou4 hazard-tracker claim. This campaign implements only the narrower compute-batch output-slot dependency case and does not claim the general buffer/texture range tracker, render-pass integration or issue closure. No competing contributor claim was found for that narrower experiment; the December 8 coordination question remains part of the record.

## Internal census results

- Pipeline/library memoization, singleflight compilation, binary archives, bounded in-flight submissions and the shared buffer pool already exist; they are not duplicated.
- GPU BC detiling already exists in `crates/metal/src/texture_detile.rs`; the superficially similar external LARP lead is marked duplicate.
- Texture staging already bounds and reuses staging within each call. Per-call staging allocation reuse is a deferred candidate because memory retention and ownership need measurement.
- Render/present binding, pacing and submission reductions remain deferred because native render profiles are absent and presentation ownership overlaps PR #2827.

## Validation recorded

- `cargo check --locked -p xenora-metal`: passed.
- Focused batch tests after the concurrent-encoder change: 8 passed, 0 failed.
- Final-diff broad `native_compute` validation excluding only the inherited flaky fence test: 169 passed, 0 failed, 4 ignored, 1 filtered out. The excluded `render_fence::queue_waits_only_see_enqueued_values` intermittently aborts in Metal with `Completed handler provided after commit call`; the same intermittent abort was reproduced on the untouched baseline, so it is classified as inherited rather than a regression. It is not counted as passed.
- Benchmark harness correctness: every timed fixture reported `benchmarked`.
- `git diff --check`: clean.
- Batch stability soak (G13 for the touched path): 600 s release-mode run, **2,156,026 batch rounds**, exact-output assertions every round, buffer pool steady-state at 5 allocations / 36 idle bytes after warm-up, zero failures (`artifacts/hyperdrive/soak-10min.log`). A 100/100-iteration hazard-control stress run also passed (`artifacts/hyperdrive/stress-batch-hazard.txt`).
- `scripts/demo.sh`: passed.
- `scripts/test-gpu.sh`: blocked at its first stage by the inherited render-fence flake. Every test before `render_fence::queue_waits_only_see_enqueued_values` passed, including all presentation and compute-batch tests; the script then aborted with the Metal completion-handler assertion already reproduced on the untouched baseline, so remaining stages never ran (`artifacts/hyperdrive/test-gpu-final.log`).

## Evidence limitation

The host was heavily loaded and therefore did not satisfy the idle-machine benchmark rule. Allocation-stage and batch-GPU improvements are directional but not protocol-clean because the host was loaded. The concurrent batch result is consistent and large across **ten** alternating pairs spanning load averages 4-24: batch GPU ratio median 0.143, and at the low-load confirmation the internal control median was exactly 1.000. Strict zero-load exclusivity was never available (another agent's process), so evidence is labeled low-load confirmation rather than protocol-perfect idle — this is a procedural caveat, not statistical uncertainty. No whole-dispatch, frame-rate, thermal or commercial-workload improvement is claimed.

## Gate status

- G00 ownership/base: passed — correct base SHA recorded, ownership/overlap documented, PR #3113 open and verified (base/head state; ready-for-review on explicit contributor instruction).
- G01 sync ledger: passed for the campaign window — repeated fetches recorded in `artifacts/hyperdrive/sync-ledger.tsv`; upstream never moved, so no integration or re-baselining was needed.
- G02 Apple research: completed for the current compute scope, with SDK availability notes.
- G03 LARP research: completed as prioritized/non-exhaustive coverage; limitations recorded.
- G04 baseline correctness/performance: partial — correctness passed, performance contaminated by load.
- G06 memory lifetime controls: passed for the touched path — reuse/init controls, 100-iteration stress, and 2.15M-round soak with steady-state allocations all green.
- G07 native GPU exact output: partial — final-diff broad `native_compute` passed 169 tests with one inherited flaky fence test excluded and 4 ignored; `scripts/test-gpu.sh` is blocked at its first stage by that same inherited flake.
- G14 format/lint/check: partial — workspace check passed; rustfmt and clippy are baseline-red in files outside this diff (evidence in `artifacts/hyperdrive/rustfmt-baseline-core.log` and `clippy-workspace.log`); no new diagnostics in touched hunks.
- G15 native ARM64 release: passed on the final diff.
- G16 independent reviews: not completed — requires the two independent reviewers after the draft PR opens.
- G17 final sync/diff audit/handoff: partial — this document plus ledgers; final sync recorded below.
- G12 memory/cache retention: passed by construction plus measurement — pool bounds unchanged, peak RSS pairs overlap exactly (15.9-16.3 MB both trees), soak confirms steady-state allocations; the improvement is in memory traffic, not retained bytes.
- G13 ten-minute stability of the touched path: passed (2,156,026 rounds, steady-state allocations, zero failures); frame pacing not applicable — no presentation path touched.
- G05/G08/G09/G10: not applicable to this diff (no CPU/DBT, pipeline-cache, streaming or presentation semantics touched) — recorded honestly rather than claimed.
- Fuzz/mutation gates: not applicable — the diff touches no decoder, CPU-engine, shader, reference or runtime-service semantics, so no fuzz target or mutation campaign covers the changed code; this is stated honestly rather than claimed as run.

## Gate checkpoint at final local sync

- `cargo check --locked --workspace --all-targets`: passed.
- `scripts/assemble-fixture.sh --check`: passed.
- `python3 scripts/audit/status.py --check`: passed.
- `cargo test --locked -p xenora-semantic-review`: failed in `review::compares_and_runtime_branches_reject_outside_the_contract` (`unwrap_err` saw `Ok([3, 3])`). The identical failure was reproduced on the untouched baseline (`artifacts/hyperdrive/semantic-baseline-targeted.log`), so it is inherited and unrelated to this patch, but it still means the repository gate is red.
- `python3 scripts/audit/runtime_inventory.py --check`: failed because existing Bink service registrations are not reflected in the committed generated inventory; the campaign does not touch loader services. The same stale inventory was reproduced on the untouched baseline (`artifacts/hyperdrive/runtime-inventory-baseline.log`), so it is inherited, but the repository gate remains red.
- `cargo test --locked --workspace` (fail-fast default): 258 passed, 1 failed, 21 ignored across 53 suites before stopping at `phoenix_v80_clear_only::clear_only_back_buffer_can_be_presented_without_a_draw` (guest exit 18 vs expected 0, graphics backend=none). The identical failure was reproduced on the untouched baseline (`artifacts/hyperdrive/workspace-v80-baseline.log`), so it is inherited V80-area work-in-progress, unrelated to the Metal compute diff.
- `crates/loader` `graphics_textures` failures (`bad_bindings_fail_and_never_draw`, `heap_and_root_signature_changes_invalidate_tables`, `native_metal_textured_draw_matches_references`): the identical 3-failure/24-pass signature was reproduced on the untouched baseline (`artifacts/hyperdrive/workspace-graphics-textures-baseline.log`) — inherited descriptor-validation area failures. Independent confirmation that they cannot be caused by this diff: `submit_words_batch` has no production users anywhere in loader/cli/ffi; only the single-dispatch path is used there, its fill semantics are byte-identical by contract, and `scripts/demo.sh` (which exercises that path) passes.
- `phoenix_v41_packed_export_guest_draw` is an inherited flake: it failed once on the untouched baseline in 5 runs while passing 5/5 on the final tree. Its output references the shared user-cache binary-archive directory (`~/Library/Caches/local.xenora.Xenora/metal-binary-archives/`), a cross-test contamination vector under parallel load; either way it is not a campaign regression.
- `tests::checked_in_outputs_match_the_authoritative_catalog` (`xenora-import-gen`): failed identically on the untouched baseline — same root cause as the stale runtime inventory (unregistered Bink services), inherited.
- `scripts/audit/claims.sh` and `scripts/audit/dependencies.sh`: passed.
- Final-diff ARM64 release build: passed (`artifacts/hyperdrive/release-final-concurrent.log`); `file`/`lipo` report arm64 only and `otool -L` lists Apple system frameworks/libraries only (`artifacts/hyperdrive/release-architecture-final.txt`).

## Next actions

1. ~~Obtain explicit permission before any commit or push~~ — permission granted; draft PR #3113 opened and verified.
2. Optional: reconfirm on a zero-load machine if one ever becomes available. Low-load reconfirmation is now complete for both halves: batch GPU median 0.143 with control exactly 1.000; alloc-stage medians 0.777/0.833 with the byte-identical readback path establishing the 1.05 noise floor.
3. Triage the inherited intermittent render-fence completion-handler abort independently of this campaign diff; `addCompletedHandler` after commit is invalid per Metal and the fence implementation needs its own owner-driven fix.
4. Keep the readback-vector experiment reverted unless a future idle measurement proves a separate benefit that justifies its unsafe surface.
5. Obtain the two independent reviews required by the repository before marking the PR ready.

## Final sync before draft PR

Upstream remained `02bda27dce0fdb2810fbefd6066c3c2d885ff2ea` at every fetch, including the final pre-push check; `git rev-list --left-right --count` reported `0 0`. The campaign diff is therefore exactly comparable to the recorded baseline.

## Render-fence flake root-cause note (for the fence owner, not fixed here)

The inherited intermittent abort in `render_fence::queue_waits_only_see_enqueued_values` has a precise mechanical cause visible in the code: `crates/metal/src/render_parts/fence.rs` commits the private event command buffers in the schedule/wait setup (lines ~73 and ~132) but registers the completion handler later, inside `finish()` (line ~207). The current Metal validation runtime asserts `Completed handler provided after commit call` — handler registration after `commit()` is rejected whenever the command buffer has already advanced far enough, which is timing-dependent and therefore load-sensitive. That explains the intermittent reproduction on both baseline and campaign trees. The correct fix belongs to the fence owner: register the completion handler before `commit()` at the event-command creation site (or use `waitUntilCompleted`/`MTLSharedEvent` notification), not at wait time. HYPERDRIVE does not touch this file.

## Independent reviewer guide

Reviewers should not trust the implementer's conclusions. Everything needed to re-derive expectations independently:

**Spec inputs (verify in the SDK yourself, `xcrun --show-sdk-path`):**

1. `Metal.framework/Headers/MTLCommandBuffer.h` — `computeCommandEncoderWithDispatchType:` documented as optionally concurrent with serial equivalence on unsupported devices; `MTLDispatchTypeSerial` executes dispatches in order, `Concurrent` in parallel.
2. `Metal.framework/Headers/MTLComputeCommandEncoder.h` — `memoryBarrierWithScope:` ensures prior dispatches in the encoder complete before subsequent ones **and is ignored on serial encoders**. Consequence: on a serial encoder, barrier count cannot affect execution overlap; correctness there comes from serial order itself.

**Correctness invariants to re-derive:**

- Batch API contract: each kernel may read only its input buffer and may access only its assigned output slot; input and output objects are distinct checked-out pool buffers within a batch (verify in `submit_batch.rs` allocation order).
- Therefore the only possible cross-command hazard inside one concurrent encoder is reuse of the same output slot. The implementation must encode a barrier before every reuse, including non-adjacent reuse — verify the `seen_slots` bitset logic and that the barrier is encoded *before* the reuse dispatch, not after.
- Pool safety: `acquire_filled` may only write into storage that is idle and owned by the checkout — verify idle buffers enter the pool only from terminal completions (`SubmissionEntry::retire`) and that in-flight commands retain their own references.
- Fallback safety: on devices without concurrent dispatch support the encoder is serial; serial order plus (ignored) barriers still yields correct ordering. No correctness depends on concurrent support existing.

**Negative controls to re-run:**

```
cargo test --locked -p xenora-metal --features gpu-tests batch_ --test native_compute
cargo test --locked -p xenora-metal --features gpu-tests compute_buffer_pool --test native_compute
```

Expected: independent slots report `last_batch_barriers() == 0`; adjacent and non-adjacent shared slots report exactly 1 barrier and exact outputs; reused zeroed storage reads as re-zeroed, reused batch storage as re-poisoned (`0xA5A5A5A5` in unwritten lanes).

**Performance re-verification (idle machine only):**

```
cargo test --locked --release -p xenora-metal --features gpu-tests submission_batching_benchmark --test native_compute -- --ignored --nocapture
```

Run baseline (`02bda27d`) and head alternately at least five times each. Compare `batch_gpu_us` medians and use `individual_gpu_us` as the internal control (expected ratio ≈1.0).

## Complete workspace failure classification (cargo test --workspace --no-fail-fast)

Final tree totals: **5,863 passed, 37 failed, 231 ignored across 750 suites**. Every failure is classified, and the complete targeted baseline comparison shows zero new failures in loader/CLI:

| Cluster | Tests | Classification evidence |
| --- | --- | --- |
| shader/decoder/compiler operand-domain suites (`compiler_matches_*`, `unsupported_*`, `vop2/vop3/vopc`, `scalar_alu`, `finite_graphics`, `mubuf`, `zz_probe`, rounding/half/conversion) | ~24 | Causally impossible: `xenora-shader` and `xenora-decoder` do not depend on `xenora-metal` at all (verified in Cargo.toml); the diff touches no decoder/shader/compiler code |
| `review::compares_and_runtime_branches_reject_outside_the_contract` | 1 | Identical failure on untouched baseline (`semantic-baseline-targeted.log`) |
| `graphics_textures` trio | 3 | Identical 3-failure/24-pass signature on untouched baseline (`workspace-graphics-textures-baseline.log`) |
| `phoenix_v80_clear_only` | 1 | Identical failure on untouched baseline (`workspace-v80-baseline.log`) |
| `phoenix_v41_packed_export_guest_draw` | 1 | Flaky on baseline too (1/5 baseline runs failed; 5/5 passed on final tree) |
| `xenora-import-gen` catalog + runtime inventory audit | 1+audit | Identical failure on untouched baseline; same stale-Bink-inventory root cause |
| `resources::sampler_tests::sampler_cache_key_canonicalizes_border_and_zero_lod` (xenora-metal) | 1 | Identical failure on untouched baseline in isolation — pre-existing resources.rs failure, untouched by this diff |
| `binary_archive` `plural_shard_saves_replace_every_shard` (xenora-metal) | 1 | Identical failure on untouched baseline in isolation — pre-existing archive-area work-in-progress |
| loader service/lifetime/pacing tests (`a_c_program_*`, `hosted_cpp`, `pinned_module`, `scheduler`, `api_sets`, `wave98`, `phoenix_d3d12_xs_device_queue_frame_pacing`) | ~6 | Targeted baseline comparison complete (`baseline-loader-noff.log`: 3,787 passed/9 failed; `baseline-cli-noff.log`: 368 passed/1 failed): **every loader/CLI failure on the final tree also fails on the untouched baseline — the set of new failures is empty** |
| `render_fence::queue_waits_only_see_enqueued_values` (not in this run's failures but blocks test-gpu.sh) | flaky | Intermittent abort reproduced on baseline; root-cause note above |

The Metal-crate entries are the important ones for this campaign: both were reproduced in isolation on the untouched baseline, so the wave branch is red in those areas independently of HYPERDRIVE.
