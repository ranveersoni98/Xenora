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

## Batch 1 — SMEM refusal, HUD, pacing (`71b528a62`)

- **P0-B (SMEM x8):** `s_buffer_load_dwordx8` (and x16) decode at ISA
  level but are outside the documented supported subset
  (`docs/shaders/scalar-memory.md`: "other widths … are refused";
  supported widths are dword/x2/x4). The synthetic compiler admitted
  x8/x16. Fix landed in `71b528a62`: refuse `dwords` outside {1,2,4}
  in the synthetic compiler's scalar-buffer-load arm at the
  instruction offset. Gate: `smem_buffer` exit 0 — 3 passed,
  1 ignored (Metal variant not counted). Full
  `xenora-semantic-review` rerun remains pending (see gate log).
- **HUD (`71b528a62`):** `developerHUDProperties` wired via
  `XENORA_METAL_HUD` in `crates/metal/src/presentation.rs`
  (`cargo check -p xenora` exit 0, gate log below);
  `MTL_HUD_ENABLED=1` in the launch script remains the primary path.
- **Pacing P1/P2 (`71b528a62`):** window frames bypass redundant
  headless verification except a sampled 1-in-120; the
  `present_window` drain is latest-wins with dropped-frame
  accounting (`presented + dropped == sent`) and the test invariant
  was updated to match. The window GPU test rerun is **still
  pending** (PE GPU job held the device) — recorded as pending,
  not passed; only the `cargo check` compile gate is claimed.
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
- **Milestones (census complete):** M0 (startup/exit) is covered today
  by a production-binary reference run
  (`crates/cli/tests/phoenix_d3d12_dxgi_present.rs:46`). M1 (production
  native draw with independently expected pixels on the ordinary D3D12
  path) is **missing**: the only production-binary ordinary-D3D12 Metal
  test asserts no pixels and is `#[ignore]`
  (`phoenix_d3d12_dxgi_present.rs:64-101`); its in-process sibling
  (`:105`) has the exact-pixel asserts but is also ignored.
  (Superseded by Batch 3, `854754244`, below.) Tier-B
  harness tests (`phoenix_v39_production_draw.rs`) prove the production
  Metal backend with exact pixels but never through PE startup/entry.
  M3 (10 and 120 distinct verified frames) is **missing on any
  production path**: 120 distinct hashes exist only via test-injected
  backends with self-consistency asserts
  (`crates/loader/tests/phoenix_first_light.rs:62,256`, including a
  silent-skip early return at `:132-136`), and no ≥10-frame test
  exists at all. Neither `scripts/test-gpu.sh` nor `scripts/demo.sh`
  runs the Tier A/B fixture targets. Concrete next batch: drive
  `phoenix-first-light-120.exe` through a production binary with an
  independent per-frame oracle, un-ignore/add exact-pixel asserts to
  the production-binary Metal present test, remove the silent skip,
  and add the targets to `scripts/test-gpu.sh`. M5 pacing
  instrumentation audit still running.

## Batch 2 — HostCom budget split, heap query, A8_UNORM, IA diagnostics (`bb18c7fd4`, `5b5f382c1`)

- **HostCom budget (`bb18c7fd4`):** COM object vtables now allocate
  as `AllocationKind::HostCom` (1 GiB bound, 262,144-region cap
  shared with Heap) instead of consuming the 64 MiB guest Heap
  budget; the release path accepts HostCom through the existing
  heap-release destroy code.
- **Heap-size query + A8_UNORM + IA (`5b5f382c1`):**
  `heap_allocation_size` accepts HostCom vtables under
  `PROCESS_HEAP`; format 65 (`A8_UNORM`, 1 bpp, public
  `dxgiformat.h`) is admitted on the V36.6 color path with the
  `PreparedRenderTargetFormat::from_dxgi` R8Unorm mapping; the
  V44 explicit-subset gate is split into per-conjunct
  `Unsupported` messages (same semantics and order) so reject
  clusters are attributable per conjunct.
