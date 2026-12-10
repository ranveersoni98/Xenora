#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# Build the original cabinet.dll Compression API and Cabinet reader witness.
set -eu
here=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
out=${1:-"$here/cabinet-compress.exe"}
case "$out" in
    /*) ;;
    *) out="$PWD/$out" ;;
esac
python3 "$here/generate.py"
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
temp=$(mktemp -d "${TMPDIR:-/tmp}/xenora-cabwit.XXXXXX")
trap 'rm -rf "$temp"' EXIT
cd "$temp"
cat > cabinet.def <<'DEF'
LIBRARY cabinet.dll
EXPORTS
    CreateCompressor
    SetCompressorInformation
    QueryCompressorInformation
    Compress
    ResetCompressor
    CloseCompressor
    CreateDecompressor
    SetDecompressorInformation
    QueryDecompressorInformation
    Decompress
    ResetDecompressor
    CloseDecompressor
    FDICreate
    FDIIsCabinet
    FDICopy
    FDIDestroy
DEF
cat > kernel32.def <<'DEF'
LIBRARY kernel32.dll
EXPORTS
    CreateFileA
    WriteFile
    ReadFile
    CloseHandle
    CreateDirectoryA
    GetLastError
    ExitProcess
DEF
link /lib /def:cabinet.def /machine:x64 /out:cabinet.lib
link /lib /def:kernel32.def /machine:x64 /out:kernel32.lib
"$clang" --target=x86_64-pc-windows-msvc -O1 -Wall -Wextra -Werror \
    -ffreestanding -fno-builtin -fno-stack-protector -fno-vectorize -fno-slp-vectorize \
    -I"$here" -c "$here/witness.c" -o guest.obj
link /entry:entry /subsystem:console /nodefaultlib /timestamp:0 /machine:x64 \
    "/out:$out" guest.obj cabinet.lib kernel32.lib
