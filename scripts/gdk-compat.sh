#!/bin/bash
# SPDX-License-Identifier: GPL-3.0-or-later
set -eo pipefail

usage() {
    echo 'usage: scripts/gdk-compat.sh --pe PATH [--gdk-runtime none|synthetic|image] [--runtime-image PATH] [--package PATH]... [--graphics-backend reference|metal] [--max-steps N] [--wall-seconds N] [--output DIR] [-- guest arguments...]' >&2
    exit 2
}

pe=''
runtime=none
runtime_image=''
graphics=reference
steps=250000000
wall=300
output=''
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
        --) shift; guest_args=("$@"); break ;;
        *) usage ;;
    esac
done
[[ -n $pe && -f $pe && ! -L $pe ]] || usage
case "$runtime" in none|synthetic|image) ;; *) usage ;; esac
case "$graphics" in reference|metal) ;; *) usage ;; esac
if [[ $runtime == image ]]; then
    [[ -n $runtime_image && -f $runtime_image && ! -L $runtime_image ]] || usage
else
    [[ -z $runtime_image ]] || usage
fi
[[ $steps =~ ^[1-9][0-9]*$ && $wall =~ ^[1-9][0-9]*$ ]] || usage
for package in "${packages[@]}"; do
    [[ -f $package && ! -L $package ]] || usage
done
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
pin=$(shasum -a 256 -- "$pe" | awk '{print $1}')
args=(run --experimental --pe "$pe" --sha256 "$pin" --gdk-runtime "$runtime"
      --graphics-backend "$graphics" --max-steps "$steps" --wall-seconds "$wall"
      --trace --startup-report)
if [[ $runtime == image ]]; then
    args+=(--runtime-image "xgameruntime.dll=$runtime_image")
fi
for package in "${packages[@]}"; do args+=(--package "$package"); done
if ((${#guest_args[@]})); then args+=(-- "${guest_args[@]}"); fi

printf 'guest_sha256=%s\nruntime_backend=%s\ngraphics_backend=%s\n' "$pin" "$runtime" "$graphics" > "$output/summary.txt"
if cargo run --locked -p xenora --bin xenora -- "${args[@]}" > "$output/stdout.log" 2> "$output/stderr.log"; then
    status=0
else
    status=$?
fi
printf 'host_exit_status=%s\n' "$status" >> "$output/summary.txt"
printf 'diagnostics: %s\n' "$output"
exit "$status"
