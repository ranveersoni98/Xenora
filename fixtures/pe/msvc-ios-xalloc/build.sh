#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# Usage: fixtures/pe/msvc-ios-xalloc/build.sh OUTPUT_DIRECTORY
# Original guests for the bounded Microsoft x64 ios_base xalloc and sparse
# iword/pword storage. CLANG and LLD_LINK may select other native ARM64 tools.
set -eu

here=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
outdir=${1:?usage: build.sh OUTPUT_DIRECTORY}
mkdir -p "$outdir"
outdir=$(cd -- "$outdir" && pwd)
clang=${CLANG:-$(xcrun --find clang)}
linker=${LLD_LINK:-/opt/homebrew/opt/lld/bin/lld-link}
if [ -z "${LLD_LINK:-}" ] && [ ! -x "$linker" ]; then
    linker="$(rustc --print sysroot)/lib/rustlib/aarch64-apple-darwin/bin/rust-lld"
fi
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
        -fno-stack-protector -fno-vectorize -fno-slp-vectorize -I "$here" "$@"
}

scratch=$(mktemp -d "${TMPDIR:-/tmp}/xenora-ios-xalloc.XXXXXX")
trap 'rm -rf "$scratch"' EXIT
cd "$scratch"

# Every runtime export a compiled caller may reach. The small documented
# bodies of xalloc, iword and pword let the compiler choose per optimization
# level: at -O0 the member functions are imported; at -O1 they are inlined
# and the guest instead imports the _Index data cell and the private
# _Findarr entry, which has no body and so is never inlined.
cat > msvcp.def <<'DEF'
LIBRARY msvcp140.dll
EXPORTS
    ??0?$basic_ios@DU?$char_traits@D@std@@@std@@IEAA@XZ
    ??1?$basic_ios@DU?$char_traits@D@std@@@std@@UEAA@XZ
    ?init@?$basic_ios@DU?$char_traits@D@std@@@std@@IEAAXPEAV?$basic_streambuf@DU?$char_traits@D@std@@@2@_N@Z
    ??0ios_base@std@@IEAA@XZ
    ??1ios_base@std@@UEAA@XZ
    ?xalloc@ios_base@std@@SAHXZ
    ?iword@ios_base@std@@QEAAAEAJH@Z
    ?pword@ios_base@std@@QEAAAEAPEAXH@Z
    ?_Findarr@ios_base@std@@AEAAAEAU_Iosarray@12@H@Z
    ?_Index@ios_base@std@@0HA DATA
DEF
cat > kernel32.def <<'DEF'
LIBRARY kernel32.dll
EXPORTS
    ExitProcess
    GetProcessHeap
    HeapSize
DEF
cat > ucrtbase.def <<'DEF'
LIBRARY ucrtbase.dll
EXPORTS
    malloc
    free
DEF
for module in msvcp kernel32 ucrtbase; do
    link /lib "/def:$module.def" /machine:x64 "/out:$module.lib"
done
compile -c "$here/support.cpp" -o support.obj

# The compiled storage guest at two optimization levels, covering both
# import shapes an ordinary compiled caller produces.
for level in O1 O0; do
    compile "-$level" -c "$here/guest.cpp" -o "guest-$level.obj"
    link /entry:entry /subsystem:console /nodefaultlib /timestamp:0 /machine:x64 \
        "/out:$outdir/ios-xalloc-NORMAL-$level.exe" "guest-$level.obj" \
        support.obj msvcp.lib kernel32.lib ucrtbase.lib
done

# Raw-ABI controls for memory faults and explicit refusals.
for mode in UNKNOWN_ARRAY CORRUPT_CYCLE FOREIGN_ACCESS UNKNOWN_CALLBACKS \
            FAULT_ACCESS FAULT_DESTROY; do
    compile "-DXENORA_$mode" -c "$here/controls.cpp" -o "$mode.obj"
    link /entry:entry /subsystem:console /nodefaultlib /timestamp:0 /machine:x64 \
        "/out:$outdir/ios-xalloc-$mode.exe" "$mode.obj" support.obj \
        msvcp.lib kernel32.lib ucrtbase.lib
done
