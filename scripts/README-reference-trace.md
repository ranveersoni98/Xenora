# Reference tracing

`scripts/reference-trace.sh` captures a bounded synchronization trace from one
of the two reference implementations, and `scripts/reference_trace_mine.py`
turns that log into compact tables. The traces exist to see how the reference
synchronizes when a stall recurs: which handles or server objects wait, which
ones are released, and where the wait was issued from.

Both helpers only observe. They do not change the title, the runtime, or any
build.

## Usage

```sh
# Native the native reference port port, 120 seconds (the default):
scripts/reference-trace.sh baremetal 120

# the Wine reference launcher launcher under Wine/CrossOver, 90 seconds:
scripts/reference-trace.sh wine 90

# Print the exact working directory, environment and command, run nothing:
scripts/reference-trace.sh --dry-run baremetal 120
scripts/reference-trace.sh --dry-run wine

# Mine the log afterwards:
python3 scripts/reference_trace_mine.py artifacts/reference-baremetal-<timestamp>.log
python3 scripts/reference_trace_mine.py artifacts/reference-wine-<timestamp>.log --top 25
```

`--kind auto|baremetal|wine` overrides the automatic log detection. `--top N`
controls how many rows the ranked and suspicious tables show (default 15).
The script prints the log path when the run starts and when it ends.

Logs are written to `artifacts/reference-<mode>-<timestamp>.log`, which is
git-ignored.

### Paths

The defaults match this machine and can be overridden with environment
variables:

| Variable | Default |
| --- | --- |
| `NATIVE_LAUNCHER` | `/Users/ranveersoni/Developer/clones-vi/the native reference port/tools/macos/run-native.sh` |
| `WINE_DIR` | `/Users/ranveersoni/Developer/clones-vi/the Wine reference launcher` |
| `WINE_LAUNCHER` | `tools/macos/repro-native.sh` (relative to `WINE_DIR`) |
| `WINE_GAME_EXE` | `/Volumes/192.168.1.5/games/GuestPackage.Xbox.v1.0.2.1-RELEASE/game_scarlett_master.exe` |

The `baremetal` mode needs the title's lift to already exist. If the launcher
would have to lift the title (about 40 minutes), the trace timer ends the run
long before it starts, and the log shows only the lift. Run the launcher once
without the trace first.

## What each mode can and cannot see

### `baremetal` (native the native reference port port)

Environment: `NATIVE_TRACE_HANDLES=1 NATIVE_TRACE_RESUME=1
NATIVE_LOG=info`, then `run-native.sh --seconds N`.

Can see:

- Every handle creation, its object kind, and the caller chain
  (`image+ [address, ...]`) inside the runtime.
- Semaphore initial and maximum counts, plus the periodic ledger line with
  `released` and `taken` totals per semaphore.
- Wait/timeout/release records with caller chains for the watched handle
  (`NATIVE_WATCH_HANDLE`) or handles already in the watch set. Without a
  watch handle, waits and releases are only visible through the semaphore
  ledger.
- Exception resumes (`resume rip .. ret .. rsp ..`) and title thread exits.

Cannot see:

- Guest code addresses as symbols by itself; the chains are `image+offset`
  values and need the matching binary to symbolize.
- Every wait on every object. Events and mutexes have no ledger, so they only
  appear if they are watched.
- Anything from a run that never reached the title because of a lift or a
  startup failure.

### `wine` (the Wine reference launcher launcher under Wine/CrossOver)

Environment: `WINEDEBUG=+server,+module,+sync,+thread,+seh,+loaddll
WINE_LOG=info WINE_PREWARM=0`, plus `WINE_GAME_EXE`, then
`tools/macos/repro-native.sh <exe>`.

Can see:

- Wine server requests: object creation by type (`create_event`,
  `create_mutex`, `create_semaphore`, `create_timer`, `create_file`, ...),
  `select` wait requests with the waited handle list and timeout, wait results
  (`0`, `TIMEOUT`, `PENDING`, `KERNEL_APC`), `close_handle`, and explicit
  `set_event`/`release_*` requests when those channels are present.
- Server-side thread ids and object types, and whether a handle was still open
  at the end of the log.

Cannot see:

- Guest RIPs or Xbox code. Wine traces show wineserver objects and Unix/Wine
  entry points, not the title's instruction pointer. Use the BareMetal trace
  for guest-side caller chains.
- In-process synchronization. Event signalling, futex wakeups and many spin
  locks never reach wineserver, so an object can look "never released" while
  the title released it inside the process. Treat those rows as leads.
- Which handle of a multi-handle wait was signalled: the server return does
  not name it. The miner credits the first handle, or all of them for
  `WAIT_ALL`.

## One GPU job, and cleanup

- Only one GPU job may run at a time. Do not start a trace while another game
  run, GPU test, or benchmark is running, and do not run `baremetal` and
  `wine` together.
- Each invocation is bounded by a hard timer: `seconds` for `wine`, and
  `seconds + 30` as a backstop for `baremetal` (the launcher stops the game at
  `seconds` itself).
- The run starts in its own session/process group. When the timer fires, the
  script sends `TERM`, waits 10 seconds, then sends `KILL` to the whole group.
- After the run the script kills any remaining descendants, then verifies with
  `pgrep -g <pgid>` that nothing is left. It exits non-zero and prints the
  survivors if verification fails.
- An exit code of 143 (`TERM`) or 137 (`KILL`) means the hard timer ended the
  run, which is expected for a bounded trace.
- Do not run these scripts from a command that will itself be killed by the
  process-group cleanup: the target gets its own group, so the invoking shell
  is not in it.
