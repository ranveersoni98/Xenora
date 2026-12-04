#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# Build the original PE with native clang/LLD. No Windows SDK is needed.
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
native_check_dir=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
native_check=$native_check_dir/../../scripts/check-native-tool.sh
if [ ! -f "$native_check" ]; then
    native_check=$native_check_dir/../../../scripts/check-native-tool.sh
fi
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

scratch=$(mktemp -d "${TMPDIR:-/tmp}/xenora-phoenix-d3d12-dxgi.XXXXXX")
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
    D3D12CreateDevice
    D3D12SerializeVersionedRootSignature
DEF
cat > xgameruntime.def <<'DEF'
LIBRARY xgameruntime.dll
EXPORTS
    XGameRuntimeInitialize
    XGameRuntimeUninitialize
DEF
for module in kernel32 user32 dxgi d3d12; do
    link /lib "/def:$module.def" /machine:x64 "/out:$module.lib"
done
link /lib /def:xgameruntime.def /machine:x64 /out:xgameruntime.lib

arch -arm64 "$clang" --target=x86_64-pc-windows-msvc -O1 -Wall -Wextra -Werror \
    -ffreestanding -fno-builtin -fno-stack-protector -fno-vectorize -fno-slp-vectorize \
    -c "$here/phoenix-d3d12-dxgi-present.c" -o guest.obj
link /entry:entry /subsystem:console /nodefaultlib /timestamp:0 /machine:x64 \
    /out:phoenix-d3d12-dxgi-present.exe guest.obj kernel32.lib user32.lib dxgi.lib d3d12.lib

arch -arm64 "$clang" --target=x86_64-pc-windows-msvc -O1 -Wall -Wextra -Werror \
    -ffreestanding -fno-builtin -fno-stack-protector -fno-vectorize -fno-slp-vectorize \
    -DSYNTHETIC_RUNTIME_LIFECYCLE \
    -c "$here/phoenix-d3d12-dxgi-present.c" -o runtime-guest.obj
link /entry:entry /subsystem:console /nodefaultlib /timestamp:0 /machine:x64 \
    /out:phoenix-runtime-d3d12-dxgi-present.exe runtime-guest.obj \
    kernel32.lib user32.lib dxgi.lib d3d12.lib xgameruntime.lib

if "$check"; then
    cmp phoenix-d3d12-dxgi-present.exe "$here/phoenix-d3d12-dxgi-present.exe"
    cmp phoenix-runtime-d3d12-dxgi-present.exe "$here/phoenix-runtime-d3d12-dxgi-present.exe"
else
    install -m 0644 phoenix-d3d12-dxgi-present.exe "$here/phoenix-d3d12-dxgi-present.exe"
    install -m 0644 phoenix-runtime-d3d12-dxgi-present.exe "$here/phoenix-runtime-d3d12-dxgi-present.exe"
fi
