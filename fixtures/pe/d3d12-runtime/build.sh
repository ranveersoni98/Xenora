#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
set -eu
case $# in
    0) check=false ;;
    1) [ "$1" = --check ] || exit 2; check=true ;;
    *) exit 2 ;;
esac
here=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
root=$(CDPATH= cd -- "$here/../../.." && pwd)
if "$check"; then python3 "$here/generate.py" --check; else python3 "$here/generate.py"; fi
clang=${CLANG:-/opt/homebrew/opt/llvm/bin/clang}
if [ -z "${CLANG:-}" ] && [ ! -x "$clang" ]; then clang=$(command -v clang); fi
linker=$(sh "$root/scripts/find-win64-linker.sh")
for tool in "$clang" "$linker"; do sh "$root/scripts/check-native-tool.sh" "$tool"; done
link() {
    case "${linker##*/}" in
        rust-lld) arch -arm64 "$linker" -flavor link "$@" ;;
        *) arch -arm64 "$linker" "$@" ;;
    esac
}
scratch=$(mktemp -d "${TMPDIR:-/tmp}/xenora-d3d12.XXXXXX")
trap 'rm -rf "$scratch"' EXIT
cd "$scratch"
cat > kernel32.def <<'DEF'
LIBRARY kernel32.dll
EXPORTS
    ExitProcess
    CreateEventW
    WaitForSingleObject
    CloseHandle
DEF
cat > d3d12.def <<'DEF'
LIBRARY d3d12.dll
EXPORTS
    D3D12CreateDevice
    D3D12GetDebugInterface
DEF
cat > user32.def <<'DEF'
LIBRARY user32.dll
EXPORTS
    RegisterClassExW
    CreateWindowExW
    DefWindowProcW
DEF
cat > dxgi.def <<'DEF'
LIBRARY dxgi.dll
EXPORTS
    CreateDXGIFactory2
DEF
for module in kernel32 d3d12 user32 dxgi; do
    link /lib "/def:$module.def" /machine:x64 "/out:$module.lib"
done
cp "$here/shaders.h" .
arch -arm64 "$clang" --target=x86_64-pc-windows-msvc -O1 -Wall -Wextra -Werror \
    -ffreestanding -fno-builtin -fno-stack-protector -fno-vectorize -fno-slp-vectorize -mno-stack-arg-probe \
    -I. -c "$here/witness.c" -o witness.obj
link /entry:entry /subsystem:console /nodefaultlib /timestamp:0 /machine:x64 \
    /out:witness.exe witness.obj kernel32.lib d3d12.lib user32.lib dxgi.lib
if "$check"; then cmp witness.exe "$here/witness.exe"; else install -m 0644 witness.exe "$here/witness.exe"; fi
