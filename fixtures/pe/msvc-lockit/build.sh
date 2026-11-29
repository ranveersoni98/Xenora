#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
set -eu
here=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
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
# $flavor is empty or two words on purpose.
# shellcheck disable=SC2086
link() { "$linker" $flavor "$@"; }
scratch=$(mktemp -d "${TMPDIR:-/tmp}/xenora-lockit.XXXXXX")
trap 'rm -rf "$scratch"' EXIT
cd "$scratch"
printf 'LIBRARY msvcp140.dll\nEXPORTS\n ??0_Lockit@std@@QEAA@XZ\n ??0_Lockit@std@@QEAA@H@Z\n ??1_Lockit@std@@QEAA@XZ\n ?_Lockit_ctor@_Lockit@std@@SAXH@Z\n ?_Lockit_dtor@_Lockit@std@@SAXH@Z\n _Mtxinit\n _Mtxdst\n _Mtxlock\n _Mtxunlock\n _lock_locales\n _unlock_locales\n' > msvcp.def
printf 'LIBRARY kernel32.dll\nEXPORTS\n ExitProcess\n CreateThread\n WaitForSingleObject\n Sleep\n CloseHandle\n' > kernel.def
for lib in msvcp kernel; do
    link /lib /def:"$lib.def" /machine:x64 /out:"$lib.lib"
done
for mode in normal unowned negative; do
    define=
    [ "$mode" = normal ] || define="-DXENORA_$(printf '%s' "$mode" | tr '[:lower:]' '[:upper:]')"
    "$clang" --target=x86_64-pc-windows-msvc -x c++ -std=c++20 -O1 -Wall -Wextra -Werror -ffreestanding -fno-builtin -fno-exceptions -fno-rtti -fno-stack-protector $define -c "$here/guest.cpp" -o guest.obj
    link /entry:entry /subsystem:console /nodefaultlib /timestamp:0 /machine:x64 /out:guest.exe guest.obj msvcp.lib kernel.lib
    destination="$here/msvc-lockit.exe"
    [ "$mode" = normal ] || destination="$here/msvc-lockit-$mode.exe"
    if [ "${1:-}" = --check ]; then cmp guest.exe "$destination"; else install -m 0644 guest.exe "$destination"; fi
done
