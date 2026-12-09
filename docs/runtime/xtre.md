# XTRE startup slice

`xenora-xtre` is the first executable slice of the unified Xenora runtime
orchestration layer. It composes existing loader, service, scheduler and
synthetic Gaming Runtime components instead of reimplementing them. The name
XTRE is introduced here as the host-side startup orchestration layer; it is not
an Xbox runtime and does not authenticate a title.

This is Windows-shaped synthetic execution on native Apple Silicon. It is not
Xbox startup, does not load a console container, does not prove game
compatibility and has not received independent acceptance.

## Host contract

A caller supplies an `ApplicationConfig`: a logical application name, the
original PE32+ executable bytes, zero or more companion PE DLL bytes, a guest
address layout, a step budget, an optional cooperative scheduler quantum, an
opt-in Gaming Runtime flag, an optional logical storage scope, an optional
graphics backend and the expected process exit status. No host filesystem
search, title metadata inference or authentication is performed.

`ApplicationConfig::validate` runs before any session exists. It rejects an
empty or path-like name, duplicate image names, non-PE bytes, a DLL supplied as
the root executable, a companion module that is not a DLL, a package over the
256 MiB mapped-image budget, a misaligned or overlapping guest layout, a
storage scope that is not 1 to 64 ASCII letters, digits, hyphens or
underscores, a step budget outside `1..=10_000_000` and a quantum outside
`1..=4096`.

`RuntimeSession::new` owns a fresh `ServicesState` with a deterministic clock
and the application name as the guest command line. A selected storage scope
is published as the `XENORA_STORAGE_SCOPE` environment variable; it stays a
logical name and is never converted to a host path. A selected graphics backend
is installed before launch: `Reference` selects the deterministic software
rasterizer, while `Metal` installs the existing native adapter from
`xenora::hosted_graphics::install_metal` and fails session creation with the
`graphics-backend` service failure when no native device is available. XTRE
does not add a second renderer or a Vulkan path. `launch` consumes the session,
registers the standard service set, optionally registers the synthetic Gaming
Runtime lifecycle, runs either the single-image startup or the explicit package
startup, and reports the first failure or a `StartupReport`. A second session
cannot observe the first session's handles, task queues, command line, storage
directory, graphics context or Gaming Runtime state.

Use `RuntimeSession::new_with_system_clock(config)` or
`PersistentSession::new_with_system_clock(config, inputs)` to give the guest
and scheduler the host's monotonic clock. Native Core Audio is selected automatically by default on supported
macOS hosts (set `XENORA_AUDIO_OUTPUT=offline` for deterministic headless
capture). The default constructors still
use a deterministic clock, and the replay constructors use their replay
clock and existing input protocol.

For a single-image launch, XTRE retains the validated executable for the
existing `CreateProcess` and CRT spawn services. The same file is visible in
the session's synthetic drive when it fits the drive's limits. The guest can
start a child from that image with the runtime's existing descriptor
redirection and process status. A child uses the standard guest-service
registry and this path admits one root PE.

Call `with_startup_inputs(&inputs)` on an ordinary or persistent session
before launch to pass literal arguments and standard input, including in
replay mode. `StartupInputs` keeps the logical executable name as `argv[0]`.
The argument service enforces its 32,767 UTF-8 byte and quoted UTF-16 unit
limits, including terminators. An argument with an interior NUL or raw
stdin larger than 1 MiB fails during configuration. Reads on C runtime
(CRT) descriptor 0 see CRLF translated to LF and reach EOF after the
supplied bytes are consumed.

Call `with_startup_environment(&[("APP_MODE", "demo")])` before launching a
single-image, package or persistent session. Replay sessions receive the same
explicit variables. The environment starts with the typed storage scope if
configured and does not inherit host process variables. The startup builder
reserves `XENORA_STORAGE_SCOPE` for `ApplicationConfig::with_storage_scope`.
Names compare ASCII case-insensitively. Later entries replace the value and
retain the original spelling. Empty values appear in the Win32 environment
block, including when the current Win32 getter reports them as missing.

The builder rejects empty names, equals signs in names, NUL characters,
more than 256 entries in a batch or in the resulting environment, names or
values over 32,767 UTF-16 units, and a resulting UTF-16 block larger than
1 MiB. It validates the batch before installing any entries.

Use repeated `--env NAME=VALUE` options to run the same kind of configuration
through the command line.

```sh
xenora run --experimental --pe application.exe --env APP_MODE=demo --env APP_LABEL= -- arg
```

Place the options before the guest argument separator. Only the first equals
sign separates the name from its value. Both the program and authored
persistent runners use the same validation as XTRE and install the entries
before guest initialization. The command-line launchers also use the host
command line, so its argument size limits apply.

In Xenora.app, open **Guest environment** in **Run Program** and add the
variables for that launch. A row with a name and an empty value supplies an
empty guest variable. The launch captures the rows with the other program
inputs. Selecting a different executable clears those inputs.

