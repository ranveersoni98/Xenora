#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# Cross-compile the three freestanding Win64 fixtures using native ARM64 tools.
set -eu

case $# in
    0) check=false ;;
    1) [ "$1" = --check ] || { echo "usage: $0 [--check]" >&2; exit 2; }; check=true ;;
    *) echo "usage: $0 [--check]" >&2; exit 2 ;;
esac

here=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
scripts=$here/../../../scripts
clang=${CLANG:-/opt/homebrew/opt/llvm/bin/clang}
if [ -z "${CLANG:-}" ] && [ ! -x "$clang" ]; then
    clang=$(command -v clang)
fi
linker=$(sh "$scripts/find-win64-linker.sh")
for tool in "$clang" "$linker"; do
    sh "$scripts/check-native-tool.sh" "$tool"
done

link() {
    if [ "$(basename "$linker")" = rust-lld ]; then
        arch -arm64 "$linker" -flavor link "$@"
    else
        arch -arm64 "$linker" "$@"
    fi
}

scratch=$(mktemp -d "${TMPDIR:-/tmp}/xenora-cpu-extensions.XXXXXX")
trap 'rm -rf "$scratch"' EXIT
cd "$scratch"

for fixture in sse avx avx2; do
    case $fixture in
        sse) isa=-msse2; source=sse.c; set -- -std=c17 ;;
        avx) isa=-mavx; source=avx.c; set -- -std=c17 ;;
        avx2) isa=-mavx2; source=avx2.cpp; set -- -std=c++17 -fno-exceptions -fno-rtti ;;
    esac
    arch -arm64 "$clang" --target=x86_64-pc-windows-msvc -O2 "$@" -Wall -Wextra -Werror \
        -ffreestanding -fno-builtin -fno-stack-protector -fno-vectorize -fno-slp-vectorize \
        -mno-stack-arg-probe "$isa" -c "$here/$source" -o "$fixture.obj"
    link /entry:entry /subsystem:console /nodefaultlib /timestamp:0 \
        /machine:x64 /out:"$fixture.exe" "$fixture.obj"
    if "$check"; then
        cmp "$fixture.exe" "$here/$fixture.exe"
    else
        install -m 0644 "$fixture.exe" "$here/$fixture.exe"
    fi
done