- **Sustained-run evidence (maintainer PE runs; operational
  context, not a hardware/spec agreement claim):** the old binary
  faulted `E_OUTOFMEMORY` ×8168 at ~15k live pipelines (first at
  log line 305550) and the guest then INT3-asserted. The HostCom
  binary run recorded `OOM_COUNT=0` and passed that point,
  faulting later at `CreateRtvHeap` with `E_INVALIDARG` from a
  mis-parsed standard descriptor (caller `0x151f75fb4`, verified
  `pe-hostcom2.log:829451`); fixed via a per-caller Standard16
  layout policy in the launch script. That script lives under
  ignored `artifacts/` — it is **not** a committed change, and no
  committed code adopts the per-caller policy.
- **Gate:** `graphics_d3d12` suite — 9 passed, 3 ignored (not
  counted). Guest heap contracts (crt heap-fill, process-heap)
  verified unchanged in `bb18c7fd4`.

## Batch 3 — M1 production-binary exact pixels (`854754244`)

- `xenora run --pixels` (hosted Metal) emits per-frame
  sha256/rgba lines on stdout (pe-session protocol), mutually
  exclusive with `--present-window` and explicit resolutions, and
  forwarded to the supervisor worker.
- The production-binary ordinary-D3D12 Metal present test now
  verifies exact per-frame pixels and hashes through the CLI
  (closes the Batch 1 census gap at
  `phoenix_d3d12_dxgi_present.rs:64-101`).
- Gates (all with Metal validation requested): `phoenix_d3d12_dxgi_present`
  2 passed; `phoenix_v39_production_draw` 3 passed; `pe_session`
  (run `--ignored`) 4 passed, 18 filtered out. The three targets
  are wired into `scripts/test-gpu.sh`.

## V66/V70 design — three families, diagnostic-gated (not implemented)

Reject clusters from Burst C name three families, now ledger-filed
as `V79-V66F1/F2/F3`: (F1) V66 derived-pointer, (F2) V66
dynamic-descriptor, (F3) V70 dynamic-sampler. Sequencing is
diagnostic-gated: a **writer census first** (who writes and
consumes the dynamic pointer/descriptor/sampler state in the
guest, from traces/logs), then per-family diagnostics, and only
then any admission widening with an independent oracle. No code
change is claimed for these families in this batch.

## Batch candidates from decoder inventory (read-only census complete)

Ranked relaxations where the decoder already admits an ISA encoding
that ref/independent still refuse (three-way parity fixes), or where
alignment checks exceed the guide (§3.6.4/§3.6.1 span-only pattern):
(1) generalise unused SRC2/SRC1 zero-selector admission in ref +
independent beyond `V_ADD_NC_U32` to all two-source VOP3/VOP3P arms
the decoder admits as {0,128}; (2) MTBUF format loads span-only
(no components alignment) in decoder/ref/independent; (3)
`buffer_atomic_cmpswap` odd data pair span-only; (4) ignore
cache-hint bits (GLC/DLC/SLC) on loads/stores across MUBUF/MTBUF/
FLAT/SCRATCH/MIMG/SMEM in decoder/ref/independent (TFE and reserved
bits stay strict). Further candidates (VOP2 SRC0 selector space,
partial-EN EXP, `buffer_load_dwordx3`, cndmask inline sources) need
lifter/ISA work and are ledger-filed, not batched blindly.
Multiword *stores* alignment remains an open recheck item: §3.6.4's
pair wording may cover stores, but the just-landed subset decision
is not reversed without fresh primary-source text.

## PE timeline findings (maintainer runs, historical context only)

Main run (`pe-run-main.log`, step-capped): after one clear-only frame
at lines 66186–66310, the guest never executes a command list again.
Burst B: 10,241 × `CreatePrecompiledGraphicsPipelineX` all returning
`E_NOTIMPL` (host does not implement the precompiled-PSO extension;
guest falls back to explicit creation). Burst C: continuous
`CreatePipelineStateX` enumeration (9,474 prepared, 162 failures in
six clusters — pixel-SGPR-init, interpolation-overwrite, V66
derived-pointer/dynamic-descriptor, V70 dynamic-sampler), only 169
distinct logged shader combos, handles strictly increasing, flat
attempt rate with no termination marker. Sustained run (no step cap)
passed 23,304 prepared PSOs and entered further rejecting clusters
(`V44 explicit fixed-function/IA/resource subset`). Removing the step
limit alone therefore buys more enumeration, not draws; whether the
enumeration is finite at the full shader-cache scale is the open
question the 3600s edited-script run answers. No interface derivation
in V79 batches rests on these logs.