Call `RuntimeSession::with_startup_files` or `PersistentSession::with_startup_files`
with a `Vec<(String, Vec<u8>)>` before launch to install explicit binary
snapshots. The host can obtain bytes for a known canonical guest path with
`ServicesState::file_contents`. Input paths are relative to the synthetic `C:`
root, with an optional drive-root prefix. Parent directories must already
exist. Normalized duplicate names, existing drive entries, invalid names and
exhausted limits fail with the `config` phase and `startup-files` code
before any file from that batch becomes visible. A batch supplies at most
16 MiB of bytes and shares the existing file count and storage budget with
the rest of that drive. The new files receive the drive's normal timestamps
and are writable by the receiving guest. A snapshot carries bytes alone.
Each session owns its drive independently of the host filesystem. The
[persistent PE launcher](authored-pe-session.md) exposes the same admission
as `--startup-file` for files selected by the host.

## Observable milestones

A successful report records these milestones in observed order:

1. `config-validated`
2. `services-prepared`
3. `storage-scope-prepared` when a storage scope is selected
4. `graphics-prepared` when a graphics backend is selected
5. `parsed`, `mapped`, `relocated`, `imports-bound`, `tls-completed` and
   `entering` for a single-image launch
6. `package-initialized` and `package-shutdown` around a multi-module launch
7. `exited`

`StartupReport::summary_json` uses stable machine-readable codes, the optional
storage scope, the graphics backend name, a numeric exit status, open-handle
count, captured standard streams and a comma-separated milestone list. Its
human-facing `ExitReason` display text is reported separately in the `exited`
milestone. Use the machine-readable codes for automation.

Call `launch_with_diagnostics` on an ordinary or persistent XTRE session to
receive its usual report and a `LaunchDiagnostics` value. The opt-in record
keeps entry scheduler steps separate from dynamic binary translation (DBT)
counters. The DBT counters describe the main engine's startup and entry work,
including block compilation, cache activity, emitted bytes, dispatches,
executed instructions, interpreter fallbacks, and service calls. Package
detach runs on a separate engine outside the reported window.
`LaunchDiagnostics::summary_json` returns the counters and names that scope.
The existing startup and compatibility reports use their original schemas.

## First failures

A failure carries a phase, a stable code and a message. The phases are
`config`, `services`, `package`, `imports`, `initialization`, `execution` and
`shutdown`. For package execution, XTRE records the entry result and guest
exit status before detach. An entry fault, unexpected exit, or persistent
protocol failure at entry takes precedence over a later teardown error.
After successful entry, a failed module detach reports
`shutdown/module-detach` with the recorded outcome. Unresolved imports
and leftover guest handles also fail the launch.

The separate `xenora-pe-session` supervisor reports the phase and child exit
status or signal when its worker closes the reply pipe before Ready, Frame, or
Done. It waits for the child's status within the configured phase deadline.
A healthy session can still wait indefinitely for host input. An early exit
ends the failed session without publishing Done.

## Executable acceptance fixture

`fixtures/pe/xtre-startup.cpp` is an original guest program built with the
native ARM64 clang and `lld-link` cross toolchain by
`fixtures/pe/build-xtre-startup.sh`. It initializes the synthetic Gaming
Runtime twice to check idempotence, creates a manual task queue, drives the
merged XAsync provider protocol through `Begin`, `DoWork`, completion callback,
`GetStatus`, `GetResult` and `Cleanup`, checks the exact payload, closes its
queue, uninitializes, reinitializes once more and exits with the first failed
check as its status.

The test suite in `crates/xtre/tests/startup_slice.rs` covers:

- two repeated isolated sessions of the original PE fixture;
- the original multi-DLL package with dependency initialization and teardown;
- invalid configuration before a session is created;
- an expected-exit mismatch as a structured execution failure;
- an earlier entry mismatch followed by a detach fault, a detach memory
  fault after successful entry, and a detach callback that calls `ExitProcess`;
- an unresolved package export as a structured import failure.

The original multi-DLL import tables declare nine imports: seven in the
consumer and two in the chain. Eight resolve to package exports and
`kernel32!ExitProcess` resolves to a standard host service. The single-image
fixture declares ten `xgameruntime.dll` imports plus `ExitProcess`; all eleven
must bind before entry.

`fixtures/pe/xtre-storage.cpp` is a second original guest program built by
`fixtures/pe/build-xtre-storage.sh`. It reads `XENORA_STORAGE_SCOPE`, creates
`C:\xtre-storage-<scope>`, writes and rereads a sixteen-byte journal through
the UCRT file services, and exits with the first failed check. The host
verifies the journal through the session's `ServicesState`. The four tests in
`crates/xtre/tests/storage_scope.rs` cover two isolated scopes, the maximum
scope length, a missing scope and invalid scope names. Its seven imports are
`GetEnvironmentVariableA` and `ExitProcess` from `kernel32.dll`, plus `_mkdir`,
`_open`, `_write`, `_read` and `_close` from `ucrtbase.dll`.

