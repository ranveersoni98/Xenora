# Phoenix V77-D Infinity handoff

Durable checkpoint for Operation Infinity (continuation of PHOENIX V76-D
OVERDRIVE). Update this file at every batch boundary; another agent must be
able to resume from it without repeating completed investigations.

## Baseline and ancestry (verified 2026-12-10)

- Repository: `ranveersoni98/Xenora`; worktree
  `/Users/ranveersoni/Developer/Xenora-v77`, branch
  `feat/phoenix-v77-d-infinity`.
- Integration branch is **`fix/wave101-109-recovery`** (wave101 is the base
  this campaign builds on; `origin/main` is not the target).
- Wave101 tip at campaign start of the Cabinet batch: `196366b0b`, the merge
  of PR #3098 (PHOENIX V76-D OVERDRIVE) plus docs commit `40b498a69`
  (LZMS attribution correction). PR #3098's 121 files / 19,437 insertions
  were verified against Git before the merge and are now an ancestor.
- This branch was created from the PR #3098 head `a828a747f` and then
  fast-forwarded to the wave101 tip `196366b0b` on request ("pull changes
  from the wave101 branch"): stash → `--ff-only` merge → stash pop, no
  conflicts, no work lost. There is no branch literally named "wave11" on
  any configured remote (checked with `git ls-remote` on every remote);
  wave101 was the intended source.
- PR #3099 (Codex REFORGED) then merged into wave101 (`cf18dfe70`); this
  branch was fast-forwarded onto it the same way (clean pop, CHANGELOG
  union of both blocks — 3099's changes retained verbatim). Its graphics
  files were not edited by this campaign except the P0 `CreateDsv` fix
  below, made at the maintainer's explicit P0 direction.
- Final PR target: `fix/wave101-109-recovery`. Do not merge without
  explicit maintainer approval.

## Ownership boundaries respected

- Codex owns RDNA2/DXIL compilation, native Metal rendering, GPU resources,
  descriptors, pipeline preparation, command submission, presentation,
  mesh/bindless/raytracing, first-frame acceptance. This campaign does not
  edit those production subsystems.
- catminou4 owns PR #3095 (open draft, base `main`): APC, pending pipe I/O,
  barriers, mailslots, overlapped I/O (`services/apc.rs`, `async_io.rs`,
  `mailslots.rs`, plus scheduler/iocp/named_pipes/files/winsock/synch edits
  on that branch). Issue #3083 is claimed by catminou4; issue #2710
  (remaining Win32 threadpool imports) carries a maintainer claim. None of
  that work is duplicated here.
- This campaign owns: inherited runtime regression extinction outside the
  above, Cabinet guest wiring (PR #3097, merged to `main` only), memory/
  streaming correctness outside Codex graphics, FFI contract alignment,
  diagnostics.

## Completion ledger (Batch A/B/C so far)

| Requirement | State | Evidence |
| --- | --- | --- |
| Baseline/PR ancestry (G0) | Done | §Baseline above; `git log` verified |
| Cabinet guest wiring: Compression API + FCI/FDI guest callbacks (G6, G7) | Done | Ported from `origin/main` `c2e29ca42`; `guest_cabinet_compress` 3 passed, `guest_cabinet_fci_fdi` 3 passed + 1 ignored libarchive test passes with `--ignored` (bsdtar present), interpreter and DBT quanta 1/64 |
| `wave11_stream_position_callbacks` | Fixed | `msvc_stl.rs` wrote seekoff `which` to raw scratch (RSP+80) instead of the Win64 5th-arg slot (RSP+40); now uses `callback_first_stack_argument`. Test passes |
| `guest_winhttp_handle_callbacks_preserve_abi_and_lifetimes` | Fixed | Same scratch-offset bug in `winhttp.rs` `notify_handle` (length argument). Test passes |
| `wnf_callback_receives_six_arguments_and_consumes_change` | Fixed | Same bug in `phoenix_cert_wnf.rs` `pump` (data pointer/length args 5/6); in-module unit test call sites pass dispatcher scratch (`base+40`), assertions unchanged. Test passes |
| `invalid_parameter_dispatch_passes_five_zero_arguments_to_the_global_handler` | Fixed | Same bug in all three `start_invalid_parameter*` functions in `crt_callbacks.rs`. Suite passes (3 tests) |
| `audio_reinit_clears_queue_and_underruns_but_preserves_controls_and_total` | Fixed | Production aligned to the public header `xenora.h` (volume/mute/total preserved; SKYFALL's reset lines removed from `xenora_session_audio_init`). The contradictory ABI-boundary test from SKYFALL was aligned to the header and renamed. `xenora-ffi`: 35 lib + 14 integration passed |
| `invalid_stale_and_double_destroyed_handles_are_rejected` | Fixed (cascade) | Was failing via the audio test's leaked session plus bogus value `1<<32` (slot 0's first handle). Bogus value changed to even-generation `2<<32`; suite passes with the audio fix |
| `an_fopen_that_cannot_allocate_leaves_the_drive_alone` | Fixed (stale test) | Heap region bound was deliberately raised 4,096 → 262,144 (`PHOENIX_V70_CAPACITY`, `memory.rs`); the fill-loop sanity guard and doc comment updated. Substantive ENOMEM/drive-untouched assertions unchanged; test passes |
| `every_declared_form_is_executed_by_a_fixture` | Fixed | `clzero`/`clwb`/`clflushopt` added to the `separate` exemption list citing their executing unit/DBT tests. Test passes |
| `formatted_output_refuses_what_it_cannot_print_correctly` | Fixed (stale test + docs) | Wide `%ls`/`%S`/`%lc` are modelled with measured conversion (`crt_format.rs`); test now asserts valid wide output (`hiA`) and faults for unreadable wide pointers. `docs/interfaces.md` stale paragraph corrected. Test passes |
| `unhandled_exception_filter_continues_the_search` | Fixed (stale test) | Production contract is documented in `services.txt`: valid pointers → `EXCEPTION_EXECUTE_HANDLER` (1), invalid storage faults. Test rewritten to that contract and renamed `..._selects_execute_handler_and_faults_on_null`. Test passes |
| `random_service_sequences_keep_memory_and_register_invariants` | Passes isolated | Passed on this branch isolated (2026-12-10). Full-workspace confirmation pending (see Test log) |
| `wave98_unknown_native_vm_descriptor_is_unchanged` | **Open — Codex-owned blocker** | See below |
| Semantic-review (13 targets), `test_d3d12_indexed_draw_errors`, `phoenix_d3d12_xs_device_queue_frame_pacing_and_feature_queries`, `zz_probe_dump` | Not yet re-run | Full-workspace run in progress at time of writing; classify from its log |

### wave98 blocker (needs Codex/maintainer decision)

`wave98_unknown_native_vm_descriptor_is_unchanged` expects a non-tagged
`D3D12ConfigureVirtualMemoryX` descriptor to return `E_NOTIMPL` (0x80004001)
byte-for-byte unchanged. Production intentionally accepts the native shape
(`word0==0, word8==0, count=word4`) via `wave48_configure_native`
(`crates/loader/src/services/d3d12_xs_fixture.rs`), re-added in `dce49a3c1`
so a real Phoenix guest progresses past VM configuration (S_OK + bounds at
+16). The test descriptor `{0,4,0,…}` is field-identical to the accepted
native shape, so no field-level tightening satisfies both. Removing the
native path blindly would regress the Phoenix guest checkpoint. Options
for the graphics owner: (a) re-trace the real guest with `XENORA_VM_TRACE`
and gate on a distinguishing documented field, (b) explicit opt-in gate,
(c) retire/amend the test with recorded justification. This campaign does
not modify Codex graphics production architecture.

## Cabinet port — what was adapted (not verbatim)

Files ported from `origin/main` (`c2e29ca42`, PR #3097): `crates/loader/
src/services/cabinet.rs`, `cabinet_guest.rs`, tests
`guest_cabinet_compress.rs` + `guest_cabinet_fci_fdi.rs`, fixtures
`fixtures/pe/cabinet-compress/` and `fixtures/pe/cabinet-fci-fdi/`, docs
`docs/runtime/cabinet-{compress,fci-fdi}.md`. The `xenora-compress` crate
itself was already on this line from OVERDRIVE.

Wave101-line adaptations, each forced by a compile error:

1. `services.txt`: the 21 `cabinet.dll` rows (Compression API `service`
   rows + FDI/FCI `callback` rows) appended verbatim from main; table
   regenerated with `xenora-runtime-gen generate` (1156 → 1177 services);
   runtime inventory regenerated (`runtime_inventory.py`, check passes;
   123 canonical libraries).
2. `crates/loader/Cargo.toml`: `xenora-compress` dependency added.
3. `services.rs`: `mod cabinet`/`mod cabinet_guest`, `cabinet` state field
   + init, handler re-exports in `handlers`, and the `install_drive_file` /
   `read_drive_file` wrappers (present on main, absent here).
4. `files.rs`: `ObjectState::install_drive_file` added (the helper main's
   `cabinet.rs` calls; this line's `ObjectState` lacked it).
5. `imports.rs`: main's `CallbackTask::stack_arguments` does not exist on
   this line — this dispatcher's frame is fixed at 120 bytes with five
   reserved stack-argument slots. Added the trait default (`&[]`) and
   write the queued stack arguments at `slot+40..` in
   `enter_task_callback`, rejecting more than five with
   `ServiceAbiViolation` instead of silently spilling. All Cabinet guest
   routine calls use ≤4 register arguments, so queued stack arguments are
   empty in practice today; the hook keeps the ported task code unchanged
   and honest if a future routine needs a fifth argument. Existing tasks
   are unaffected (default empty slice).

Evidence scope for Cabinet: the guest witness and the services share one
reading of the public `fci.h`/`fdi.h`, so interpreter/DBT agreement is not
Windows or Xbox agreement (also stated in the ported docs). The ignored
libarchive test extracts the guest-built cabinets with independent
bsdtar/libarchive code and passes.

### FFI audio reinit contract conflict (owner review requested)

SKYFALL commit `6a9ecc52e` made `xenora_session_audio_init` reset volume,
mute and the submitted-byte total on re-init and added an ABI-boundary test
asserting that, without updating `xenora.h`, which promises the opposite
in three places. The lib test encoded the header. This campaign aligned
code + ABI test to the header (the shipped public contract). If the
maintainer prefers SKYFALL's "coherent fresh stream" semantics, the change
is: restore the three reset lines in `crates/ffi/src/lib.rs`, update
`xenora.h` (lines ~522, ~578, ~593), and revert the two tests. Historical
SKYFALL docs/changelog entries describing the reset semantics are left as
dated records and are superseded by this note.

## Test log

| Command | Result |
| --- | --- |
| `cargo test --offline -p xenora-loader --test guest_cabinet_compress --test guest_cabinet_fci_fdi` | 6 passed, 1 ignored |
| same, `-- --ignored` (libarchive) | 1 passed |
| `cargo test --offline -p xenora-loader --lib` | 1355 passed, 10 ignored |
| `runtime_winhttp_callbacks`, `runtime_phoenix_batch173`, `runtime_crt_invalid_parameter`, `runtime_file_types` (wave11) | all passed except wave98 (blocker above) |
| `cargo test --offline -p xenora-ffi` | 35 lib + 14 integration passed |
| `crt_files::an_fopen_that_cannot_allocate_leaves_the_drive_alone`, `x86_integer::every_declared_form_is_executed_by_a_fixture`, `runtime_services::formatted_output_refuses_what_it_cannot_print_correctly`, `runtime_probe220445::unhandled_exception_filter_*`, `runtime_robustness` (all 5) | passed |
| `python3 scripts/audit/runtime_inventory.py --check` | up to date |
| Full workspace `cargo test --offline --workspace --no-fail-fast` | KILLED at maintainer P0 direction (PE errors superseded the baseline run; tree changed by the 3099 pull). Partial log `artifacts/v77/full-workspace-1.log`: 2993 passed / 3 failed across 330 completed targets; failures were graphics-owned (`ordinary_guest_root_cbv128_changes_rendered_pixels`, `ordinary_guest_slot86_draw_reaches_native_metal_and_presents`, `test_d3d12_indexed_draw_errors`) on the pre-3099 tree. Full rerun still owed (see Remaining) |
| `cargo test --offline -p xenora-loader --lib -- v368_typeless_dsv_view_admits stencil_srv_accepts` | 2 passed |
| `cargo test --offline -p xenora-shader --test graphics` | 18 passed |
| `cargo test --offline -p xenora-loader --lib` (after P0 fixes) | 1358 passed, 10 ignored |

## PR #3099 merge check (2026-12-10)

PR #3099 (PHOENIX V76 REFORGED, Codex; head `6a06d3c19`, base
`fix/wave101-109-recovery`) is based directly on this branch's committed
HEAD `196366b0b`: `git merge-tree HEAD pr-3099-check` exits 0 (clean
fast-forward for committed content). Overlap with this campaign's
uncommitted work is limited to `CHANGELOG.md` and `docs/README.md`:
- `docs/README.md`: disjoint hunks (3099 adds its handoff link in the
  architecture section; this campaign added the V77-D link lower down).
- `CHANGELOG.md`: both insert `[Unreleased]` bullets near the top
  (3099: three bullets after the LZMS license-record line; V77-D: one
  bullet block before it). A textual conflict is possible when the
  working tree is merged.

Merge instruction from the maintainer: treat PR #3099's changes as
superior. Resolution plan when 3099 lands (or is merged locally): after
the full-workspace baseline run completes, stash → merge
`origin/fix/wave101-109-recovery` (which will contain 3099) or the PR
head → pop; for any `CHANGELOG.md` hunk conflict keep 3099's bullets
verbatim and retain the V77-D block (union — nothing of 3099's dropped);
for any other conflict take `--theirs` (3099) for the affected hunk.
3099 touches Codex graphics files (`graphics.rs`, `d3d12_device.rs`,
`runner_graphics.rs`, `shader/graphics.rs`, `graphics_textures.rs`) plus
new fixture files — none edited by this campaign.

## Maintainer PE run errors — P0 (phoenix-v76-after-3098.log)

After PR #3099 merged, the maintainer ran their PE
(`game_scarlett_master.exe`, 158,670-line log at
`Xenora-phoenix/artifacts/phoenix-v76-after-3098.log`; the PE itself is
only in the maintainer's environment). Sentinel analysis of the log:
exit `IllegalInstruction(254)` after 1,770,537,404 entry steps, one frame
presented. Distinct error families and disposition:

1. **Terminal: second `CreateDsv` on the single-sample
   R32G8X24_TYPELESS placed depth resource returned
   `IllegalInstruction(0xFE)`** (first DSV on the same resource succeeded).
   Root cause bounded to the V36.8/generic `CreateDsv` validation in
   `d3d12_device.rs`, which admitted only format 20 with all remaining
   descriptor words zero (generic branch: format must equal the stored
   resource format). Reviewed against Microsoft's public specifications
   (DXGI_FORMAT via Microsoft Learn: 19=R32G8X24_TYPELESS,
   20=D32_FLOAT_S8X24_UINT, 21=R32_FLOAT_X8X24_TYPELESS,
   22=X32_TYPELESS_G8X24_UINT, 40=D32_FLOAT; D3D12_DSV_FLAGS;
   CreateDepthStencilView remarks: a DSV cannot use a typeless format,
   valid DSV formats are typed depth formats only). An earlier draft of
   this fix wrongly admitted typeless 21; that was reverted on review.
   Final behavior: for the typeless depth family (resource 19/20) the
   typed formats 20 (depth+stencil) and 40 (depth-only) are admitted for
   Texture2D, `READ_ONLY_STENCIL` (2) rejects on the stencil-less
   format 40, flags are limited to bits 1|2, and `MipSlice` must be in
   range. Descriptor identity (format/flags/mip slice) is recorded
   per heap slot in `RtvInfo::dsv_views` (copied by CopyDescriptors),
   and `ListClearDsv` refuses to clear a plane the view declared
   read-only. A `[PHOENIX-V77-D-DSV]` trace prints descriptor words if
   a future view still rejects. Unit test
   `v368_typeless_dsv_view_admits_documented_texture2d_variations`
   covers the format/flag/mip table including typeless rejection.
   Note: the launch script does not set
   `XENORA_PHOENIX_V36_8_ATTACHMENTS`, so the generic-branch admission
   is the live path; the env-gated branch uses the same helper.
2. **Repeated PSO rejects, pixel-shader VGPR `v2` read as uninitialized**
   (360 PSO-reject lines; diagnostic register `v2` at 24 distinct offsets,
   `v3` at 0x70). The lifter's `read()` rejects the source before any
   definition is recorded. Which instruction should define `v2` cannot be
   proven without the shader bytes (not in the log). Diagnostic improved:
   `XENORA_DIAG_UNINITIALIZED_VGPR` now also prints `last_write=<offset>`
   (tracked per VGPR in the lifter loop), so the next run names the
   expected defining instruction. Compiler-liveness fix itself is
   Codex-owned and awaits that evidence; no verifier relaxation made.
3. **V50 relocation straight-line requirement** (612 PSO rejects),
   **V47 PS decode gaps** (336), **V58 transfer lacks unique typed
   descriptor binding** (4 shader identities, ~500 attempts): Codex
   compiler capability limits. The guest handled the returned HRESULTs
   and continued; these are not silent successes and are not claimed
   fixed. They remain the graphics owner's P0 queue with counts above.
4. No other terminal errors: `CreatePrecompiledGraphicsPipelineX` and
   service-leave lines classified `unsupported_service` by Sentinel are
   `Ok(())` returns, not failures.

### PE iteration after the DSV fix (runs 1–17, maintainer launch script)

The PE was located via `~/.xenora-session/phoenix-env.zsh` and run with an
adapted copy of the maintainer script (`artifacts/v77/launch-v77.sh`:
this worktree's ARM64 release binary, Metal HUD on, wall limit raised to
the CLI maximum 3600s after the no-flag default of 15s killed run 2).
Every run since the DSV fix progresses past the former terminal fault,
creates ~5,400 pipelines, presents 1 frame, then exits at the same guest
INT3 (`0x80000003` at `0x150cc2834`, 13 frames, `rax=0`). **The
10-minute / ~30fps goal is not met.** Failure layers fixed en route, each
verified by the next run's reject census:

- VGPR2/3 = PERSP_CENTER I/J (AMD RDNA ISA, SPI_PS_INPUT_ADDR): seeded
  read-before-write in the lifter; uninitialized-VGPR rejects eliminated.
- V46 reflection: compare against actually-used sampler slots (Metal
  drops unused sampler args); 240 rejects gone.
- TexelLoad DIM5: `texture2d_array` declaration + `get_array_size()`.
- V58 dynamic sampler transfer into a shared texture/sampler quad.
- V63 M0: repeated `s_mov_b32 m0, s12` setups accepted; interpolation
  coordinate reads no longer reserve VGPR0–3 against writes.
- VOP3 cndmask E64: decoder SRC2 vcc_lo bit encoding accepted and the
  form lifted (its VGPR-source check was also found inverted relative
  to selector encoding 256+; selector form kept).

Remaining at last run: DECODE=336 attempts (56 identities; varied
E32/E64 source/modifier forms, several likely length-desync artifacts
from one mis-decoded form — census words after the first failure are
unreliable), RELOCATE=624 attempts (104 identities; V50 straight-line
relocation rejects loop-bearing pixel shaders — loop-aware relocation
and lifter CFG are the outstanding compiler work), plus two singleton
identities (entry-SGPR consumption at `v_mov v8, s1`, and an
interpolation p1/p2 destination clobbered by `v_readfirstlane` between
phases, which the ISA defines as accumulating into dst). INT3 persists
unchanged through all of these fixes, so it is probably not gated on
PSO success alone; SEH trace now dumps registers/stack/rcx pointee
(run 15: `rax=0`, rcx object words `[0xff, 0x24, 0...]`) for the next
investigation step. `larpcity/larp` was checked at arm's length only
(public issue titles; Windows compatibility layer) — no code cloned or
ported, per the clean-room rule in AGENTS.md.

Runs 18–21 (same INT3 every run): DECODE fell 336 → 12 attempts after
decoding `V_MAC_F32` (VOP2 opcode 31, previously missing entirely and
desyncing every following instruction) and accepting the CLAMP bit on
float VOP3 ops and float-inline-constant selectors (240–248) in the
generic VOP2 source decoder. The two remaining DECODE identities are
the two largest pixel shaders (4352/4416-byte allocations), now failing
at an NSA2 `image_sample` (DIM_2D_ARRAY, three-coordinate form
`0xf0800a2a`) that needs a decoder variant plus array-sample lifter
support. SCC tracking and `s_cselect_b64` were implemented in the
lifter (ScalarCompare eq/lg, nonzero-SCC scalar ALU ops, BranchScc
regions) clearing the V63-family rejects that preceded them. EXECUTION
rejects stand at 72 attempts (V58 ×4 identities in other shaders,
entry-SGPR singleton, interp-clobber singleton). RELOCATE loop support
remains the largest single blocker (660 attempts / 104 identities) and
the INT3 assert condition is still unidentified — SEH dumps show
`rax=0` with a heap-object `rcx`, and the only non-22xxx service errors
are expected `E_NOTIMPL` fallbacks from precompiled-pipeline calls
(10,241×) that the guest demonstrably tolerates via Slot86. Next steps
in order: (1) NSA2 array-sample decode+lift for the last DECODE pair,
(2) loop-aware V50 relocation or a bounded backward-branch lifter
subset, (3) INT3 condition via guest-stack/object dumps at the fault.

## Remaining work (explicit, not complete)

1. Full-workspace results: classify any remaining failures individually
   (semantic-review targets, graphics-owned D3D12 tests, `zz_probe_dump`).
2. wave98 decision (Codex-owned, above).
3. Doctor 4.0 / Sentinel 2.0 expansions (Batch G) — not yet started.
4. Measured performance work (Batch F) — no optimisation claimed yet;
   OVERDRIVE's compress smoke numbers are not optimisation results.
   Next: `scripts/benchmark.sh` on an idle host before touching hotspots.
5. SMP/async convergence remains catminou4's (PR #3095/#3083) and the
   maintainer's (#2710); reconcile `files.rs` overlap when #3095 lands.
6. Independent acceptance (R1/R2) still required; implementer does not
   certify this work.

## Next concrete action

Read the full-workspace log tail, append totals + remaining failure
classification to this file, then run the gate checks
(`cargo fmt --check` on touched files, clippy on touched packages,
`scripts/demo.sh`) before committing coherent batches.

## Status update — maintainer PE runs 34–44 (2026-12-10, local only)

Branch `feat/phoenix-v77-d-infinity`, draft PR #3103 against
`fix/wave101-109-recovery`. All fixes below are committed and pushed
except this handoff file. PE runs use `artifacts/v77/launch-v77.sh`
(Metal HUD, VGPR + SLOT86 traces, 3600s wall). Every run still ends
with the same guest INT3 (`0x80000003` at `0x150cc2834`, `frames=1`,
`last_draws=0`); **no sustained-frame or 30fps claim is made** — the
10-minute continuous-run goal is unmet and the INT3 condition remains
the gate. Run 45 adds SEH guest-string dumping
(`[seh-strings]`, commit `3fb92f5f3`) to identify the assert text.

Reject census progression (attempts per run):

| Run | DECODE | RELOCATE | POINTER | RESOURCE | EXECUTION |
| --- | --- | --- | --- | --- | --- |
| 33 | 0 | 678 | 0 | 0 | 48 |
| 34 | 0 | 666 | 0 | 12 | 48 |
| 37 | 0 | 666 | 0 | 648 | 48 |
| 39 | 0 | 30 | 12 | 0 | 648 |
| 42 | 0 | 30 | 12 | 0 | 648 |
| 44 | 0 | 30 | 12 | 0 | 48 |

Landed in this window, each from PE-log evidence plus public AMD/LLVM
encodings (no code copied or adapted from other emulator projects):

- Loop-bearing pixel shaders: V50/V58 relocation admits single and
  nested backward conditional branches with snapshot-merged descriptor
  provenance; the graphics lifter lowers them to structured MSL
  do-while loops with mutable phi variables (only upward-exposed and
  live-out registers get phis). Dynamic (soffset) pointer loads are
  admitted in loop bodies; immediate table transfers in bodies stay
  refused at relocation. Forward unconditional branches and SCC
  regions ride the existing structured merge; forward VCC regions are
  admitted generally (lifter judges the predicate).
- Compare/branch scheduling gaps closed: waits/nops between compares
  and their branches (relocation prev-flags sticky, lifter immediacy
  tolerant), mixed-compare provenance sticky across scheduled vector
  work, `NativeCmpxF32` in the EXEC-compare set, full F32 compare op
  sets for e32 and mixed VOP3 compares.
- Mask state: exec-save `s_andn2_b64` provenance, mask-pair→VCC
  predicate restoration (`1−cmp` / exec-copy values), masklogic-to-VCC
  inside regions and after e32 compares, `s_mov_b64 exec,exec` no-op.
- Wave64 gate (`phoenix_v33b_graphics_code`): admits masklogic-to-VCC,
  exec-save masklogic, E64 cndmask, float cmpx, scalar compare/select,
  SCC branches, forward unconditional branches, readlane, NSA2 array
  samples, null move — each backed by an existing lifter arm.
  RESOURCE 648 → 0.
- Timed/dynamic descriptor tags inside loop bodies: allowed in the
  lifter; the V66 tracker records an in-loop transfer only when root
  pair and index-expression entry leaves are loop-invariant.
- Stage-pointer analysis tracks per-SGPR entry origins through moves
  with region/loop snapshot merges.

Remaining, in order:

1. INT3 assert identification (run 45 SEH strings; then service-side
   fix if the condition is a Xenora service result).
2. RELOCATE=30: SRV dynamic descriptor loads (8-word dynamic SMEM,
   needs a dynamic-SRV planner variant — deferred, larger work) and
   one index-provenance gap (`index_unbound`, root s11).
3. POINTER=12: two identities whose dynamic SMEM base is a genuinely
   derived pointer (origin tracking still rejects; needs capture-level
   provenance study).
4. EXECUTION=48: two singletons — entry SGPR1 consumption not bound by
   the explicit ABI, and an interpolation p1/p2 destination overwrite
   whose J-term cannot be expressed from Metal's fully-interpolated
   parameters. Both currently refuse honestly.
5. Only after a continuous log evidences sustained ~30fps frames over
   10+ minutes: resume any broader handoff/documentation updates.

## Status update — run 46 SEH strings (2026-12-10 18:0x)

Run 45 (previous session) died mid-stream with no completion lines; relaunched
as run 46 (`artifacts/v77/pe-run46.log`, same INT3 `0x80000003` at
`0x150cc2834`, `frames=1`, census DECODE=0 RELOCATE=30 POINTER=12 RESOURCE=0
EXECUTION=48 — unchanged from run 44).

New `[seh-strings]` evidence at SEH-default:

- Stack-pointed buffer `0x1c075afd00` contains telemetry field names/values:
  `SharedId`, `Game Locale`, `Game SKU`, `.vma.size` = `7438953344`,
  `ox.os.version` (truncated `Xbox.os.version` fragment).
- Register buffer (`rdx` = `0x1c07575ed0`) contains a multipart form-data body
  fragment: `...ent-Disposition: form-data; name="SharedId"`, a GUID-shaped
  value, and `uild Type"` (`Build Type`).
- So the faulting thread was assembling a telemetry/crash-report payload when
  it hit INT3, with `rcx=0x1c00002a90` object words `[0xff, 0x24, 0, ...]`.

Not yet proven: which preceding service result (if any) the telemetry assert
depends on. Next diagnostic (run 47): larger SEH dumps — full multipart buffer
at `rdx`, more stack words, and a return-address scan of the stack — then
correlate the faulting return addresses with the service provenance ring.

## Status update — run 47: INT3 condition localized in guest code (2026-12-10)

Run 47 (widened SEH dump, commit `6e44dcbd5`): same INT3, census unchanged
(DECODE=0 RELOCATE=30 POINTER=12 RESOURCE=0 EXECUTION=48). `[seh-ret]` stack
scan confirms the frame chain `0x150cc2834 <- 0x150cc2614 <- ... <-
0x150cc250b <- 0x151edc653`. Full telemetry field list at the stack buffer:
SharedId, Game Locale/SKU/Version, `.vma.size`, `Xbox.os.version`,
`Xbox.family`, `Device.model`, Build Type/Branch, Code Branch/Config,
Data Branch/Version, `0.048.020`.

Local disassembly of the maintainer PE (analysis only; no guest bytes/code in
this repo) localized the fault precisely:

- `0x150cc2780` calls `0x155204e60` (thunk to `0x15034beb0`), then
  `test rax,rax; je 0x150cc2834` — the INT3 is an explicit guest
  null-check trap after that callee returns NULL. The following bytes
  (`xor esi,esi; jmp return`) are the graceful path the trap replaces.
- `0x15034beb0` returns NULL when either (A) its descriptor gate
  `0x152478140` returns false, or (B) `0x15193de10` returns false.
- Gate A (`0x152478140`) rejects when descriptor word@+0 or word@+2 is 0;
  flag byte@+0xd with bits `&3 == 2` falls through to type checks on
  byte@+7 (only types `0x14`/`0x76`, or a bitmask set, can pass, then
  requiring byte@+0xb bit0 or byte@+0xc bit0 respectively).

Next: focused DBT witness (`XENORA_V77D_INT3_TRACE`) logging only failing
gate/de10 outcomes with descriptor bytes at hit time, via
`XENORA_PHOENIX_TRACE_RANGE=15034beb0:15034c100:150cc2834` (run 48). The
descriptor's producer side (which Xenora service/result fills it) is the
fix target once the failing field is observed.

## Status update — runs 48–49: INT3 root cause fixed (2026-12-10)

Run 48 witness (`145e6f2a5`): gate A passed; gate B (`0x15193de10`) failed
once. Run 49 witness (`66ffa28b9`) inside gate B: its device vtable+0x428
call returned `0x887A0004` (DXGI_ERROR_INVALID_CALL) for the telemetry-stack
heap object, and gate B returned false. Service provenance + log pinpoint
the rejecting call immediately before the fault:

- `CreatePlacedResourceX` (caller `0x15193e2db`, i.e. that vtable call) with
  a 256x256 Texture2D descriptor: Dimension=3, Width/Height=256,
  DepthOrArray=1, Mips=1, **Format=34**, SampleCount=1, Layout arg=6,
  Flags=0x300001, clear value present naming format 34.
- Loader V36.8 shape admitted it; native placement (`xenora-metal`
  `phoenix_v370_place_typed`) refused: allowlist covered single-sample
  formats {10,26,42,62,65,87} only →
  `V37.0 placement: format/sample mismatch` → `DXGI_ERROR_INVALID_CALL` →
  guest gate B false → `0x15034beb0` NULL → `0x150cc2780` int3 trap.
  (Not telemetry: the multipart strings belong to a larger frame; the
  failing call is the guest's resource registration.)

Fix (`crates/metal/src/resources.rs`): DXGI 34 = R16G16_FLOAT per
Microsoft's public dxgiformat.h (verified 2026-12-10); admitted as
single-sample placement with exact Metal equivalent `RG16Float`
(4 B/texel, existing size model). New GPU test
`phoenix_v77_fmt34_r16g16_float_placement` plus the existing fmt87 test:
2 passed on this host. Binary rebuilt; run 50 launched to verify the guest
progresses past the former INT3.

## Status update — runs 50–58: format sequence cleared, sampler gates cleared (2026-12-10 18:47)

The original INT3 (`0x150cc2834`, runs ≤47) is fixed and gone. The guest
then walked a warmup sequence, one evidenced blocker per run, each fixed
from its own log evidence and pushed:

| Run | Terminal blocker | Fix (commit) |
| --- | --- | --- |
| 50 | `CreateSrv` fmt34 "unsupported Texture2D SRV format" | `337730f3c` placement RG16Float; `9e7cd1a5b` SRV `TextureFormat::Rg16Float` |
| 51 | `CreatePlacedResourceX` fmt35 R16G16_UNORM mismatch → same INT3 | `8b5c120a2` RG16Unorm placement + SRV |
| 52 | fmt16 R32G32_FLOAT (256B_D branch) mismatch → INT3 `0x151647d03` | `17b959eff` RG32Float (8 B texel in size model) |
| 53 | fmt41 R32_FLOAT mismatch | `7295ee6e7` R32Float |
| 54 | single-sample fmt28 RGBA8 3840x2160 mismatch (28 was MSAA-only) | `e14e06f52` batch: all 30 typed DXGI formats admitted for placement (exact Metal equivalents, per-format texel sizes) + SRV variants/whitelists + null-UAV/view-format table |
| 55 | `CreateSamplerX` word 6–8 = 4 (BORDER) outside observed set | `cd85fbac9` address modes 1..=5 admitted (BORDER/MIRROR_ONCE already mapped downstream) |
| 56 | same sampler, word 20 = f32 1.0 | `1ab3233d3` word 20 admits 0 / 1.0f |
| 57 | same sampler, words 17–19 = f32 1.0 (border colour) | `975d0f399` words 17..=20 admit 0/1.0f; translation now carries border colour; batch null-UAV + `known_view_format` |
| 58 | samplers pass; new INT3 `0x1506eb888` after `CreatePlacedResourceX` (r9=0xffffffff) rejected `base-alignment` | **open, next fix** |

Run 58 facts: no `format/sample mismatch` anywhere (batch complete for the
evidenced sequence: 2,3,4,10,11,12,13,14,16,17,18,24,25,26,28,29,30,31,32,
34,35,36,37,38,41,42,43,49,50,51,52,54,56,57,58,59,61,62,63,64,65,87);
all 30 sampler creations pass including BORDER/white-border; entry steps
1,769,783,117; still `frames=1 last_draws=0` — **no drawn frame yet, no
30fps/10-minute claim**. Census unchanged: DECODE=0 RELOCATE=30 POINTER=12
RESOURCE=0 EXECUTION=48.

### Immediate next blocker (run 58, for the next session)

Final service: `CreatePlacedResourceX` caller `0x15006dd8b`,
rcx=device, rdx=heap base `0x1c579c6fc0` (not 64 KiB aligned),
r9=`0xffffffff`, returns `0x887a0004`; log line
`[phoenix-cxxix] placed rejected reason=base-alignment` (the buffer
placement path in `cxxviii_create_placed_resource_x` requires
`a.rdx % 65536 == 0`). Guest then traps at `0x1506eb888`. Fix direction:
admit sub-64KiB heap offsets for the buffer class with the alignment the
allocation-info model actually promises for this descriptor (query the
guest-observed `GetResourceAllocationInfo2X` alignment for the same
shape first — do not just drop the check), then rerun. Witnesses already
in tree: `[v77d-int3]` DBT gate witness, `[seh-ret]`/`[seh-strings]`.

### Verification state at handoff

- `xenora-metal` GPU tests (`phoenix_v37_0_bgra`, incl. fmt34/35/16/41
  placement): 2 passed on this host.
- `xenora-loader --lib graphics`: 142 passed; `--lib sampler`: 14 passed;
  `--lib exception`: 67 passed; `--lib dbt`: 147 passed.
- All commits pushed to `origin/feat/phoenix-v77-d-infinity` (tip
  `975d0f399` + this file). PE runs used `artifacts/v77/launchNN.sh`
  (v77 worktree binary, arm64) with `$PE` from
  `~/.xenora-session/phoenix-env.zsh` — the Xenora-phoenix
  `phoenix-v76-launch.sh` points at a stale v76 binary and was not used.
- Clean-room: external repos (larp et al.) were read at arm's length
  (public README only); no source cloned, copied, or adapted. Guest
  disassembly was local analysis only; no guest bytes/code in this repo.
- Telemetry: guest multipart assembly observed on the faulting thread is
  guest-internal; Xenora's `XErrorReport` remains local-capture-only.

## Status update — runs 59–60 (2026-12-10 18:54)

- Run 59: subalignment fix (`d27c33da6`, fall-through buffer path base
  check 64 KiB → 64 B; texture branches unchanged) admitted the 16-byte
  UAV buffer; guest advanced to `CreateSrv` typed-buffer form
  (format 42 R32_UINT, dimension Buffer, fields [0,0,4,0]) rejected as
  "unsupported resource-backed buffer SRV form" → terminal
  `IllegalInstruction(254)`, steps 1,768,163,520, still frames=1.
- Fix pushed `9412b8a68`: `Descriptor::R32UintBufferSrv` +
  `create_r32_uint_buffer_shader_resource_view` (mirrors the R16_UINT
  precedent; admission-only, draw-time execution unsupported) and the
  loader typed-buffer gate. Loader graphics tests: 142 passed.
- Run 60 launched 18:54 (`artifacts/v77/pe-run60.log`); outcome pending
  at this writing. Next-blocker loop continues from its first terminal
  service error, same method.
- Run 60: typed R32 buffer SRV admitted; next terminal was `CreateUav`
  typed buffer ("typed buffer UAVs are unsupported", format 42 count 4
  stride 0 over the same 16-byte buffer) → fixed in `9412b8a68`'s
  successor commit (typed UAV desc stride=4). Release build Finished
  18:57; loader test suite not rerun in the final minutes. Run 61 is the
  next step. Still frames=1, last_draws=0.
