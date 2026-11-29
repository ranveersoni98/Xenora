#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
set -eu

here=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
out=${1:?usage: build-images.sh OUTPUT}
mkdir -p "$out"
out=$(CDPATH= cd -- "$out" && pwd)

clang=${CLANG:-$(xcrun --find clang)}
linker=${LLD_LINK:-"$(rustc --print sysroot)/lib/rustlib/aarch64-apple-darwin/bin/rust-lld"}
test "$(uname -m)" = arm64
for tool in "$clang" "$linker"; do
    file -L "$tool"
    lipo -archs "$tool"
    lipo -verify_arch arm64 "$tool"
    otool -L "$tool"
done

link() {
    case "${linker##*/}" in
        rust-lld) arch -arm64 "$linker" -flavor link "$@" ;;
        *) arch -arm64 "$linker" "$@" ;;
    esac
}

scratch=$(mktemp -d "${TMPDIR:-/tmp}/xenora-module-tls-rss.XXXXXX")
trap 'rm -rf "$scratch"' EXIT
cd "$scratch"
arch -arm64 "$clang" --target=x86_64-pc-windows-msvc -O1 -ffreestanding \
    -Wall -Wextra -Werror -fno-stack-protector -c "$here/entry.c" -o entry.obj
arch -arm64 "$clang" --target=x86_64-pc-windows-msvc -c "$here/tls.s" -o tls.obj
link /entry:entry /subsystem:console /nodefaultlib /machine:x64 /timestamp:0 \
    /include:_tls_used "/out:$out/tls.exe" entry.obj tls.obj
link /entry:entry /subsystem:console /nodefaultlib /machine:x64 /timestamp:0 \
    "/out:$out/no-tls.exe" entry.obj