MRT (render-target count 5) assessment: not viable as a bounded
batch — the PSO layers already parse 1..=8, but OM binding, the
prepared Metal draw, shader EXP decode (MRT4–7), and present/commit
are all single-target today, and the guest's >1-RTV `ListDxilTarget`
convention is undocumented in-repo. Relaxing the PipelineSpec count
gate alone would only move rejects downstream. Sequenced future
work: (1) observe guest >1-RTV convention + blend state from logs,
(2) decoder/shader MRT4–7 widening, (3) Metal prepared MRT draw,
(4) OM binding array, (5) only then open V36/V44 gates.
(Ledger row `V79-MRT`; assessed not viable this batch, unchanged.)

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
| `cargo test --locked -p xenora-semantic-review --test smem_buffer` (exit 0, pipefail) | Batch 1 | 3 passed, 1 ignored (Metal variant not counted); P0-B x8 refusal verified |
| `cargo check --locked -p xenora` (exit 0, pipefail) | Batch 1 | compiles with P0-B + HUD + pacing P1/P2 edits; window GPU test rerun pending (PE GPU job held the device) |
| `cargo test --locked -p xenora --test phoenix_d3d12_dxgi_present -- --ignored` (MTL validation env) | M1 batch | 2 passed — production `xenora run --pixels` verifies exact per-frame pixels through the CLI |
| `cargo test --locked -p xenora --test phoenix_v39_production_draw` (MTL validation env) | M1 batch | 3 passed |
| `cargo test --locked -p xenora --test pe_session -- --ignored` | M1 batch | 4 passed, 18 filtered out |
| `cargo test --locked -p xenora-loader --test graphics_d3d12` (`gate-graphics-hostcom.log`) | `5b5f382c1` | 9 passed, 3 ignored (not counted) |
| crt heap-fill + process-heap filtered runs (`gate-crt.log`, `gate-x15heap.log`) | `bb18c7fd4` | 1 passed each; guest heap contracts unchanged |
| Full `cargo test --locked -p xenora-semantic-review` | Batch 1 | pending full rerun after PE GPU job clears |

## Scout integration (public prior art, facts only)

Two scout rounds over larpcity/larp (+gamingwithhomie redirect, identical
lineage), larp-amd, xcl-mac, ScarlettMac, ReVictory-RDNA3, VIctory-xmem,
ReVIctory, longroad, MiniXS, victory-bogdy, plus Leonida/palmetto/five-star
measured docs. No code copied; mechanisms reimplemented independently.
Dispositions for Xenora:

- Descriptor heaps: title requests 1,245,184 slots. Layouts are exactly
  1M (title end 606,782, null-clamp past it) or 2M uncapped (title end
  1,703,934) with SINGLES 131,072 + STAGED 262,144 reserves; intermediate
  sizes are invalid because replacement shaders bake the constants. Our
  cap is already the 2M uncapped size and the title's Extended32 heap
  (guest-supplied address) works; no probe needed on Metal.
- Fence slot 12 (done): returns address of the completed-value cell
  (LARP keeps value at object+0x10 with a 16-byte header; title uses the
  returned address, not the offset). Our separate cell matches the
  observable contract; barrier header fields at +0x18/+0x30 are zeroed.
- Queue slots (done dual): console inserts two methods before Signal
  (Signal 16, Wait 17); ExecuteCommandLists is slot 10 in both layouts.
  PresentX sits at older slot 30 / newer slot 32 (ours: slot 32 gated).
- PresentX planes (future): 72-byte plane records, colour_space at +0x28;
  base plane = first colour-space-12 plane with a resource, else plane 0;
  others composite premultiplied over in order; placement is constant
  full-screen for this title. Our single-resource gate will need this
  when real present frames arrive.
- Precompiled PSO (deferred, keep E_NOTIMPL): slot 57/67 descriptors are
  measured (0x108/0x48 records, state/layout/stage blobs) but the state
  blob is undecoded in all public sources; returning success without it
  would suppress the guest's working slot-86 fallback. Revisit only with
  cross-validation oracles from slot-86 streams for the same pipelines.
- Shader-cache sessions: no surface in Xenora yet; if added, miss =
  DXGI_ERROR_NOT_FOUND with *valueSize set to 0 (null-safe), and session
  discrimination by explicit Session/Session1 IIDs only.
