#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
set -eu
here=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
output=${1:?usage: build.sh OUTPUT_DIRECTORY}
mkdir -p "$output"
output=$(CDPATH= cd -- "$output" && pwd)

clang=${CLANG:-$(xcrun --find clang)}
linker=${LLD_LINK:-$(rustc --print sysroot)/lib/rustlib/aarch64-apple-darwin/bin/rust-lld}
test "$(uname -m)" = arm64
for tool in "$clang" "$linker"; do
    file -L "$tool"
    lipo -archs "$tool"
    lipo "$tool" -verify_arch arm64
    otool -L "$tool"
done

link() {
    case "${linker##*/}" in
        rust-lld) arch -arm64 "$linker" -flavor link "$@" ;;
        *) arch -arm64 "$linker" "$@" ;;
    esac
}

scratch=$(mktemp -d "${TMPDIR:-/tmp}/xenora-crt-ldexp.XXXXXX")
trap 'rm -rf "$scratch"' EXIT
cd "$scratch"
printf 'LIBRARY kernel32.dll\nEXPORTS\n ExitProcess\n' > kernel.def
printf 'LIBRARY api-ms-win-crt-math-l1-1-0.dll\nEXPORTS\n ldexp\n' > math.def
printf 'LIBRARY api-ms-win-crt-runtime-l1-1-0.dll\nEXPORTS\n _errno\n' > runtime.def
for library in kernel math runtime; do
    link /lib /def:"$library.def" /machine:x64 /out:"$library.lib"
done
for optimization in 1 2; do
    arch -arm64 "$clang" --target=x86_64-pc-windows-msvc -std=c17 "-O$optimization" \
        -Wall -Wextra -Werror -ffreestanding -fno-builtin -fno-stack-protector \
        -fno-vectorize -fno-slp-vectorize -c "$here/entry.c" -o entry.obj
    link /entry:entry /subsystem:console /nodefaultlib /timestamp:0 /machine:x64 \
        /out:"$output/ldexp-O$optimization.exe" entry.obj kernel.lib math.lib runtime.lib
done
