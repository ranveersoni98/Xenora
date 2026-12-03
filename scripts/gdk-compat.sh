#!/bin/bash
# SPDX-License-Identifier: GPL-3.0-or-later
set -eo pipefail

usage() {
    echo 'usage: scripts/gdk-compat.sh --pe PATH [--gdk-runtime none|synthetic|image] [--runtime-image PATH] [--package PATH]... [--graphics-backend reference|metal] [--release] [--max-steps N] [--wall-seconds N] [--output DIR] [-- guest arguments...]' >&2
    exit 2
}

pe=''
runtime=none
runtime_image=''
graphics=reference
steps=250000000
wall=300
output=''
release=0
packages=()
guest_args=()
while (($#)); do
    case "$1" in
        --pe) (($# >= 2)) || usage; pe=$2; shift 2 ;;
        --gdk-runtime) (($# >= 2)) || usage; runtime=$2; shift 2 ;;
        --runtime-image) (($# >= 2)) || usage; runtime_image=$2; shift 2 ;;
        --package) (($# >= 2)) || usage; packages+=("$2"); shift 2 ;;
        --graphics-backend) (($# >= 2)) || usage; graphics=$2; shift 2 ;;
        --max-steps) (($# >= 2)) || usage; steps=$2; shift 2 ;;
        --wall-seconds) (($# >= 2)) || usage; wall=$2; shift 2 ;;
        --output) (($# >= 2)) || usage; output=$2; shift 2 ;;
        --release) release=1; shift ;;
        --) shift; guest_args=("$@"); break ;;
        *) usage ;;
    esac
done
[[ -n $pe && -f $pe && ! -L $pe ]] || usage
case "$runtime" in none|synthetic|image) ;; *) usage ;; esac
case "$graphics" in reference|metal) ;; *) usage ;; esac
[[ $steps =~ ^[1-9][0-9]*$ && $wall =~ ^[1-9][0-9]*$ ]] || usage
packaged_runtime=0
for package in "${packages[@]}"; do
    [[ -f $package && ! -L $package ]] || usage
    if [[ $(basename "$package" | tr '[:upper:]' '[:lower:]') == xgameruntime.dll ]]; then
        packaged_runtime=1
    fi
done
if [[ $runtime == image ]]; then
    if [[ -n $runtime_image ]]; then
        [[ -f $runtime_image && ! -L $runtime_image && $packaged_runtime == 0 ]] || usage
    else
        ((packaged_runtime)) || usage
    fi
else
    [[ -z $runtime_image && $packaged_runtime == 0 ]] || usage
fi
pe=$(realpath "$pe")
if [[ -n $runtime_image ]]; then runtime_image=$(realpath "$runtime_image"); fi
for index in "${!packages[@]}"; do packages[$index]=$(realpath "${packages[$index]}"); done
if [[ -n $output ]]; then
    mkdir -p -- "$output"
    output=$(CDPATH= cd -- "$output" && pwd)
fi

root=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
cd "$root"
if [[ -z $output ]]; then
    output="artifacts/gdk-compat-$(date -u +%Y%m%dT%H%M%SZ)-$$"
fi
mkdir -p -- "$output"
output=$(CDPATH= cd -- "$output" && pwd)
now_ns() { python3 -c 'import time; print(time.monotonic_ns())'; }
profile=debug
build_args=(build --locked -p xenora --bin xenora -j 2)
if ((release)); then
    profile=release
    build_args+=(--release)
fi
printf 'build_profile=%s\nruntime_backend=%s\ngraphics_backend_requested=%s\n' "$profile" "$runtime" "$graphics" > "$output/summary.txt"
started=$(now_ns)
if cargo "${build_args[@]}" > "$output/build.log" 2>&1; then
    build_status=0
else
    build_status=$?
fi
finished=$(now_ns)
printf 'build_time_ms=%s\nbuild_status=%s\n' "$(((finished - started) / 1000000))" "$build_status" >> "$output/summary.txt"
if ((build_status)); then
    printf 'build diagnostics: %s/build.log\n' "$output" >&2
    exit "$build_status"
fi
binary=${CARGO_TARGET_DIR:-$root/target}
if [[ $binary != /* ]]; then binary="$root/$binary"; fi
binary="$binary/$profile/xenora"
[[ -x $binary ]] || { echo "built executable missing: $binary" >&2; exit 1; }
started=$(now_ns)
pin=$(shasum -a 256 -- "$pe" | awk '{print $1}')
finished=$(now_ns)
printf 'guest_sha256=%s\nexecutable_hash_time_ms=%s\n' "$pin" "$(((finished - started) / 1000000))" >> "$output/summary.txt"
args=(run --experimental --pe "$pe" --sha256 "$pin" --gdk-runtime "$runtime"
      --graphics-backend "$graphics" --max-steps "$steps" --wall-seconds "$wall"
      --trace --startup-report)
if [[ -n $runtime_image ]]; then
    args+=(--runtime-image "xgameruntime.dll=$runtime_image")
fi
for package in "${packages[@]}"; do args+=(--package "$package"); done
if ((${#guest_args[@]})); then args+=(-- "${guest_args[@]}"); fi

started=$(now_ns)
if XENORA_MODULE_TRACE=1 "$binary" "${args[@]}" > "$output/stdout.log" 2> "$output/stderr.log"; then
    status=0
else
    status=$?
fi
finished=$(now_ns)
printf 'guest_execution_time_ms=%s\nhost_exit_status=%s\n' "$(((finished - started) / 1000000))" "$status" >> "$output/summary.txt"
python3 - "$output/stderr.log" >> "$output/summary.txt" <<'PY'
import json
import re
import sys

log = open(sys.argv[1], encoding="utf-8", errors="replace").read()
graphics = re.findall(r"trace graphics backend=([^\s]+) frames=(\d+)", log)
backend, frames = graphics[-1] if graphics else ("unknown", "unknown")
print(f"graphics_backend_observed={backend}")
print(f"graphics_frames_observed={frames}")
reports = []
for line in log.splitlines():
    if line.startswith("xenora-session-compat "):
        try:
            reports.append(json.loads(line[len("xenora-session-compat "):]))
        except json.JSONDecodeError:
            pass
stages = {stage.get("category"): stage.get("state") for stage in reports[-1].get("stages", [])} if reports else {}
for category in ("graphics_submission", "frame_presentation"):
    print(f"{category}_state={stages.get(category, 'unknown')}")
PY
printf 'diagnostics: %s\n' "$output"
exit "$status"
