#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# Build the original V6 interactive guest against the shared persistent-session
# ABI. `--check` rebuilds into a scratch directory and compares the image.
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

scratch=$(mktemp -d "${TMPDIR:-/tmp}/xenora-acceptance-interactive.XXXXXX")
trap 'rm -rf "$scratch"' EXIT
arch -arm64 "$clang" --target=x86_64-pc-windows-msvc -std=c17 -O1 -Wall -Wextra -Werror \
    -ffreestanding -fno-builtin -fno-stack-protector -fno-vectorize -fno-slp-vectorize \
    -mno-stack-arg-probe -c "$here/interactive.c" -o "$scratch/interactive.obj"
cd "$scratch"

library() {
    { echo "LIBRARY $1"; echo EXPORTS; sed 's/^/    /'; } > "$2.def"
    arch -arm64 "$linker" /lib /machine:x64 /def:"$2.def" /out:"$2.lib"
}
names=$(sed -n 's/^IMPORT .*[ *]\([A-Za-z][A-Za-z0-9]*\)(.*/\1/p' "$here/interactive.c")
echo "$names" | grep '^Xenora' | library xenora_graphics.dll graphics
echo "$names" | grep -v '^Xenora' | library kernel32.dll kernel32
printf 'XenoraSessionNextInput\nXenoraSessionPresent\nXenoraSessionFinish\n' \
    | library xenora-session-v1.dll session
arch -arm64 "$linker" /entry:entry /subsystem:console /nodefaultlib /timestamp:0 /machine:x64 \
    /out:interactive.exe interactive.obj graphics.lib kernel32.lib session.lib

if "$check"; then
    cmp interactive.exe "$here/interactive.exe"
else
    install -m 0644 interactive.exe "$here/interactive.exe"
fi
