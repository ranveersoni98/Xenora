# Xenora.app architecture

`Xenora.app` is the native macOS front end in `app/`. It is a Swift package
with one executable target, `Xenora`, built in the Swift 6 language mode with
complete concurrency checking. It links the Rust runtime as a static library
(`libxenora_ffi.a`) and launches two bundled helper executables.
`scripts/build-app.sh` builds the library, the helpers and the bundle.

This page records how the app is put together: who owns each piece of state,
where Swift meets Rust, and what an audit of the app found. Read it before
changing the app's structure. It describes the app only and says nothing about
game compatibility.

## Entry point

`main.swift` ends with top-level code. Before starting the user interface, it
checks for command-line modes that run without a window and exit:

- `--inspect <path>` prints the read-only inspection report for a file;
- the `--smoke-*` modes and `--list-audio-outputs` run self-checks that
  `scripts/build-app.sh --test` uses.

Otherwise it calls `XenoraApp.main()`.

## Windows

| Window | Scene | Contents |
| --- | --- | --- |
| Xenora (main window) | `WindowGroup` | `ContentView`: a persistent application library sidebar, application details, inspection, program runs, authored PE sessions, fixtures, the persistent frame loop and the runtime check. |
| Guest Presentation (Shift-Command-G) | `Window` | `LiveGuestDisplayView`: frames from an authored PE guest in a Metal view. See [Live guest presentation](../runtime/live-guest-presentation.md). |
| MetalFX Temporal Fixture | `Window` | `TemporalFixtureView`: Xenora's own animated test scene, rendered at a reduced resolution and enlarged with bilinear, MetalFX spatial or MetalFX temporal scaling, optionally with MetalFX frame interpolation. See [MetalFX temporal upscaling](metalfx-temporal.md) and [MetalFX frame interpolation](frame-interpolation.md). |

The File menu adds Open Executable… (Command-O), Add Executables to Library…, Add Library Folder…, Scan Library, Open Guest Presentation and Open MetalFX Temporal Fixture.
The View menu adds Show Metal HUD (Shift-Command-H).

## State ownership

`AppDelegate` creates one `AppModel` (`app/Sources/Xenora/AppModel.swift`).
SwiftUI creates the delegate once, before any scene, so a file opened from
Finder at launch reaches the same model the windows show. Every scene gets
its models from there; the app has no singletons for these models.

