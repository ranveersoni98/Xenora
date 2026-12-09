# SKYFALL V73 handoff for Phoenix V72.5

SKYFALL V73 is the supporting-crate campaign that runs alongside Phoenix
V72.5. It owns save, import-generation, foreign-function-interface (FFI),
decoder *validation*, media-clock, and auxiliary-crate audit work. It does
not edit the shader compiler, Metal backend, texture, loader-service, or CPU
production paths that Phoenix owns.

## Base revision

- Branch: `feat/skyfall-v73-supporting-crates`, created in an independent
  worktree from `19d57bdbf` ("Merge pull request #3060"), the verified
  post-merge integration revision on `fix/wave101-109-recovery`. PR #3060
  merged the Phoenix V70 head `a6e165072` into that integration branch on
  2026-12-09; it is **not** an ancestor of `origin/main` (`1fce920e7`) at the
  time of writing, so SKYFALL bases on the integration branch, not `main`.
- Local worktree: `Xenora-skyfall` (the Phoenix worktree was left untouched).

## Ownership ledger

| Area | Package / path | SKYFALL action | Phoenix boundary |
| --- | --- | --- | --- |
| Save | `xenora-save` (`crates/save`) | Primary owner: submit-path copy elimination, stress/reopen/cross-provider tests | No loader-side save integration edits |
| Import generation | `xenora-import-gen` (`crates/import-gen`) | Primary owner except `src/typed.rs` (see below): escaping, CSV bounds/errors, atomic write + check mode | Open PR #3045 touches `crates/import-gen/src/typed.rs`; SKYFALL did not edit that file |
| FFI | `xenora-ffi` (`crates/ffi`) | Primary owner: audio re-init reset fix, C layout witness, boundary tests | No shared ABI redesign; header symbols unchanged |
| Decoder | `xenora-decoder` / `xenora-isa` | Validation only: new `tests/skyfall_decoder.rs`, no production edits | Phoenix owns decoder/ISA/shader production code |
| Media | `xenora-media` (`crates/media`) | Library-local tests: rational-oracle clock, tolerance boundary, seek-while-paused | Audio/presentation adapters remain Phoenix's |
| Auxiliary crates | `xenora-frame`, `xenora-profile`, `xenora-package-vfs`, `xenora-gameinput`, `xenora-xaudio2` | Baseline audit only; all suites pass, no edits justified | Audio-adjacent crates stay with Phoenix |

Shared files were not edited: `Cargo.toml`/`Cargo.lock`, `crates/cli`,
`crates/loader`, `crates/shader`, `crates/metal`, `crates/texture`,
`crates/isa` production sources, and `crates/import-gen/src/typed.rs`.

## Status matrix

