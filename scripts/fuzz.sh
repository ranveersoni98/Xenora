#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
set -eu
cd "$(dirname "$0")/.."

target=${1:-}
case "$target" in
    instruction_stream|fixture|reference|runtime_services|cpu_engines|pe_parse|pe_startup|pe_package) ;;
    *) printf '%s\n' 'usage: scripts/fuzz.sh <instruction_stream|fixture|reference|runtime_services|cpu_engines|pe_parse|pe_startup|pe_package> [seconds]' >&2; exit 2 ;;
esac
seconds=${2:-600}
case "$seconds" in
    ''|*[!0-9]*) printf '%s\n' 'seconds must be a positive integer' >&2; exit 2 ;;
esac
[ "$seconds" -gt 0 ]
corpus="artifacts/fuzz/$target"
mkdir -p "$corpus"
# The PE targets start from the synthetic executables; the others from the
# RDNA2 fixtures. The PE fixtures are up to 8 KiB, and a package seed is an
# executable followed by its DLLs, so those targets need a larger input limit.
case "$target" in
    pe_parse|pe_startup) seeds='fixtures/pe/*.exe' max_len=16384 ;;
    pe_package) seeds='fixtures/pe/*.exe' max_len=32768 ;;
    *) seeds='fixtures/rdna2/*.bin' max_len=4096 ;;
esac
for fixture in $seeds; do
    cp "$fixture" "$corpus/seed-${fixture##*/}"
done
if [ "$target" = pe_package ]; then
    pe=fixtures/pe
    cat "$pe/acceptance-modules/modules-app.exe" "$pe/acceptance-modules/core.dll" \
        "$pe/acceptance-modules/shapes.dll" "$pe/acceptance-modules/plugin.dll" \
        > "$corpus/seed-package-modules"
    cat "$pe/multidll/multidll-consumer.exe" "$pe/multidll/xenora_math.dll" \
        "$pe/multidll/xenora_chain.dll" > "$corpus/seed-package-multidll"
    cat "$pe/package-scene/xenora-package-scene.exe" "$pe/package-scene/xenora_scene.dll" \
        > "$corpus/seed-package-scene"
fi
export CARGO_BUILD_JOBS=${CARGO_BUILD_JOBS:-2}
nightly_bin=$(dirname "$(rustup which --toolchain nightly rustc)")
export PATH="$nightly_bin:$PATH"
export RUSTC="$nightly_bin/rustc"
exec rustup run nightly cargo fuzz run "$target" "$corpus" -- \
    "-max_total_time=$seconds" "-max_len=$max_len" -timeout=5 -rss_limit_mb=2048
