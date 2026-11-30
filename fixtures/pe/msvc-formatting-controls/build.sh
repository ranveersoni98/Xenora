#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# Usage: fixtures/pe/msvc-formatting-controls/build.sh OUTPUT_DIRECTORY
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
        -fno-stack-protector -fno-vectorize -fno-slp-vectorize "$@"
}

scratch=$(mktemp -d "${TMPDIR:-/tmp}/xenora-formatting-controls.XXXXXX")
trap 'rm -rf "$scratch"' EXIT
cd "$scratch"

cat > msvcp.def <<'DEF'
LIBRARY msvcp140.dll
EXPORTS
    ??0?$basic_ostream@DU?$char_traits@D@std@@@std@@QEAA@PEAV?$basic_streambuf@DU?$char_traits@D@std@@@1@_N@Z
    ??1?$basic_ostream@DU?$char_traits@D@std@@@std@@UEAA@XZ
    ??_8?$basic_ostream@DU?$char_traits@D@std@@@std@@7B@ DATA
    ?flags@ios_base@std@@QEAAHH@Z
    ?setf@ios_base@std@@QEAAHH@Z
    ?setf@ios_base@std@@QEAAHHH@Z
    ?unsetf@ios_base@std@@QEAAXH@Z
    ?precision@ios_base@std@@QEAA_J_J@Z
    ?width@ios_base@std@@QEAA_J_J@Z
    ?fill@?$basic_ios@DU?$char_traits@D@std@@@std@@QEAADD@Z
    ?write@?$basic_ostream@DU?$char_traits@D@std@@@std@@QEAAAEAV12@PEBD_J@Z
DEF
cat > kernel32.def <<'DEF'
LIBRARY kernel32.dll
EXPORTS
    ExitProcess
DEF
for module in msvcp kernel32; do
    link /lib "/def:$module.def" /machine:x64 "/out:$module.lib"
done

compile -c "$here/guest.cpp" -o guest.obj
link /entry:entry /subsystem:console /nodefaultlib /timestamp:0 /machine:x64 \
    "/out:$outdir/msvc-formatting-controls.exe" guest.obj msvcp.lib kernel32.lib
compile -DXENORA_NOWRITE -c "$here/guest.cpp" -o nowrite.obj
link /entry:entry /subsystem:console /nodefaultlib /timestamp:0 /machine:x64 \
    "/out:$outdir/msvc-formatting-controls-nowrite.exe" nowrite.obj msvcp.lib kernel32.lib
compile -DXENORA_INVALID -c "$here/guest.cpp" -o invalid.obj
link /entry:entry /subsystem:console /nodefaultlib /timestamp:0 /machine:x64 \
    "/out:$outdir/msvc-formatting-controls-invalid.exe" invalid.obj msvcp.lib kernel32.lib

# The buffer callouts are guest code in the same image: the guest declares
# them extern "C" and the linker resolves them from the definitions below.
