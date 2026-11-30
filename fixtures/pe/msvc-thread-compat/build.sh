#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
set -eu

here=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
out=${1:?usage: build.sh OUTPUT_DIRECTORY}
mkdir -p "$out"
out=$(CDPATH= cd -- "$out" && pwd)

clang=${CLANG:-/opt/homebrew/opt/llvm/bin/clang}
linker=${LLD_LINK:-}
if [ -z "$linker" ]; then
    linker=/opt/homebrew/opt/lld/bin/lld-link
    if [ ! -x "$linker" ]; then
        host=$(rustc -vV | sed -n 's/^host: //p')
        linker="$(rustc --print sysroot)/lib/rustlib/$host/bin/rust-lld"
    fi
fi
for tool in "$clang" "$linker"; do
    [ -x "$tool" ] && lipo "$tool" -verify_arch arm64 >/dev/null 2>&1 || { echo "Native ARM64 tool required: $tool" >&2; exit 1; }
done
flavor=
if [ "$(basename "$linker")" = rust-lld ]; then
    flavor="-flavor link"
fi
link() { "$linker" $flavor "$@"; }

scratch=$(mktemp -d "${TMPDIR:-/tmp}/xenora-thread-compat.XXXXXX")
trap 'rm -rf "$scratch"' EXIT
cd "$scratch"

printf 'LIBRARY msvcp140.dll\nEXPORTS\n _Thrd_abort\n _Thrd_hardware_concurrency\n' > msvcp.def
printf 'LIBRARY kernel32.dll\nEXPORTS\n ExitProcess\n CreateThread\n WaitForSingleObject\n GetSystemInfo\n GetNativeSystemInfo\n' > kernel.def
printf 'LIBRARY ucrtbase.dll\nEXPORTS\n _write\n atexit\n exit\n' > ucrt.def
for lib in msvcp kernel ucrt; do
    link /lib /def:"$lib.def" /machine:x64 /out:"$lib.lib"
done

for mode in 0 1 2 3; do
    case "$mode" in
        0) name=msvc-thread-compat ;;
        1) name=msvc-thread-abort-main ;;
        2) name=msvc-thread-abort-worker ;;
        3) name=msvc-thread-normal-exit ;;
    esac
    "$clang" --target=x86_64-pc-windows-msvc -x c++ -std=c++20 -O1 -Wall -Wextra -Werror -ffreestanding -fno-builtin -fno-exceptions -fno-rtti -fno-stack-protector -DMODE="$mode" -c "$here/guest.cpp" -o "guest-$mode.obj"
    link /entry:entry /subsystem:console /nodefaultlib /timestamp:0 /machine:x64 /out:"$out/$name.exe" "guest-$mode.obj" msvcp.lib kernel.lib ucrt.lib
done
