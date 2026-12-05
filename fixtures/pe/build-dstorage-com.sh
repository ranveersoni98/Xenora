#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# Build the original DirectStorage COM witness with native clang/LLD.
set -eu

usage() {
    echo "usage: $0 [--check]" >&2
    exit 2
}

case $# in
    0) check=false ;;
    1) [ "$1" = --check ] || usage; check=true ;;
    *) usage ;;
esac

here=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
native_check=$here/../../scripts/check-native-tool.sh
clang=${CLANG:-/opt/homebrew/opt/llvm/bin/clang}
if [ -z "${CLANG:-}" ] && [ ! -x "$clang" ]; then
    clang=$(command -v clang)
fi
linker=$(sh "$here/../../scripts/find-win64-linker.sh")
for tool in "$clang" "$linker"; do
    sh "$native_check" "$tool"
done
link() {
    case "${linker##*/}" in
        rust-lld) arch -arm64 "$linker" -flavor link "$@" ;;
        *) arch -arm64 "$linker" "$@" ;;
    esac
}

scratch=$(mktemp -d "${TMPDIR:-/tmp}/xenora-dstorage-com.XXXXXX")
trap 'rm -rf "$scratch"' EXIT
cd "$scratch"

cat > kernel32.def <<'DEF'
LIBRARY kernel32.dll
EXPORTS
    ExitProcess
    CreateFileW
    WriteFile
    CloseHandle
    CreateEventW
    WaitForSingleObject
    ResetEvent
DEF
cat > dstorage.def <<'DEF'
LIBRARY dstorage.dll
EXPORTS
    DStorageGetFactory
    DStorageSetConfiguration
DEF
for module in kernel32 dstorage; do
    link /lib "/def:$module.def" /machine:x64 "/out:$module.lib"
done

arch -arm64 "$clang" --target=x86_64-pc-windows-msvc -std=c11 -O1 \
    -Wall -Wextra -Werror -ffreestanding -fno-builtin -fno-stack-protector \
    -fno-vectorize -fno-slp-vectorize -c "$here/dstorage-com.c" -o guest.obj
link /entry:entry /subsystem:console /nodefaultlib /timestamp:0 /machine:x64 \
    /out:dstorage-com.exe guest.obj kernel32.lib dstorage.lib

if "$check"; then
    cmp dstorage-com.exe "$here/dstorage-com.exe"
else
    install -m 0644 dstorage-com.exe "$here/dstorage-com.exe"
fi
