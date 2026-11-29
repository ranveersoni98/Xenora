#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
set -eu

here=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
output=${1:?provide an output directory}
mkdir -p "$output"
output=$(CDPATH= cd -- "$output" && pwd)
clang=${CLANG:-$(xcrun --find clang)}
linker=${LLD_LINK:-$(rustc --print sysroot)/lib/rustlib/aarch64-apple-darwin/bin/rust-lld}
test "$(uname -m)" = arm64
for tool in "$clang" "$linker"; do
    sh "$here/../../../scripts/check-native-tool.sh" "$tool"
done

link() {
    case "${linker##*/}" in
        rust-lld) arch -arm64 "$linker" -flavor link "$@" ;;
        *) arch -arm64 "$linker" "$@" ;;
    esac
}

compile() {
    arch -arm64 "$clang" --target=x86_64-pc-windows-msvc -O2 -Wall -Wextra -Werror \
        -ffreestanding -fno-builtin -fno-stack-protector "$@"
}

scratch=$(mktemp -d "${TMPDIR:-/tmp}/xenora-package-detach.XXXXXX")
trap 'rm -rf "$scratch"' EXIT
cd "$scratch"
printf 'LIBRARY kernel32.dll\nEXPORTS\n ExitProcess\n' > kernel.def
link /lib /machine:x64 /def:kernel.def /out:kernel.lib
compile -c "$here/root.c" -o root.obj
for fail in 0 1; do
    mkdir -p "$output/$fail"
    compile "-DFAIL_DETACH=$fail" -c "$here/provider.c" -o provider.obj
    link /dll /entry:DllMain /nodefaultlib /dynamicbase /timestamp:0 /machine:x64 \
        "/out:$output/$fail/provider.dll" /implib:provider.lib provider.obj
done
link /entry:entry /subsystem:console /nodefaultlib /dynamicbase /timestamp:0 /machine:x64 \
    "/out:$output/root.exe" root.obj provider.lib kernel.lib

if [ "${2:-}" = --with-export ]; then
    printf 'LIBRARY kernel32.dll\nEXPORTS\n ExitProcess\n CreateFileA\n WriteFile\n CloseHandle\n' > kernel-export.def
    link /lib /machine:x64 /def:kernel-export.def /out:kernel-export.lib
    compile -c "$here/export.c" -o export.obj
    link /entry:entry /subsystem:console /nodefaultlib /dynamicbase /timestamp:0 /machine:x64 \
        "/out:$output/export.exe" export.obj provider.lib kernel-export.lib
fi
