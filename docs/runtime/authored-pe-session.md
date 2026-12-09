# Persistent sessions for authored PE programs

`xenora-pe-session` starts an explicitly supplied PE32+ application in a
separate worker. Each input runs on the same translated CPU, guest address
space, system-service state and graphics context. The guest implements the
frame boundary and performs its own application teardown.

On Apple Silicon, build the original example and the native launcher from
the repository root.

```sh
sh fixtures/pe/authored-session/build-authored-session.sh artifacts/authored-session
cargo build --locked -p xenora --bin xenora-pe-session
guest=artifacts/authored-session/authored-session.exe
digest=$(shasum -a 256 "$guest" | cut -d ' ' -f 1)
printf '10\n21\n10\n' | cargo run --locked -p xenora --bin xenora-pe-session -- \
    --experimental --pe "$guest" --sha256 "$digest"
```

The build also produces a packaged example. The companion DLL initializes
its state on attach and updates it across all three inputs.

```sh
guest=artifacts/authored-session/authored-session-package.exe
companion=artifacts/authored-session/xenora-authored-companion.dll
guest_pin=$(shasum -a 256 "$guest" | cut -d ' ' -f 1)
companion_pin=$(shasum -a 256 "$companion" | cut -d ' ' -f 1)
printf '10\n21\n10\n' | cargo run --locked -p xenora --bin xenora-pe-session -- \
    --experimental --pe "$guest" --sha256 "$guest_pin" \
    --package "$companion" "$companion_pin" --graphics-backend metal
```

Repeat `--package <dll-path> <sha256>` for each companion. The package
loader resolves imports using the supplied basenames and registered Xenora
services. Package basenames use printable ASCII and are case-insensitive.
`xenora-session-v1.dll` is reserved for the host protocol. The worker
reads regular files into a combined snapshot of at most 64 MiB and
verifies the SHA-256 of each image before executing guest code. Up to 255
companions may accompany the executable. Package startup orders attach and
initialization according to dependencies and uses a 64 KiB entry stack.

`--graphics-backend reference` selects the default software Reference
renderer. `--graphics-backend metal` uses the native offscreen Metal
adapter and surfaces backend failures. Both backends report the same RGBA8
format and use the same session protocol.

`--gdk-runtime synthetic` opts an authored guest into Xenora's limited
Gaming Runtime fixture services. The default, `none`, leaves the public
Gaming Runtime lifecycle imports unresolved. The fixture
`authored-session-gdk.exe` calls `XSystemGetRuntimeInfo` before and after
initialization, initializes with documented default options, renders through
the native Metal backend, presents a frame and uninitializes at shutdown.
The two runtime versions are zero because no installed Gaming Runtime service
is represented. The session worker does not accept a real runtime image.
This is an authored PE regression, not evidence that a Microsoft runtime image
or an Xbox game executes.

For a separate compatibility run against a user-supplied executable, use
`scripts/gdk-compat.sh --pe PATH --gdk-runtime synthetic`. The harness pins
the executable snapshot by SHA-256, enables startup diagnostics and writes
`summary.txt`, `stdout.log` and `stderr.log` under ignored `artifacts/`.
`--gdk-runtime image --runtime-image PATH` selects an identity-checked,
explicitly supplied `xgameruntime.dll` snapshot for dynamic module loading.
The image's own guest exports are used; Xenora does not substitute synthetic
lifecycle or version responses in that mode. `--package PATH` can be repeated
for independently supplied companion modules. These options do not bypass
authentication, package, licensing or entitlement checks.

Use `--release` to build and run the optimized host executable. Cargo reuses
an up-to-date build. The harness records `build_time_ms`,
`executable_hash_time_ms`, `guest_execution_time_ms`, the requested runtime
backend, and the observed graphics backend in `summary.txt`; build output is
in `build.log`. `--graphics-backend metal` requests native Metal, but a
successful process exit alone does not establish a submitted or presented
frame. The summary reports graphics submission and frame presentation
separately from the guest compatibility report. The general run command does
not present session frames; use the session worker and its terminal `done`
record to verify presentation.

The independently authored runtime image fixture can be built with
`sh tests/compat_fixtures/gdk_runtime_image/build.sh artifacts/gdk-runtime-image`.
Its `gdk-dynamic.exe` uses `--runtime-image
artifacts/gdk-runtime-image/xgameruntime.dll`; `gdk-static.exe` uses
`--package artifacts/gdk-runtime-image/xgameruntime.dll`. The former exercises
dynamic lookup and the latter exercises static imports. Both use the same
authored DLL source. Missing and mismatched DLL variants provide negative
coverage. These fixture interfaces do not grant access to services that need
authentication or entitlements.

