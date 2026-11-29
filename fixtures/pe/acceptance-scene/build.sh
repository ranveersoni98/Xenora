#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# Build the original V5 graphics scene guest. `--check` rebuilds into a scratch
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

scratch=$(mktemp -d "${TMPDIR:-/tmp}/xenora-acceptance-scene.XXXXXX")
trap 'rm -rf "$scratch"' EXIT
arch -arm64 "$clang" --target=x86_64-pc-windows-msvc -O1 -std=c17 -Wall -Wextra -Werror \
    -ffreestanding -fno-builtin -fno-stack-protector -fno-vectorize -fno-slp-vectorize \
    -mno-stack-arg-probe -c "$here/scene.c" -o "$scratch/scene.obj"
cd "$scratch"

{
    echo "LIBRARY xenora_graphics.dll"
    echo "EXPORTS"
    # Every imported name, taken from the source declarations.
    sed -n 's/^IMPORT u32 \(Xenora[A-Za-z0-9]*\)(.*/    \1/p' "$here/scene.c"
} > graphics.def
cat > kernel32.def <<'DEF'
LIBRARY kernel32.dll
EXPORTS
    CloseHandle
    CreateFileW
    ExitProcess
    WriteFile
DEF
for module in graphics kernel32; do
    arch -arm64 "$linker" /lib /machine:x64 /def:"$module.def" /out:"$module.lib"
done
arch -arm64 "$linker" /entry:entry /subsystem:console /nodefaultlib /timestamp:0 \
    /machine:x64 /out:acceptance-scene.exe scene.obj graphics.lib kernel32.lib

if "$check"; then
    cmp acceptance-scene.exe "$here/acceptance-scene.exe"
else
    install -m 0644 acceptance-scene.exe "$here/acceptance-scene.exe"
fi
