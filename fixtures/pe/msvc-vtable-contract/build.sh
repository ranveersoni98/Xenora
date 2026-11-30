#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# Usage: fixtures/pe/msvc-vtable-contract/build.sh OUTPUT_DIRECTORY
# Original guests for the basic_ios family virtual-table data-import and
# virtual-dispatch contracts. CLANG and LLD_LINK may select other native tools.
set -eu

here=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
outdir=${1:?usage: build.sh OUTPUT_DIRECTORY}
mkdir -p "$outdir"
outdir=$(cd -- "$outdir" && pwd)
clang=${CLANG:-$(xcrun --find clang)}
linker=$(sh "$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)/../../../scripts/find-win64-linker.sh")
test "$(uname -m)" = arm64
for tool in "$clang" "$linker"; do
    file -L "$tool"
    lipo -archs "$tool"
    lipo "$tool" -verify_arch arm64
    otool -L "$tool"
done

link() {
    case "${linker##*/}" in
        rust-lld) "$linker" -flavor link "$@" ;;
        *) "$linker" "$@" ;;
    esac
}

compile() {
    "$clang" --target=x86_64-pc-windows-msvc -O1 -Wall -Wextra -Werror \
        -std=c++17 -ffreestanding -fno-exceptions -fno-rtti -fno-builtin \
        -fno-stack-protector -fno-vectorize -fno-slp-vectorize "$@"
}

scratch=$(mktemp -d "${TMPDIR:-/tmp}/xenora-vtable-contract.XXXXXX")
trap 'rm -rf "$scratch"' EXIT
cd "$scratch"

cat > msvcp.def <<'DEF'
LIBRARY msvcp140.dll
EXPORTS
    ??_7?$basic_ios@DU?$char_traits@D@std@@@std@@6B@
    ??_7?$basic_ios@_WU?$char_traits@_W@std@@@std@@6B@
    ??_7ios_base@std@@6B@
    ??0?$basic_ios@DU?$char_traits@D@std@@@std@@IEAA@XZ
    ??0?$basic_ios@_WU?$char_traits@_W@std@@@std@@IEAA@XZ
    ??0ios_base@std@@IEAA@XZ
    ?init@?$basic_ios@DU?$char_traits@D@std@@@std@@IEAAXPEAV?$basic_streambuf@DU?$char_traits@D@std@@@2@_N@Z
DEF
cat > kernel32.def <<'DEF'
LIBRARY kernel32.dll
EXPORTS
    ExitProcess
    GetProcessHeap
    HeapAlloc
    HeapSize
DEF
for module in msvcp kernel32; do
    link /lib "/def:$module.def" /machine:x64 "/out:$module.lib"
done

for mode in NORMAL RTTI READONLY UNSUPPORTED_FLAGS; do
    compile -DXENORA_$mode -c "$here/guest.cpp" -o "$mode.obj"
    link /entry:entry /subsystem:console /nodefaultlib /timestamp:0 /machine:x64 \
        "/out:$outdir/vtable-contract-$mode.exe" "$mode.obj" msvcp.lib kernel32.lib
done
