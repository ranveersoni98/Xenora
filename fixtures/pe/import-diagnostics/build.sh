#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# Usage: fixtures/pe/import-diagnostics/build.sh OUTPUT_DIRECTORY
# Original PE/DLL guests for structured import diagnostics. CLANG and
# LLD_LINK may select other native ARM64 tools.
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

scratch=$(mktemp -d "${TMPDIR:-/tmp}/xenora-import-diagnostics.XXXXXX")
trap 'rm -rf "$scratch"' EXIT
cd "$scratch"

cat > absent.def <<'DEF'
LIBRARY xenora_absent.dll
EXPORTS
    AbsentName
    AbsentFromLibrary
DEF
cat > trap.def <<'DEF'
LIBRARY xenora_trap.dll
EXPORTS
    TrapMe
DEF
cat > kernel32.def <<'DEF'
LIBRARY kernel32.dll
EXPORTS
    ExitProcess
DEF
cat > library.def <<'DEF'
LIBRARY xenora_diag_library.dll
EXPORTS
    DiagLibraryEntry
DEF
for module in absent trap kernel32 library; do
    link /lib "/def:$module.def" /machine:x64 "/out:$module.lib"
done

for mode in MISSING TRAP; do
    compile -DXENORA_$mode -c "$here/guest.cpp" -o "$mode.obj"
    link /entry:entry /subsystem:console /nodefaultlib /timestamp:0 /machine:x64 \
        "/out:$outdir/import-diag-$mode.exe" "$mode.obj" absent.lib trap.lib kernel32.lib
done

compile -c "$here/library.cpp" -o library.obj
compile -c "$here/entry.cpp" -o entry.obj
link /dll /noentry /nodefaultlib /timestamp:0 /machine:x64 \
    "/out:$outdir/xenora_diag_library.dll" /implib:library_impl.lib \
    library.obj absent.lib kernel32.lib
link /entry:entry /subsystem:console /nodefaultlib /timestamp:0 /machine:x64 \
    "/out:$outdir/import-diag-package.exe" entry.obj library_impl.lib kernel32.lib
