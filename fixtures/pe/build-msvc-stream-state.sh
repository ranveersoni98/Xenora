#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
set -eu
here=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
clang=${CLANG:-/opt/homebrew/opt/llvm/bin/clang}
linker=${LLD_LINK:-/opt/homebrew/opt/lld/bin/lld-link}
if [ -z "${LLD_LINK:-}" ] && [ ! -x "$linker" ]; then
    linker="$(rustc --print sysroot)/lib/rustlib/aarch64-apple-darwin/bin/rust-lld"
fi
test "$(uname -m)" = arm64
for tool in "$clang" "$linker"; do
    lipo "$tool" -verify_arch arm64
done
linkit() {
    case "${linker##*/}" in
        rust-lld) arch -arm64 "$linker" -flavor link "$@" ;;
        *) arch -arm64 "$linker" "$@" ;;
    esac
}
scratch=$(mktemp -d "${TMPDIR:-/tmp}/xenora-stream-state.XXXXXX")
trap 'rm -rf "$scratch"' EXIT
cd "$scratch"
printf 'LIBRARY msvcp140.dll\nEXPORTS\n ?clear@ios_base@std@@QEAAXH@Z\n ?clear@ios_base@std@@QEAAXH_N@Z\n ?setstate@ios_base@std@@QEAAXH@Z\n ?setstate@ios_base@std@@QEAAXH_N@Z\n ?exceptions@ios_base@std@@QEBAHXZ\n ?exceptions@ios_base@std@@QEAAXH@Z\n ?clear@?$basic_ios@DU?$char_traits@D@std@@@std@@QEAAXH_N@Z\n ?setstate@?$basic_ios@DU?$char_traits@D@std@@@std@@QEAAXH_N@Z\n' > msvcp.def
printf 'LIBRARY kernel32.dll\nEXPORTS\n ExitProcess\n' > kernel.def
for lib in msvcp kernel; do
    linkit /lib /def:"$lib.def" /machine:x64 /out:"$lib.lib"
done
for mode in normal fault-setter fault-clear fault-reraise fault-receiver; do
    define=
    case "$mode" in
        fault-setter) define=-DXENORA_FAULT_SETTER ;;
        fault-clear) define=-DXENORA_FAULT_CLEAR ;;
        fault-reraise) define=-DXENORA_FAULT_RERAISE ;;
        fault-receiver) define=-DXENORA_FAULT_RECEIVER ;;
    esac
    arch -arm64 "$clang" --target=x86_64-pc-windows-msvc -x c++ -std=c++20 -O1 -Wall -Wextra -Werror -ffreestanding -fno-builtin -fno-exceptions -fno-rtti -fno-stack-protector -fno-vectorize -fno-slp-vectorize $define -c "$here/msvc-stream-state.cpp" -o guest.obj
    linkit /entry:entry /subsystem:console /nodefaultlib /timestamp:0 /machine:x64 /out:guest.exe guest.obj msvcp.lib kernel.lib
    destination="$here/msvc-stream-state.exe"
    [ "$mode" = normal ] || destination="$here/msvc-stream-state-$mode.exe"
    if [ "${1:-}" = --check ]; then cmp guest.exe "$destination"; else install -m 0644 guest.exe "$destination"; fi
done