The original `fixtures/pe/package-scene` package is reused unchanged as the
graphics acceptance fixture. Its executable and provider DLL draw two frames
through the standard graphics services, export 96 bytes to
`C:\package-frames.bin`, and destroy every graphics object before exit. The
host checks the exported bytes and the last `FramePresentation` through
`ServicesState`. The reference case runs in the ordinary CPU suite; the native
Metal case is marked `ignored` and is run by `scripts/test-gpu.sh`. A rejected
provider DLL stops initialization before anything is exported, and the
reference case is repeated to check session isolation.

The original `fixtures/pe/authored-session` package is reused unchanged as the
persistent-session fixture. Its executable and companion DLL keep state across
input-and-presentation pairs, write a journal to
`C:\authored-session.bin`, draw a bounded 4-by-3 frame for each input, and call
`XenoraSessionFinish` only after closing their runtime handles. The shared
`xenora::persistent_session` ABI is installed by both the CLI worker and XTRE;
XTRE supplies `PersistentInputs` from memory and captures each presentation in
`PersistentReport`. Build a plan with up to 64 inputs followed by one
`stop()` request. A cloned plan holds its own requests and can seed a separate
session. `PersistentSession::new` rejects over-limit plans and requests after
Stop before preparing the application. If a plan omits Stop, exhausting
the input queue still produces an execution-phase protocol error.
`crates/xtre/tests/persistent_session.rs` covers independent replay, the input
limit, rejected plans, companion state, presentation and cleanup errors,
and a native Metal comparison against reference output. The Metal case is
`ignored` in the ordinary suite and is run by `scripts/test-gpu.sh`.

Use `PersistentSession::new_with_replay_clock(config, inputs)` to replay the
CLI's `--deterministic-clock` workload through XTRE. Each session starts at
the Unix epoch, advances guest time by 16 ms per accepted input and advances
that same clock for a guest sleep. Stop and idle host time consume no guest
time. The original clock fixture verifies the frame bytes, file journal and
orderly shutdown on an independent replay.

Use `PersistentSession::new_with_input_callback` or
`PersistentSession::new_with_replay_input_callback` to choose requests as the
guest runs. The first callback receives `None`. Each following callback
borrows the preceding frame after XTRE checks its backend, sequence,
dimensions and RGBA byte count. Return `SessionRequest::Input(value)` to
continue or `SessionRequest::Stop` to let the guest finish.

```rust
let session = PersistentSession::new_with_replay_input_callback(config, |previous| {
    Ok(match previous {
        None => SessionRequest::Input(10),
        Some(frame) if frame.sequence == 1 => SessionRequest::Input(u32::from(frame.rgba[0])),
        Some(_) => SessionRequest::Stop,
    })
})?;
let report = session.launch()?;
```

The callback runs synchronously in `launch`, so the guest instruction
budget cannot interrupt it. A callback error ends the launch with its
diagnostic. The input boundary after frame 64 still accepts Stop. A further
Input is rejected before the guest input buffer or replay clock changes.

Run locally on native Apple Silicon. The self-launch test builds the original
hosted C guest with native MinGW-w64.

```sh
fixtures/pe/build-xtre-startup.sh --check
fixtures/pe/build-xtre-storage.sh --check
fixtures/pe/package-scene/build-package-scene.sh --check
LLD_LINK=/opt/homebrew/bin/lld-link cargo test --locked -p xenora-xtre
# Native Metal cases only:
LLD_LINK=/opt/homebrew/bin/lld-link cargo test --locked -p xenora-xtre \
    --test graphics_startup -- --ignored --nocapture --test-threads=1
LLD_LINK=/opt/homebrew/bin/lld-link cargo test --locked -p xenora-xtre \
    --test persistent_session -- --ignored --nocapture --test-threads=1
```

## Current boundaries

- No native launcher, CLI command or app UI is wired to this crate yet.
- Scoped storage is a directory on the synthetic in-memory `C:` drive. It has
  no host filesystem mapping, no persistence beyond the session and no quota
  separate from the drive's existing byte bound.
- Native Metal startup is opt-in and covered by a headless two-frame package
  acceptance test. It is not a native window, a first-frame host loop or an
  interactive present path; those remain separate integration work.
- Persistent XTRE sessions accept up to 64 host-supplied inputs through the
  authored ABI. The Rust callback runs in the caller's launch, while the
  authored CLI supervises its worker as a separate process.
- Dynamic module load/unload and the wider C/C++ runtime work remain with their
  existing owners. XTRE registers the available services; it does not replace
  them.
- The earlier XAsync debug overflow was corrected by #1293 and the targeted
  runtime robustness test passes. Four unrelated upstream loader test targets
  still fail on unmodified main and remain in their owners' lanes; the XTRE
  fixture does not weaken or mask them.
- No Xbox hardware execution, authenticated SDK material, commercial title,
  independent acceptance or game compatibility is claimed.