| Model | Owner | Purpose | Stored between launches |
| --- | --- | --- | --- |
| `RuntimeProbe` | `AppModel` | Checks the runtime library's interface version and inspects the trusted fixture, once per launch. | No |
| `GraphicsCapabilities` | `AppModel` | What the Metal device and macOS release support. See [MetalFX upscaling](metalfx-presentation.md#capability-detection). | No |
| `GraphicsSettingsStore` | `AppModel` | Upscaling choice. | `GraphicsSettings` (versioned JSON) |
| `HudSettings` | `AppModel` | Whether the Metal HUD is shown. | `MetalHUDEnabled` |
| `InspectionModel` | `AppModel` | Read-only inspection of the selected file. | No |
| `ProgramRunModel` | `AppModel` | Runs the inspected executable. Cleared when a new file is selected. | No |
| `FrameModel` | `AppModel` | Trusted and textured fixture runs. | No |
| `FrameLoopModel` | `AppModel` | The persistent frame loop and its controller input. | No |
| `AudioVfsPlaybackModel` | `AppModel` | The audio and virtual file system fixture. | No |
| `AuthoredPESessionModel` | each main window | The authored PE session panel. Closing the window cancels its session. | No |
| `LiveGuestSessionModel` | the Guest Presentation window | The live session. Closing the window cancels it. | No |
| `TemporalFixtureModel` | the MetalFX Temporal Fixture window | Scaling mode, quality, pause, frame interpolation and camera cut, and the latest report. | No |
| `GuestSurfaceRenderer` | the Metal view in the Guest Presentation window | Metal device objects, upload textures and the MetalFX stage. | No |
| `TemporalFixturePresenter` | the Metal view in the MetalFX Temporal Fixture window | The fixture renderer, its render targets, the MetalFX stages, the output-resolution frame history and the frame pacing. | No |

Rules for app state:

- Models are `@MainActor` classes that use Observation (`@Observable`). Every
  property that used to be `@Published` is observed. Every other stored
  property is `@ObservationIgnored`, so the same properties notify views as
  before the move to Observation.
- A view reads only the model it presents. `ContentView` passes each model to
  its own section view (`TrustedFixtureSection`, `FrameLoopSection`,
  `AudioVfsFixtureView` and others). An update to one section therefore
  redraws that section, not the whole window. `AppModelTests` evaluates each
  body under Observation tracking to check this.
- The two per-window session models are held in `@State`. SwiftUI evaluates
  a `@State` initial value each time it initializes the view and keeps only
  the first instance. Their initializers therefore do only cheap lookups: the
  helper executable and, for the live session, the Metal device's memory
  budget. They start no process.
- Work that blocks runs off the main actor: file inspection, fixture runs and
  program runs use detached tasks. Helper output is read on dispatch queues,
  and the results are delivered to the main actor.
- Two settings stores read and write the `UserDefaults` instance given to
  `AppModel`, which is `.standard` in the app and a throwaway suite in tests.


## Application library

The library is local user data, not a compatibility database and not a cache of
proprietary content. It is stored under
`~/Library/Application Support/local.xenora.Xenora/Library/` as a versioned
JSON snapshot plus bounded PNG artwork. The snapshot is written atomically by
`LibraryStore`; writes carry monotonically increasing revisions so an older
save cannot replace a newer one.

Executables and scan folders are represented by security-scoped bookmarks when
the platform can create them, with a local fallback path for diagnostics and
last-resort resolution. Bookmark resolution disables user interface and volume
mounting. A scan therefore reports an unavailable external or network location
instead of blocking the application while trying to mount it. Folder scans are
explicitly bounded: at most 64 folders, 1024 discovered results in one scan,
recursion depth four, hidden files skipped and package contents skipped. These
bounds are correctness limits, not compatibility statements.

Scanning runs in a detached task. Each executable is opened as a regular file
through the same validated descriptor path as inspection. Files within the
static-inspection input limit are passed once to the runtime compatibility
report, whose parsed PE metadata and SHA-256 are reused when present. Larger
regular files are streamed only for size and SHA-256 and are marked as not
statically inspected. Missing files, non-regular files and unreadable files
are distinct availability states. Scan-derived fields may change, but user
fields (custom names, notes, favorites, settings and artwork references) are
preserved.

Entries can be shown as a list or grid, searched, sorted by title, size, add
date or launch recency, and filtered to all, favorites, recently launched or
exact-content duplicates. Duplicate detection uses SHA-256 equality only; it
means identical content under this implementation, not ownership, safety or
compatibility.

The details page records the evidence ladder explicitly. Static parsing can
raise an entry only to “Parsing verified”. Higher levels come solely from a
validated runtime-observed session report: image mapping plus relocation for
loading, then import binding, guest CPU execution, graphics submission and
frame presentation. Each stage requires the ordered earlier runtime evidence;
a later completed stage cannot skip admission, loading, binding or execution.
“Interactive execution verified” is never inferred by the app. Evidence entries
carry the scanned SHA-256 when known. Replacing the executable with different
content therefore makes older evidence historical rather than the current
classification; the entries remain visible with their content hash, and the
current level is recomputed from evidence for the current hash. Missing later
stages, unsupported capabilities and absent reports do not erase that history.

Per-application settings currently consist of program arguments and the
graphics backend. They are copied into `ProgramRunModel` after selecting the
executable for inspection and before starting the run. Run completion is
reported back through a model-owned completion hook rather than a global
singleton.

## Where Swift meets Rust

The app reaches the runtime in two ways.

**In process, through C.** `app/Sources/CXenora/module.modulemap` imports
`crates/ffi/include/xenora.h` and links `libxenora_ffi`. The header declares
`XENORA_ABI_VERSION` (currently 1). `RuntimeProbe` compares it with
`xenora_abi_version()` before the main window enables fixture actions.
Sessions are integer handles (`xenora_session`) that Swift releases with
`xenora_session_destroy`. Every other function returns an `xenora_status` and
writes into buffers that Swift allocates. Text reports use a two-call pattern:
one call reports the size, the next fills a caller-sized buffer. No function
returns a pointer to memory that Rust owns. Swift decodes text buffers with
`String(nulTerminated:)`, which stops at the first NUL or at the end of the
buffer.

**Out of process, through bundled helpers.**

- `xenora-pe-session` runs authored PE sessions. The session panel reads its
  line protocol (`ready`, `frame`, `done`). The Guest Presentation window adds
  `--present` and reads the binary `XPF1` stream instead. See
  [Authored PE sessions](../runtime/authored-pe-session.md).
- `xenora-cli` runs executables for the Run section and reads headers of files
  too large to inspect in memory. It is not named `xenora` because the default
  macOS file system ignores case, so that name would clash with the app's own
  executable.

Executables the user selects run only in these helper processes, so a crash
there ends the helper and not the app. The built-in fixtures run inside the app
through the C interface. The app validates what it reads: the `XPF1` decoder
checks magic, sequence, dimensions and SHA-256, and the presentation surface
checks each frame's size and byte count again before copying it.

Not covered yet (phase A1.3):

- The line protocol has no version field. `XPF1` carries its version only in
  its magic bytes. The app and its helpers ship in one bundle, so packaging
  keeps their versions matched. A mismatch is not detected at run time.
- Runtime capabilities, graphics settings and performance metrics do not cross
  the process boundary. The app measures its own presentation and reports it
  as such.

## Program Run diagnostic export

The noninteractive Program Run panel offers **Save diagnostic report…** after a
run. The native save dialog captures an immutable JSON document when opened,
so a later run cannot change the selected report. The version 1
`program_run_diagnostic` record includes observed host and guest exit statuses,
launch failure and output-truncation indicators, finite nonnegative host
elapsed milliseconds, and the availability of the runtime report. When a
validated CLI report is available, the document includes the outcome kind,
known failure phase, message-truncation flag, and ordered compatibility stage
categories and states. Unsupported capabilities must agree with the stage list.

The app requires the immediately adjacent startup and session records to agree
on the CLI source, terminal outcome, exit status, phase and stage observations.
A rejected session record stays in the local diagnostic text. Local on-screen
summaries may contain free-form startup messages, including path details. The
shareable export excludes those messages, paths, names, arguments, environment
values, guest output and arbitrary stage details. It is a local file chosen by
the user. A missing or incomplete supervisor record produces
`session_report_available: false`, even when the process exit status is known.
A validated worker-reported deadline can carry the observed `partial` status.
Neither status implies that an unsupported stage executed.

Local verification on Apple M1 Max used the native CLI and the original
`fixtures/pe/delay-imports.exe` fixture. The worker returned status 125 at
import binding, with relocation observed completed. The app retained the
local failure message and exported the fixed stage and outcome data without
the fixture path or raw message. The serial Swift suite passed on the same
source baseline, with optional hardware tests reported separately. Independent
maintainer acceptance remains pending.

## Concurrency

All models are main-actor isolated. Process and decoder state that callbacks
touch from other threads lives in types marked `@unchecked Sendable`:

- `SessionProcessState` (`AuthoredPESession.swift`), `LiveGuestProcessState`
  (`LiveGuestSession.swift`) and `VideoDecodeCompletion`
  (`VideoHardwareDecoder.swift`) guard their mutable fields with an `NSLock`;
- `LiveGuestProcess` holds only constants, including its `LiveGuestProcessState`;
- `HardwareVideoFrame` is an immutable structure holding a decoded `CVPixelBuffer`, which clients must only read.

This audit lists these types. Their locking was not re-reviewed for this
change and is unchanged.

The app target builds without warnings with Xcode 27.2 (Swift 6.4.2). Before
this change it reported four. Two were deprecated `String(cString:)` calls on
arrays. The other two were `FrameLoopSmoke.swift` checks that changed a local
variable after capturing it in a main-actor closure, a closure that Swift
treats as sendable. Those checks now share a main-actor reference box.

## Main-thread work

Found in the audit:

| Finding | Status |
| --- | --- |
| `ContentView` created a runtime session to run `RuntimeProbe` whenever SwiftUI initialized it. | Fixed: `AppModel` runs the probe once. |
| Every frame-loop, fixture or HUD update invalidated the whole main window, because `ContentView` observed every model. | Fixed: each section observes its own model. |
| The frame loop polls on the main actor every 16 ms while running (250 ms while paused). Each poll copies the 4×3 fixture frame, and a new frame also creates a `CGImage`. | Unchanged. The work is small, and polling stops when the loop ends. |
| The Guest Presentation window copies each frame into its upload texture during its draw on the main thread, at most 256 KiB under the session protocol. | Unchanged. See [Frame transport and display timing](../runtime/live-guest-presentation.md#frame-transport-and-display-timing). |

## Duplicate code

`AuthoredPESessionModel.workerURL()` and `LiveGuestSessionModel.launcherURL()`
find `xenora-pe-session` the same way, including the `XENORA_PE_SESSION`
override. They are left as they are and could be merged.

## Building

`scripts/build-app.sh` needs Xcode, not only the Command Line Tools. With the
macOS 27.2 SDK, SwiftUI's `@State` is a macro implemented in `SwiftUIMacros`,
which the installed Command Line Tools (Swift 6.4.2) do not include. They do
include the Observation macro plugin (`libObservationMacros.dylib`), so
`@Observable` is not the obstacle. Class A local evidence: on an Apple M1 Max
with macOS 27.2.1, a build with
`DEVELOPER_DIR=/Library/Developer/CommandLineTools` failed only on `@State`
declarations.

## Tests

`app/Tests/XenoraTests/AppModelTests.swift` covers model ownership:

- settings come from and go to the `UserDefaults` given to `AppModel`;
- selecting a file clears the previous file's program run;
- a file opened from Finder reaches the inspection model;
- the main window's body observes the selection and nothing a section shows,
  and each section observes its own model;
- `String(nulTerminated:)` stops at NUL and replaces invalid UTF-8.

Run the app tests from the repository root after building the static library
(see `scripts/build-app.sh`):

```sh
swift test --package-path app --arch arm64 --no-parallel \
    -Xlinker -L -Xlinker "$PWD/target/aarch64-apple-darwin/release"
```

Keep `--no-parallel`. Many tests run on the main actor, which also delivers
the results that the session and library models wait for. In a parallel run a
test that holds the main thread, for example while the GPU finishes, uses up
the few seconds that other tests allow for their own results.
