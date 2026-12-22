#!/bin/bash
# Reference-tracing kit: bounded, cleaned-up traces of the two reference
# implementations (the native the native reference port port and the the Wine reference launcher/Wine launcher).
# See scripts/README-reference-trace.md.
#
#   scripts/reference-trace.sh baremetal [seconds]
#   scripts/reference-trace.sh wine [seconds]
#   scripts/reference-trace.sh --dry-run baremetal [seconds]
#
# Only one GPU job may run at a time: do not start a trace while another GPU
# job is running. Every invocation is bounded by a hard timer, and every
# descendant is killed and the cleanup verified with pgrep before it exits.
set -uo pipefail

repo_root=$(cd "$(dirname "$0")/.." && pwd)
artifacts_dir="$repo_root/artifacts"

baremetal_launcher="${NATIVE_LAUNCHER:-/Users/ranveersoni/Developer/clones-vi/the native reference port/tools/macos/run-native.sh}"
wine-reference_dir="${WINE_DIR:-/Users/ranveersoni/Developer/clones-vi/the Wine reference launcher}"
wine-reference_launcher="${WINE_LAUNCHER:-tools/macos/repro-native.sh}"
wine-reference_exe="${WINE_GAME_EXE:-/Volumes/192.168.1.5/games/GuestPackage.Xbox.v1.0.2.1-RELEASE/game_scarlett_master.exe}"

usage() {
    cat <<'EOF'
Usage: reference-trace.sh [--dry-run] <baremetal|wine> [seconds]

  baremetal [seconds]   Trace the native the native reference port port with handle and
                        resume tracing on (default 120 seconds).
  wine [seconds]        Trace the the Wine reference launcher/Wine launcher with server, module,
                        sync, thread, SEH and loaddll channels
                        (default 120 seconds).

Options:
  -n, --dry-run         Print the exact working directory, environment and
                        command without running anything.
  -h, --help            Show this help.

Logs: artifacts/reference-<mode>-<timestamp>.log
The run is bounded by a hard timer, then every descendant is killed and the
cleanup is verified with pgrep. Only one GPU job may run at a time.

Overridable paths: NATIVE_LAUNCHER, WINE_DIR, WINE_LAUNCHER,
WINE_GAME_EXE.
EOF
}

mode=''
seconds=''
dry_run=0
while [[ $# -gt 0 ]]; do
    case "$1" in
        --dry-run|-n) dry_run=1 ;;
        baremetal|wine) mode=$1 ;;
        --seconds)
            [[ $# -ge 2 ]] || { echo "reference-trace: --seconds needs a value" >&2; exit 2; }
            seconds=$2
            shift
            ;;
        --seconds=*) seconds=${1#--seconds=} ;;
        -h|--help) usage; exit 0 ;;
        '') ;;
        *[!0-9]*) echo "reference-trace: unknown argument: $1" >&2; usage >&2; exit 2 ;;
        *) seconds=$1 ;;
    esac
    shift
done

[[ -n "$mode" ]] || { usage >&2; exit 2; }
seconds=${seconds:-120}
[[ "$seconds" =~ ^[0-9]+$ ]] || { echo "reference-trace: seconds must be a non-negative integer" >&2; exit 2; }
(( seconds > 0 )) || { echo "reference-trace: seconds must be greater than zero" >&2; exit 2; }

declare -a cmd env_parts
workdir=''
hard_seconds=$seconds
if [[ $mode == baremetal ]]; then
    # run-native.sh takes --seconds as a graceful stop; the hard timer is the
    # backstop for children it does not reap.
    cmd=(/bin/bash "$baremetal_launcher" --seconds "$seconds")
    env_parts=(NATIVE_TRACE_HANDLES=1 NATIVE_TRACE_RESUME=1 NATIVE_LOG=info)
    workdir=$repo_root
    hard_seconds=$((seconds + 30))
else
    cmd=(/bin/bash "$wine-reference_launcher" "$wine-reference_exe")
    env_parts=(
        "WINE_GAME_EXE=$wine-reference_exe"
        'WINEDEBUG=+server,+module,+sync,+thread,+seh,+loaddll'
        WINE_LOG=info
        WINE_PREWARM=0
    )
    workdir=$wine-reference_dir
fi

ts=$(date +%Y%m%d-%H%M%S)
log="$artifacts_dir/reference-$mode-$ts.log"

quote() {
    printf "'%s'" "${1//\'/\'\\\'\'}"
}

