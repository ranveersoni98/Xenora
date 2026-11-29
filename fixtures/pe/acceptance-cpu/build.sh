#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# Build the original V1 CPU acceptance guest. `--check` rebuilds into a scratch
# directory and compares with the checked-in image byte for byte.
set -eu

case $# in
    0) check=false ;;
    1) [ "$1" = --check ] || { echo "usage: $0 [--check]" >&2; exit 2; }; check=true ;;
    *) echo "usage: $0 [--check]" >&2; exit 2 ;;
esac

here=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
native_check=$here/../../../scripts/check-native-tool.sh
clang=${CLANG:-/opt/homebrew/opt/llvm/bin/clang}
linker=${LLD_LINK:-/opt/homebrew/bin/lld-link}
if [ -z "${CLANG:-}" ] && [ ! -x "$clang" ]; then
    clang=$(command -v clang)
fi
for tool in "$clang" "$linker"; do
    sh "$native_check" "$tool"
done

scratch=$(mktemp -d "${TMPDIR:-/tmp}/xenora-acceptance-cpu.XXXXXX")
trap 'rm -rf "$scratch"' EXIT

for source in scalar vector state blocked; do
    arch -arm64 "$clang" --target=x86_64-pc-windows-msvc -O2 -std=c17 -Wall -Wextra -Werror \
        -ffreestanding -fno-builtin -fno-math-errno -fno-stack-protector -fno-vectorize -fno-slp-vectorize \
        -mno-stack-arg-probe -c "$here/$source.c" -o "$scratch/$source.obj"
done
cd "$scratch"
arch -arm64 "$linker" /entry:v1_dispatch /subsystem:console /nodefaultlib /timestamp:0 \
    /machine:x64 /out:acceptance-cpu.exe scalar.obj vector.obj state.obj blocked.obj

if "$check"; then
    cmp acceptance-cpu.exe "$here/acceptance-cpu.exe"
else
    install -m 0644 acceptance-cpu.exe "$here/acceptance-cpu.exe"
fi
