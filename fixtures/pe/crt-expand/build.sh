#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# Build the original Xenora `_expand` fixture: a consumer EXE importing the
# canonical CRT heap exports and a provider DLL importing `_expand` through
# the CRT heap API set, both compiled by the native ARM64 LLVM toolchain
# into x86-64 PE32+ images.
set -eu
here=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
outdir=${1:-"$here"}
case "$outdir" in
    /*) ;;
    *) outdir="$PWD/$outdir" ;;
esac
mkdir -p "$outdir"
clang=${CLANG:-/opt/homebrew/opt/llvm/bin/clang}
if [ -z "${CLANG:-}" ] && [ ! -x "$clang" ]; then
    clang=$(xcrun --find clang)
fi
linker=${LLD_LINK:-/opt/homebrew/opt/lld/bin/lld-link}
if [ ! -x "$linker" ]; then
    linker="$(rustc --print sysroot)/lib/rustlib/aarch64-apple-darwin/bin/rust-lld"
fi
for tool in "$clang" "$linker"; do
    lipo "$tool" -verify_arch arm64 >/dev/null
done
link() {
    case "${linker##*/}" in
        rust-lld) "$linker" -flavor link "$@" ;;
        *) "$linker" "$@" ;;
    esac
}
temp=$(mktemp -d "${TMPDIR:-/tmp}/xenora-crt-expand.XXXXXX")
trap 'rm -rf "$temp"' EXIT
cd "$temp"

cat > ucrtbase.def <<'DEF'
LIBRARY ucrtbase.dll
EXPORTS
    malloc
    free
    _expand
    _errno
    _set_invalid_parameter_handler
DEF
cat > apiheap.def <<'DEF'
LIBRARY api-ms-win-crt-heap-l1-1-0.dll
EXPORTS
    _expand
DEF
cat > kernel32.def <<'DEF'
LIBRARY kernel32.dll
EXPORTS
    ExitProcess
DEF
cat > xenora_expand.def <<'DEF'
LIBRARY xenora_expand.dll
EXPORTS
    XenoraExpandInDll
DEF
for module in ucrtbase apiheap kernel32 xenora_expand; do
    link /lib "/def:$module.def" /machine:x64 "/out:$module.lib"
done

flags="--target=x86_64-pc-windows-msvc -O1 -Wall -Wextra -Werror -ffreestanding -fno-builtin -fno-stack-protector -fno-vectorize -fno-slp-vectorize"
"$clang" $flags -c "$here/provider.c" -o provider.obj
link /dll /entry:DllMain /nodefaultlib /dynamicbase /timestamp:0 /machine:x64 \
    "/out:$outdir/xenora_expand.dll" provider.obj apiheap.lib

for mode in normal fault-null; do
    define=
    [ "$mode" = normal ] || define=-DXENORA_EXPAND_NULL
    "$clang" $flags $define -c "$here/consumer.c" -o consumer.obj
    link /entry:entry /subsystem:console /nodefaultlib /dynamicbase /timestamp:0 /machine:x64 \
        "/out:consumer.exe" consumer.obj ucrtbase.lib xenora_expand.lib kernel32.lib
    destination="$outdir/crt-expand.exe"
    [ "$mode" = normal ] || destination="$outdir/crt-expand-fault-null.exe"
    if [ "${XENORA_CHECK:-}" = 1 ]; then cmp consumer.exe "$destination"; else install -m 0644 consumer.exe "$destination"; fi
done
chmod 644 "$outdir/xenora_expand.dll"
