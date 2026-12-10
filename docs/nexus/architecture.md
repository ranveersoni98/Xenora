# Xenora app / CLI architecture (OPERATION NEXUS)

This note describes how the native Swift app (`app/`) reaches the Rust
backend after the NEXUS parity work. For the pre-existing ownership and
main-thread audit see [`docs/app/architecture.md`](../app/architecture.md);
this page only adds the parity-relevant boundaries introduced by NEXUS.
The feature-by-feature ledger is the
[parity matrix](cli-app-parity-matrix.md); build and test evidence is in
[validation.md](validation.md).

## Two backend routes, chosen per job

| Route | Used for | Why |
|---|---|---|
| In-process FFI (`CXenora`, `crates/ffi/include/xenora.h`, ABI v1) | Built-in fixtures only (trusted/textured/audio frame loop), static inspection (`xenora_inspect_executable`, `xenora_compat_report_executable`), controller recognition | Zero-copy fixture playback owned by the app; these paths never execute a user-selected file |
| Bundled CLI subprocess (`xenora-cli`, `xenora-pe-session`, `xenora-session` next to the app executable) | Program runs (`xenora run`), authored PE sessions, and every developer tool (doctor, profiles, saves, probe, present, shaders, imports, demo, info) | The CLI supervisor owns process isolation, wall deadlines, step limits, and bounded snapshots; reusing it avoids duplicating the emulator in Swift |

User files never run in-process. The app adds no execution path of its own:
a program run is the same `xenora run` worker the command line uses, with
its separate process, wall deadline, and step limit unchanged
(`app/Sources/Xenora/ProgramRun.swift`). Helpers resolve from
`$XENORA_CLI` / `$XENORA_PE_SESSION` / `$XENORA_SESSION` when set (for
`swift run` development), else from the app bundle
(`BundledTools` in `ToolsModel.swift`). Execution always uses a typed
`[String]` argument array; the shell-quoted command shown in the UI is a
display preview only and is never executed.

## Shared configuration model

`LaunchConfiguration.swift` is the single typed model for `xenora run`
options. Design rules, mirroring the hand-rolled CLI parser in
`crates/cli/src/runner.rs`:

- **Omitted means CLI default.** Every advanced field is optional; unset
  fields serialize to nothing. There is no config file in the CLI
  (precedence: builtin default < `XENORA_*` environment < explicit flag,
  `docs/configuration.md`), so the app stores *explicit choices only* and
  lets the CLI supply defaults.
- **Validation mirrors the parser's rules** (ranges, mutual exclusions,
  `--gdk-runtime` dependencies, GUID/basename shapes, presentation gating
  on the Metal backend) and blocks Run with the same message class the CLI
  would print. The CLI remains the authority: its exit-2 errors surface
  verbatim in the run output.
- **Stable argument order** inside `LaunchConfiguration.arguments()` and
  inside `ProgramRunner.arguments(for:…)` so previews and tests are
  deterministic. Program arguments always follow the `--` terminator.
- **Internal worker flags are never modeled.** `--worker`, `--program`,
  `--startup-report-worker`, `--guest-file-export-worker`, and
  `--session-worker` belong to the supervisor/worker protocol; the app
  constructs them only by invoking the supervisor normally.

`xenora-pe-session` options extend `AuthoredPESessionConfiguration`
(pins, startup files, GDK mode, phase/step limits, frame profile,
record-replay, deterministic clock) with the same omitted-means-default
rule; note this binary rejects `--gdk-runtime image`, unlike `xenora run`.

## Session lifecycle

- **Program runs** (`ProgramRunModel`): one worker slot, explicit
  `running` state, monotonic request token (stale results are discarded
  for display), live bounded stdout/stderr (256 KiB per stream, decoded
  from accumulated bytes so split UTF-8 and partial lines render
  correctly), and Stop/Restart. Stop cancels a `ProgramCancellationToken`:
  SIGTERM to the worker, SIGKILL after a 2 s grace. There is no
  pause/resume because the `xenora run` backend has no such flag; the FFI
  frame-loop pause belongs to in-process fixtures only and stays there.
  Quitting the app stops the in-flight run (`AppDelegate
  applicationShouldTerminate`), so no orphan worker outlives the app
  through the normal quit path.
- **Authored/Live sessions**: unchanged pre-existing lifecycles
  (phases, generation tokens, stdin-close stop, SIGTERM/SIGKILL
  escalation, window-close cancellation).
- **Tools**: `ToolProcessRunner` drains both pipes on reader queues
  (deadlock-free), caps capture at 512 KiB per stream, enforces an
  optional wall timeout, and supports the same terminate/kill
  cancellation. Interactive `xenora-session` keeps its stdin pipe open
  for Left/Right sends while the window lives and is stopped on disappear.

## Profiles and settings

- **Launch profiles** (`LaunchProfile`, schema v1, `LaunchProfileStore`):
  a versioned JSON snapshot of the whole Run working set (advanced
  options, program arguments, guest environment, backend, companions,
  stdin, export, trace choice). Round-trips deterministically
  (sorted-keys pretty JSON); a newer schema version is rejected and the
  stored file is never overwritten. Export redacts guest-environment
  *values* unless the user explicitly opts in; the app stores no secrets
  because the CLI accepts none.
- **Settings window** (⌘,): graphics upscaling (existing versioned
  `GraphicsSettingsStore`, now with its reset action wired), HUD, audio
  environment choices (`XENORA_AUDIO_OUTPUT` /
  `XENORA_AUDIO_INTERPOLATION`, persisted separately and applied only to
  subprocess environments — never written into the app's own process
  environment), host capability summary, and resolved helper paths.
- **Guest profiles/saves tools** operate on their existing on-disk stores
  through the CLI (`xenora profiles`, `xenora saves`); roots default from
  the environment presence only, and restore requires confirmation.

## Diagnostics and privacy

Doctor runs through the bundled CLI with `--json` parsed into checks and
facts (schema v1), or text/Markdown shown raw. Reports contain no paths
or usernames by CLI design; the app writes a report to a file only when
the user picks a save location, and copies only on explicit request.
Program-run diagnostic export keeps its pre-existing redacted schema-v1
shape (no paths, messages, arguments, env, or output). Live log buffers
are bounded in memory; nothing is uploaded automatically.

## Drift control

`scripts/audit/nexus_parity.py` generates the parity matrix and, under
`--check`, fails if (a) the committed matrix differs from regeneration, or
(b) any expected public flag is missing from the Swift
command-construction sources (`LaunchConfiguration.swift`,
`ToolsModel.swift`, `ProgramRun.swift`, `AuthoredPESession.swift`,
`GuestEnvironment.swift`) or from the matrix. When the CLI gains a flag,
the gate fails until the flag is modeled or explicitly excluded with a
reason in the matrix.
