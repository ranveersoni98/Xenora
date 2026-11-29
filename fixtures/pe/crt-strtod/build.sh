#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# Build the original strtod guests with native Clang and LLD. No Windows SDK
# is needed: the import libraries come from the documented export names alone.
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
native_check="$here/../../../scripts/check-native-tool.sh"
clang=${CLANG:-/opt/homebrew/opt/llvm/bin/clang}
if [ -z "${CLANG:-}" ] && [ ! -x "$clang" ]; then
    clang=$(command -v clang)
fi
linker=${LLD_LINK:-/opt/homebrew/opt/lld/bin/lld-link}
if [ -z "${LLD_LINK:-}" ] && [ ! -x "$linker" ]; then
    linker="$(rustc --print sysroot)/lib/rustlib/aarch64-apple-darwin/bin/rust-lld"
fi
for tool in "$clang" "$linker"; do
    sh "$native_check" "$tool" >/dev/null
done
link() {
    case "${linker##*/}" in
        rust-lld) arch -arm64 "$linker" -flavor link "$@" ;;
        *) arch -arm64 "$linker" "$@" ;;
    esac
}

scratch=$(mktemp -d "${TMPDIR:-/tmp}/xenora-crt-strtod.XXXXXX")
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

convert=api-ms-win-crt-convert-l1-1-0
import_library "$convert" strtod
import_library ucrtbase strtod _errno
import_library kernel32 ExitProcess

compile() {
    output=$1
    shift
    arch -arm64 "$clang" --target=x86_64-pc-windows-msvc -x c++ -std=c++20 \
        -O1 -Wall -Wextra -Werror -ffreestanding -fno-builtin -fno-exceptions \
        -fno-rtti -fno-stack-protector "$@" -c "$here/guest.cpp" -o "$output"
}
compile guest.obj
compile guest-rounding-control.obj -DXENORA_CONTROL_ROUNDING
compile guest-end-control.obj -DXENORA_CONTROL_END

link_guest() {
    object=$1
    output=$2
    shift 2
    link /entry:entry /subsystem:console /nodefaultlib /timestamp:0 /machine:x64 \
        "/out:$output" "$object" kernel32.lib "$@"
}
link_guest guest.obj crt-strtod.exe "$convert.lib" ucrtbase.lib
link_guest guest.obj crt-strtod-canonical.exe ucrtbase.lib
link_guest guest-rounding-control.obj crt-strtod-rounding-control.exe "$convert.lib" ucrtbase.lib
link_guest guest-end-control.obj crt-strtod-end-control.exe "$convert.lib" ucrtbase.lib

for output in crt-strtod.exe crt-strtod-canonical.exe \
    crt-strtod-rounding-control.exe crt-strtod-end-control.exe; do
    if "$check"; then
        cmp "$output" "$here/$output"
    else
        install -m 0644 "$output" "$here/$output"
    fi
done
