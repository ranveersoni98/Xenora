# IRONHEART V1 baseline, ownership ledger, and SKYFALL requirement matrix

Operation Native Ascension strengthens the infrastructure around Xenora's
CPU and GPU execution: native audio, media timing, input, save/profile
storage, package filesystems, streaming codecs, the C foreign-function
interface (FFI), import generation, configuration, diagnostics (Doctor),
caching, continuous integration, release preparation, and documentation.
Phoenix V75 (Catminou4) owns graphics execution — shader translation,
RDNA2 and DXIL execution, Metal rendering, mesh shaders, bindless
resources, raytracing, and GPU command submission. This document records
the integration base, who owns what, which SKYFALL requirements were
already complete, and what this campaign changed. It makes no claim of
commercial game execution or Xbox hardware verification; evidence classes
follow the repository convention in `docs/claims.toml`.

## Integration base (determined by Git ancestry, not assumed)

The two most recent campaigns did **not** merge into the same branch:

| Revision | Contents | Where it landed |
| --- | --- | --- |
| `4602772c9` | SKYFALL V73–V74.1 (#3093) on top of Phoenix V70 first-draw (#3060) | `origin/fix/wave101-109-recovery` |
| `00c6ff073` | PR #3094 (bounded DXIL mesh, bindless, DXR) | `origin/main` |
| `8c1afc1ab` | Last common ancestor of the two branches above | — |

Ancestry checks performed for this campaign: the SKYFALL head `9be9412e9`
and the PR #3094 head `975b54f2e` are each absent from the other branch
(PR #3094's changelog/docs entries were union-integrated into the SKYFALL
head; its DXIL mesh code is not in the SKYFALL base). A trial merge of
`origin/fix/wave101-109-recovery` into `origin/main` produced 76
conflicted files concentrated in Phoenix-owned loader, Metal, and shader
production files. Resolving that merge is Phoenix integration work, not
an IRONHEART patch, so IRONHEART bases on **`4602772c9`** — the tip that
contains merged SKYFALL — in the independent worktree branch
`feat/ironheart-v1-native-infrastructure`. The PR #3094 code integration
into this branch remains a recorded Phoenix/maintainer requirement (see
"Phoenix coordination record" below); no competing graphics
implementation was introduced.

## Ownership ledger (verified against Cargo metadata, 24 workspace crates)

IRONHEART owns: native audio (`xenora-audio`, with the loader-side
XAudio2/WASAPI guest audio services), `xenora-xaudio2`, `xenora-media`,
`xenora-input`, `xenora-gameinput`, `xenora-save`, `xenora-profile`,
`xenora-package-vfs`, `xenora-streaming`, `xenora-ffi`,
`xenora-import-gen`, `xenora-frame` (audit only), the `xenora` CLI
frontend (Doctor, configuration, session commands), Sentinel tooling
(`scripts/sentinel/`), CI workflows, and architecture documentation.

Phoenix owns and this campaign did not modify: `xenora-loader` graphics
and CPU/DBT production paths, `xenora-shader`, `xenora-metal`,
`xenora-texture`, `xenora-decoder`/`xenora-isa` production code, and
`xenora-ref`. Shared Cargo manifests changed only to add two existing
workspace crates (`xenora-input`, `xenora-media`) as CLI dependencies for
Doctor self-tests; the lockfile gained exactly those two edges.

Open PRs checked at baseline time (2026-12-09) touch Phoenix graphics,
TLS, AVX, and synchronization areas; none claimed the files this campaign
edited. No issue claim was taken over: this campaign implements the
directive as a single consolidated branch rather than claiming a
long-lived issue from the queue.

## SKYFALL requirement matrix (V73–V74.1 outstanding-work review)

| Requirement | State before IRONHEART | Evidence / disposition |
| --- | --- | --- |
| Core Audio automatic default output | Implemented (#3093, V74.1) | `resolve_backend(None) = (true, true)`; automatic open failure falls back to offline capture with `coreaudio_fallback` diagnostic |
| Native Core Audio consumption (not just init) | Implemented, re-verified here | Three previously ignored native tests pass with `--include-ignored` and no env override on Apple M5 (evidence class A, this host) |
| Doctor 2.0/2.1 (JSON/Markdown/self-test, Metal facts, audio policy) | Implemented | Extended to Doctor 3.0 by this campaign (below) |
| Sentinel log analyzer bounds + cache tool | Implemented, hardened here | Bounded retained lines/signatures existed; this campaign added §18 categories, secret redaction, and cache age reporting |
| Save submit copy elimination + churn tests | Implemented | Re-run green (`xenora-save` suites) |
| Import-gen escaping, CSV bounds, atomic writes, library `check()` | Implemented; CLI wiring deferred by SKYFALL | Wired here: `xenora imports generate --check` (§14) |
| Import-gen `check()` completeness | Partial: `generated_manifest.csv` was not compared | Fixed here; check now covers all five outputs |
| FFI audio re-init reset + C layout witness | Implemented | Unchanged; witness suite passes (`xenora-ffi` not rebuilt by this campaign's edits) |
| Media clock boundary oracles | Implemented (validation only) | Loop-after-seek policy was an open owner question → resolved and implemented here |
| Media loop budget after seek | Proposed question only (no change made) | `seek_units` now resets the completed-loop count; regression test added |
| CI RDNA2 snapshot repair, workflow hardening | Implemented | macos-26 runner capacity remains outside repository control |
| Workspace `cargo fmt --check` / clippy clean | Blocked by Phoenix-owned files | Still blocked on Phoenix files; this campaign verified its own packages and made no unrelated reformatting |
| Architecture audit (oversized files) | Implemented at SKYFALL revision | Recomputed here: 152 oversized files, 96 handwritten production, identical bands; `doctor.rs` item-mapped after growing to 1,612 lines |
| GPU pipeline smoke test in Doctor | Deferred (Phoenix interface) | Still deferred; Doctor reports *detected* Metal capabilities only and labels them as detection, not execution |
| `typed.rs` import-gen runtime-table generation | Blocked/coowned (open PR overlap noted by SKYFALL) | Untouched here |
| Unified configuration (`XENORA_TRACE` grouping) | Proposed only in `docs/configuration.md` | Effective-configuration reporting implemented in Doctor; trace-flag grouping remains a documented proposal, no Phoenix flag renamed or removed |

## What this campaign changed

- **Media (§7):** seeking now restarts the loop budget
  (`AvSynchronizer::seek_units` resets `completed_loops`), resolving
  SKYFALL's open policy question in favor of seek-restarts-playback
  semantics, with an exhaustion→seek→replay regression test.
- **Import generation (§14):** `Manifest::to_csv_string` factored out;
  library `check()` now also compares `generated_manifest.csv`; new CLI
  mode `xenora imports generate --csv … --check` exits non-zero on
  missing/stale outputs, writes nothing, and rejects `--pe` inputs as a
  usage error (no CSV baseline exists for them).
- **Doctor 3.0 (§16/§17/§19):** macOS build version, swap-in-use and raw
  memory-pressure-level facts; guarded Metal capability detection
  (`hasUnifiedMemory`, `isLowPower`, `supportsRaytracing`,
  `argumentBuffersSupport`) queried only when the device answers the
  selector and labeled "detected only, not an execution test";
  effective-configuration reporting for audio interpolation and
  save/profile root overrides (presence only, never values); subsystem
  inventory extended to media/input/profile/texture. `--self-test` grew
  from 3 to 9 bounded probes: media timestamp conversion, input
  connect/state/disconnect transitions, filesystem round-trip,
  configuration validation, profile-fixture isolation, and cache-root
  sanity join the original save/import/decoder probes. No probe opens a
  native audio stream or emits sound.
- **Diagnostics (§18):** Sentinel log analyzer gained `configuration`,
  `image_admission`, `initialization`, `audio`, `cpu_execution`,
  `resource_lifetime`, `synchronization`, `cancellation`, and `shutdown`
  categories, plus redaction of credential-shaped values
  (`token=…`, `password=…`, `Bearer …`) from signatures, examples, and
  reports. Crash-report Doctor allowlist extended with the new numeric
  Doctor 3.0 facts.
- **Cache (§20):** cache inventory now reports per-root oldest/newest
  entry times and a `stale_candidate` flag against a configurable
  `--max-age-days` (default 90). Dry-run default, exact-confirmation
  cleanup, symlink refusal, and the never-clean-`target/` rule are
  unchanged.
- **Integrated witness (§30/§31):** `crates/cli/tests/doctor.rs` now runs
  the production `xenora doctor --self-test --json` path three times and
  requires all nine probes to pass with no probe-directory leftovers and
  no paths in output.
- **Architecture (§27):** oversized-file inventory regenerated at this
  base (`scripts/audit/sentinel_inventory.py`, `--check` passes after
  convergence): 3,247 tracked files; 152 over 1,000 lines (60 over
  2,000; 7 over 10,000); 96 handwritten production files. `doctor.rs`
  (1,612 lines) is item-mapped; its cohesive single-command structure is
  a recorded future split candidate (`doctor_selftest` extraction), not
  restructured in this campaign.
- **Configuration documentation (§19):** `docs/configuration.md` updated
  with Doctor 3.0 effective-configuration reporting and the
  `imports generate --check` mode; no flag renamed or removed.

## Verification (this host: Apple M5, macOS 27.3 build 26C60, Rust 1.100.0)

All commands run natively on aarch64 (`file`/`lipo -archs` on the built
`xenora` binary report Mach-O arm64). Test counts below are from runs in
this campaign; ignored tests were run explicitly where stated and are
never counted as ordinary passes.

- `xenora-media`: all suites pass, including the new loop-after-seek
  regression test.
- `xenora-import-gen`: 60 passed (44 unit, 1 binary, 3 demangle,
  6 pipeline, 6 SKYFALL boundary incl. updated check-mode expectations);
  new `xenora imports generate --check` CLI test passes.
- `xenora` (CLI) Doctor unit tests: 9 passed; `--test doctor`
  integration: 13 passed (incl. the 3× self-test witness); imports-sync
  CLI tests: 2 passed.
- Live `xenora doctor --self-test` on this host: 43 pass, 0 warn,
  0 fail, 4 skip (unconfigured requested inputs), exit 0. New facts
  verified live: `macos_build=26C60`, `swap_used_mib=863` at inquiry
  time (informational), `memory_pressure_level=1` (raw),
  `metal_has_unified_memory=true`, `metal_is_low_power=false`,
  `metal_supports_raytracing=true` (detected only),
  `metal_argument_buffers_support=1` (raw SDK tier value, detected only).
- Supporting suites re-run green: `xenora-save`, `xenora-profile`,
  `xenora-input`, `xenora-package-vfs`, `xenora-streaming`,
  `xenora-frame`, `xenora-gameinput`.
- Native audio (explicit `--include-ignored`, `XENORA_AUDIO_OUTPUT`
  unset): `guest_sustains_both_audio_apis_on_native_output`,
  `guest_xaudio2_callbacks` (4 tests incl. native), and xtre
  `native_audio` pass with rendered frames consumed by the native
  callback. This machine produces audible output during those tests;
  they are not part of the default suite.
- Sentinel Python suites: 15 unittest tests pass (log analyzer
  categories/redaction, cache age/stale, bisector, bench).
- Performance (debug build, this host): `xenora doctor --self-test`
  median 0.071 s over 5 runs (range 0.069–0.087 s). No before/after
  speedup is claimed for other components; no matched baseline was run
  for the media or import-gen changes (their cost profiles are
  unchanged: one counter reset per seek, one extra file comparison per
  check run).
- Clippy: `xenora-media` and `xenora-import-gen` are clean under
  `-D warnings`; the CLI binary's remaining warnings are pre-existing
  findings in Phoenix-owned decoder/shader/loader/Metal code, with none
  in the files this campaign touched (`doctor.rs`, `doctor_devices.rs`,
  `main.rs`).
- Not run / not claimed: full-workspace test suite, release build, GPU
  test script, demo fixtures, fuzzing, mutation, physical-controller
  verification (none attached; Doctor reported 0 controllers), and any
  game execution. Workspace-wide `cargo fmt --check` and clippy remain
  blocked by pre-existing Phoenix-owned findings documented by SKYFALL;
  touched packages were tested as listed above.

## Phoenix coordination record

- No Phoenix-owned file was edited (loader graphics/CPU, shader, Metal,
  texture, decoder/ISA production code). The audio selection file,
  `crates/loader/src/services/xaudio2_audio.rs`, was inspected and
  re-verified but not modified: SKYFALL's automatic-Core-Audio policy is
  already the merged behavior on this base.
- Integration requirement for the maintainer/Phoenix: merge
  `origin/main` (PR #3094 and successors) with
  `origin/fix/wave101-109-recovery` (V70 + SKYFALL + this campaign),
  resolving the 76 trial-merge conflicts in Phoenix-owned files. Until
  that lands, IRONHEART features here are based on `4602772c9` and must
  be re-verified after the branch integration.
- Doctor's Metal capability facts are detection-only by design; any
  mesh/raytracing/indirect *execution* reporting in Doctor requires a
  Phoenix-owned runtime probe and is deliberately not claimed here.
