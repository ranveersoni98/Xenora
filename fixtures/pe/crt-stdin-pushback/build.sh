#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
set -eu
here=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
clang=${CLANG:-$(xcrun --find clang)}
linker=${LLD_LINK:-$(rustc --print sysroot)/lib/rustlib/aarch64-apple-darwin/bin/rust-lld}
test "$(uname -m)" = arm64
for tool in "$clang" "$linker"; do
    file -L "$tool"
    lipo -archs "$tool"
    lipo "$tool" -verify_arch arm64
    otool -L "$tool"
done
output=${1:?usage: build.sh OUTPUT_DIRECTORY}
mkdir -p "$output"
output=$(CDPATH= cd -- "$output" && pwd)
scratch=$(mktemp -d "${TMPDIR:-/tmp}/xenora-crt-stdin-pushback.XXXXXX")
trap 'rm -rf "$scratch"' EXIT
cd "$scratch"
link() {
    case "${linker##*/}" in
        rust-lld) arch -arm64 "$linker" -flavor link "$@" ;;
        *) arch -arm64 "$linker" "$@" ;;
    esac
}
printf 'LIBRARY kernel32.dll\nEXPORTS\n ExitProcess\n' > kernel.def
cat > stdio.def <<'EOF'
LIBRARY api-ms-win-crt-stdio-l1-1-0.dll
EXPORTS
    __acrt_iob_func
    __stdio_common_vfscanf
    _close
    _dup
    _dup2
    _pipe
    _read
    _write
    clearerr
    feof
    ferror
    fgetc
    fgets
    fread
    getchar
    ungetc
EOF
for library in kernel stdio; do
    link /lib /def:"$library.def" /machine:x64 /out:"$library.lib"
done
for optimization in 1 2; do
    arch -arm64 "$clang" --target=x86_64-pc-windows-msvc -std=c17 "-O$optimization" \
        -Wall -Wextra -Werror -ffreestanding -fno-builtin -fno-stack-protector \
        -fno-vectorize -fno-slp-vectorize -c "$here/entry.c" -o entry.obj
    link /entry:entry /subsystem:console /nodefaultlib /timestamp:0 /machine:x64 \
        /out:"$output/stdin-pushback-O$optimization.exe" entry.obj kernel.lib stdio.lib
done
