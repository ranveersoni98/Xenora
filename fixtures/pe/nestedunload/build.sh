#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
#
# Build the nested-unload experiment: inner DLL, outer DLL (loads inner at
# attach, frees it from inside its own detach), and a no-CRT consumer EXE
# verifying the nested unload ordering through armed probes.
set -eu
here=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
outdir=${1:-"$here"}
case "$outdir" in
    /*) ;;
    *) outdir="$PWD/$outdir" ;;
esac
mkdir -p "$outdir"
clang=${CLANG:-/opt/homebrew/opt/llvm/bin/clang}
linker=$(sh "$here/../../../scripts/find-win64-linker.sh")
link() {
    case "${linker##*/}" in
        rust-lld) "$linker" -flavor link "$@" ;;
        *) "$linker" "$@" ;;
    esac
}
temp=$(mktemp -d "${TMPDIR:-/tmp}/xenora-nestedunload.XXXXXX")
trap 'rm -rf "$temp"' EXIT
cd "$temp"

cat > inner.def <<'DEF'
LIBRARY xenora_nested_inner.dll
EXPORTS
    XenoraInnerInit DATA
    XenoraInnerArm
DEF
cat > outer.def <<'DEF'
LIBRARY xenora_nested_outer.dll
EXPORTS
    XenoraOuterLoadOk DATA
    XenoraOuterArm
DEF
cat > kernel32.def <<'DEF'
LIBRARY kernel32.dll
EXPORTS
    LoadLibraryA
    GetProcAddress
    GetModuleHandleA
    FreeLibrary
    ExitProcess
DEF
link /lib /machine:x64 "/def:kernel32.def" "/out:kernel32.lib"

flags="--target=x86_64-pc-windows-msvc -O1 -Wall -Wextra -Werror -ffreestanding -fno-builtin -fno-stack-protector -fno-vectorize -fno-slp-vectorize"
"$clang" $flags -c "$here/inner.c" -o inner.obj
"$clang" $flags -c "$here/outer.c" -o outer.obj
"$clang" $flags -c "$here/consumer.c" -o consumer.obj

link /dll /entry:DllMain /nodefaultlib /dynamicbase /timestamp:0 /machine:x64 \
    "/def:inner.def" "/out:$outdir/xenora_nested_inner.dll" inner.obj
link /dll /entry:DllMain /nodefaultlib /dynamicbase /timestamp:0 /machine:x64 \
    "/def:outer.def" "/out:$outdir/xenora_nested_outer.dll" outer.obj kernel32.lib
link /entry:entry /subsystem:console /nodefaultlib /dynamicbase /timestamp:0 /machine:x64 \
    "/out:$outdir/nestedunload-consumer.exe" consumer.obj kernel32.lib

chmod 644 "$outdir/xenora_nested_inner.dll" "$outdir/xenora_nested_outer.dll" "$outdir/nestedunload-consumer.exe"
