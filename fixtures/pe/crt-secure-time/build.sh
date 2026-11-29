#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# Build the original secure CRT time guests with native Clang and LLD.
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

scratch=$(mktemp -d "${TMPDIR:-/tmp}/xenora-crt-secure-time.XXXXXX")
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

time_api=api-ms-win-crt-time-l1-1-0
import_library "$time_api" _gmtime64_s _localtime64_s
import_library kernel32 ExitProcess
import_library ucrtbase 'ucrt_gmtime64_s == _gmtime64_s' \
    'ucrt_localtime64_s == _localtime64_s' _errno _set_invalid_parameter_handler

for mode in normal default; do
    define=
    [ "$mode" = normal ] || define=-DDEFAULT_INVALID
    arch -arm64 "$clang" --target=x86_64-pc-windows-msvc -O1 -Wall -Wextra -Werror \
        -ffreestanding -fno-builtin -fno-stack-protector -fno-vectorize -fno-slp-vectorize \
        $define -c "$here/entry.c" -o guest.obj
    name=crt-secure-time.exe
    [ "$mode" = normal ] || name=crt-secure-time-default.exe
    link /entry:entry /subsystem:console /nodefaultlib /timestamp:0 /machine:x64 \
        "/out:$name" guest.obj kernel32.lib "$time_api.lib" ucrtbase.lib
    if "$check"; then
        cmp "$name" "$here/$name"
    else
        install -m 0644 "$name" "$here/$name"
    fi
done
