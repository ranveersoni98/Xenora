# Phoenix V76-D Overdrive handoff

Durable checkpoint for Operation Overdrive (DeepSeek). Update this file in the
same task whenever a batch lands; another agent must be able to resume from it.

## Baseline (verified 2026-12-10)

- Repository: `ranveersoni98/Xenora`; worktree
  `/Users/ranveersoni/Developer/Xenora-overdrive`, branch
  `feat/phoenix-v76-d-overdrive`, created from `fix/wave101-109-recovery`.
- Wave101 head: `578c829f1` (merge of PR #3096 Ironheart V1; includes PR #3093
  SKYFALL, PR #3011/#3017/#3018/#3060 Phoenix V66-V70).
- `origin/main` head at fetch time: `c2e29ca42` (merge of PR #3097), parent
  `00c6ff073` (merge of PR #3094 DXIL/mesh/bindless/DXR).
- Divergence: `origin/main...fix/wave101-109-recovery` =
  492 commits only on main, 286 commits only on wave101. A PR merged to `main`
  is therefore **not** automatically present on wave101.
- Muse integration commit `329ed9ac9` ("unify wave101/SKYFALL/IRONHEART line
  into main", branch `feat/ironheart-v1.5-unification`) is anchored on
  `6e18a7ffc` (wave101 content) and is **not** an ancestor of wave101 or main.
  Versus wave101 it changes 1913 files (+527303/-96124), deletes live-window
  presentation (`crates/cli/src/present_window.rs`), several Phoenix
  production-draw tests, and rewrites `crates/cli/src/runner.rs` wholesale.
  It must not be cherry-picked blindly; treat it as a parts catalogue only.

## PR status (verified via `gh pr view`)

| PR | State | Base | Present on wave101? |
| --- | --- | --- | --- |
| #3011 dynamic descriptors | merged | wave101 | yes (ancestor) |
| #3017 runtime infrastructure | merged | wave101 | yes |
| #3018 performance | merged | wave101 | yes |
| #3060 Phoenix V70 | merged | wave101 | yes |
| #3093 SKYFALL | merged | wave101 | yes |
| #3094 DXIL/mesh/bindless/DXR | merged | main | **no** (main-only) |
| #3095 APC/async I/O/threadpool (`catminou4/feat/smp-apc-overlapped-threadpool`, head `0a61c09b4`) | **open draft** | main | no; **owned by catminou4, do not duplicate** |
| #3096 IRONHEART V1 | merged | wave101 | yes (HEAD) |
| #3097 compress + FCI/FDI cabinet (`catminou4`, head `b1edbbca1`) | merged | main | **no** until this branch (see below) |

Issues: #3083 (APC/overlapped/SMP/IPC) claimed by catminou4 — the same work as
open PR #3095. #2710 (remaining Win32 threadpool imports) has a maintainer
claim comment ("I'll implement the five imports…"); threadpool production
code is therefore **not** taken by V76-D.

## Ownership ledger for this campaign

Codex (PHOENIX V76 REFORGED) owns: production graphics backend integration,
RDNA2/DXIL compilation, native Metal rendering, GPU resources/descriptors,
pipeline creation, command submission, mesh/bindless/raytracing, first-frame
acceptance. V76-D does not edit those subsystems except compile-restoring
test fixes noted below.

catminou4 owns: APC, pending pipe I/O, barriers, mailslots, overlapped I/O
(PR #3095 files: `services/apc.rs`, `services/async_io.rs`,
`services/mailslots.rs`, plus its edits to `scheduler.rs`, `services.rs`,
`iocp.rs`, `named_pipes.rs`, `files.rs`, `winsock.rs`, `synch.rs`).

V76-D scope: regression preservation, runtime-service correctness outside the
above, memory correctness, streaming, diagnostics, compression-crate
preservation on wave101, performance measurement of demonstrated hotspots.

## Completed batches

### Batch A — baseline and preservation

- `cargo check --locked --workspace --all-targets` on clean wave101 **failed**:
  `crates/loader/tests/graphics_textures.rs:1630` non-exhaustive
  `TextureFormat` match (variants `R8Uint`, `Rgba16Float`,
  `R11G11B10Float`, `R32FloatX8X24Typeless` were added by V70.5 without
  updating this GPU-gated fixture). Fixed by adding an explicit arm that
  returns a backend error for those formats, mirroring the existing
  `R32Uint` refusal — no assertion removed or weakened, no silent sampling.
  This is a compile-restoration fix in a Codex-owned graphics test; flag it
  in the PR description for Codex review.
- After the fix: `cargo check --offline --workspace --all-targets` passes.
  Remaining warnings are pre-existing wave101 debt (documented in the
  Ironheart V1 changelog entry: CLI warnings in Phoenix-owned files).

### Batch C (partial) — compression crate preservation (PR #3097)

- `crates/compress` (Zstandard encode/decode, LZ4, DEFLATE/zlib/gzip, LZX,
  MSZIP/XPRESS/LZMS, Cabinet parsing; GPL-3.0-or-later workspace licence)
  existed only on `main`. Ported verbatim from `origin/main` (`c2e29ca42`)
  to this branch: 52 files. Workspace uses `members = ["crates/*"]`, so no
  workspace manifest edit was needed; `Cargo.lock` gained the
  `xenora-compress` package entry (offline resolution, no new downloads).
- Verified on wave101: `cargo test --offline -p xenora-compress` —
  135 lib + 9 + 8 + 3 + 13 + 13 integration tests passed (181 passed,
  3 ignored, 0 failed). The 3 ignored are pre-existing upstream ignores.
- **Not ported:** the guest `cabinet.dll` service wiring
  (`crates/loader/src/services/cabinet.rs` changes,
  `cabinet_guest.rs` FCI/FDI guest callbacks, `services.txt` and
  `runtime_table.rs` registrations, `guest_cabinet_fci_fdi` fixture).
  Reasons: wave101 has no `cabinet.dll` service at all, and wave101's
  `runtime_table.rs`/`services.txt` diverge heavily from main's; the
  registration surface is shared with Codex's convergence. Migration map:
  (1) add the `cabinet.dll` rows to wave101 `services.txt` using main's
  arities; (2) regenerate/extend `runtime_table.rs` handlers dispatching to
  a ported `cabinet.rs` + `cabinet_guest.rs`; (3) add `xenora-compress`
  dependency to `crates/loader/Cargo.toml`; (4) regenerate
  `docs/runtime/inventory.{json,md}`; (5) port
  `crates/loader/tests/guest_cabinet_fci_fdi.rs` and
  `fixtures/pe/cabinet-fci-fdi/`. Until then the codecs are library-level
  only on wave101 — no guest cabinet behaviour is claimed.

### Batch A (continued) — Muse integration loss map (§5)

`git diff --name-status 578c829f1 329ed9ac9 --diff-filter=D` shows 28 deleted
files in Muse's `329ed9ac9` relative to wave101, including exactly the
reported loss categories. All of the following **exist and are preserved on
wave101** (this branch does not take Muse's rewrite):

- Native presentation: `crates/cli/src/present_window.rs` (deleted by Muse).
- Prepared graphics pipelines: `crates/metal/tests/prepared_pipeline.rs`,
  `crates/loader/tests/phoenix_guest_first_light.rs`.
- GPU resource tracking / VA accounting:
  `crates/loader/tests/graphics_resource_lifetime.rs`,
  `crates/loader/tests/graphics_gpu_virtual.rs`,
  `crates/loader/tests/graphics_descriptors.rs`.
- Production-draw acceptance:
  `crates/cli/tests/phoenix_v39_production_draw.rs`,
  `phoenix_v40_wave_runner.rs`, `phoenix_v41_packed_draw.rs`.
- Shader regression: `crates/shader/tests/v70_offline_census.rs`,
  `crates/loader/tests/rdna2_abi_pipeline.rs`,
  `crates/loader/tests/phoenix_guest_dxil_vtables.rs`,
  `crates/metal/tests/phoenix_v43_stage_abi.rs`,
  `phoenix_v44_explicit_bgra.rs`, `phoenix_v37_2_packed_vertex.rs`.

Muse's branch also contains genuinely new material not on wave101 (e.g. a
different `crates/compress` with LZMS/XPRESS, `crates/cng`, `crates/cfb`,
winsock loopback fixtures). That material is **not** imported here: the
merged-to-main PR #3097 compress crate supersedes Muse's variant for the
codecs in §10, and the remainder needs per-file licence/ownership review
before any port (documented research task, not silently dropped).

### §14 public-reference investigation (accessibility only)

Checked via `gh repo view` 2026-12-10: `Androtim/MiniXS` (= MiniVI, same
repo), `utkarshxdev/xcl-mac`, `VGLALALA/ReVictory-RDNA3`,
`gamingwithhomie/larp`, `larpcity/larp`, `lobomfz/VIctory-xmem`,
`ReTerryDavis/ReVIctory`, `Lesloo/longroad`, `ByBogdy/victory-bogdy`,
`iceboerg00/larp-amd` are accessible; `pavedelits/ScarlettMac` does not
resolve (recorded once, not retried). GitHub reports no detected licence for
any of them (`licenseInfo` null) even where descriptions claim GPL — so no
code may be copied from them under Xenora's licence rules, and consistent
with the clean-room rule no emulator source from these projects is ported,
translated or adapted. Several describe themselves as builds of the `larp`
codebase for running commercial copies; that provenance is incompatible
with Xenora's authorised-materials constraint. No transferable code is
taken; any engineering lesson must come from primary public specifications
(Microsoft docs, RFCs), which the compress crate already cites.

### Batch B — runtime correctness (§6/§9, audit-driven)

Two independent read-only audits (runtime services; memory/streaming/
doctor) produced the findings below. Each was re-verified in-tree before
fixing. PR #3095 overlap note: catminou4's branch already fixes the
empty-peek case and the `open_length` panic class on `main`-based code;
the wave101 fixes here are the minimal equivalents on this line (plus the
`lpBytesLeft` count #3095 still writes as zero), and will need a trivial
reconciliation when the lines converge — flagged for the PR description.

Fixed, with regression tests:

- **Host panic on content-free handles** (`files.rs`): `GetFileSizeEx`,
  `SetEndOfFile`, `SetFilePointerEx(FILE_END)`, `ReadFile`/`WriteFile`
  dereferenced `files.get(...).expect("open file exists")` for NUL,
  directory (`FILE_FLAG_BACKUP_SEMANTICS`) and reparse
  (`FILE_FLAG_OPEN_REPARSE_POINT`) handles, which have no drive entry.
  Now: directories/reparse refuse transfers and EOF-setting with
  `ERROR_ACCESS_DENIED`, NUL EOF-setting is `ERROR_INVALID_PARAMETER`,
  size queries on content-free handles report 0 (matching the existing
  `GetFileSize`), missing regular entries are `ERROR_FILE_NOT_FOUND`.
  Test: `content_free_handles_answer_errors_instead_of_faulting`.
- **MoveFileEx ordering** (`files.rs`): `MOVEFILE_REPLACE_EXISTING`
  deleted the target before any source validation (a missing source, or
  `MoveFileEx(f, f, REPLACE)`, destroyed `f` then failed). `move_file`
  now validates everything (stream-backed, parents, source kind/open
  sharing) first, refuses directory and open targets, and removes the
  target only when the rename can proceed.
  Test: `move_file_ex_replace_validates_before_removing_the_target`.
- **PeekNamedPipe** (`files.rs`): empty live pipes now succeed with
  zeros instead of `ERROR_BROKEN_PIPE` (only `!write_open` is broken);
  `lpBytesLeft` writes `available - copied`. Test extends
  `peek_reports_without_taking`.
- **LockFile/LockFileEx length 0** (`files.rs`): normalized to
  offset-to-EOF (`u64::MAX` span) for both lock and unlock, per the
  public contract. Test: `lock_file_ex_zero_length_locks_to_end_of_file`.
- **CRT `_open` on read-only files** (`crt_files.rs`): writable opens
  (incl. `_O_TRUNC`) now fail `EACCES` before create/truncate like the
  stream path; a failed truncate also surfaces `EACCES` instead of being
  discarded. Test: `open_for_writing_a_readonly_file_fails_eacces`.
- **Token handles** (`advapi.rs`, `win32_compat_batch208.rs`,
  `services.rs`, `services.txt`, `docs/runtime/services.md`):
  `OpenProcessToken`/`DuplicateToken`/`SaferComputeTokenFromLevel`
  previously returned the shared `MACHINE_TOKEN` constant, which
  `CloseHandle` rejects and which makes duplicates alias the original.
  They now mint distinct closable handles via the existing batch208
  registry; `DuplicateToken`'s second argument is the impersonation
  level (catalog corrected `access` → `level`) and is validated
  (≤3, `ERROR_BAD_IMPERSONATION_LEVEL` above an impersonation source).
  Also: `LocalFileTimeToFileTime` fails
  `ERROR_NOACCESS` on a null output instead of silently succeeding.
  Tests: updated `advapi_token_family` (distinct handle, level 99
  refusal) and the advapi unit token assertions.
- **Zero-size heap aliasing** (`memory.rs`): a 0-byte same-heap allocation
  could share a live nonzero block's base and overwrite its exact-size
  record. The allocator now steps above a candidate base carrying a
  nonzero same-heap record (non-heap-mapping and empty-marker sharing
  preserved). Test extended in
  `heap_allocations_commit_page_slack_but_report_exact_sizes`.
- **Sentinel redaction bypass** (`scripts/sentinel/log_analyzer.py`):
  `Bearer` substitution now runs before the generic key=value pattern
  (which previously consumed only the word "Bearer" and leaked the
  token); quoted keys/values and URL userinfo passwords are redacted.
  Test: `test_categorized_secret_lines_never_leak_the_secret` (the old
  Bearer assertion was vacuous — the line matched no failure category).
- **Doctor bounds + destructive temp probes** (`crates/cli/src/doctor.rs`):
  all probe subprocesses (`rustc`/`cargo`/`git`/`clang`/`xcodebuild`,
  `/bin/df`, `sw_vers`, `sysctl`) now run through `run_probe` — 8 KiB
  stdout cap, 5 s deadline with kill+reap, `None` on overflow/timeout.
  Probe dir/file creation is exclusive (`create_dir`/`create_new` with
  suffix retries); pre-existing paths are never reused, truncated or
  deleted. Tests: `probe_locations_never_clobber_preexisting_paths`,
  `probe_runner_bounds_output_and_returns_small_output`,
  `probe_runner_kills_a_hanging_tool`.
- **GDeflate trailing bytes** (`crates/streaming/src/gdeflate.rs`):
  exact end-of-stream check (`table_end + last_start + entries[0] ==
  input.len()`), matching the LZ4/zlib siblings. Test:
  `trailing_bytes_after_the_final_tile_are_rejected`.

Audit observations deliberately **not** implemented (documented, not
hidden): `OpenEvent`/`OpenMutex` missing on `kernel32.dll` (the
api-ms-win-core-synch registrations exist; adding kernel32 rows touches
the shared `runtime_table.rs`/`services.txt` convergence surface with
#3095 — migration step, same class as the cabinet wiring);
`SetFileAttributes` attribute tracking (drive models no attribute bits;
observable only through read-only clearing, and `SetFileAttributes`
refusals are already honest for non-normal/archive bits);
`GetFileSize` (legacy) returning 0-success for content-free handles is
kept consistent with the new `GetFileSizeEx` behaviour.

### Batch D (partial) — performance measurement (§12)

Single-shot release timings on this host (Apple M5, arm64) for the newly
ported `xenora-compress`, 1 MiB of highly compressible synthetic text,
temporary probe binary (not committed): Zstandard enc 159.7 / dec
745.8 MiB/s, LZ4 enc 235.6 / dec 797.4 MiB/s, DEFLATE enc 216.4 / dec
514.7 MiB/s. These are smoke measurements of the ported crate on a
best-case input, **not** throughput claims for real workloads, and no
optimisation was made from them (no demonstrated hotspot in owned code;
the known workspace hotspot work is Codex's graphics path).

## Outstanding / unfinished requirements (explicitly not complete)

This batch does **not** claim completion of the following. Each item names
its owner/blocker so the convergence PR can track it:

1. **SMP / CPU verification (§8)** — unfinished. No new SMP witnesses were
   added: atomic correctness, cross-worker visibility, thread migration,
   guest affinity, scheduler fairness, deadlock detection and
   interpreter/DBT parity audits require the parallel-worker and DBT
   internals owned by the CPU/Codex convergence line. V76-D investigated
   ownership only and deliberately did not rewrite CPU production
   internals. Next concrete action: Codex/ISA-owned reproducible
   concurrency fixtures (original instruction bytes) run on interpreter
   and ARM64 DBT at quanta 1 and 64, minimised to first disagreement.
2. **Asynchronous I/O and threadpool (§7, Issue #3083 / PR #3095)** —
   unfinished by ownership. Genuine pending regular-file I/O, overlapped
   lifecycle/cancellation races, completion callbacks/ports, transactional
   named pipes, mailslots, timer queues and barriers are catminou4's open
   draft PR #3095 (claimed on #3083); the remaining Win32 threadpool
   imports (#2710) carry a maintainer claim. V76-D made no
   `services/apc.rs`/`async_io.rs`/`mailslots.rs`/`threadpool.rs` changes
   and duplicated none of that work. Note for convergence: #3095's
   `peek_named_pipe_typed` still writes `lpBytesLeft = 0` unconditionally;
   this batch's wave101 fix writes `available - copied` — reconcile when
   #3095 lands. Next concrete action: maintainer/Codex review of #3095
   against this branch's `files.rs` hunks (content-free-handle guards,
   MoveFileEx ordering, lock-length normalization may textually conflict).
3. **Cabinet guest integration (§10)** — unfinished. The `xenora-compress`
   codecs are library-level on wave101; the guest `cabinet.dll` service
   (Compression API + FCI/FDI guest callbacks from PR #3097) is not wired
   because wave101 has no cabinet service and its
   `runtime_table.rs`/`services.txt` diverge from `main`'s. Migration
   steps are listed under Batch C above. Next concrete action: port in
   Codex's convergence pass together with the `main`↔wave101 registry
   reconciliation; do not claim guest cabinet behaviour until
   `guest_cabinet_fci_fdi` passes on this line.
4. **Supporting systems (§11)** — partially unfinished. No new defects
   were found in the audited areas beyond Batch B, but the following were
   not re-verified end-to-end in this batch and remain open requirements:
   native Core Audio output under load, XAudio2/WASAPI guest semantics
   beyond the existing suites, GameInput/HID physical-device paths,
   save durability under crash injection, profile isolation across
   concurrent sessions, package-VFS streaming under cancellation, and
   FFI/import-generation edge cases beyond SKYFALL's coverage. Existing
   suites for these crates pass (see Test log); that is regression
   preservation, not a completeness claim for any of them.
5. **Performance optimisation (§12)** — measurement only. No hotspot was
   optimised in owned code because none was demonstrated with
   before/after evidence on an identical original workload. The
   compression smoke numbers in Batch D are not optimisation results.
   Next concrete action: `scripts/benchmark.sh` on an idle host for the
   runtime-service/memory/streaming benches, then optimise only measured
   hotspots.
6. **Inherited failures left open** — full-workspace run:
   5584 passed / 35 failed / 224 ignored. Two failures were this batch's
   (stale generated `runtime_table.rs` after the `services.txt` change —
   fixed by regenerating; `GetSecurityInfo` bogus-handle rejection —
   reverted, see Batch B note in code) and both retest green. The other
   33 reproduce **identically on clean wave101** in a separate baseline
   worktree (verified 2026-12-10): `wave11_stream_position_callbacks`,
   `wave98_unknown_native_vm_descriptor_is_unchanged`,
   `an_fopen_that_cannot_allocate_leaves_the_drive_alone` (heap-capacity
   raise predates the test's 4096-block assertion),
   `audio_reinit_clears_queue_and_underruns_but_preserves_controls_and_total`,
   `invalid_stale_and_double_destroyed_handles_are_rejected`,
   `formatted_output_refuses_what_it_cannot_print_correctly`,
   `random_service_sequences_keep_memory_and_register_invariants`,
   `guest_winhttp_handle_callbacks_preserve_abi_and_lifetimes`,
   `unhandled_exception_filter_continues_the_search`,
   `wnf_callback_receives_six_arguments_and_consumes_change`,
   `invalid_parameter_dispatch_passes_five_zero_arguments_to_the_global_handler`,
   `every_declared_form_is_executed_by_a_fixture`, 13 `xenora-semantic-review`
   targets (vop/mubuf families, sampled on baseline),
   `test_d3d12_indexed_draw_errors`,
   `phoenix_d3d12_xs_device_queue_frame_pacing_and_feature_queries`,
   and `zz_probe_dump` (temporary probe reading absent `artifacts/`
   captures). `ordinary_guest_root_sig_instanced_multiframe_present`
   flakes only under parallel load and passes isolated. None fixed here;
   owners are the respective subsystem lines (MSVC streams, CRT format,
   FFI audio, SEH/WNF, shader/semantic-review, Codex graphics).
7. **Independent acceptance** — per project rules the implementer does not
   certify this work. R1/R2 independent review of the Batch B fixes and
   the compress port is still required before any release claim.

## Next concrete actions

1. Cabinet guest wiring port (item 3) in the convergence pass.
2. Reconcile `files.rs` overlap with PR #3095 when it lands (item 2).
3. `scripts/benchmark.sh` on an idle host (item 5) before any optimisation.
4. PR body targets `fix/wave101-109-recovery`; never merge without
   maintainer approval.

## Test log

| Command | Result |
| --- | --- |
| `cargo check --locked --workspace --all-targets` (clean wave101) | FAIL (inherited, `graphics_textures.rs:1630`) |
| `cargo check --offline --workspace --all-targets` (after test fix + compress port) | PASS (pre-existing warnings only) |
| `cargo test --offline -p xenora-compress` | 181 passed, 3 ignored, 0 failed |
| `cargo test --offline -p xenora-loader --lib` | 1355 passed, 10 ignored, 0 failed |
| `cargo test --offline -p xenora-streaming --test gdeflate` | 11 passed (incl. new trailing-bytes test) |
| `python3 -m unittest tests.sentinel.*` | 16 passed OK (incl. new categorized-secret test) |
| Focused loader suites (`runtime_pipes`, `runtime_crt_file_locks`, `advapi_token_family`, `runtime_win32_batch208`, new `runtime_file_types` tests) | all passed |
| `cargo build --offline --release --target aarch64-apple-darwin -p xenora --bin xenora` | PASS; binary verified `Mach-O 64-bit executable arm64`, `lipo -archs` = `arm64` only, linked only against system frameworks/libs (`otool -L`) |
| `target/aarch64-apple-darwin/release/xenora doctor --self-test` | 43 pass / 0 warn / 0 fail / 4 skip, exit 0 (Apple M5) |
| `scripts/demo.sh` (three RDNA-to-Metal fixtures, Metal debug layer + shader validation) | PASS, exit 0 ("Metal, reference and known answers match") |
| `cargo test --offline --workspace --no-fail-fast` (full run, 744 targets) | 5584 passed, 35 failed, 224 ignored. 2 failures were this batch's (stale generated `runtime_table.rs`; `GetSecurityInfo` handle rejection) — both fixed and retested green (`xenora-runtime-gen` catalog test, `advapi_security_info`). Remaining 33 verified inherited: each reproduced identically on clean wave101 `578c829f1` in a separate baseline worktree (loader targets, `xenora-ffi`, sampled `xenora-semantic-review`/`x86_integer`/`graphics_d3d12`/`phoenix_first_light`), plus `zz_probe_dump` (needs absent `artifacts/` captures) and one parallel-load flake that passes isolated |
| `cargo test --offline -p xenora --bin xenora` (Doctor unit tests) | 42 passed, incl. 3 new probe tests |
| `cargo test --offline -p xenora --test doctor` | 13 passed |
| `cargo test --offline -p xenora --test phoenix_v39_production_draw` (isolated, ×2) | passed; under full-workspace parallel load one run flaked (`ordinary_guest_root_sig_instanced_multiframe_present`, frames 2 vs 3) — Codex graphics area, passes isolated |
| `cargo test --offline -p xenora-loader --test runtime_file_types` (full target) | 2 inherited failures, reproduced identically on clean wave101 (stash-verified): `wave11_stream_position_callbacks` (`runtime_file_types.rs:2231`, tellg returns 0 not 1), `wave98_unknown_native_vm_descriptor_is_unchanged` (`:4697`). Not caused by this batch; left as documented inherited defects for the MSVC-stream owner |
| Clippy on touched packages (`xenora-compress`, `xenora-streaming`, `xenora`, `xenora-loader`) | no warnings in changed code; loader retains 399 pre-existing wave101 warnings |
| rustfmt on changed hunks | changed hunks formatted; files carry pre-existing wave101 formatting debt elsewhere (whole-file formatting deliberately not applied) |