- PSO-wait watchdog: title kills a frame thread whose heartbeat stalls
  ~30 s (many small pipeline waits can sum past it). Ours are synchronous
  on the guest thread, so no wait-budget analogue is needed today.
- Wave64: we execute native wave64 lockstep; halves-splitting hazards in
  prior art (LDS ordering, cross-half reads) do not apply, but exact
  cross-lane semantics (ballot/readlane/bcnt) remain correctness-critical.
- XMem physical pools: 0x380 flag + 0x2004 cached / 0x2404 write-combine
  protections are already admitted shapes here (env gates on); address
  windows ≠ commits ≈ resident backing — keep counters separate.

Round-2 deep-scout deltas (all 11 repos re-scouted at module level):
descriptor-heap probe is once-only before first translation (2M iff wide
variants complete AND a trial 2M heap creation succeeds, else 1M; null
slot = views−1 published before translation; reserves SINGLES 131,072 +
STAGED 262,144 + null give title end 606,782 (1M) / 1,703,934 (2M)) —
our cap is already the 2M size and the title's Extended32 heap supplies
its own address, so no probe is needed on Metal. Fence object in LARP
layout carries value at +0x10 under a 16-byte header (title uses the
returned address, not the offset — our separate cell matches).
Queue kind dword sits at object +0x10 in that layout (title reads list
type right after the header): our zeroed COM header returns 0 there;
watch for submission-routing symptoms. PresentX planes are 72-byte
records (colour_space at +0x28; base = first colour-space-12 plane with
a resource, else plane 0; overlays premultiplied over in order;
placement full-screen for this title). Wait64 rule: prefix → publish →
test → suffix-only-if-holds; NEVER waits and bottom-of-pipe publication
are the audit points (separate audit running). BVH-builder dispatches
must actually execute (holding them blacks out indirect lighting);
wave64 halves hazards do not apply to our native wave64 execution, but
cross-lane ops (mbcnt/readlane/writelane/ds_permute/mask-as-data) must
stay exact over all 64 lanes. Legacy-mul elision is proof-gated there;
our reference stays exact. Precompiled PSO (slot 57/67): keep
E_NOTIMPL — success without a state-blob decode would suppress the
guest's working slot-86 fallback and likely unblock slot-55 derive
calls we cannot answer. Shader-cache sessions: no surface here yet;
if added, miss = DXGI_ERROR_NOT_FOUND with *valueSize=0 (null-safe),
session discrimination by explicit Session/Session1 IIDs only.

PE frontier runs (maintainer script, 3600s wall, no step cap unless noted):

