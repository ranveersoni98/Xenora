#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# Compile the freestanding Win64 guests using native Apple Silicon tools.
set -eu
here=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
out=${1:-"$here/../../artifacts/ucrt-math-rounding"}
mkdir -p "$out"
out=$(CDPATH= cd -- "$out" && pwd)

clang=${CLANG:-$(xcrun --find clang)}
linker=${LLD_LINK:-"$(rustc --print sysroot)/lib/rustlib/aarch64-apple-darwin/bin/rust-lld"}
for tool in "$clang" "$linker"; do
    lipo "$tool" -verify_arch arm64
done

link() {
    case "${linker##*/}" in
        rust-lld) arch -arm64 "$linker" -flavor link "$@" ;;
        *) arch -arm64 "$linker" "$@" ;;
    esac
}

scratch=$(mktemp -d "${TMPDIR:-/tmp}/xenora-ucrt-math-rounding.XXXXXX")
trap 'rm -rf "$scratch"' EXIT
cd "$scratch"

cat > kernel32.def <<'DEF'
LIBRARY kernel32.dll
EXPORTS
    ExitProcess
DEF
cat > ucrt-math.def <<'DEF'
LIBRARY api-ms-win-crt-math-l1-1-0.dll
EXPORTS
    lroundf
    modff
    remainderf
DEF
for module in kernel32 ucrt-math; do
    link /lib "/def:$module.def" /machine:x64 "/out:$module.lib"
done

for opt in 1 2; do
    arch -arm64 "$clang" --target=x86_64-pc-windows-msvc -std=c11 "-O$opt" \
        -Wall -Wextra -Werror -ffreestanding -fno-builtin -fno-stack-protector \
        -fno-vectorize -fno-slp-vectorize -c "$here/ucrt_math_rounding.c" -o guest.obj
    link /entry:entry /subsystem:console /nodefaultlib /timestamp:0 /machine:x64 \
        "/out:$out/ucrt-math-rounding-O$opt.exe" guest.obj kernel32.lib ucrt-math.lib
done
