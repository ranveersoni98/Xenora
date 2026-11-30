#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
set -eu

here=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
out=${1:?usage: build.sh OUTPUT_DIRECTORY}
mkdir -p "$out"
out=$(CDPATH= cd -- "$out" && pwd)

clang=${CLANG:-$(xcrun --find clang)}
linker=$(sh "$here/../../../scripts/find-win64-linker.sh")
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

scratch=$(mktemp -d "${TMPDIR:-/tmp}/xenora-msvc-roundtrip.XXXXXX")
trap 'rm -rf "$scratch"' EXIT
cd "$scratch"

printf 'LIBRARY kernel32.dll\nEXPORTS\n ExitProcess\n' > kernel32.def
link /lib /machine:x64 /def:kernel32.def /out:kernel32.lib

printf 'LIBRARY api-ms-win-crt-convert-l1-1-0.dll\nEXPORTS\n atoll\n' > convert.def
link /lib /machine:x64 /def:convert.def /out:convert.lib

printf 'LIBRARY api-ms-win-crt-math-l1-1-0.dll\nEXPORTS\n exp2f\n log2f\n' > math.def
link /lib /machine:x64 /def:math.def /out:math.lib

printf 'LIBRARY api-ms-win-crt-string-l1-1-0.dll\nEXPORTS\n strcpy_s\n strcat_s\n' > string.def
link /lib /machine:x64 /def:string.def /out:string.lib

arch -arm64 "$clang" --target=x86_64-pc-windows-msvc -O2 -Wall -Wextra -Werror \
    -ffreestanding -fno-builtin -fno-stack-protector -c "$here/entry.c" -o entry.obj

link /entry:entry /subsystem:console /nodefaultlib /dynamicbase /timestamp:0 /machine:x64 \
    "/out:$out/msvc-stream-roundtrip.exe" entry.obj kernel32.lib convert.lib math.lib string.lib