| Crate | Implemented by SKYFALL | Explicitly deferred / not claimed |
| --- | --- | --- |
| Save | Blob bytes move (not clone) into the snapshot on `submit`; 300-update churn, cross-provider merge, Unicode display name, empty/1 MiB payload, duplicate-action tests | No fault-injection seam added: interruption states are already covered by crafted pending/previous files in `tests/save.rs`. Cloud/Xbox Live save remains unsupported, as documented in the crate |
| Import-gen | Generated Rust escapes untrusted module/symbol text and one-lines notes; `abs` dispatch uses `wrapping_abs` (C `abs(INT_MIN)` is undefined behavior and must not panic the host); `isprint` matches the C-locale printable set; CSV input bounded (64 MiB, 1M records) with line-numbered errors and BOM tolerance; outputs written atomically per file; `stale_files` + `xenora_import_gen::check` check-only mode | `typed.rs` runtime-table generation untouched (PR #3045 overlap). No generic success stubs added; unresolved imports still fail explicitly |
| FFI | `xenora_session_audio_init` now resets submitted-byte total, volume, and mute together with queue/underruns; independent C witness compares `sizeof`/`offsetof` of all six wire structs between `xenora.h` and the Rust `#[repr(C)]` types | Witness covers the host C ABI only, not any guest convention. No callback-registration API exists in this crate to exercise |
| Decoder | Property tests: fixture boundaries tile exactly, every truncated prefix errors as `Truncated` with the available count, end offsets report zero available, unsupported opcode and branch-into-literal report exact offsets | No production decoder changes. The 15 ignored LLVM-oracle tests remain ignored and are not counted as passes |
| Media | Independent rational-oracle tests at 44.1 kHz and 48 kHz, exact lateness-tolerance boundary, chunked-vs-single advance equivalence, seek-while-paused semantics, end-of-stream frame validation | No lifecycle API added (no consumer). Open question below on loop counts after seek |

## Integration requests for Phoenix

1. **`crates/cli` check mode (optional):** `xenora_import_gen::check(csv, out_dir)`
   now provides the library-level check-only regeneration. Wiring it into
   `xenora imports` is a CLI-owned follow-up; SKYFALL did not edit the CLI.
2. **`typed.rs` coordination:** PR #3045 already modifies
   `crates/import-gen/src/typed.rs`. SKYFALL's import-gen changes avoid that
   file, so no merge conflict is expected from this branch.
3. **Media loop semantics (question, no change made):** `seek_units` does not
   reset `completed_loops`, so after a finite loop is exhausted, seeking and
   finishing input again ends the stream instead of looping. SKYFALL
   characterized the unambiguous seek behavior in tests and left this policy
   decision to the media owner.
4. **Decoder production fixes:** none requested. All new decoder property
   tests pass against current production code; no discrepancy reproducer was
   found, so there is nothing to hand over.

## Verification (targeted, native ARM64, `CARGO_BUILD_JOBS=2`)

- `xenora-save`: 40 passed (2 unit, 30 `save`, 4 `sessions`, 4 `skyfall_save`).
  The 300-update churn test took about 6.9 s in an unoptimized build on the
  development machine (300 provider opens plus fsync-heavy commits) and
  leaves exactly the active and rollback snapshots under the root.
- `xenora-import-gen`: 60 passed (44 unit, 1 binary, 3 demangle, 6 pipeline,
  6 `skyfall_import_gen`).
- `xenora-media`: 21 passed (16 `sync`, 5 `skyfall_media`).
- `xenora-decoder`: 6 new `skyfall_decoder` tests passed; pre-existing suite
  unchanged (21 unit, 30 passed + 15 ignored LLVM-oracle, 3 graphics,
  2 semantic forms).
- `xenora-ffi`: `abi_boundary` 14 passed (including the new audio re-init
  test) and `skyfall_abi_witness` 1 passed (compiles and runs an original C
  program against `xenora.h` with the host `cc`).
- Auxiliary audit: `xenora-frame`, `xenora-profile`, `xenora-package-vfs`,
  `xenora-gameinput`, `xenora-xaudio2` — 130 passed, 0 failed; no changes
  were justified.

Pre-existing tooling state on the base revision (not introduced or fixed by
SKYFALL, and not hidden): `cargo fmt --all` under Rust 1.100.0 would reformat
200+ files that SKYFALL does not own, and `cargo clippy -p xenora-decoder`
reports pre-existing `collapsible_if` errors in Phoenix-owned decoder code
(which also blocks a clean clippy run of `xenora-ffi`, a dependent). SKYFALL
verified `cargo clippy -D warnings` clean for `xenora-save`,
`xenora-import-gen`, and `xenora-media`, and `rustfmt --check` clean for its
new test files; no unrelated formatting was committed.

No full-workspace test, release build, GPU test, or game execution is claimed
for this branch. The save submit change removes one full copy of each staged
blob per commit; no before/after speedup is claimed because no matched
benchmark was run.

## V73.2 infrastructure update

- **CI snapshot repaired.** `crates/isa/data/rdna2.jsonl` had been deleted by
  Phoenix integration commit `0f6184398` while `crates/isa/src/rdna2_meta.rs`
  and the CI audit step remained, so `generate_rdna2_meta.py --check` failed
  with "no snapshot; pass --xml" before any Rust step. The snapshot blob from
  `origin/main` (`856874759f`, header SHA-256 `d671ecbc…` matching the
  generator's pinned `SOURCE_SHA256`) was restored byte-for-byte; with it,
  `--check` exits 0 against the committed generated Rust, and the following
  audit steps (`generate_semantics.py`, `semantic_coverage.py`, `status.py`,
  `runtime_inventory.py`) also pass locally. No ISA production code changed.
- **Workflow hardening.** Agent workflows (`agent-pr-checks`, `agent-claims`,
  `pr-template`) moved from `ubuntu-24.04-arm` (their runs failed at startup on
  the base branch; the jobs are pure Python and architecture-independent) to
  `ubuntu-latest` with 10-minute timeouts. `ci.yml` now runs steps under
  `bash -euo pipefail` so pipeline failures cannot be masked by a later
  command. The `macos-26` jobs remaining `queued` is runner capacity, outside
  repository control. Workspace-wide `cargo fmt --check` still fails on
  Phoenix-owned files (2,693 hunks under Rust 1.100.0 defaults; the codebase
  was formatted under different settings) — reformatting those files belongs
  to the Phoenix branch owner per `AGENTS.md`, not to SKYFALL.
- **Xenora Doctor 2.0** (`crates/cli/src/doctor.rs`, authorized V73.2 scope):
  adds `--json` (schema version 1), `--markdown`, `--verbose` (development
  tool versions), `--output PATH`, and `--self-test` (bounded save round-trip,
  import-CSV parse, decoder smoke) to the existing report. New facts: Xenora
  version/target, CPU brand and performance/efficiency core counts, physical
  memory, Rosetta status, temp-dir writability, and the real detected default
  Metal device name. Checks carry PASS/WARN/FAIL/SKIP/UNKNOWN status; exit
  codes are 0 (no FAIL), 1 (FAIL), 2 (usage). Historical default-text lines
  and requested-input checks are preserved verbatim. Reports contain no
  user-supplied paths, usernames, hostnames, serials, or save contents;
  version strings from subprocesses pass a printable/no-separator allowlist.
  Verified locally: 12 doctor tests pass (7 pre-existing + 5 new), clippy
  clean for the touched files, and manual runs of every mode on Apple M5
  (Metal device reported as `Apple M5`, self-test 3/3 PASS).
- **Issue templates.** `bug.yml` gained subsystem/reproducibility/
  expected-vs-actual/Doctor-report fields; new `build-failure.yml`, `compatibility.yml`,
  `performance.yml`, and `save-storage.yml` forms all request a reviewed
  `xenora doctor --markdown` report (or the build-failure alternative when
  Doctor cannot run) and forbid proprietary/save/credential attachments.
  A pre-existing YAML breakage in `agent-task.yml` (unquoted `agent:ready`
  label and colon-bearing plain scalars) was fixed; all templates parse.
- **README/CONTRIBUTING.** Doctor documentation synchronized with the
  implemented CLI, a "Reporting issues" section added, project-status table
  extended with supporting-library/diagnostics rows, and a "Current
  limitations" section added (this also repairs the `#current-limitations`
  anchor already linked from `docs/progress.md`).

## V74 Sentinel update (read-only architecture audit + independent tooling)

- **Architecture audit (no production files moved/split/renamed).**
  `scripts/audit/sentinel_inventory.py` inventories all 3,230 tracked files:
  152 exceed 1,000 lines (100 production, 42 tests, 5 docs, 3 app, 1 other,
  1 tooling); bands: >2,000: 60, >3,000: 42, >5,000: 25, >10,000: 7.
  Only 7 oversized files are generated by header/path classification
  (e.g. `semantics_gen.rs` 24,285 lines, `runtime_table.rs` 23,223) — the
  other 96 handwritten production files are item-mapped in
  `docs/architecture/oversized-file-audit.md` with JSON in
  `oversized-inventory.json`. Current tree, proposed tree, migration map,
  dependency analysis, and roadmap live in `docs/architecture/`. Largest
  handwritten risks: `loader/services/d3d12_device.rs` (16,367),
  `loader/graphics.rs` (12,642), `shader/lib.rs` (10,399), `ref/lib.rs`
  (8,987), `loader/dbt.rs` (8,910) — all Phoenix-owned, proposal only.
- **Sentinel tools** (`scripts/sentinel/`): streaming log analyzer
  (classification, dedup by normalized signature, final stage, JSON +
  Markdown, baseline compare; reuses `phoenix_trace_summary.py`), sanitized
  crash-report builder (Doctor fact allowlist, home-path redaction),
  isolated-worktree regression bisector (good/bad/skip/build-failure,
  timeouts, JSON results), and a benchmark runner recording revision/
  toolchain/OS context with median samples. 7 unit tests pass.
  Benchmark evidence: 100,000-line synthetic log (3.1 MB) analyzed in
  median 0.689 s over 3 runs on the development machine (Apple M5);
  classification streams, with only trace-marker lines retained for the
  reused summarizer.
- **Doctor 2.1:** build revision/dirty embedding (`crates/cli/build.rs`),
  Metal recommended working set and max buffer length facts (verified live:
  12,713,115,648 B / 9,534,832,640 B on this 16 GB Apple M5), and
  temporary-volume free-space check. `--self-test` unchanged (no GPU
  pipeline smoke test is claimed).

## V74.1 Resonance update

- **Core Audio is now the automatic default.** `XENORA_AUDIO_OUTPUT` unset
  selects native CoreAudio on supported macOS; explicit `coreaudio` still
  fails loudly on open errors, `offline` remains the deterministic headless
  mode, and automatic open failures fall back to offline capture with
  `GuestAudioDiagnostics::coreaudio_fallback` recorded and counted (never
  fake playback). Only `crates/loader/src/services/xaudio2_audio.rs`
  selection logic changed; no open Phoenix PR touches the audio files.
  Verified on Apple M5: the three previously env-gated ignored native tests
  (`guest_audio_stream`, `guest_xaudio2_callbacks`, xtre `native_audio`)
  now pass **without** the env var (rendered frames consumed by the native
  callback), explicit-offline headless tests still pass, and new unit tests
  cover the selection matrix and fallback latch.
- **Doctor audio reporting:** `audio_backend_configured` fact + PASS/FAIL
  check mirroring the runtime policy (invalid values fail), plus the
  documented fallback policy check. Doctor 2.1 facts from V74 remain.
- **Sentinel hardening:** log analyzer now caps retained trace-marker
  lines (200k) and distinct signatures (10k) with explicit
  `trace_truncated`/`signatures_truncated` flags — bounded even on
  marker-heavy logs. New cache tool (`scripts/sentinel/cache_tool.py`):
  inventory of verified Xenora cache roots + `target/` reporting, dry-run
  by default, exact confirmation string required, symlinked roots refused,
  saves never touched.
- **Configuration architecture** documented in `docs/configuration.md`
  (precedence, stable audio/storage variables, opt-in trace flags, and a
  future unification proposal that preserves Phoenix flags).
- **Architecture review strengthened:** per-file shared-state/coupling
  notes and the long-term audio subsystem organization added to
  `module-migration-map.md`. Still read-only — nothing was restructured.

## Research record

See [SKYFALL V73 reference audit](skyfall-v73-reference-audit.md) for what
was actually examined, what was not, and the provenance of each change.
