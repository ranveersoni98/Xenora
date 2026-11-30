#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# Usage: fixtures/pe/msvc-basic-istream-ctor/build.sh OUTPUT_DIRECTORY
# Original guests for the bounded Microsoft x64 basic_istream<char> lifecycle.
# CLANG and LLD_LINK may select other native ARM64 tools.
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

scratch=$(mktemp -d "${TMPDIR:-/tmp}/xenora-basic-istream-ctor.XXXXXX")
trap 'rm -rf "$scratch"' EXIT
cd "$scratch"

cat > msvcp.def <<'DEF'
LIBRARY msvcp140.dll
EXPORTS
    ??0?$basic_istream@DU?$char_traits@D@std@@@std@@QEAA@PEAV?$basic_streambuf@DU?$char_traits@D@std@@@1@_N@Z
    ??1?$basic_istream@DU?$char_traits@D@std@@@std@@UEAA@XZ
DEF
cat > kernel32.def <<'DEF'
LIBRARY kernel32.dll
EXPORTS
    ExitProcess
    GetProcessHeap
    HeapSize
DEF
for module in msvcp kernel32; do
    link /lib "/def:$module.def" /machine:x64 "/out:$module.lib"
done

for mode in NORMAL FAULT_CONSTRUCT FAULT_DESTROY UNSUPPORTED_STANDARD UNSUPPORTED_INHERITED UNSUPPORTED_TIDY; do
    compile -DXENORA_$mode -c "$here/guest.cpp" -o "$mode.obj"
    link /entry:entry /subsystem:console /nodefaultlib /timestamp:0 /machine:x64 \
        "/out:$outdir/basic-istream-ctor-$mode.exe" "$mode.obj" msvcp.lib kernel32.lib
done
