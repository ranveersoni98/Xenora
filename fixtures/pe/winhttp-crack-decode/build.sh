#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# Build the original WinHTTP URL component fixtures with native clang/LLD. No Windows SDK is
# needed: the import libraries come from the documented export names alone.
set -eu

usage() {
    echo "usage: $0 [--check]" >&2
    exit 2
}

case $# in
    0) check=false ;;
    1) [ "$1" = --check ] || usage; check=true ;;
    *) usage ;;
esac

here=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
native_check_dir=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
native_check=$native_check_dir/../../scripts/check-native-tool.sh
if [ ! -f "$native_check" ]; then
    native_check=$native_check_dir/../../../scripts/check-native-tool.sh
fi
clang=${CLANG:-/opt/homebrew/opt/llvm/bin/clang}
if [ -z "${CLANG:-}" ] && [ ! -x "$clang" ]; then
    clang=$(command -v clang)
fi
linker=${LLD_LINK:-/opt/homebrew/opt/lld/bin/lld-link}
if [ -z "${LLD_LINK:-}" ] && [ ! -x "$linker" ]; then
    linker="$(rustc --print sysroot)/lib/rustlib/aarch64-apple-darwin/bin/rust-lld"
fi
for tool in "$clang" "$linker"; do
    sh "$native_check" "$tool"
done
link() {
    case "${linker##*/}" in
        rust-lld) arch -arm64 "$linker" -flavor link "$@" ;;
        *) arch -arm64 "$linker" "$@" ;;
    esac
}

scratch=$(mktemp -d "${TMPDIR:-/tmp}/xenora-winhttp-crack-decode.XXXXXX")
trap 'rm -rf "$scratch"' EXIT
cd "$scratch"

import_library() {
    module=$1
    shift
    {
        printf 'LIBRARY %s.dll\nEXPORTS\n' "$module"
        printf '    %s\n' "$@"
    } > "$module.def"
    link /lib "/def:$module.def" /machine:x64 "/out:$module.lib"
}

import_library winhttp WinHttpCrackUrl
import_library kernel32 ExitProcess GetLastError

build_fixture() {
    source=$1
    output=$2
    arch -arm64 "$clang" --target=x86_64-pc-windows-msvc -O1 -Wall -Wextra -Werror \
        -ffreestanding -fno-builtin -fno-stack-protector -fno-vectorize -fno-slp-vectorize \
        -c "$here/$source" -o guest.obj
    link /entry:entry /subsystem:console /nodefaultlib /timestamp:0 /machine:x64 \
        "/out:$output" guest.obj kernel32.lib winhttp.lib
    if "$check"; then
        cmp "$output" "$here/$output"
    else
        install -m 0644 "$output" "$here/$output"
    fi
}

build_fixture entry.c winhttp-crack-decode.exe
build_fixture escape.c winhttp-crack-escape.exe
