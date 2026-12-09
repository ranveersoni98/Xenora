#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# Build the original PE using native ARM64 tools, without a Windows SDK.
set -eu

if [ "$#" -ne 1 ]; then
    echo "usage: $0 OUTPUT_DIRECTORY" >&2
    exit 2
fi
here=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
root=$(CDPATH= cd -- "$here/../../.." && pwd)
mkdir -p "$1"
out=$(CDPATH= cd -- "$1" && pwd)
clang=${CLANG:-/opt/homebrew/opt/llvm/bin/clang}
if [ -z "${CLANG:-}" ] && [ ! -x "$clang" ]; then
    clang=$(command -v clang)
fi
linker=$(sh "$root/scripts/find-win64-linker.sh")
for tool in "$clang" "$linker"; do
    sh "$root/scripts/check-native-tool.sh" "$tool"
done
link() {
    case "${linker##*/}" in
        rust-lld) arch -arm64 "$linker" -flavor link "$@" ;;
        *) arch -arm64 "$linker" "$@" ;;
    esac
}

scratch=$(mktemp -d "${TMPDIR:-/tmp}/xenora-dstorage-events.XXXXXX")
trap 'rm -rf "$scratch"' EXIT
cd "$scratch"
cat > kernel32.def <<'DEF'
LIBRARY kernel32.dll
EXPORTS
    CloseHandle
    CreateEventW
    CreateFileW
    DeleteFileW
    ExitProcess
    ResetEvent
    WaitForSingleObject
    WriteFile
DEF
cat > xcrdapi.def <<'DEF'
LIBRARY xcrdapi.dll
EXPORTS
    DStorageGetFactory
DEF
for module in kernel32 xcrdapi; do
    link /lib "/def:$module.def" /machine:x64 "/out:$module.lib"
done
arch -arm64 "$clang" --target=x86_64-pc-windows-msvc -O1 -Wall -Wextra -Werror \
    -ffreestanding -fno-builtin -fno-stack-protector -fno-vectorize -fno-slp-vectorize \
    -c "$here/entry.c" -o guest.obj
link /entry:entry /subsystem:console /nodefaultlib /timestamp:0 /machine:x64 \
    "/out:$out/dstorage-events.exe" guest.obj kernel32.lib xcrdapi.lib
link /entry:file_entry /subsystem:console /nodefaultlib /timestamp:0 /machine:x64 \
    "/out:$out/dstorage-file-events.exe" guest.obj kernel32.lib xcrdapi.lib
link /entry:query_entry /subsystem:console /nodefaultlib /timestamp:0 /machine:x64 \
    "/out:$out/dstorage-query.exe" guest.obj kernel32.lib xcrdapi.lib
link /entry:reuse_entry /subsystem:console /nodefaultlib /timestamp:0 /machine:x64 \
    "/out:$out/dstorage-reuse.exe" guest.obj kernel32.lib xcrdapi.lib