print_plan() {
    printf '# mode: %s\n' "$mode"
    printf '# log: %s\n' "$log"
    printf '# hard timer: %ss\n' "$hard_seconds"
    printf 'cd %s\n' "$(quote "$workdir")"
    printf 'env'
    local part
    for part in "${env_parts[@]}"; do printf ' %s' "$(quote "$part")"; done
    printf ' \\\n  '
    for part in "${cmd[@]}"; do printf ' %s' "$(quote "$part")"; done
    printf '\n'
}

if (( dry_run )); then
    [[ -d "$workdir" ]] || printf '# note: %s does not exist\n' "$workdir"
    if [[ $mode == baremetal ]]; then
        [[ -f "$baremetal_launcher" ]] || printf '# note: %s does not exist\n' "$baremetal_launcher"
    else
        [[ -f "$workdir/$wine-reference_launcher" ]] || printf '# note: %s does not exist\n' "$workdir/$wine-reference_launcher"
        [[ -f "$wine-reference_exe" ]] || printf '# note: %s does not exist (set WINE_GAME_EXE)\n' "$wine-reference_exe"
    fi
    print_plan
    exit 0
fi

[[ -d "$workdir" ]] || { echo "reference-trace: no directory $workdir" >&2; exit 2; }
if [[ $mode == baremetal ]]; then
    [[ -f "$baremetal_launcher" ]] || { echo "reference-trace: no launcher $baremetal_launcher" >&2; exit 2; }
else
    [[ -f "$workdir/$wine-reference_launcher" ]] || { echo "reference-trace: no launcher $workdir/$wine-reference_launcher" >&2; exit 2; }
    [[ -f "$wine-reference_exe" ]] || { echo "reference-trace: no game executable $wine-reference_exe (set WINE_GAME_EXE)" >&2; exit 2; }
fi
command -v python3 >/dev/null 2>&1 || { echo "reference-trace: python3 is needed to start the run in its own session" >&2; exit 2; }
command -v pgrep >/dev/null 2>&1 || { echo "reference-trace: pgrep is needed to verify cleanup" >&2; exit 2; }

mkdir -p "$artifacts_dir" || exit 1
{
    printf '# reference trace: %s\n' "$mode"
    printf '# started: %s\n' "$(date -u +%Y-%m-%dT%H:%M:%SZ)"
    printf '# cwd: %s\n' "$workdir"
    printf '# env:'
    for part in "${env_parts[@]}"; do printf ' %q' "$part"; done
    printf '\n# command:'
    for part in "${cmd[@]}"; do printf ' %q' "$part"; done
    printf '\n# hard timer: %ss\n\n' "$hard_seconds"
} > "$log" || exit 1

echo "reference-trace: logging to $log"
echo "reference-trace: hard timer ${hard_seconds}s"

cd "$workdir" || exit 1

pid=''
timer=''
cleanup() {
    local pgid=${1:-$pid} sig
    [[ -n "$pgid" ]] || return 0
    for sig in TERM KILL; do
        pgrep -g "$pgid" . >/dev/null 2>&1 || break
        kill -s "$sig" -- "-$pgid" 2>/dev/null
        sleep 2
    done
}
on_signal() {
    echo "reference-trace: interrupted, cleaning up" >&2
    if [[ -n "$timer" ]]; then
        kill "$timer" 2>/dev/null
        pkill -P "$timer" 2>/dev/null
    fi
    cleanup
    exit 130
}
trap on_signal INT TERM

# os.setsid puts the run in its own process group (pgid == pid), so the timer
# and the cleanup reach every descendant even after it is reparented.
env "${env_parts[@]}" python3 -c 'import os,sys; os.setsid(); os.execvp(sys.argv[1], sys.argv[1:])' "${cmd[@]}" >>"$log" 2>&1 &
pid=$!

(
    sleep "$hard_seconds"
    kill -s TERM -- "-$pid" 2>/dev/null
    sleep 10
    kill -s KILL -- "-$pid" 2>/dev/null
) &
timer=$!

wait "$pid"
rc=$?
kill "$timer" 2>/dev/null
pkill -P "$timer" 2>/dev/null
wait "$timer" 2>/dev/null
trap - INT TERM

cleanup "$pid"

remaining=$(pgrep -g "$pid" . 2>/dev/null | tr '\n' ' ')
if [[ -n "${remaining// /}" ]]; then
    echo "reference-trace: FAIL: processes left in group $pid: $remaining" >&2
    ps -o pid,ppid,pgid,command -p "${remaining// /,}" >&2 2>/dev/null || true
    echo "reference-trace: log: $log" >&2
    exit 1
fi
echo "reference-trace: verified: no processes left in group $pid (pgrep -g $pid)"
echo "reference-trace: exit code $rc, log: $log"
exit "$rc"
