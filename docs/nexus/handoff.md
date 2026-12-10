# NEXUS handoff

## Revisions

- Baseline: `8d2d24147ca627fe46639c65f61e6019239b0bc6` (merge of PR
  #3103 on `fix/wave101-109-recovery`), verified by fetching the remote
  — it was still the tip when the campaign started.
- Pulled during the campaign (4-minute automation, safe merges only):
  `8c9d976c5` — 8 V78 commits (decoder, LZ4, Metal detile, docs).
  Diff vs. baseline touches no `crates/cli`, `crates/ffi`, `app/`, or
  build-script surface, so the parity matrix needed no regeneration.
- Branch: `feat/nexus-swift-cli-parity` in worktree
  `~/Developer/Xenora-nexus`. The `~/Developer/Xenora-phoenix` worktree
  and V78 work were never modified. Draft PR #3104 targets
  `fix/wave101-109-recovery`; the maintainer merges when ready (after
  the integrated evidence in validation.md, including the clean
  `scripts/build-app.sh --test` exit 0).

## What changed

New files:

- `app/Sources/Xenora/LaunchConfiguration.swift` — typed `xenora run`
  options, CLI-mirrored validation, serialization, shell preview,
  SHA-256 helper, schema-1 launch profiles + store.
- `app/Sources/Xenora/LaunchConfigurationView.swift` — advanced launch
  editors and profiles row.
- `app/Sources/Xenora/ToolsModel.swift` — bundled-helper resolution,
  audio env settings, pure `ToolCommands` builders, Doctor JSON model,
  bounded streaming `ToolProcessRunner`.
- `app/Sources/Xenora/ToolsView.swift` — Diagnostics & Tools window
  (Doctor, profiles, saves, present/probe, developer tools, embedded
  session incl. interactive) and `BundledToolModel`.
- `app/Tests/XenoraTests/LaunchConfigurationTests.swift`,
  `app/Tests/XenoraTests/ToolsCommandTests.swift` — new coverage.
- `docs/nexus/` — parity matrix (md+json), architecture, validation,
  this handoff.
- `scripts/audit/nexus_parity.py` — matrix generator + drift gate.

Modified files:

- `app/Sources/Xenora/ProgramRun.swift` — advanced options in argument
  construction, cancellation token, live streaming, Stop/Restart,
  command preview, profile snapshot/apply, cancelled result state.
- `app/Sources/Xenora/AuthoredPESession.swift` — pe-session advanced
  options (pins, startup files, GDK, phase/steps, frame-profile,
  record-replay).
- `app/Sources/Xenora/AuthoredPESessionView.swift` — advanced session
  disclosure (incl. deterministic-clock toggle, previously always-on
  and invisible).
- `app/Sources/Xenora/AppModel.swift` — profile store + audio settings
  ownership, quit-time run termination.
- `app/Sources/Xenora/main.swift` — Settings scene, Tools window +
  menu item, capabilities summary in Settings.
- `scripts/build-app.sh` — bundles `xenora-session` (built, copied,
  signed, arm64/system-lib verified like the other helpers).
- `CHANGELOG.md`, `docs/README.md` — entries/index.

## Feature counts

Final matrix: 105 entries — **93 complete, 3 partial, 9
not-applicable, 0 missing, 0 backend-unsupported** (regenerate with
`python3 scripts/audit/nexus_parity.py`). By design there are no
`missing` entries for public CLI options and no
`backend-unsupported` entries; the 3 `partial` entries (interactive
session fixture run, FFI input router, FFI audio/VFS/resources) and
9 `not-applicable` entries (internal worker flags, fixture-only
`--metal-hud`, app-only windows, program pause) are justified row by
row in the matrix. This is **backend parity**, not emulation
capability: most user executables still stop at unresolved imports or
unsupported instructions, exactly as the CLI reports.

## Build and launch (maintainer)

Requirements: Apple Silicon Mac, macOS 14+, Xcode 27.2-class toolchain
(Swift 6.4.2 observed), Rust 1.100.0 for `aarch64-apple-darwin`.

```sh
cd ~/Developer/Xenora-nexus
scripts/build-app.sh --check     # toolchain report
scripts/build-app.sh             # release bundle + smokes -> build/Xenora.app
open build/Xenora.app            # main window; File > Open Diagnostics & Tools, ⌘, for Settings
scripts/build-app.sh --test      # full gate: fixtures + smokes + Swift suite
python3 scripts/audit/nexus_parity.py --check   # parity drift gate
```

The bundle is ad-hoc signed for local development only (as before);
it is not signed/notarized for distribution. Helpers
(`xenora-cli`, `xenora-pe-session`, `xenora-session`) sit next to the
app executable; `$XENORA_CLI` etc. override for `swift run` sessions.

## Integration guidance

- Target branch when integrating is `fix/wave101-109-recovery` (not
  `main`). Re-run the 4-minute pull check and
  `scripts/audit/nexus_parity.py --check` against the then-current tip
  before merging; if V78 added CLI options meanwhile, the drift gate
  will fail until they are modeled or excluded with a reason.
- Expected conflict surface with V78 is small: `CHANGELOG.md` (both
  sides append under `[Unreleased]`) and possibly `docs/README.md`.
  No Rust production code, compiler, GPU, runtime, or scheduler files
  were touched by NEXUS.
- Independent acceptance is still required (implementer does not
  certify): re-derive a sample of matrix rows from
  `crates/cli/src/runner.rs` / `doctor.rs` and click through the Tools
  window against a built bundle.

## Unresolved work / limitations

- `xenora-session --interactive` against the real fixture: implemented
  (Left/Right/Stop over the child stdin pipe), unit-tested with a
  stand-in process; needs one manual run in the Tools window.
- FFI input router and audio-volume/VFS/resource groups remain
  `partial`: Swift definitions exist without a live caller; wiring
  them changes live input behavior and was left out of scope.
- Accessibility at largest Dynamic Type sizes and VoiceOver order are
  manual-only checks (pre-existing app limitation, noted by R2).
- App-quit orphan guarantee covers the normal quit path (program runs
  stopped via token; authored/live sessions via window-close). If the
  app itself is SIGKILLed, child cleanup depends on the helpers' own
  stdin/deadline behavior (R2 UNKNOWN, unchanged).
- Gate evidence is complete (`scripts/build-app.sh --test` exit 0,
  331/331 Swift tests, all smokes); independent acceptance by the
  reviewers in AGENTS.md section 5 is still outstanding and is not
  claimed by this handoff.
