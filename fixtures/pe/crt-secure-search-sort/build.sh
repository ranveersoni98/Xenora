#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
set -eu
here=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
out=${1:?usage: build.sh OUTPUT}
mkdir -p "$out"
out=$(CDPATH= cd -- "$out" && pwd)
clang=${CLANG:-$(xcrun --find clang)}
linker=${LLD_LINK:-$(rustc --print sysroot)/lib/rustlib/aarch64-apple-darwin/bin/rust-lld}
test "$(uname -m)" = arm64
for tool in "$clang" "$linker"; do
    "$here/../../../scripts/check-native-tool.sh" "$tool"
done
scratch=$(mktemp -d "${TMPDIR:-/tmp}/xenora-crt-secure-search-sort.XXXXXX")
trap 'rm -rf "$scratch"' EXIT
cd "$scratch"

link() {
    case "${linker##*/}" in
        rust-lld) set -- -flavor link "$@" ;;
    esac
    arch -arm64 "$linker" "$@"
}
printf 'LIBRARY api-ms-win-crt-utility-l1-1-0.dll\nEXPORTS\n qsort_s\n bsearch_s\n' > utility.def
printf 'LIBRARY ucrtbase.dll\nEXPORTS\n _errno\n _set_invalid_parameter_handler\n' > ucrt.def
printf 'LIBRARY kernel32.dll\nEXPORTS\n ExitProcess\n' > kernel.def
for module in utility ucrt kernel; do
    link /lib "/def:$module.def" /machine:x64 "/out:$module.lib"
done

for optimization in 1 2; do
    for test in 0 1 2 3 4 5 6 7 8 9; do
        arch -arm64 "$clang" --target=x86_64-pc-windows-msvc -std=c17 "-O$optimization" \
            -Wall -Wextra -Werror -ffreestanding -fno-builtin -fno-stack-protector \
            -fno-vectorize -fno-slp-vectorize "-DTEST_CASE=$test" -c "$here/entry.c" -o guest.obj
        link /entry:entry /subsystem:console /nodefaultlib /timestamp:0 /machine:x64 \
            "/out:$out/O$optimization-$test.exe" guest.obj utility.lib ucrt.lib kernel.lib
    done
done
