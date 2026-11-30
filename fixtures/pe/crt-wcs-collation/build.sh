#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# Build the original wide-collation guests with native Clang and LLD. The
# import libraries come from the documented export names alone; no Windows
# SDK or CRT binary is used.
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
test "$(uname -m)" = arm64
for tool in "$clang" "$linker"; do
    sh "$native_check" "$tool" >/dev/null
done
link() {
    case "${linker##*/}" in
        rust-lld) arch -arm64 "$linker" -flavor link "$@" ;;
        *) arch -arm64 "$linker" "$@" ;;
    esac
}

scratch=$(mktemp -d "${TMPDIR:-/tmp}/xenora-crt-wcs-collation.XXXXXX")
trap 'rm -rf "$scratch"' EXIT
cd "$scratch"

string=api-ms-win-crt-string-l1-1-0
printf 'LIBRARY %s.dll\nEXPORTS\n wcscmp\n wcscoll\n wcsxfrm\n' "$string" > string.def
printf 'LIBRARY kernel32.dll\nEXPORTS\n ExitProcess\n' > kernel.def
link /lib /def:string.def /machine:x64 /out:string.lib
link /lib /def:kernel.def /machine:x64 /out:kernel.lib

compile() {
    output=$1
    optimization=$2
    shift 2
    arch -arm64 "$clang" --target=x86_64-pc-windows-msvc -std=c17 \
        "-O$optimization" -Wall -Wextra -Werror -ffreestanding -fno-builtin \
        -fno-stack-protector "$@" -c "$here/entry.c" -o "$output"
}

link_guest() {
    object=$1
    output=$2
    link /entry:entry /subsystem:console /nodefaultlib /timestamp:0 /machine:x64 \
        "/out:$output" "$object" kernel.lib string.lib
}

outputs=
for optimization in 1 2; do
    compile "guest-$optimization.obj" "$optimization"
    compile "guest-$optimization-sign-control.obj" "$optimization" -DXENORA_CONTROL_SIGN
    compile "guest-$optimization-guard-control.obj" "$optimization" -DXENORA_CONTROL_GUARD
    for variant in positive sign-control guard-control; do
        case $variant in
            positive) object="guest-$optimization.obj" ;;
            *) object="guest-$optimization-$variant.obj" ;;
        esac
        output="crt-wcs-collation-O$optimization-$variant.exe"
        link_guest "$object" "$output"
        outputs="$outputs $output"
    done
done

for output in $outputs; do
    if "$check"; then
        cmp "$output" "$here/$output"
    else
        install -m 0644 "$output" "$here/$output"
    fi
done