The same command can read lines from a terminal. Each line contains one
unsigned 32-bit decimal input followed by a newline. Type `stop` on its own
line or close stdin to request graceful shutdown. This works even if the
host keeps its end of stdin open after writing `stop`. Replay files contain
decimal inputs and stop at end of file. The launcher writes `ready` after
startup, a numbered `frame` line
with the dimensions and SHA-256 of each accepted RGBA8 image, and
`done frames=<count>` after clean exit. Add `--pixels` to include lowercase
hexadecimal RGBA bytes on each frame line. A previously delivered frame can
be followed by a session failure. Consumers should require the terminal
`done` line and a successful exit status when recording a complete replay.

Add `--present` to replace the line transcript with the bounded binary `XPF1`
stream that the app's [live guest presentation](live-guest-presentation.md)
window consumes. It is mutually exclusive with `--pixels` and `--worker`, and
carries the same frames, sequence numbers and SHA-256 digests without a
hexadecimal expansion.

The phase deadline defaults to 15 seconds for startup,
each input-to-frame exchange and shutdown. Use `--phase-seconds <1..=60>` to
change it. Host stdout writes share the active phase deadline, so a
consumer must continue draining the output pipe. Waiting at a confirmed
input boundary has no idle deadline. On macOS, disconnecting the output pipe
ends the session with exit code 125, including during startup, a frame, or
shutdown.
`--max-steps <1..=10000000>` bounds the guest entry and workers across the
session, with a default of 2,000,000. Package initialization and detach
use the loader's callback budgets. The launcher accepts up to 64 inputs
and frame sizes up to 256×256. Exit code 2 indicates a rejected command
line, 124 a phase deadline and 125 a session failure.

`--deterministic-clock` sets the guest UTC clock to 1970-01-01 00:00:00 and
starts guest monotonic time at zero. Both advance by 16 ms just before the
guest receives each input. Guest sleeps and scheduler timeout waits also
advance this clock. Host idle time and Stop add no time. The launcher still
uses real wall time for phase deadlines. The default uses the system clock.
This mode stabilizes programs whose timing comes from the guest clock.

