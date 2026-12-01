#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
set -eu

here=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
out=$1
mkdir -p "$out"
out=$(CDPATH= cd -- "$out" && pwd)
clang=${CLANG:-$(xcrun --find clang)}
linker=$(sh "$here/../../scripts/find-win64-linker.sh")
for tool in "$clang" "$linker"; do
    "$here/../../scripts/check-native-tool.sh" "$tool"
done

link() {
    case "${linker##*/}" in
        rust-lld) arch -arm64 "$linker" -flavor link "$@" ;;
        *) arch -arm64 "$linker" "$@" ;;
    esac
}

tmp=$(mktemp -d "${TMPDIR:-/tmp}/xenora-stream-archive.XXXXXX")
trap 'rm -rf "$tmp"' EXIT
cd "$tmp"

cat > kernel32.def <<'DEF'
LIBRARY kernel32.dll
EXPORTS
    CloseHandle
    CreateFileMappingA
    CreateFileW
    CreateIoCompletionPort
    CreateThread
    ExitProcess
    GetExitCodeThread
    GetLastError
    GetQueuedCompletionStatus
    GetTickCount64
    MapViewOfFile
    ReadFile
    UnmapViewOfFile
    WaitForSingleObject
    WriteFile
DEF
link /lib /def:kernel32.def /machine:x64 /out:kernel32.lib

arch -arm64 "$clang" --target=x86_64-pc-windows-msvc -std=c11 -O1 -Wall -Wextra -Werror \
    -ffreestanding -fno-builtin -fno-stack-protector -fno-vectorize -fno-slp-vectorize \
    -c "$here/stream_archive.c" -o guest.obj
link /entry:entry /subsystem:console /nodefaultlib /timestamp:0 /machine:x64 \
    "/out:$out/stream-archive.exe" guest.obj kernel32.lib
