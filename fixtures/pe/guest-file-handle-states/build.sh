#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
set -eu
here=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
output=${1:?usage: build.sh OUTPUT_DIRECTORY}
mkdir -p "$output"
output=$(CDPATH= cd -- "$output" && pwd)
clang=${CLANG:-$(xcrun --find clang)}
linker=$(sh "$here/../../../scripts/find-win64-linker.sh")
test "$(uname -m)" = arm64
for tool in "$clang" "$linker"; do
    file -L "$tool"
    lipo -archs "$tool"
    lipo "$tool" -verify_arch arm64
    otool -L "$tool"
done
link() {
    case "${linker##*/}" in
        rust-lld) arch -arm64 "$linker" -flavor link "$@" ;;
        *) arch -arm64 "$linker" "$@" ;;
    esac
}
scratch=$(mktemp -d "${TMPDIR:-/tmp}/xenora-guest-file-handle-states.XXXXXX")
trap 'rm -rf "$scratch"' EXIT
cd "$scratch"
cat > kernel32.def <<'DEF'
LIBRARY kernel32.dll
EXPORTS
    CloseHandle
    CreateDirectoryW
    CreateFileW
    CreateSymbolicLinkW
    ExitProcess
    GetEnvironmentVariableA
    GetFileSize
    GetFileSizeEx
    GetLastError
    ReadFile
    SetEndOfFile
    SetFilePointer
    SetFilePointerEx
    WriteFile
DEF
cat > ucrtbase.def <<'DEF'
LIBRARY ucrtbase.dll
EXPORTS
    _close
    _errno
    _open
    _unlink
    _wunlink
    _write
    remove
    rename
DEF
for library in kernel32 ucrtbase; do
    link /lib "/def:$library.def" /machine:x64 "/out:$library.lib"
done
arch -arm64 "$clang" --target=x86_64-pc-windows-msvc -std=c17 -O1 -Wall -Wextra -Werror \
    -ffreestanding -fno-builtin -fno-stack-protector -fno-vectorize -fno-slp-vectorize \
    -c "$here/entry.c" -o entry.obj
link /entry:entry /subsystem:console /nodefaultlib /timestamp:0 /machine:x64 /base:0x150000000 \
    "/out:$output/guest-file-handle-states.exe" entry.obj kernel32.lib ucrtbase.lib
