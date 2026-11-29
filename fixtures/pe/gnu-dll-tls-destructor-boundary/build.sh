#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
set -eu

here=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
out=${1:?usage: build.sh OUTPUT}
mkdir -p "$out"
out=$(CDPATH= cd -- "$out" && pwd)

gxx=${MINGW_GXX:-/opt/homebrew/opt/mingw-w64/bin/x86_64-w64-mingw32-g++}
if [ ! -x "$gxx" ] && [ -z "${MINGW_GXX:-}" ]; then
    gxx=$(command -v x86_64-w64-mingw32-g++)
fi
native_tool() {
    file -L "$1"
    lipo -archs "$1"
    lipo "$1" -verify_arch arm64
    otool -L "$1"
}
test "$(uname -m)" = arm64
native_tool "$gxx"
test "$(arch -arm64 "$gxx" -dumpmachine)" = x86_64-w64-mingw32
for helper in cc1plus as ld collect2 nm; do
    tool=$(arch -arm64 "$gxx" "-print-prog-name=$helper")
    if [ ! -x "$tool" ]; then
        tool=$(command -v "$tool")
    fi
    native_tool "$tool"
done
nm=$tool
import_lib() {
    path=$(arch -arm64 "$gxx" "-print-file-name=$1")
    test "$path" != "$1" && test -f "$path"
    printf '%s\n' "$path"
}
stdcpp=$(import_lib libstdc++.dll.a)
libgcc=$(import_lib libgcc_s.a)
kernel=$(import_lib libkernel32.a)

scratch=$(mktemp -d "${TMPDIR:-/tmp}/xenora-gnu-tls-destructor.XXXXXX")
trap 'rm -rf "$scratch"' EXIT
cd "$scratch"
compile() {
    arch -arm64 "$gxx" "-$optimization" -std=c++17 -Wall -Wextra -Werror \
        -ffreestanding -fno-exceptions -fno-rtti -fno-stack-protector "$@"
}
for optimization in O1 O2; do
    images="$out/$optimization"
    mkdir -p "$images/control" "$images/destructor"
    compile -c "$here/provider.cpp" -o control.o
    compile -DNONTRIVIAL_TLS -c "$here/provider.cpp" -o destructor.o
    compile -c "$here/entry.cpp" -o entry.o
    for mode in control destructor; do
        arch -arm64 "$nm" "$mode.o" > "$images/$mode/provider.symbols"
        arch -arm64 "$gxx" -shared -nostdlib -Wl,--entry,DllMain,--image-base,0x180000000,--no-insert-timestamp \
            "-Wl,--out-implib,$mode.a" "$mode.o" "$stdcpp" "$libgcc" \
            -o "$images/$mode/xenora_tls_object.dll"
    done
    arch -arm64 "$gxx" -nostdlib -Wl,--entry,entry,--subsystem,console,--no-insert-timestamp \
        entry.o control.a "$kernel" -o "$images/tls-destructor.exe"
done
