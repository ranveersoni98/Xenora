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
link() {
    case "${linker##*/}" in
        rust-lld) arch -arm64 "$linker" -flavor link "$@" ;;
        *) arch -arm64 "$linker" "$@" ;;
    esac
}
scratch=$(mktemp -d "${TMPDIR:-/tmp}/xenora-crt-strftime.XXXXXX")
trap 'rm -rf "$scratch"' EXIT
cd "$scratch"
printf 'LIBRARY api-ms-win-crt-time-l1-1-0.dll\nEXPORTS\n strftime\n wcsftime\n' > time.def
printf 'LIBRARY kernel32.dll\nEXPORTS\n ExitProcess\n' > kernel.def
printf 'LIBRARY ucrtbase.dll\nEXPORTS\n _errno\n _set_invalid_parameter_handler\n' > ucrt.def
for library in time kernel ucrt; do
    link /lib /def:"$library.def" /machine:x64 /out:"$library.lib"
done
build() {
    arch -arm64 "$clang" --target=x86_64-pc-windows-msvc -std=c17 -O1 -Wall -Wextra -Werror \
        -ffreestanding -fno-builtin -fno-stack-protector -fno-vectorize -fno-slp-vectorize \
        -DCASE_LITERAL="$2" -c "$here/entry.c" -o guest.obj
    link /entry:entry /subsystem:console /nodefaultlib /timestamp:0 \
        /machine:x64 /out:"$output/$1.exe" guest.obj time.lib kernel.lib
}
build literal 1
build directives 0

build_calendar() {
    arch -arm64 "$clang" --target=x86_64-pc-windows-msvc -std=c17 "-O$2" -Wall -Wextra -Werror \
        -ffreestanding -fno-builtin -fno-stack-protector -fno-vectorize -fno-slp-vectorize \
        -DWIDE_CALENDAR="$3" -c "$here/calendar.c" -o guest.obj
    link /entry:entry /subsystem:console /nodefaultlib /timestamp:0 \
        /machine:x64 /out:"$output/$1-O$2.exe" guest.obj time.lib kernel.lib ucrt.lib
}
for optimization in 1 2; do
    build_calendar calendar-narrow "$optimization" 0
    build_calendar calendar-wide "$optimization" 1
done
