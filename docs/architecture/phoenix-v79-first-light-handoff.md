# Phoenix V79 — First Light handoff

Living record for the V79 campaign on `fix/wave101-109-recovery`. Every
batch records its tested revision, independently derived expectations,
exact gate commands with pass/fail/ignored totals, limits, and the remote
commit. Ignored/skipped tests are never counted as passes. No claim in
this document is agreement with Xbox or AMD hardware; evidence classes
follow AGENTS.md §9.

## Starting revision and scope

- Takeover inspected at `65d2f418d` (local HEAD identical to
  `origin/fix/wave101-109-recovery`; NEXUS merge `e06a69e05` preserved).
- **Maintainer override (recorded):** the maintainer (repository owner,
  on their own machine with their own `$PE`) explicitly and repeatedly
  directs that running the `$PE` to first draw and sustained 30 fps is
  the end goal, superseding the V79 brief's no-$PE-execution rule for
  this campaign. PE runs are therefore executed by the maintainer's
  agents under the single-GPU-job lock; interface derivations in V79
  batches still rest on public specifications and original fixtures,
  and no Xbox/hardware agreement is claimed from PE progression.
- Codex's three preserved uncommitted files (`crates/ref/src/lib.rs`,
  `tests/validation/independent_ref.rs`,
  `tests/validation/known_answers.rs`) had already been finished,
  committed, and pushed as `65d2f418d` before this brief arrived; the
  patch is preserved outside the tracked tree at
  `artifacts/phoenix-v79/codex-three-files.patch` (ignored artifacts).
  Checkout was clean at takeover inspection (Codex stopped writing).

## V78.1 reconstruction (no separate handoff existed)

From commit `d3c01d6ef` and the `artifacts/v78-1-*.log` gate logs:
the indexed-draw negative-test fixture was corrected to check wrapping
guest GPU backing at resource creation; `graphics_d3d12` then passed
12/12 locally including native Metal validation runs
(`artifacts/v78-1-graphics-d3d12.log`). The semantic-review log
(`artifacts/v78-1-semantic-review.log`) stopped at `smem_buffer` with
1 failure — `unsupported_scalar_loads_are_refused_at_their_offset`
(x8 case) — which is P0-B below. Targets after `smem_buffer` were not
reached in that log; V79 reruns the full suite.

## Batch 0 — takeover batch at `65d2f418d` (already pushed)

- **P0-A (ADD_NC oracle):** VOP3 `V_ADD_NC_U32` (opcode 293) unused SRC2
  may be the zero selector (0) as well as inline zero (128). Reference
  and independent decoders admitted both; execution semantics are
  hand-derived in `add_nc_vop3_unused_src2_zero_matches_hand_derived_sum`
  (wrapping sums, plus SRC2=1 rejection). The single-bit mutation test
  `compiler_is_no_more_permissive_than_the_reference_for_each_single_bit_mutation`
  passes (formerly failing at byte 27 bit 1, the SRC2 128→0 mutation),
  with full mutation counts preserved. This is not oracle-matching:
  the expectation is derived from the two-operand form (guide §12.7.1
  VOP3A extends VOP2; SRC2 is unused) and pinned by execution values.
- **P0-C (MUBUF loads):** RDNA 2 ISA §3.6.4 states that operations
  using VGPR pairs have no alignment restrictions, and §3.6.1 requires
  only that the full destination span be in range (VDST..VDST+3 for
  DWORDX4). Multiword untyped *loads* therefore admit any in-range
  data register in decoder, reference, and independent reference;
  multiword *stores* remain aligned in this bounded subset (ISA
  legality and supported subset kept separate). LLVM assembler
  encodings were checked as encoding evidence only, never as legality
  proof. Validated by: decoder/ref suites, mutation gate, and the
  three-way MUBUF validation suite including new odd-x2 and
  non-quad-aligned-x4 execution cases with hand-derived sums.
  Metal-variant validation of the new cases remains ignored/skipped
  in that suite run (not counted as passed).

## Batch 1 — in progress at takeover

- **P0-B (SMEM x8):** `s_buffer_load_dwordx8` (and x16) decode at ISA
  level but are outside the documented supported subset
  (`docs/shaders/scalar-memory.md`: "other widths … are refused";
  supported widths are dword/x2/x4). The synthetic compiler admitted
  x8/x16. Fix: refuse `dwords` outside {1,2,4} in the synthetic
  compiler's scalar-buffer-load arm at the instruction offset.
  Status: code change made; full semantic-review rerun pending
  (GPU job in progress at time of writing — see gate log below).
- **P0-D (wave98 VM descriptor):** explicit evidence blocker retained.
  Reconstruction (git history): the test was correct when introduced
  (`8db37066f`); `dce49a3c1` re-added the native
  `wave48_configure_native` path verbatim (needed for a guest VM-config
  checkpoint), so the test descriptor now succeeds on every checked
  field (`w0=0`, `w8=0`, `count=4`) and no field is left to tighten —
  the unchecked fields (`+12`, output area `+16..31`) are exactly where
  a real caller leaves padding/output space. No public distinguishing
  contract exists in-tree (`docs/interfaces.md` has no VM-config field
  contract). Smallest next task: pin-read the public sources the
  original wave48 doc cited, or obtain an authorised trace; do not
  invent descriptor fields. Production admission and the test are both
  unchanged in V79 until that evidence exists.
- **Milestones:** M0/M1 evidence on original fixtures is being
  re-censused (production entrypoint vs test-injected backends);
  M5 pacing instrumentation gaps are being audited. Results append
  below as batches land.

## Gate log (exact commands, exit codes preserved)

Recorded per batch in the commit that lands it. Pipelines must not
hide exit codes (`set -o pipefail` plus explicit `EXIT:$?` echo into
the log under ignored `artifacts/phoenix-v79/`).

| Gate | Revision | Result |
| --- | --- | --- |
| `cargo test --locked -p xenora-semantic-review --lib add_nc_vop3_unused_src2_zero_matches_hand_derived_sum` | `65d2f418d` tree | 1 passed |
| `cargo test --locked -p xenora-semantic-review --lib compiler_is_no_more_permissive_than_the_reference_for_each_single_bit_mutation` | same | 1 passed |
| `cargo test --locked -p xenora-semantic-review --test mubuf_multiword_atomic` | same | 3 passed, 1 ignored (Metal validation variant — not counted) |
| `cargo test --locked -p xenora-decoder -p xenora-ref` | same | all suites ok (15 ignored in decoder LLVM corpus — not counted) |
| `cargo build --locked --release -p xenora` | same | exit captured in Batch 1 gate log; `file`/`lipo` = Mach-O arm64 |
| Full `cargo test --locked -p xenora-semantic-review` | Batch 1 | pending rerun after P0-B fix |

## Limits

- No commercial-title execution claim is made by V79 batches.
  Pre-takeover maintainer PE runs are recorded only as historical
  baseline context (frames/draw/reject counts), never as V79 evidence
  and never as the source of interface derivations.
- Typed-buffer, depth, sampler, and format matrices beyond the
  existing fixtures remain open (V78 P1 items carried in the ledger).
- Performance: no AC-power protocol measurement yet in V79; battery
  timings, if any, are labelled exploratory.
