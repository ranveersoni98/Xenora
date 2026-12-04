#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# Build the independently authored 120-frame First Light PE with native clang/LLD.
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

scratch=$(mktemp -d "${TMPDIR:-/tmp}/xenora-phoenix-first-light-120.XXXXXX")
trap 'rm -rf "$scratch"' EXIT
cd "$scratch"

cat > kernel32.def <<'DEF'
LIBRARY kernel32.dll
EXPORTS
    CreateEventExW
    WaitForSingleObject
    CloseHandle
    ExitProcess
DEF
cat > user32.def <<'DEF'
LIBRARY user32.dll
EXPORTS
    RegisterClassExA
    CreateWindowExA
    ShowWindow
    DestroyWindow
    UnregisterClassA
    DefWindowProcA
DEF
cat > dxgi.def <<'DEF'
LIBRARY dxgi.dll
EXPORTS
    CreateDXGIFactory2
DEF
cat > d3d12.def <<'DEF'
LIBRARY d3d12.dll
EXPORTS
    D3D12GetDebugInterface
    D3D12CreateDevice
    D3D12SerializeVersionedRootSignature
DEF
for module in kernel32 user32 dxgi d3d12; do
    link /lib "/def:$module.def" /machine:x64 "/out:$module.lib"
done

arch -arm64 "$clang" --target=x86_64-pc-windows-msvc -O1 -Wall -Wextra -Werror \
    -ffreestanding -fno-builtin -fno-stack-protector -fno-vectorize -fno-slp-vectorize \
    -c "$here/phoenix-first-light-120.c" -o guest.obj
link /entry:entry /subsystem:console /nodefaultlib /timestamp:0 /machine:x64 \
    /out:phoenix-first-light-120.exe guest.obj kernel32.lib user32.lib dxgi.lib d3d12.lib

if "$check"; then
    cmp phoenix-first-light-120.exe "$here/phoenix-first-light-120.exe"
else
    install -m 0644 phoenix-first-light-120.exe "$here/phoenix-first-light-120.exe"
fi
