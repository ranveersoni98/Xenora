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

scratch=$(mktemp -d "${TMPDIR:-/tmp}/xenora-hypot3.XXXXXX")
trap 'rm -rf "$scratch"' EXIT
cd "$scratch"

printf 'LIBRARY msvcp140_2.dll\nEXPORTS\n __std_smf_hypot3\n __std_smf_hypot3f\n' > msvcp.def
printf 'LIBRARY kernel32.dll\nEXPORTS\n ExitProcess\n' > kernel.def
for lib in msvcp kernel; do
    link /lib /def:"$lib.def" /machine:x64 /out:"$lib.lib"
done

"$clang" --target=x86_64-pc-windows-msvc -x c++ -std=c++20 -O1 -Wall -Wextra -Werror -ffreestanding -fno-builtin -fno-exceptions -fno-rtti -fno-stack-protector -c "$here/guest.cpp" -o guest.obj
link /entry:entry /subsystem:console /nodefaultlib /timestamp:0 /machine:x64 /out:"$out/msvc-hypot3.exe" guest.obj msvcp.lib kernel.lib
