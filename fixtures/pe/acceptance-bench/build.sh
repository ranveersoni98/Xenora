#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# Build the V8 call loop with a service call, a local call and no call.
# `--check` rebuilds into a scratch directory and compares the images.
set -eu

case $# in
    0) check=false ;;
    1) [ "$1" = --check ] || { echo "usage: $0 [--check]" >&2; exit 2; }; check=true ;;
    *) echo "usage: $0 [--check]" >&2; exit 2 ;;
esac

here=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
native_check=$here/../../../scripts/check-native-tool.sh
clang=${CLANG:-/opt/homebrew/opt/llvm/bin/clang}
linker=${LLD_LINK:-/opt/homebrew/bin/lld-link}
if [ -z "${CLANG:-}" ] && [ ! -x "$clang" ]; then
    clang=$(command -v clang)
fi
for tool in "$clang" "$linker"; do
    sh "$native_check" "$tool"
done

scratch=$(mktemp -d "${TMPDIR:-/tmp}/xenora-acceptance-bench.XXXXXX")
trap 'rm -rf "$scratch"' EXIT
cd "$scratch"
printf 'LIBRARY kernel32.dll\nEXPORTS\n    ExitProcess\n    GetCurrentProcessId\n' > kernel32.def
arch -arm64 "$linker" /lib /machine:x64 /def:kernel32.def /out:kernel32.lib
build() {
    name=$1
    shift
    arch -arm64 "$clang" --target=x86_64-pc-windows-msvc -std=c17 -O1 -Wall -Wextra -Werror \
        -ffreestanding -fno-builtin -fno-stack-protector -mno-stack-arg-probe "$@" \
        -c "$here/calls.c" -o "$name.obj"
    arch -arm64 "$linker" /entry:entry /subsystem:console /nodefaultlib /timestamp:0 \
        /machine:x64 /out:"$name.exe" "$name.obj" kernel32.lib
    if "$check"; then
        cmp "$name.exe" "$here/$name.exe"
    else
        install -m 0644 "$name.exe" "$here/$name.exe"
    fi
}
build service-calls
build local-calls -DLOCAL
build empty-calls -DEMPTY -Wno-unused-function
