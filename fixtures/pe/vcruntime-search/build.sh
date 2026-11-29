#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# Build the original PE with native Clang and LLD from named import definitions.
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
native_check=$here/../../../scripts/check-native-tool.sh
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

scratch=$(mktemp -d "${TMPDIR:-/tmp}/xenora-vcruntime-search.XXXXXX")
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

import_library kernel32 ExitProcess

build_guest() {
    guest=$1
    source=$2
    shift 2
    import_library vcruntime140 "$@"
    arch -arm64 "$clang" --target=x86_64-pc-windows-msvc -ffreestanding -fno-builtin \
        -Wall -Wextra -Werror -O1 -c "$here/$source" -o guest.obj
    link /entry:entry /subsystem:console /nodefaultlib /timestamp:0 /machine:x64 \
        "/out:$guest" guest.obj kernel32.lib vcruntime140.lib
    if "$check"; then
        cmp "$guest" "$here/$guest"
    else
        install -m 0644 "$guest" "$here/$guest"
    fi
}

build_guest vcruntime-search.exe entry.c strchr strrchr strstr
build_guest vcruntime-wide-search.exe wide.c wcsrchr
