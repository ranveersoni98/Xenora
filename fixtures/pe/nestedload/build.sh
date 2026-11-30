#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
#
# Build the Xenora nested-load fixture: one inner DLL, one outer DLL whose
# DllMain loads it, and a no-CRT consumer EXE. All three are compiled by the
# native ARM64 LLVM toolchain into x86-64 PE32+ images. Nothing here is
# derived from any commercial binary.
set -eu
here=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
outdir=${1:-"$here"}
case "$outdir" in
    /*) ;;
    *) outdir="$PWD/$outdir" ;;
esac
mkdir -p "$outdir"
clang=${CLANG:-/opt/homebrew/opt/llvm/bin/clang}
linker=$(sh "$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)/../../../scripts/find-win64-linker.sh")
for tool in "$clang" "$linker"; do
    case "$(file -bL "$tool")" in
        *arm64*) ;;
        *) echo "Expected a native ARM64 tool: $tool" >&2; exit 1 ;;
    esac
    if ! lipo "$tool" -verify_arch arm64; then
        echo "Expected a native ARM64 tool: $tool" >&2; exit 1
    fi
done
link() {
    case "${linker##*/}" in
        rust-lld) "$linker" -flavor link "$@" ;;
        *) "$linker" "$@" ;;
    esac
}
temp=$(mktemp -d "${TMPDIR:-/tmp}/xenora-nestedload.XXXXXX")
trap 'rm -rf "$temp"' EXIT
cd "$temp"

cat > inner.def <<'DEF'
LIBRARY xenora_nested_inner.dll
EXPORTS
    XenoraInnerValue
    XenoraInnerInit DATA
DEF
cat > outer.def <<'DEF'
LIBRARY xenora_nested_outer.dll
EXPORTS
    XenoraOuterLoadOk DATA
    XenoraOuterGpaOk DATA
    XenoraOuterInnerInitSeen DATA
DEF
cat > kernel32.def <<'DEF'
LIBRARY kernel32.dll
EXPORTS
    LoadLibraryA
    GetProcAddress
    ExitProcess
DEF
link /lib /machine:x64 "/def:kernel32.def" "/out:kernel32.lib"

flags="--target=x86_64-pc-windows-msvc -O1 -Wall -Wextra -Werror -ffreestanding -fno-builtin -fno-stack-protector -fno-vectorize -fno-slp-vectorize"
"$clang" $flags -c "$here/inner.c" -o inner.obj
"$clang" $flags -c "$here/outer.c" -o outer.obj
"$clang" $flags -c "$here/consumer.c" -o consumer.obj

link /dll /entry:DllMain /nodefaultlib /dynamicbase /timestamp:0 /machine:x64 \
    "/def:inner.def" "/implib:inner.lib" "/out:$outdir/xenora_nested_inner.dll" inner.obj
link /dll /entry:DllMain /nodefaultlib /dynamicbase /timestamp:0 /machine:x64 \
    "/def:outer.def" "/implib:outer.lib" "/out:$outdir/xenora_nested_outer.dll" outer.obj kernel32.lib
link /entry:entry /subsystem:console /nodefaultlib /dynamicbase /timestamp:0 /machine:x64 \
    "/out:$outdir/nestedload-consumer.exe" consumer.obj kernel32.lib

chmod 644 "$outdir/xenora_nested_inner.dll" "$outdir/xenora_nested_outer.dll" "$outdir/nestedload-consumer.exe"
