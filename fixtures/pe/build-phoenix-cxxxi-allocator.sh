#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
set -eu
case "${1:-}" in ''|--check) ;; *) echo 'usage: build-phoenix-cxxxi-allocator.sh [--check]' >&2; exit 2;; esac
here=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
clang=${CLANG:-/opt/homebrew/opt/llvm/bin/clang}
linker=$(sh "$here/../../scripts/find-win64-linker.sh")
sh "$here/../../scripts/check-native-tool.sh" "$clang"
sh "$here/../../scripts/check-native-tool.sh" "$linker"
scratch=$(mktemp -d "${TMPDIR:-/tmp}/xenora-cxxxi.XXXXXX")
trap 'rm -rf "$scratch"' EXIT
cd "$scratch"
cat > d3d12.def <<'DEF'
LIBRARY d3d12.dll
EXPORTS
    D3D12CreateDevice
DEF
cat > kernel32.def <<'DEF'
LIBRARY kernel32.dll
EXPORTS
    ExitProcess
DEF
link() {
    case "${linker##*/}" in
        rust-lld) arch -arm64 "$linker" -flavor link "$@" ;;
        *) arch -arm64 "$linker" "$@" ;;
    esac
}
link /lib /def:d3d12.def /machine:x64 /out:d3d12.lib
link /lib /def:kernel32.def /machine:x64 /out:kernel32.lib
arch -arm64 "$clang" --target=x86_64-pc-windows-msvc -O1 -Wall -Wextra -Werror \
    -ffreestanding -fno-builtin -fno-stack-protector \
    -c "$here/phoenix-cxxxi-allocator.c" -o guest.obj
link /entry:entry /subsystem:console /nodefaultlib /timestamp:0 /machine:x64 \
    /out:phoenix-cxxxi-allocator.exe guest.obj d3d12.lib kernel32.lib
if [ "${1:-}" = --check ]; then
    cmp phoenix-cxxxi-allocator.exe "$here/phoenix-cxxxi-allocator.exe"
else
    install -m 0644 phoenix-cxxxi-allocator.exe "$here/phoenix-cxxxi-allocator.exe"
fi
