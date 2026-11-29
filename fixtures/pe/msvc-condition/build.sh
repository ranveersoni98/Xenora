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

scratch=$(mktemp -d "${TMPDIR:-/tmp}/xenora-condition.XXXXXX")
trap 'rm -rf "$scratch"' EXIT
cd "$scratch"

printf 'LIBRARY msvcp140.dll\nEXPORTS\n _Mtx_init\n _Mtx_lock\n _Mtx_unlock\n _Mtx_destroy\n _Cnd_init\n _Cnd_init_in_situ\n _Cnd_destroy\n _Cnd_destroy_in_situ\n _Cnd_wait\n _Cnd_timedwait\n _Cnd_signal\n _Cnd_broadcast\n' > msvcp.def
printf 'LIBRARY kernel32.dll\nEXPORTS\n ExitProcess\n CreateThread\n WaitForSingleObject\n Sleep\n CloseHandle\n WakeAllConditionVariable\n WakeConditionVariable\n' > kernel.def
for lib in msvcp kernel; do
    link /lib /def:"$lib.def" /machine:x64 /out:"$lib.lib"
done

for mode in normal negative; do
    define=
    [ "$mode" = normal ] || define="-DXENORA_NEGATIVE"
    "$clang" --target=x86_64-pc-windows-msvc -x c++ -std=c++20 -O1 -Wall -Wextra -Werror -ffreestanding -fno-builtin -fno-exceptions -fno-rtti -fno-stack-protector $define -c "$here/guest.cpp" -o "guest-$mode.obj"
    suffix=
    [ "$mode" = normal ] || suffix="-$mode"
    link /entry:entry /subsystem:console /nodefaultlib /timestamp:0 /machine:x64 /out:"$out/msvc-condition$suffix.exe" "guest-$mode.obj" msvcp.lib kernel.lib
done
