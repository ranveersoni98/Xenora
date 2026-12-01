#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# Usage: fixtures/pe/msvc-wide-ostream-insert/build.sh OUTPUT_DIRECTORY
# Original guest for the bounded Microsoft x64 basic_ostream<wchar_t> formatted
# insertion contract. CLANG and LLD_LINK may select other native ARM64 tools.
set -eu

here=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
outdir=${1:?usage: build.sh OUTPUT_DIRECTORY}
mkdir -p "$outdir"
outdir=$(cd -- "$outdir" && pwd)
clang=${CLANG:-$(xcrun --find clang)}
linker=$(sh "$here/../../../scripts/find-win64-linker.sh")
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

scratch=$(mktemp -d "${TMPDIR:-/tmp}/xenora-wide-ostream-insert.XXXXXX")
trap 'rm -rf "$scratch"' EXIT
cd "$scratch"

cat > msvcp.def <<'DEF'
LIBRARY msvcp140.dll
EXPORTS
    ??6?$basic_ostream@_WU?$char_traits@_W@std@@@std@@QEAAAEAV01@H@Z
    ??6?$basic_ostream@_WU?$char_traits@_W@std@@@std@@QEAAAEAV01@I@Z
    ??6?$basic_ostream@_WU?$char_traits@_W@std@@@std@@QEAAAEAV01@_N@Z
    ??6?$basic_ostream@_WU?$char_traits@_W@std@@@std@@QEAAAEAV01@N@Z
    ??6?$basic_ostream@_WU?$char_traits@_W@std@@@std@@QEAAAEAV01@PEBX@Z
DEF
cat > kernel32.def <<'DEF'
LIBRARY kernel32.dll
EXPORTS
    ExitProcess
DEF
for module in msvcp kernel32; do
    link /lib "/def:$module.def" /machine:x64 "/out:$module.lib"
done

"$clang" --target=x86_64-pc-windows-msvc -O1 -Wall -Wextra -Werror \
    -std=c++17 -ffreestanding -fno-exceptions -fno-rtti -fno-builtin \
    -fno-stack-protector -fno-vectorize -fno-slp-vectorize \
    -c "$here/guest.cpp" -o guest.obj
link /entry:entry /subsystem:console /nodefaultlib /timestamp:0 /machine:x64 \
    "/out:$outdir/wide-ostream-insert.exe" guest.obj msvcp.lib kernel32.lib
