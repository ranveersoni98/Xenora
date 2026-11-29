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
# rust-lld needs -flavor link; a real lld-link does not.
flavor=
if [ "$(basename "$linker")" = rust-lld ]; then
    flavor="-flavor link"
fi
# $flavor is empty or two words on purpose.
# shellcheck disable=SC2086
link() { "$linker" $flavor "$@"; }
scratch=$(mktemp -d "${TMPDIR:-/tmp}/xenora-locale-lifetime.XXXXXX")
trap 'rm -rf "$scratch"' EXIT
cd "$scratch"
printf 'LIBRARY msvcp140.dll\nEXPORTS\n ?_Init@locale@std@@SAPEAV_Locimp@12@_N@Z\n ?_Getgloballocale@locale@std@@SAPEAV_Locimp@12@XZ\n ?_Setgloballocale@locale@std@@CAXPEAX@Z\n ?classic@locale@std@@SAAEBV12@XZ\n ?_New_Locimp@_Locimp@locale@std@@SAPEAV123@_N@Z\n ?_New_Locimp@_Locimp@locale@std@@SAPEAV123@AEBV123@@Z\n' > msvcp.def
printf 'LIBRARY kernel32.dll\nEXPORTS\n ExitProcess\n' > kernel.def
for lib in msvcp kernel; do
    link /lib /def:"$lib.def" /machine:x64 /out:"$lib.lib"
done
arch -arm64 "$clang" --target=x86_64-pc-windows-msvc -x c++ -std=c++20 -O1 -Wall -Wextra -Werror -ffreestanding -fno-builtin -fno-exceptions -fno-rtti -fno-stack-protector -fno-vectorize -fno-slp-vectorize -c "$here/msvc-locale-lifetime.cpp" -o guest.obj
link /entry:entry /subsystem:console /nodefaultlib /timestamp:0 /machine:x64 /out:guest.exe guest.obj msvcp.lib kernel.lib
if [ "${1:-}" = --check ]; then cmp guest.exe "$here/msvc-locale-lifetime.exe"; else install -m 0644 guest.exe "$here/msvc-locale-lifetime.exe"; fi
