#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# Build the original cabinet.dll FCI/FDI guest-callback witness.
set -eu
here=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
out=${1:-"$here/cabinet-fci-fdi.exe"}
case "$out" in
    /*) ;;
    *) out="$PWD/$out" ;;
esac
clang=${CLANG:-/opt/homebrew/opt/llvm/bin/clang}
linker=$(sh "$here/../../../scripts/find-win64-linker.sh")
for tool in "$clang" "$linker"; do
    case "$(file -bL "$tool")" in
        *arm64*) ;;
        *) echo "Expected a native ARM64 tool: $tool" >&2; exit 1 ;;
    esac
done
link() {
    case "${linker##*/}" in
        rust-lld) "$linker" -flavor link "$@" ;;
        *) "$linker" "$@" ;;
    esac
}
temp=$(mktemp -d "${TMPDIR:-/tmp}/xenora-cabfci.XXXXXX")
trap 'rm -rf "$temp"' EXIT
cd "$temp"
cat > cabinet.def <<'DEF'
LIBRARY cabinet.dll
EXPORTS
    CreateCompressor
    Compress
    CloseCompressor
    CreateDecompressor
    Decompress
    CloseDecompressor
    FDICreate
    FDIIsCabinet
    FDICopy
    FDIDestroy
    FCICreate
    FCIAddFile
    FCIFlushFolder
    FCIFlushCabinet
    FCIDestroy
DEF
cat > kernel32.def <<'DEF'
LIBRARY kernel32.dll
EXPORTS
    ExitProcess
    CreateFileA
    WriteFile
    CloseHandle
    CreateDirectoryA
    GetLastError
DEF
link /lib /def:cabinet.def /machine:x64 /out:cabinet.lib
link /lib /def:kernel32.def /machine:x64 /out:kernel32.lib
"$clang" --target=x86_64-pc-windows-msvc -O1 -Wall -Wextra -Werror \
    -ffreestanding -fno-builtin -fno-stack-protector -fno-vectorize -fno-slp-vectorize \
    -c "$here/witness.c" -o guest.obj
link /entry:entry /subsystem:console /nodefaultlib /timestamp:0 /machine:x64 \
    "/out:$out" guest.obj cabinet.lib kernel32.lib