| Run log | Binary milestone | Exit | Steps | Notes |
|---|---|---:|---:|---|
| pe-run-main (step-capped) | MUBUF loads | StepLimitExceeded | 2,000,000,002 | frames=1 draws=0, V44=9,474 |
| pe-sustained-A | no step cap | INT3 after E_OUTOFMEMORY | 5,078,109,517 | V44=23,304, OOM×8,168 |
| pe-hostcom1 | HostCom split | FAULT CreateCommandListX | 479,288,300 | heap-size query missed HostCom kind |
| pe-hostcom2/pe-fence1 | +heap-size fix, fence slot 12 | INT3 at Alloc2 reject | ~5.08B | RtvHeap Standard16 caller next |
| pe-rtvfix1 | +Standard16 caller | AV at Barrier146 packet write | 5,073,211,491 | list object fields aliased vtable |
| pe-alloc2fix1 | +Alloc2 layout 0x100 (same binary as fence1 for barrier) | AV at Barrier146 | 5,076,933,183 | V44=34,956 (format widening) |
| pe-barrierfix1 | +COM header separation | FAULT unknown list slot 126 | 5,072,962,304 | slot 126 recorder fallback next |
| pe-wave4 (bd5f3ddcb) | slot 126 + slot 75 recorder fallbacks | FAULT `ListSetIndexBuffer` IllegalInstruction(254) | 5,066,096,295 | frames=1 last_draws=0, V44=35,100 plateau, SLOT75 hit once; the bind-state sequence (caller 0x1500328be) calls the console index-buffer slot (desktop 43 → console 47) with a null view (`rdx=0`) after setting pipeline/root from real objects. Wave-5 treats a null view as clearing the index binding. |
| pe-wave5 (4108d2d14) | +null-IB clear, empty-list tolerance, presenter mailbox, sharded binary archives | FAULT unknown list slot 23 | 5,064,770,195 | frames=1 last_draws=0, V44=35,100, IBNULL hit once and passed; next call is console slot 23 (OMSetBlendFactor, `rdx=float[4]*`, caller 0x150032a0c). |
| pe-wave6 (874a124ab) | +slot 23 OMSetBlendFactor end-to-end, recorded IB clear, QoS threads, fence-cell sync-all, archive hardening, blend-factor completeness | FAULT barrier146 type-2 record | 5,068,998,610 | frames=1 last_draws=0, V44=35,100, BLEND:1 (factor [1,1,1,1]); enhanced-barrier group Type=2 (GLOBAL) rejected by type-1-only admission. |
| pe-wave7 (db9aeb09e) | +barrier146 type-2, quad-mask recording, sparse-MRT seam, fence blocking wait, guest QoS | FAULT `OMSetRenderTargets` InvalidDescriptor | 5,074,894,975 | frames=1 draws=0, QUAD:1 (mask all-ones), BLEND:1; V370 BGRA-only entry check rejected the guest target. |
| pe-wave8 (3bb96bd48) | +OM routing to generic path | FAULT `OMSetRenderTargets` InvalidResourceHandle | 5,080,294,172 | frames=1 draws=0; non-BGRA routing exposed that MSAA-registered (placed-linear) targets are absent from the generic `resources` registry. |
| pe-wave9 (46a887345) | +MSAA target recording, larp robustness batch, archive CLI session, generalized vertex buffers | build failed mid-flight (concurrent speed-agent edits), relaunched after agents land | — | Watch for `OM-MSAATARGET`, vertex-buffer/draw admission, first `V36-RETIRE draws>0`. |

Wave-5 batch (`4108d2d14`, verified locally before launch: workspace
check, loader-lib 1365 passed/10 ignored, metal-lib 27 + binary-archive
2 passed/2 ignored, graphics_d3d12 + graphics_lifecycle + resolution-CLI
pass; ignored GPU variants not counted):

- Null index-buffer view = clear (logged `[PHOENIX-V36.9-IBNULL]`).
- Closed empty command lists are no-op successes: preflight no longer
  refuses them and the V36 cooperative pump retires zero-command jobs
  with `draws=0` instead of poisoning the queue. The synthetic
  frame-executor layer still refuses empties (separate path, unchanged).
- Window presenter: latest-wins mailbox, deadline-anchored wait,
  occlusion skip, close-path frame accounting; headless sampled
  readback skipped when a window observer is installed.
- Metal binary archives: plural shard attach/save/stats APIs with
  singular wrappers, render add-before-create harvesting, strict
  fail-on-miss skipping harvest in the same build, latched any-non-zero
  `MTL_SHADER_VALIDATION` parsing.

Apple scout round (2026-12-11, read-only, docs fetched; no benchmarks
claimed): CAMetalDisplayLink is the constant-30 recipe (CAFrameRateRange
30/30/30, latency 2.0 to start, plain `presentDrawable:` only — timed
presents assert under a link; prep work landed as follow-up agents);
MetalFX spatial wants a coherent sRGB/perceptual pairing and no
extra full-screen quad when the target qualifies as the private output;
binary-archive strict mode must not self-harvest (fixed above) and
shard count/device identity remain unbounded (open); shader-compile
parallelism is blocked by three Xenora-side locks plus missing
singleflight dedup (instrument first, then unblock, then pool sized by
`maximumConcurrentCompilationTaskCount`); thermals want QoS-classed host
threads (guest worker = userInitiated, utility workers = utility) and a
reactive thermal tier — logging only today. Implementation agents for
QoS, legacy-mul elision, flat interpolation, fence-stall watchdog, and
display-link prep were launched from these findings; results pending
central verification.

## Limits

- No commercial-title execution claim is made by V79 batches.
  Pre-takeover maintainer PE runs are recorded only as historical
  baseline context (frames/draw/reject counts), never as V79 evidence
  and never as the source of interface derivations.
- Typed-buffer, depth, sampler, and format matrices beyond the
  existing fixtures remain open (V78 P1 items carried in the ledger).
- Performance: no AC-power protocol measurement yet in V79; battery
  timings, if any, are labelled exploratory.