Use repeated `--env NAME=VALUE` flags to pass explicit Win32 environment
variables before the first guest initializer, including in deterministic
mode. `--env NAME=` supplies an empty value, and the last value for a name
wins under ASCII case-insensitive comparison. The launcher starts each
session without the host environment. The [XTRE environment limits](xtre.md#host-contract)
also apply.

Put the guest program arguments after `--`. The launcher uses the
executable's filename as `argv[0]` and passes each following shell argument
as a separate guest argument, including empty strings. `--stdin-file PATH`
loads up to 1 MiB from a local regular file into the guest CRT's startup
stdin. File admission completes before guest initialization and errors
stop the session before its first Ready record. The CRT applies its ordinary
text-mode rules. The launcher reads interactive frame commands from its
own stdin, or from the selected plan in replay mode. With no startup input
options, the guest receives its executable name and empty stdin.

```sh
printf '10\n21\n10\n' | xenora-pe-session --experimental --pe authored-session.exe \
    --stdin-file settings.bin -- "two words" "" --guest-option
```

Use `--startup-file <guest-path> <host-path>` to copy a selected local regular
file into the worker's synthetic `C:` drive before package attach or the
executable's entry point. The option can be repeated for up to 256 files
and 16 MiB combined. A symbolic link may resolve to a regular source file.
Guest names use the drive's normal case-insensitive rules and require
existing parent directories. The entire batch is rejected if a name
collides or any source fails admission. The receiving guest can modify its
copy. Host paths and host file metadata stay outside the guest.

Use `--export-guest-file <guest-path> <host-path>` to save a single file of
up to 16 MiB from the synthetic drive when the session finishes. Export
matches names using the synthetic drive's Unicode lowercase keys. The host
destination must be new, in an existing directory.

```sh
printf '10\n21\n10\n' | xenora-pe-session --experimental --deterministic-clock \
    --pe authored-session.exe --export-guest-file 'C:\authored-session.bin' ./journal.bin
```

The supervisor publishes the file after the worker completes the guest
shutdown and exits successfully. The reported `done` follows publication.
A guest or worker failure, a missing guest file or an occupied destination
prevents publication. Once a file is published, it remains available if the
output stream closes before receiving `done`. Pass that export to a later
worker with `--startup-file` when an authored guest needs to resume from it.

### Record a replay plan

Add `--record-replay PATH` to an interactive CLI session to save its numeric
inputs as a replay plan. Recording enables the deterministic guest clock.
An input enters the plan after the worker produces a frame, returns to its
input boundary, and the launcher flushes that frame to its output.
The plan contains at most 64 decimal lines. A clean stop before any inputs
produces an empty plan. `--record-replay` and `--replay` apply to separate runs.

```sh
printf '10\n21\n10\nstop\n' | xenora-pe-session --experimental \
    --pe authored-session.exe --record-replay ./session.txt
xenora-pe-session --experimental --pe authored-session.exe --replay ./session.txt
```

Use the same executable, package, startup data, environment, arguments, and
graphics backend for playback. The plan contains only the acknowledged
numeric inputs. The destination must be new, in an existing directory.
After a clean worker exit, the launcher publishes any requested guest-file
export, then the recording, then writes `done`. Each file has an independent
publication step. A later write or publication failure leaves earlier
published files available. Filesystem operations use ordinary host I/O and
can delay shutdown on a slow filesystem.

## Xenora.app

Open **Authored PE Session** in the main window. Select the authored EXE,
add any companion DLLs, and select Reference or Metal. Use **Guest
environment** to set explicit variables before starting the session.
Each launch captures those variables with its selected files and backend.
Use **Guest startup inputs** to add argument rows and choose the guest's
standard input file. A blank argument row passes an empty string. The app
captures both settings when starting a manual session or a replay.

To save a file generated by the guest, open **Guest file export** before
starting, enter its guest path and choose a new host file
in an existing directory. The launch captures both paths together. The
same 16 MiB limit and publication rules as the command-line launcher
apply. After a successful export, the app shows the destination used by
that launch.

For a manual run, send one unsigned 32-bit input when the session is ready.
The app checks the size and SHA-256 of each RGBA frame before displaying it. **Finish session**
closes the input stream and waits for the guest's final frame count and
successful exit. **Cancel session** ends an active session without confirming
completion. Cancel before Finish leaves the requested destination untouched.
An export that has already been published after Finish remains available.
The app uses the bundled ARM64 `xenora-pe-session` runner and the
deterministic guest clock by default.

**File ▸ Open Guest Presentation** (`⇧⌘G`) opens a dedicated window that shows
the same genuine guest frames live, outside the inspector. It forwards keyboard,
mouse-button and controller input one frame at a time, supports pause, resume,
stop and fullscreen, and reports guest cadence and frame intervals. The
[live guest presentation](live-guest-presentation.md) page documents its
transport, limits and verification status.

After a successful deterministic manual run, use **Save replay plan…** to
save the inputs whose frames were verified. A successful run with zero
frames saves an empty plan. To reproduce a run, use its plan with the same
package, guest environment and graphics backend.

For a replay, use **Choose replay file…** and **Start replay**. The file uses
the same decimal-line format as the terminal's `--replay` option. The app
displays the verified frames as they arrive. The launcher closes the guest
at the end of the plan, then publishes any selected guest file before reporting
completion. A file already published remains available if cancellation races
completion. The result records the replay file used by that launch.

Use **Save frame as PNG…** to save the verified frame at its original pixel
size. The export keeps the frame that was displayed when you opened Save,
even if the session presents another frame before you choose the destination.

The result shows the executable path and graphics backend from its launch.
Expand **Run companion DLLs** to see each companion's path. These details
stay with the status and any displayed frame when you edit the setup for
the next run.

## Guest contract

Link against the Win64 C ABI from `xenora-session-v1.dll`. The
[`xenora-session-v1.h`](../../fixtures/pe/authored-session/xenora-session-v1.h)
header and the example's import-library build script define the three calls.

1. Call `XenoraSessionNextInput(&value)` on the main guest thread during
   root executable entry and again after each frame. The worker pauses at
   this call and returns 1 with the input, or 0 on Stop. Guest workers must
   be quiescent at the boundary since they share the scheduler and can
   only run while guest execution proceeds.
2. Execute exactly one supported graphics command list per accepted input,
   then call `XenoraSessionPresent()`. The worker checks the completed
   presentation and sends its pixels. A frame is accepted when the guest
   has returned to its next input boundary.
3. After Stop, close system-service handles and release the application's
   graphics resources. Call `XenoraSessionFinish()` to confirm cleanup and
   terminate with status zero, for example through `ExitProcess(0)`. At
   Finish the worker checks the kernel, socket, WinHTTP and GDK task queue
   handle tables. Graphics cleanup remains the guest's responsibility. The
   worker checks the final frame index before reporting completion. For
   packages it also requires completed detach callbacks and checks for
   handles left open by those callbacks before returning `done`. Session
   ABI calls from package attach or detach callbacks are rejected.

The example keeps one synthetic file open across requests. Its journal
records the full input and sequence, and the guest rereads and verifies it
before closing the file. Each 4×3 frame encodes the input and same session's
sequence. The CLI tests compare every RGBA byte and exercise invalid input,
digest rejection, a stalled guest, protocol errors and forgotten handles.

This entry point is for authored guests that implement the session ABI.
