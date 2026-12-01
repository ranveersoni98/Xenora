#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# Build the circular-import experiment: two modules importing each other,
# linked through def-generated import libraries, plus a consumer.
set -eu
here=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
outdir=${1:-"$here"}
mkdir -p "$outdir"
clang=${CLANG:-/opt/homebrew/opt/llvm/bin/clang}
linker=$(sh "$here/../../../scripts/find-win64-linker.sh")
link() {
    case "${linker##*/}" in
        rust-lld) "$linker" -flavor link "$@" ;;
        *) "$linker" "$@" ;;
    esac
}
temp=$(mktemp -d "${TMPDIR:-/tmp}/xenora-cycle.XXXXXX")
trap 'rm -rf "$temp"' EXIT
cd "$temp"

cat > a.def <<'DEF'
LIBRARY xenora_cycle_a.dll
EXPORTS
    XenoraAValue
    XenoraASeenB DATA
    XenoraAInit DATA
DEF
cat > b.def <<'DEF'
LIBRARY xenora_cycle_b.dll
EXPORTS
    XenoraBValue
    XenoraBSeenA DATA
    XenoraBInit DATA
DEF
cat > kernel32.def <<'DEF'
LIBRARY kernel32.dll
EXPORTS
    LoadLibraryA
    LoadLibraryW
    LoadLibraryExA
    LoadLibraryExW
    GetModuleHandleExA
    GetModuleHandleExW
    GetLastError
    GetProcAddress
    GetModuleHandleA
    FreeLibrary
    ExitProcess
DEF
link /lib /machine:x64 "/def:a.def" "/out:a.lib"
link /lib /machine:x64 "/def:b.def" "/out:b.lib"
link /lib /machine:x64 "/def:kernel32.def" "/out:kernel32.lib"

flags="--target=x86_64-pc-windows-msvc -O1 -Wall -Wextra -Werror -ffreestanding -fno-builtin -fno-stack-protector -fno-vectorize -fno-slp-vectorize"
"$clang" $flags -c "$here/moda.c" -o moda.obj
"$clang" $flags -c "$here/modb.c" -o modb.obj
"$clang" $flags -c "$here/consumer.c" -o consumer.obj
"$clang" $flags -c "$here/static_consumer.c" -o static_consumer.obj

link /dll /entry:DllMain /nodefaultlib /dynamicbase /timestamp:0 /machine:x64 \
    "/def:a.def" "/out:$outdir/xenora_cycle_a.dll" moda.obj b.lib
link /dll /entry:DllMain /nodefaultlib /dynamicbase /timestamp:0 /machine:x64 \
    "/def:b.def" "/out:$outdir/xenora_cycle_b.dll" modb.obj a.lib
link /entry:entry /subsystem:console /nodefaultlib /dynamicbase /timestamp:0 /machine:x64 \
    "/out:$outdir/cycle-consumer.exe" consumer.obj kernel32.lib
link /entry:entry /subsystem:console /nodefaultlib /dynamicbase /timestamp:0 /machine:x64 \
    "/out:$outdir/cycle-static-consumer.exe" static_consumer.obj a.lib b.lib kernel32.lib

chmod 644 "$outdir/xenora_cycle_a.dll" "$outdir/xenora_cycle_b.dll" "$outdir/cycle-consumer.exe" "$outdir/cycle-static-consumer.exe"
