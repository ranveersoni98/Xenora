#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# Cross-build the original guest from public Win64 ABI declarations.
set -eu

here=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
scripts=$here/../../../scripts
out=${1:?usage: build.sh OUTPUT_DIRECTORY}
mkdir -p "$out"
out=$(CDPATH= cd -- "$out" && pwd)
clang=${CLANG:-/opt/homebrew/opt/llvm/bin/clang}
if [ -z "${CLANG:-}" ] && [ ! -x "$clang" ]; then
    clang=$(command -v clang)
fi
linker=$(sh "$scripts/find-win64-linker.sh")
for tool in "$clang" "$linker"; do
    sh "$scripts/check-native-tool.sh" "$tool"
done
link() {
    case "${linker##*/}" in
        rust-lld) arch -arm64 "$linker" -flavor link "$@" ;;
        *) arch -arm64 "$linker" "$@" ;;
    esac
}

scratch=$(mktemp -d "${TMPDIR:-/tmp}/xenora-stack-guard-growth.XXXXXX")
trap 'rm -rf "$scratch"' EXIT
cd "$scratch"
cat > kernel32.def <<'DEF'
LIBRARY kernel32.dll
EXPORTS
    CloseHandle
    CreateThread
    ExitProcess
    GetExitCodeThread
    VirtualQuery
    WaitForSingleObject
DEF
link /lib /def:kernel32.def /machine:x64 /out:kernel32.lib
for optimization in O1 O2; do
    arch -arm64 "$clang" --target=x86_64-pc-windows-msvc "-$optimization" \
        -std=c++17 -Wall -Wextra -Werror -ffreestanding -fno-builtin \
        -fno-exceptions -fno-rtti -fno-stack-protector -fno-vectorize -fno-slp-vectorize \
        -c "$here/guest.cpp" -o guest.obj
    link /entry:entry /subsystem:console /nodefaultlib /timestamp:0 /machine:x64 \
        /stack:262144,4096 "/out:$out/stack-guard-growth-$optimization.exe" guest.obj kernel32.lib
done
