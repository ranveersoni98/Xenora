#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
#
# Build the Xenora dependency-chain fixture: one dependency DLL, one dependent
# DLL importing its function and evidence variable, and a no-CRT consumer EXE.
# All three are compiled by the native ARM64 LLVM toolchain into x86-64 PE32+
# images. Nothing here is derived from any commercial binary.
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
temp=$(mktemp -d "${TMPDIR:-/tmp}/xenora-depchain.XXXXXX")
trap 'rm -rf "$temp"' EXIT
cd "$temp"

cat > xenora_dep.def <<'DEF'
LIBRARY xenora_dep.dll
EXPORTS
    XenoraDepBase
    XenoraDepInit DATA
    XenoraDepTls DATA
    XenoraDepArm
DEF
cat > xenora_root.def <<'DEF'
LIBRARY xenora_root.dll
EXPORTS
    XenoraRootCompute
    XenoraRootInit DATA
    XenoraRootDepInitSeen DATA
    XenoraRootArm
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
"$clang" $flags -c "$here/dep.c" -o dep.obj
"$clang" $flags -c "$here/root.c" -o root.obj
"$clang" $flags -c "$here/consumer.c" -o consumer.obj

# The dependency first: its import library is how the dependent binds.
link /dll /entry:DllMain /nodefaultlib /dynamicbase /timestamp:0 /machine:x64 \
    "/def:xenora_dep.def" "/implib:dep.lib" "/out:$outdir/xenora_dep.dll" dep.obj
link /dll /entry:DllMain /nodefaultlib /dynamicbase /timestamp:0 /machine:x64 \
    "/def:xenora_root.def" "/implib:root.lib" "/out:$outdir/xenora_root.dll" root.obj dep.lib
link /entry:entry /subsystem:console /nodefaultlib /dynamicbase /timestamp:0 /machine:x64 \
    "/out:$outdir/depchain-consumer.exe" consumer.obj kernel32.lib
link /entry:entry_survive /subsystem:console /nodefaultlib /dynamicbase /timestamp:0 /machine:x64 \
    "/out:$outdir/depchain-survive.exe" consumer.obj kernel32.lib

chmod 644 "$outdir/xenora_dep.dll" "$outdir/xenora_root.dll" "$outdir/depchain-consumer.exe" "$outdir/depchain-survive.exe"
